//! `dbento team join | status | sync | resolve | unlink`: one core call each, printed and mapped
//! to an exit code, plus `sync --watch`, which keeps a driver running. Results go to stdout,
//! notes to stderr.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbento_core::paths::StatePaths;
use dbento_core::{
    ApiError, BindingRecord, CancelFlag, CloneError, ConflictFile, ConflictKind, FolderSync,
    FolderSyncError, GitError, GitOptions, JoinError, OpenConflict, Refusal, Resolution, ServerUrl,
    Settle, SyncError, SyncOutcome, SyncState, SyncStatus, TeamAccount, TeamDeletes, TeamFile,
    TeamResolveError, TeamSync, TokenStore, WatchEvent, WorkspaceWatcher, display_key,
    secret_env_var, team_bring_back, team_conflicts, team_join, team_resolve, team_sync, unpushed,
};

use crate::Exit;
use crate::confirm::{confirm, stdin_is_terminal};
use crate::interrupt::Interrupt;
use crate::team::{api_failed, failed};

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

/// Prints the binding of `dir` without calling the network: "signed in" means a stored token.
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
    let last = match b.last_synced {
        None => "never".to_owned(),
        Some(at) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            format!("{}s ago", now.saturating_sub(at))
        }
    };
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
    Exit::Ok
}

/// What a sync does about missing files of the team's that it would have to ask about.
pub(crate) enum Answer {
    /// Asks at a terminal, and stops elsewhere.
    Ask,
    /// Deletes those the code was shown for, and asks about any others.
    Delete(String),
    /// Puts every missing file back before it syncs.
    BringBack,
}

/// One sync of the folder bound at or around `dir`. A yes counts for one try, so whatever goes
/// missing meanwhile is asked about again.
pub(crate) async fn sync(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    answer: Answer,
) -> Exit {
    let mut code = None;
    match answer {
        Answer::Ask => {}
        Answer::Delete(given) => code = Some(given),
        Answer::BringBack => match team_bring_back(paths, dir, &GitOptions::new()) {
            Ok(back) => match back.len() {
                0 => println!("nothing to bring back"),
                1 => println!("brought back 1 file"),
                n => println!("brought back {n} files"),
            },
            Err(e) => return sync_failed(&e),
        },
    }
    let mut base = GitOptions::new();
    let mut interrupt = None;
    loop {
        let e = match team_sync(tokens, paths, dir, &base) {
            Ok(done) => return print_sync(paths, &done),
            Err(e) => e,
        };
        let FolderSyncError::Sync(SyncError::Unconfirmed { deletes, .. }) = &e else {
            // Only a Ctrl-C cancels a sync, and its press has said so already.
            if matches!(
                e,
                FolderSyncError::Sync(SyncError::Git(GitError::Cancelled))
            ) {
                eprintln!("interrupted");
                return Exit::Failed;
            }
            return sync_failed(&e);
        };
        if let Some(code) = code.take() {
            if code == deletes.code() {
                base = GitOptions::new().delete_for_everyone(deletes.clone());
                continue;
            }
            eprintln!("The files changed since that code was shown.");
        }
        if !stdin_is_terminal() {
            return unanswered(&e, deletes);
        }
        // It takes over the signals for the rest of the process, so once is enough.
        let interrupt = match interrupt.take().map_or_else(Interrupt::install, Ok) {
            Ok(installed) => interrupt.insert(installed),
            Err(e) => return failed(e),
        };
        eprintln!("{e}");
        let files = deletes.paths();
        for path in &files {
            eprintln!("  {}", display_key(path));
        }
        let question = match files.len() {
            0 => "Sync anyway?".to_owned(),
            1 => "Delete this file for the whole team?".to_owned(),
            n => format!("Delete these {n} files for the whole team?"),
        };
        if !confirm(&question, false, interrupt).await {
            eprintln!("{}", how_to_answer(deletes));
            return Exit::Unconfirmed;
        }
        // From here on a first press stops git, as the handler no longer lets it end the process.
        let stop = CancelFlag::new();
        interrupt.arm_flag(stop.clone());
        base = GitOptions::new()
            .delete_for_everyone(deletes.clone())
            .cancel(stop);
    }
}

/// Prints the question `e` about `deletes` where nobody is there to answer it.
fn unanswered(e: &dyn std::fmt::Display, deletes: &TeamDeletes) -> Exit {
    eprintln!("error: {e} {}", how_to_answer(deletes));
    Exit::Unconfirmed
}

/// The commands that answer the question about `deletes`.
fn how_to_answer(deletes: &TeamDeletes) -> String {
    let (delete, back) = match deletes.paths().len() {
        0 => ("sync anyway", "them"),
        1 => ("delete it for everyone", "it"),
        _ => ("delete them for everyone", "them"),
    };
    format!(
        "Run \"dbento team sync --delete {}\" to {delete}, or \"dbento team sync --bring-back\" to \
         get {back} back.",
        deletes.code()
    )
}

/// Settles conflicted `rel`; keeping mine syncs right after.
pub(crate) fn resolve(
    tokens: &dyn TokenStore,
    paths: &StatePaths,
    dir: &Path,
    rel: &str,
    keep_mine: bool,
) -> Exit {
    let choice = if keep_mine {
        Resolution::KeepMine
    } else {
        Resolution::TakeTheirs
    };
    match team_resolve(
        tokens,
        paths,
        dir,
        rel,
        &Settle::new(choice),
        &GitOptions::new(),
    ) {
        Ok(Some(done)) => print_sync(paths, &done),
        Ok(None) => {
            eprintln!("kept the server's {rel}");
            Exit::Ok
        }
        Err(TeamResolveError::Sync(e)) => sync_failed(&e),
        Err(e) => failed(e),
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

fn print_sync(paths: &StatePaths, done: &FolderSync) -> Exit {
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
        SyncOutcome::Conflicted(files) => {
            print_met(paths, &done.dir, files);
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

/// The lines for the conflicts a sync of the folder at `dir` met, older ones on the same files
/// included.
fn print_met(paths: &StatePaths, dir: &Path, files: &[ConflictFile]) {
    match team_conflicts(paths, dir, &GitOptions::new()) {
        Ok(mut open) => {
            open.retain(|c| files.iter().any(|f| f.path == c.path));
            print_conflicts(dir, &open);
        }
        Err(e) => {
            for f in files {
                println!("conflict: {} ({})", f.path, kind_text(f.kind));
            }
            eprintln!("error: {e}");
        }
    }
}

/// One line per open conflict of the folder at `dir`, with where the local side was saved.
fn print_conflicts(dir: &Path, open: &[OpenConflict]) {
    for c in open {
        match &c.copy {
            // A local delete keeps no copy, only a mark, so there is nothing to compare.
            None => println!("conflict: {} ({})", c.path, kind_text(c.kind)),
            Some(copy) => {
                println!(
                    "conflict: {} ({}); yours is saved at {}",
                    c.path,
                    kind_text(c.kind),
                    copy.display()
                );
                println!(
                    "  compare: git diff --no-index {} {}",
                    copy.display(),
                    dir.join(&c.path).display()
                );
            }
        }
    }
    println!("settle each with: dbento team resolve <path> --keep-mine | --take-theirs");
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
        dir: folder.clone(),
        name: full_name(&rec),
        server: rec.server.clone(),
        code: Arc::clone(&code),
        last: Mutex::new(None),
    };
    let sync = match TeamSync::start(rec.to_binding(&folder), tokens, paths, move |status| {
        printer.show(status);
    }) {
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

fn watch_lost(reason: &str) {
    eprintln!(
        "warning: not watching the folder ({reason}); local saves sync when the server changes or on the next start"
    );
}

/// An end state as `--watch` compares it: the state, its read-only note, for a sync, when, and
/// the open conflicts.
type EndState = (
    SyncState,
    Option<String>,
    Option<SystemTime>,
    Vec<OpenConflict>,
);

/// Turns `--watch` statuses into lines: one per new end state, none for progress.
struct Printer {
    dir: PathBuf,
    name: String,
    server: String,
    code: Arc<AtomicI32>,
    last: Mutex<Option<EndState>>,
}

impl Printer {
    fn show(&self, status: SyncStatus) {
        let SyncStatus {
            state,
            note,
            last_synced,
            conflicts,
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
        let end = (state, note, stamp, conflicts);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref() == Some(&end) {
            return;
        }
        let name = &self.name;
        match &end {
            (SyncState::Synced | SyncState::ReadOnly, _, _, open) if !open.is_empty() => {
                print_conflicts(&self.dir, open);
            }
            (SyncState::Synced, ..) => println!("synced {name}"),
            (SyncState::ReadOnly, None, ..) => println!("read-only: following {name}"),
            (SyncState::ReadOnly, Some(note), ..) => {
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
                let exit = unanswered(deletes, deletes);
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

fn kind_text(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::BothChanged => "changed on both sides",
        ConflictKind::DeletedLocally => "deleted here, changed on the server",
        ConflictKind::DeletedRemotely => "changed here, deleted on the server",
        _ => "conflicted",
    }
}

fn full_name(b: &BindingRecord) -> String {
    format!("{}/{}", b.team, b.workspace)
}

fn sync_failed(e: &FolderSyncError) -> Exit {
    match e {
        FolderSyncError::SignedOut { .. } | FolderSyncError::Api(ApiError::Unauthenticated) => {
            signed_out(e)
        }
        FolderSyncError::Api(api) => api_failed(api),
        FolderSyncError::Sync(SyncError::Git(GitError::Missing)) => git_missing(),
        FolderSyncError::Sync(asked @ SyncError::Unconfirmed { deletes, .. }) => {
            unanswered(asked, deletes)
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
