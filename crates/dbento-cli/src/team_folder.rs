//! `dbento team join | status | sync | resolve | unlink`: one core call each, printed and mapped
//! to an exit code, plus `sync --watch`, which keeps a driver running. Results go to stdout,
//! notes to stderr.

use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbento_core::paths::StatePaths;
use dbento_core::{
    ApiError, BindingRecord, CancelFlag, CloneError, FolderSync, FolderSyncError, GitError,
    GitOptions, HeldBack, JoinError, LeftOut, OpenConflict, Refusal, ServerUrl, Settle,
    SubmoduleMove, SyncConfig, SyncError, SyncOutcome, SyncState, SyncStatus, TeamAccount,
    TeamDeletes, TeamFile, TeamResolveError, TeamSync, TokenStore, WatchEvent, WorkspaceWatcher,
    display_key, secret_env_var, team_bring_back, team_conflicts, team_join, team_question,
    team_resolve, team_sync, unpushed,
};

use crate::Exit;
use crate::confirm::{confirm, stdin_is_terminal};
use crate::interrupt::Interrupt;
use crate::team::{api_failed, failed};
use crate::team_conflicts::{Commands, gone, list, print_conflicts, refused};
use crate::team_held_back::Meant;
use crate::{team_held_back, team_left_out};

const NOT_BOUND: &str = "not a team workspace; join it with `dbento team join`";

/// Clones workspace `name` of `server` into `dir` and binds it.
pub(crate) fn join(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    server: &str,
    name: &str,
    dir: &Path,
    user: Option<&str>,
) -> Exit {
    let server = match ServerUrl::parse(server) {
        Ok(server) => server,
        Err(e) => return failed(e),
    };
    match team_join(tokens, paths, &server, user, name, dir, &GitOptions::new()) {
        Ok(b) => {
            eprintln!("joined {}/{} into {}", b.team, b.workspace, dir.display());
            Exit::Ok
        }
        Err(e @ JoinError::SignedOut { .. }) => signed_out(&e),
        Err(JoinError::Api(e)) => api_failed(&e),
        Err(JoinError::Clone(CloneError::Git(GitError::Missing))) => git_missing(),
        Err(e) => failed(e),
    }
}

/// Prints the binding of `dir`, its last failure, the question the next sync would ask, every open
/// conflict and the files that stay here. It changes nothing, waits for no lock and asks no server:
/// "signed in" means a stored token.
pub(crate) fn status(tokens: &dyn TokenStore, paths: &StatePaths, dir: &Path) -> Exit {
    let data = match TeamFile::new(&paths.team).load() {
        Ok(data) => data,
        Err(e) => return failed(e),
    };
    let Some((folder, b)) = data.binding_for(dir) else {
        return failed(NOT_BOUND);
    };
    let has_token = ServerUrl::parse(&b.server)
        .ok()
        .map(|server| TeamAccount::new(server, b.username.as_str()))
        .and_then(|account| tokens.get(&account).ok().flatten())
        .is_some();
    let ahead = match unpushed(&b.to_binding(&folder), &GitOptions::new()) {
        Ok(n) => n.to_string(),
        Err(e) => format!("unknown ({e})"),
    };
    let last = b.last_synced.map_or_else(|| "never".to_owned(), ago);
    let state = if has_token { "signed in" } else { "signed out" };
    let rows = [
        ("workspace", format!("{}/{}", b.team, b.workspace)),
        ("server", b.server.clone()),
        ("branch", b.branch.clone()),
        ("role", b.role.clone()),
        ("account", format!("{} ({state})", b.username)),
        ("unpushed", ahead),
        ("last sync", last),
    ];
    for (key, value) in rows {
        println!("{:<11}{}", format!("{key}:"), value);
    }
    if let Some(failed) = b.last_failure() {
        println!("failed {}: {}", ago(failed.at), failed.text);
    }
    let commands = Commands::for_folder(&folder);
    let question = team_question(paths, dir, &GitOptions::new());
    let is_asked = matches!(question, Ok(Some(_)));
    match question {
        Ok(None) => {}
        Ok(Some(deletes)) => {
            println!(
                "As of the last sync with the server: {deletes} {}",
                how_to_answer(&deletes, &commands)
            );
            for line in unnamed(&deletes) {
                println!("  {line}");
            }
        }
        // It tells of the files itself.
        Err(FolderSyncError::Sync(e @ SyncError::FlaggedRules { .. })) => println!("{e}"),
        Err(FolderSyncError::Sync(SyncError::UnderWay)) => {
            println!(
                "a sync is running or was interrupted; run {}",
                commands.team("sync")
            );
            if let Some(hint) = commands.where_to_run("it") {
                println!("{hint}");
            }
        }
        Err(e) => println!("cannot tell which files are missing or empty: {e}"),
    }
    let listed = list(paths, dir, &GitOptions::new());
    print_conflicts(&commands, &listed.open);
    for error in &listed.errors {
        println!("error: {error}");
    }
    team_held_back::in_status(paths, dir, &commands, is_asked);
    team_left_out::in_status(paths, dir);
    Exit::Ok
}

/// How long ago the unix time `at` was.
fn ago(at: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    format!("{}s ago", now.saturating_sub(at))
}

/// What a sync does about files that it has to ask about: those of the team's that are missing or
/// empty here, and those that a rule kept here until it went.
pub(crate) enum Answer {
    /// Asks at a terminal, and stops elsewhere.
    Ask,
    /// Deletes those the code was shown for, and asks about any others.
    Delete(String),
    /// Puts every missing file back before it syncs.
    BringBack,
    /// Sends those a rule kept here that the code was shown for.
    Share(String),
    /// Keeps all of those here for good before it syncs.
    KeepHere,
}

/// One sync of the folder bound at or around `dir`, and then every conflict still open, which
/// [`Listed::exit`](crate::team_conflicts::Listed::exit) counts in, and the files that stay here.
pub(crate) async fn sync(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    answer: Answer,
) -> Exit {
    let commands = commands_for(paths, dir);
    let (mut share, mut misfit) = (None, false);
    if let Answer::Share(code) = &answer {
        match team_held_back::meant(paths, dir, code) {
            Ok(Meant::Here(held)) => share = Some(held),
            Ok(Meant::Saved) => {}
            Ok(Meant::Nothing) => misfit = true,
            Err(e) => return sync_failed(&e, &commands),
        }
    }
    let done = sync_once(tokens, paths, dir, &commands, answer, share.clone()).await;
    let mut git = GitOptions::new();
    if done.is_none() {
        eprintln!("interrupted");
        // Whoever stopped it is not kept waiting for the list.
        git = git.timeout(Duration::from_secs(1));
    }
    // Outside a team workspace the error has said so, and nothing is listed.
    let listed = list(paths, dir, &git);
    listed.print(&commands);
    let exit = listed.exit(done.unwrap_or(Exit::Failed));
    team_held_back::unsent(paths, dir, &git, &commands);
    match done {
        Some(Exit::Ok | Exit::Conflicted) => {
            let shared = share.as_ref();
            if misfit {
                team_held_back::fits_nothing();
            } else if shared.is_some_and(|held| team_held_back::is_still_here(paths, dir, held)) {
                team_held_back::changed_since();
                misfit = true;
            }
            match team_left_out::after_sync(paths, dir, &commands, exit) {
                Exit::Ok if misfit => Exit::Unconfirmed,
                exit => exit,
            }
        }
        _ => exit,
    }
}

/// The commands for the folder bound at or around `dir`.
fn commands_for(paths: &StatePaths, dir: &Path) -> Commands {
    let data = TeamFile::new(&paths.team).load().ok();
    let bound = data.and_then(|d| d.binding_for(dir));
    Commands::for_folder(&bound.map_or_else(|| dir.to_owned(), |(folder, _)| folder))
}

/// The sync itself, which sends `share` as well, or `None` when Ctrl-C stopped it. A yes to missing
/// files counts for one try, so whatever goes missing meanwhile is asked about again.
async fn sync_once(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    commands: &Commands,
    answer: Answer,
    share: Option<HeldBack>,
) -> Option<Exit> {
    let mut code = None;
    match answer {
        Answer::Ask | Answer::Share(_) => {}
        Answer::KeepHere => {
            if let Err(e) = team_held_back::keep(paths, dir) {
                return Some(sync_failed(&e, commands));
            }
        }
        Answer::Delete(given) => code = Some(given),
        Answer::BringBack => match team_bring_back(paths, dir, &GitOptions::new()) {
            Ok(back) => {
                match back.paths.len() {
                    0 => println!("nothing to bring back"),
                    1 => println!("brought back 1 file"),
                    n => println!("brought back {n} files"),
                }
                for path in &back.kept_here {
                    let path = display_key(path);
                    println!("no longer to be sent, as .gitignore is back: {path}");
                }
            }
            Err(e) => return Some(sync_failed(&e, commands)),
        },
    }
    let options = || match &share {
        Some(held) => GitOptions::new().share(held.clone()),
        None => GitOptions::new(),
    };
    let mut base = options();
    let mut interrupt = None;
    loop {
        let e = match team_sync(tokens, paths, dir, &base) {
            Ok(done) => return Some(print_sync(&done)),
            Err(e) => e,
        };
        let FolderSyncError::Sync(SyncError::Unconfirmed { deletes, .. }) = &e else {
            // Only a Ctrl-C cancels a sync, and its press has said so already.
            if matches!(
                e,
                FolderSyncError::Sync(SyncError::Git(GitError::Cancelled))
            ) {
                return None;
            }
            return Some(sync_failed(&e, commands));
        };
        if let Some(code) = code.take() {
            if code == deletes.code() {
                base = options().delete_for_everyone(deletes.clone());
                continue;
            }
            eprintln!("The files changed since that code was shown.");
        }
        if !stdin_is_terminal() {
            return Some(unanswered(&e, deletes, commands));
        }
        // It takes over the signals for the rest of the process, so once is enough.
        let interrupt = match interrupt.take().map_or_else(Interrupt::install, Ok) {
            Ok(installed) => interrupt.insert(installed),
            Err(e) => return Some(failed(e)),
        };
        eprintln!("{e}");
        // The text above names only the first few, and the yes is for all of them.
        for line in deletes.list() {
            eprintln!("  {line}");
        }
        let question = match deletes.paths().len() {
            _ if !deletes.only_deletes() => "Sync anyway?".to_owned(),
            1 => "Delete this file for the whole team?".to_owned(),
            n => format!("Delete these {n} files for the whole team?"),
        };
        if !confirm(&question, false, interrupt).await {
            eprintln!("{}", how_to_answer(deletes, commands));
            return Some(Exit::Unconfirmed);
        }
        // From here on a first press stops git, as the handler no longer lets it end the process.
        let stop = CancelFlag::new();
        interrupt.arm_flag(stop.clone());
        base = options().delete_for_everyone(deletes.clone()).cancel(stop);
    }
}

/// Prints the question `e` about `deletes` where nobody is there to answer it.
fn unanswered(e: &dyn std::fmt::Display, deletes: &TeamDeletes, commands: &Commands) -> Exit {
    eprintln!("error: {e} {}", how_to_answer(deletes, commands));
    for line in unnamed(deletes) {
        eprintln!("  {line}");
    }
    Exit::Unconfirmed
}

/// The whole list of files where the text of the question about `deletes` names only some.
fn unnamed(deletes: &TeamDeletes) -> Vec<String> {
    if deletes.is_cut() {
        deletes.list()
    } else {
        Vec::new()
    }
}

/// The commands that answer the question about `deletes`.
fn how_to_answer(deletes: &TeamDeletes, commands: &Commands) -> String {
    let yes = match deletes.paths().len() {
        _ if !deletes.only_deletes() => "sync anyway",
        1 => "delete it for everyone",
        _ => "delete them for everyone",
    };
    let back = if deletes.missing() == 1 { "it" } else { "them" };
    let hint = commands.where_to_run("them");
    let hint = hint.map_or_else(String::new, |hint| format!(" {hint}"));
    format!(
        "Run {} to {yes}, or {} to get {back} back.{hint}",
        named(&commands.team(&format!("sync --delete {}", deletes.code()))),
        named(&commands.team("sync --bring-back")),
    )
}

/// `command` set apart from the words around it.
pub(crate) fn named(command: &str) -> String {
    // Quotes of its own would end the double ones early.
    let mark = if command.contains('"') { '`' } else { '"' };
    format!("{mark}{command}{mark}")
}

/// Settles the conflict on `rel`, or the one whose code `how` has, and lists those that are left,
/// which count for the exit code as they do after a sync; keeping mine or both syncs right after.
pub(crate) fn resolve(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    rel: Option<&str>,
    mut how: Settle,
) -> Exit {
    let commands = commands_for(paths, dir);
    let base = GitOptions::new();
    let open = match team_conflicts(paths, dir, &base) {
        Ok(list) => list.open,
        Err(e) => return failed(e),
    };
    let meant: Vec<&OpenConflict> = open
        .iter()
        .filter(|c| rel.is_none_or(|rel| c.is_at(rel)))
        .filter(|c| how.copy.as_ref().is_none_or(|code| *code == c.code))
        .collect();
    // It is said here, as a version that is gone must not be taken for the one there is now.
    let is_gone = |code: &str| {
        let now = list(paths, dir, &GitOptions::new());
        let exit = failed(gone(code, rel, &now.open));
        now.print(&commands);
        exit
    };
    let (rel, dropped) = match (&meant[..], &how.copy, rel) {
        ([], Some(code), _) => return is_gone(code),
        ([only], ..) => {
            // From here on this text is meant, whatever is saved for the path meanwhile.
            how.copy = Some(only.code.clone());
            let dropped = match (&only.copy, &only.submodule) {
                (None, _) => "delete",
                (Some(_), Some(_)) => "commit id",
                (Some(_), None) => "version",
            };
            (only.path.clone(), dropped)
        }
        (_, _, rel) => (rel.unwrap_or_default().to_owned(), "version"),
    };
    let mut synced = false;
    let exit = match team_resolve(tokens, paths, dir, &rel, &how, &base) {
        Ok(Some(done)) => {
            let exit = print_sync(&done);
            synced = matches!(exit, Exit::Ok | Exit::Conflicted);
            exit
        }
        Ok(None) => {
            eprintln!(
                "kept {} as it is in the folder; deleted your saved {dropped}",
                display_key(&rel)
            );
            Exit::Ok
        }
        Err(TeamResolveError::Sync(e)) => sync_failed(&e, &commands),
        Err(e) => {
            return match (&e, &how.copy) {
                (
                    TeamResolveError::Several { .. } | TeamResolveError::NoSavedCopy(_),
                    Some(code),
                ) => is_gone(code),
                _ => failed(refused(&commands, &rel, &how, &e)),
            };
        }
    };
    let left = list(paths, dir, &base);
    left.print(&commands);
    let exit = left.exit(exit);
    if synced {
        team_left_out::after_sync(paths, dir, &commands, exit)
    } else {
        exit
    }
}

/// Forgets the binding of the folder at or around `dir`; the files and history stay.
pub(crate) fn unlink(paths: &StatePaths, dir: &Path) -> Exit {
    let file = TeamFile::new(&paths.team);
    let removed = file.update(|d| {
        let (folder, _) = d.binding_for(dir)?;
        d.remove_binding(&folder).then_some(folder)
    });
    match removed {
        Ok(Some(folder)) => {
            eprintln!(
                "unlinked {}; the folder and its git history stay",
                folder.display()
            );
            Exit::Ok
        }
        Ok(None) => failed(NOT_BOUND),
        Err(e) => failed(e),
    }
}

/// Prints how a sync ended but for the conflicts, which are listed with those from before.
fn print_sync(done: &FolderSync) -> Exit {
    let name = full_name(&done.binding);
    let exit = match &done.outcome {
        SyncOutcome::Synced => {
            println!("synced {name}");
            Exit::Ok
        }
        SyncOutcome::ReadOnly => {
            println!("read-only: {name} is up to date with the server; nothing pushed");
            Exit::Ok
        }
        SyncOutcome::ReadOnlyBlocked(block) => {
            println!("read-only: {name} not updated. {block}");
            Exit::Ok
        }
        SyncOutcome::Refused(refusal) => {
            print_refused(refusal);
            Exit::Refused
        }
        SyncOutcome::Conflicted(_) => {
            println!("{name} has conflicts");
            Exit::Conflicted
        }
        _ => {
            println!("{name}: {:?}", done.outcome);
            Exit::Failed
        }
    };
    for r in &done.renames {
        println!(
            "renamed connection '{}' to '{}': move its secret with `dbento secret set {}` (or rename ${} to ${})",
            r.from,
            r.to,
            r.to,
            secret_env_var(&r.from),
            secret_env_var(&r.to)
        );
    }
    exit
}

fn print_refused(refusal: &Refusal) {
    for row in refusal.rows() {
        println!("refused: {row}");
    }
}

/// Keeps the folder bound at or around `dir` in sync until Ctrl-C, a sign-out, missing git or a
/// question, printing each new end state.
pub(crate) fn watch(tokens: Arc<dyn TokenStore>, paths: &StatePaths, dir: &Path) -> Exit {
    let data = match TeamFile::new(&paths.team).load() {
        Ok(data) => data,
        Err(e) => return failed(e),
    };
    let Some((folder, rec)) = data.binding_for(dir) else {
        return failed(NOT_BOUND);
    };
    let interrupt = match Interrupt::install() {
        Ok(interrupt) => interrupt,
        Err(e) => return failed(e),
    };
    // The status callback runs on the driver thread; it hands a final exit code back here.
    let code = Arc::new(AtomicI32::new(-1));
    let printer = Printer {
        commands: Commands::for_folder(&folder),
        name: full_name(&rec),
        server: rec.server.clone(),
        code: Arc::clone(&code),
        last: Mutex::new(None),
        open: Mutex::new(Vec::new()),
        held_back: Mutex::new(None),
        unsent: Mutex::new(None),
        left_out: Mutex::new(Vec::new()),
        unknown: Mutex::new(None),
    };
    let show = move |status| printer.show(status);
    let binding = rec.to_binding(&folder);
    let sync = match TeamSync::start_with(binding, tokens, paths, watch_config(), show) {
        Ok(sync) => Arc::new(sync),
        Err(e) => return failed(e),
    };
    // The watcher holds only a weak handle, so the sync is dropped, and flushed, on this thread.
    let target = Arc::downgrade(&sync);
    let watcher = WorkspaceWatcher::start(&folder, move |event| match event {
        WatchEvent::Changed => {
            if let Some(sync) = target.upgrade() {
                sync.changed();
            }
        }
        WatchEvent::Failed { reason } => watch_lost(&reason),
        _ => {}
    });
    let watcher = watcher.map_err(|e| watch_lost(&e.to_string())).ok();
    while !interrupt.stopped() && code.load(Ordering::SeqCst) < 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(watcher);
    // A save reported just as the watcher stopped may hold the sync a moment longer.
    let mut sync = sync;
    loop {
        match Arc::try_unwrap(sync) {
            Ok(last) => break drop(last),
            Err(held) => {
                sync = held;
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    match code.load(Ordering::SeqCst) {
        c if c == Exit::SignedOut as i32 => Exit::SignedOut,
        c if c == Exit::Failed as i32 => Exit::Failed,
        c if c == Exit::Unconfirmed as i32 => Exit::Unconfirmed,
        _ => Exit::Ok,
    }
}

/// The pace of `--watch`. Debug builds take `DBENTO_TEST_POLL_MS`, so tests need not wait a minute.
fn watch_config() -> SyncConfig {
    let config = SyncConfig::new();
    let poll = std::env::var("DBENTO_TEST_POLL_MS").ok();
    match poll.and_then(|ms| ms.parse().ok()) {
        Some(ms) if cfg!(debug_assertions) => config.poll_every(Duration::from_millis(ms)),
        _ => config,
    }
}

fn watch_lost(reason: &str) {
    eprintln!(
        "warning: not watching the folder ({reason}); local saves sync when the server changes or on the next start"
    );
}

/// An end state as `--watch` compares it: the state, its read-only note and, for a sync, when.
type EndState = (SyncState, Option<String>, Option<SystemTime>);

/// Turns `--watch` statuses into lines: one per new end state, none for progress, and the open
/// conflicts and the files that stay here whenever they are others than before.
struct Printer {
    commands: Commands,
    name: String,
    server: String,
    code: Arc<AtomicI32>,
    last: Mutex<Option<EndState>>,
    /// The path and code of each conflict printed last, and what was told of a repository: its
    /// commands are out of date once the team moves on.
    open: Mutex<Vec<(String, String, Option<SubmoduleMove>)>>,
    /// The files that wait for an answer, as printed last.
    held_back: Mutex<Option<HeldBack>>,
    /// The files that are saved but not sent, as printed last.
    unsent: Mutex<Option<HeldBack>>,
    /// The files that stay here, as printed last.
    left_out: Mutex<Vec<LeftOut>>,
    /// Why that could not be told, as printed last.
    unknown: Mutex<Option<String>>,
}

impl Printer {
    fn show(&self, status: SyncStatus) {
        let conflicts = status.conflicts.clone();
        // Its end says that another question stands.
        let another = matches!(status.state, SyncState::Unconfirmed(_));
        let held_back = status.held_back.clone().filter(|_| !another);
        let unsent = status.unsent.clone();
        let (left_out, reads) = (status.left_out.clone(), status.state == SyncState::ReadOnly);
        let unknown = status.failed.as_ref().filter(|failed| failed.look);
        let unknown = unknown.map(|failed| failed.text.clone());
        self.show_end(status);
        self.show_conflicts(&conflicts);
        self.show_unsent(unsent);
        if !another {
            self.show_held_back(held_back);
        }
        let mut told = self.unknown.lock().unwrap_or_else(|e| e.into_inner());
        if *told != unknown {
            if let Some(why) = &unknown {
                println!("error: {why}");
            }
            *told = unknown;
        }
        let mut last = self.left_out.lock().unwrap_or_else(|e| e.into_inner());
        if !team_left_out::is_same_note(&last, &left_out) {
            // For a reader the files stay all the same: they send nothing.
            if !reads {
                team_left_out::changed(&left_out);
            }
            *last = left_out;
        }
    }

    /// That they went is told by the sync that sent them, and that they stay by the command that said
    /// so.
    fn show_unsent(&self, now: Option<HeldBack>) {
        let mut last = self.unsent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(unsent) = now.as_ref().filter(|_| *last != now) {
            team_held_back::tell_unsent(unsent, &self.commands);
        }
        *last = now;
    }

    fn show_held_back(&self, now: Option<HeldBack>) {
        let mut last = self.held_back.lock().unwrap_or_else(|e| e.into_inner());
        if *last == now {
            return;
        }
        match &now {
            Some(held) => team_held_back::ask(held, &self.commands),
            None => println!("no file waits for an answer any more"),
        }
        *last = now;
    }

    fn show_conflicts(&self, conflicts: &[OpenConflict]) {
        let now: Vec<_> = conflicts
            .iter()
            .map(|c| (c.path.clone(), c.code.clone(), c.submodule.clone()))
            .collect();
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if *open == now {
            return;
        }
        if now.is_empty() {
            println!("all conflicts settled");
        } else {
            print_conflicts(&self.commands, conflicts);
        }
        *open = now;
    }

    fn show_end(&self, status: SyncStatus) {
        let SyncStatus {
            state,
            note,
            last_synced,
            ..
        } = status;
        if matches!(
            state,
            SyncState::Committing | SyncState::Pulling | SyncState::Pushing
        ) {
            return;
        }
        // Each completed sync stamps a new time, so every push gets a line; retries stay deduped.
        let stamp = (state == SyncState::Synced)
            .then_some(last_synced)
            .flatten();
        let end = (state, note, stamp);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref() == Some(&end) {
            return;
        }
        let name = &self.name;
        match &end {
            (SyncState::Synced, ..) => println!("synced {name}"),
            (SyncState::ReadOnly, None, _) => println!("read-only: following {name}"),
            (SyncState::ReadOnly, Some(note), _) => {
                println!("read-only: {name} not updated; {note}");
            }
            (SyncState::Refused(refusal), ..) => print_refused(refusal),
            (SyncState::Offline, ..) => println!("offline; retrying"),
            (SyncState::Busy, ..) => {
                println!("busy: another Dbento is syncing this workspace; retrying");
            }
            (SyncState::Failed(text), ..) => println!("error: {text}"),
            (SyncState::SignedOut, ..) => {
                eprintln!(
                    "error: signed out of {}; run dbento team login",
                    self.server
                );
                self.code.store(Exit::SignedOut as i32, Ordering::SeqCst);
            }
            (SyncState::Unconfirmed(deletes), ..) => {
                let exit = unanswered(deletes, deletes, &self.commands);
                self.code.store(exit as i32, Ordering::SeqCst);
            }
            (SyncState::GitMissing, ..) => {
                eprintln!("error: git is not installed");
                self.code.store(Exit::Failed as i32, Ordering::SeqCst);
            }
            _ => {}
        }
        *last = Some(end);
    }
}

fn full_name(b: &BindingRecord) -> String {
    format!("{}/{}", b.team, b.workspace)
}

fn sync_failed(e: &FolderSyncError, commands: &Commands) -> Exit {
    match e {
        FolderSyncError::SignedOut { .. } | FolderSyncError::Api(ApiError::Unauthenticated) => {
            signed_out(e)
        }
        FolderSyncError::Api(api) => api_failed(api),
        FolderSyncError::Sync(SyncError::Git(GitError::Missing)) => git_missing(),
        FolderSyncError::Sync(asked @ SyncError::Unconfirmed { deletes, .. }) => {
            unanswered(asked, deletes, commands)
        }
        _ => failed(e),
    }
}

fn signed_out(e: &dyn std::fmt::Display) -> Exit {
    eprintln!("error: {e}");
    Exit::SignedOut
}

fn git_missing() -> Exit {
    failed("git is not installed")
}
