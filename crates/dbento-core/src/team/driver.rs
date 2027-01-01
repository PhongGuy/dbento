//! The sync driver: one thread per bound folder that carries out what the state machine
//! decides (cycles and polls) and reports each change of status to its viewer.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::account::{ServerUrl, TeamAccount, TeamToken, TimedTokenStore, TokenStore};
use super::api::PotluckClient;
use super::conflicts::ConflictStore;
use super::flows::{
    GitFailure, NO_ACCESS, Resolution, Settle, TeamResolveError, diagnose, record_sync,
    refresh_role,
};
use super::machine::{
    Action, Cycle, Ended, Input, Machine, SyncFailure, SyncState, SyncStatus, Timing,
};
use super::notice::{Notice, ReaderConfig, spawn_reader};
use super::settle::settle_path;
use super::team_file::TeamFile;
use super::told::Told;
use super::{Binding, OpenConflict, Role, SyncOutcome, git_text, sync_steps};
use crate::git::{
    CancelFlag, GitError, GitOptions, HeldBack, KeptHere, LeftOut, SAVE_MESSAGE, SyncError,
    TeamDeletes, bring_back, commit_pending, ensure_on_branch, git_available_with, held_back,
    keep_here, left_out, look, open_question, remote_tip, repo_lock, unpushed, unsent,
};
use crate::paths::StatePaths;

/// The driver's intervals, limits and git options. [`SyncConfig::new`] gives the defaults.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SyncConfig {
    debounce: Duration,
    poll_every: Duration,
    silence: Duration,
    backoff_min: Duration,
    backoff_max: Duration,
    drop_bound: Duration,
    token_timeout: Duration,
    git: GitOptions,
}

impl Default for SyncConfig {
    fn default() -> SyncConfig {
        SyncConfig {
            debounce: Duration::from_secs(4),
            poll_every: Duration::from_secs(60),
            silence: Duration::from_secs(45),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            drop_bound: Duration::from_secs(10),
            // Below the drop bound, so a keychain that never answers cannot outlast a drop.
            token_timeout: Duration::from_secs(5),
            git: GitOptions::new(),
        }
    }
}

impl SyncConfig {
    /// The defaults: 4 s debounce, 60 s poll, 45 s silence, 1-60 s backoff, 10 s drop bound,
    /// 5 s token timeout and [`GitOptions::new`].
    pub fn new() -> SyncConfig {
        SyncConfig::default()
    }

    /// How long the folder must stay quiet after a change before a cycle runs.
    pub fn debounce(mut self, wait: Duration) -> SyncConfig {
        self.debounce = wait;
        self
    }

    /// How often the server is polled when no notice says it moved.
    pub fn poll_every(mut self, every: Duration) -> SyncConfig {
        self.poll_every = every;
        self
    }

    /// How long an open notice stream may stay silent before polls resume.
    pub fn silence(mut self, limit: Duration) -> SyncConfig {
        self.silence = limit;
        self
    }

    /// The shortest and longest wait between notice stream reconnects.
    pub fn backoff(mut self, min: Duration, max: Duration) -> SyncConfig {
        self.backoff_min = min;
        self.backoff_max = max;
        self
    }

    /// How long dropping the handle waits for the last flush before killing git.
    pub fn drop_bound(mut self, limit: Duration) -> SyncConfig {
        self.drop_bound = limit;
        self
    }

    /// How long each token store call may take.
    pub fn token_timeout(mut self, limit: Duration) -> SyncConfig {
        self.token_timeout = limit;
        self
    }

    /// The options every git call starts from.
    pub fn git(mut self, opts: GitOptions) -> SyncConfig {
        self.git = opts;
        self
    }
}

/// Why a sync driver did not start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TeamError {
    /// The binding's server is not a usable URL.
    #[error("{0}")]
    BadServer(String),
    /// The driver thread could not be spawned.
    #[error("cannot start the sync thread: {0}")]
    Spawn(String),
}

/// What the handle tells its thread.
enum Msg {
    Changed,
    Flush,
    Retry,
    Settle(String, Settle),
    DeleteForEveryone(TeamDeletes),
    BringBack,
    Share(HeldBack),
    KeepHere,
    /// From the reader thread.
    Notice(Notice),
    Stop,
}

/// A running sync of one bound folder. Dropping it flushes pending changes, waiting at most
/// the drop bound before killing any git still running; it never joins the thread. Dropping it
/// from inside its own `on_status` callback always waits the full bound, so do not.
pub struct TeamSync {
    tx: Sender<Msg>,
    /// Disconnects when the thread ends.
    done: Mutex<Receiver<()>>,
    cancel: CancelFlag,
    drop_bound: Duration,
}

impl std::fmt::Debug for TeamSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamSync").finish_non_exhaustive()
    }
}

impl TeamSync {
    /// [`TeamSync::start_with`] with [`SyncConfig::new`].
    pub fn start(
        binding: Binding,
        tokens: Arc<dyn TokenStore>,
        paths: &StatePaths,
        on_status: impl Fn(SyncStatus) + Send + 'static,
    ) -> Result<TeamSync, TeamError> {
        TeamSync::start_with(binding, tokens, paths, SyncConfig::new(), on_status)
    }

    /// Starts syncing `binding` on its own thread, which runs a first cycle at once and calls
    /// `on_status` whenever the status changes. Each token store call is bounded by the
    /// config's token timeout.
    pub fn start_with(
        binding: Binding,
        tokens: Arc<dyn TokenStore>,
        paths: &StatePaths,
        config: SyncConfig,
        on_status: impl Fn(SyncStatus) + Send + 'static,
    ) -> Result<TeamSync, TeamError> {
        let server = ServerUrl::parse(&binding.server).map_err(|e| TeamError::BadServer(e.0))?;
        let account = TeamAccount::new(server, binding.username.as_str());
        let file = TeamFile::new(&paths.team);
        let data = file.load().ok();
        let record = data
            .as_ref()
            .and_then(|d| d.binding_for(&binding.dir))
            .map(|(_, record)| record);
        let last_synced = record
            .as_ref()
            .and_then(|record| record.last_synced)
            .map(|secs| UNIX_EPOCH + Duration::from_secs(secs));
        let failed = record
            .as_ref()
            .and_then(|record| Some(record.last_failure()?.failure()));
        let insecure_http = data
            .as_ref()
            .and_then(|d| d.account(&account.server, Some(&account.username)))
            .is_some_and(|rec| rec.insecure_http);
        let cancel = CancelFlag::new();
        let timing = Timing {
            debounce: config.debounce,
            poll_every: config.poll_every,
            silence: config.silence,
        };
        let (tx, rx) = mpsc::channel();
        let driver = Driver {
            machine: Machine::new(binding.role, timing, Instant::now()),
            binding,
            account,
            insecure_http,
            reader_config: ReaderConfig {
                backoff_min: config.backoff_min,
                backoff_max: config.backoff_max,
            },
            reader: None,
            notices: tx.clone(),
            tokens: TimedTokenStore::new(tokens, config.token_timeout),
            paths: paths.clone(),
            file,
            git: config.git.cancel(cancel.clone()),
            delete: None,
            share: None,
            asked: None,
            recorded: failed.clone(),
            report: Report {
                on_status: Box::new(on_status),
                last: None,
                unpushed: 0,
                last_synced,
                note: None,
                conflicts: Vec::new(),
                left_out: Vec::new(),
                held_back: None,
                unsent: None,
                kept_here: None,
                choice: None,
                told: Told::new(failed),
                waiting: false,
            },
        };
        let (done_tx, done_rx) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("dbento-team-sync".to_owned())
            .spawn(move || {
                let _done = done_tx;
                driver.run(&rx);
            })
            .map_err(|e| TeamError::Spawn(e.to_string()))?;
        Ok(TeamSync {
            tx,
            done: Mutex::new(done_rx),
            cancel,
            drop_bound: config.drop_bound,
        })
    }

    /// A file in the folder changed; a cycle runs once the folder has been quiet.
    pub fn changed(&self) {
        let _ = self.tx.send(Msg::Changed);
    }

    /// Sync now, without waiting for the folder to go quiet.
    pub fn flush(&self) {
        let _ = self.tx.send(Msg::Flush);
    }

    /// Retry whatever holds the sync, such as a sign-out or missing git.
    pub fn retry(&self) {
        let _ = self.tx.send(Msg::Retry);
    }

    /// Settle conflicted path `rel` as `how` says; whatever keeps the local side is synced at once.
    /// Why that failed is told as [`OpenConflict::why`].
    pub fn settle(&self, rel: &str, how: Settle) {
        let _ = self.tx.send(Msg::Settle(rel.to_owned(), how));
    }

    /// Answers the question of [`SyncState::Unconfirmed`] with yes: the next sync, which starts at
    /// once, deletes the files `asked` names for the whole team. If they are others by then, it
    /// asks anew instead.
    pub fn delete_for_everyone(&self, asked: TeamDeletes) {
        let _ = self.tx.send(Msg::DeleteForEveryone(asked));
    }

    /// Puts every missing file of the team's back in the folder, then syncs. With anything in the
    /// way it overwrites nothing and says so with [`SyncState::BackBlocked`].
    pub fn bring_back(&self) {
        let _ = self.tx.send(Msg::BringBack);
    }

    /// Answers [`SyncStatus::held_back`] with yes: syncs now and sends the files `held` names. If they
    /// are others by then, it sends none of them and the question stands.
    pub fn share(&self, held: HeldBack) {
        let _ = self.tx.send(Msg::Share(held));
    }

    /// Answers [`SyncStatus::held_back`] with no: its files stay on this machine for good.
    /// [`SyncStatus::kept_here`] tells what that means for new ones.
    pub fn keep_here(&self) {
        let _ = self.tx.send(Msg::KeepHere);
    }
}

impl Drop for TeamSync {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        let done = self.done.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = done.recv_timeout(self.drop_bound);
        // A flush still running past the bound is killed rather than waited for.
        self.cancel.cancel();
    }
}

/// The status last sent and the parts of it that outlive one state.
struct Report {
    on_status: Box<dyn Fn(SyncStatus) + Send>,
    last: Option<SyncStatus>,
    unpushed: u32,
    last_synced: Option<SystemTime>,
    note: Option<String>,
    /// The conflicts as last listed.
    conflicts: Vec<OpenConflict>,
    /// The files that stay on this machine, as last found.
    left_out: Vec<LeftOut>,
    /// The files held back for want of an answer, as last found.
    held_back: Option<HeldBack>,
    /// The files that were shared and are not sent yet, as last found.
    unsent: Option<HeldBack>,
    /// What the user kept last, until there is another question about such files.
    kept_here: Option<KeptHere>,
    /// The user's last choice, if it failed, until something new happens.
    choice: Option<FailedChoice>,
    told: Told,
    waiting: bool,
}

/// A choice for conflict `rel`, of the version `copy` if it named one, that failed.
struct FailedChoice {
    rel: String,
    copy: Option<String>,
    why: String,
}

impl Report {
    /// Whether files stay on this machine, or the last look could not tell.
    fn has_left_out(&self) -> bool {
        !self.left_out.is_empty() || self.told.is_look_due()
    }

    /// Sends the status in `state`, unless it equals the last one sent.
    fn show(&mut self, state: SyncState) {
        let mut conflicts = self.conflicts.clone();
        if let Some(choice) = &self.choice {
            let meant = |c: &&mut OpenConflict| {
                c.path == choice.rel && choice.copy.as_ref().is_none_or(|code| *code == c.code)
            };
            for conflict in conflicts.iter_mut().filter(meant) {
                conflict.why = Some(choice.why.clone());
            }
        }
        let well = matches!(state, SyncState::Synced | SyncState::ReadOnly);
        // One question at a time.
        let asks = matches!(
            state,
            SyncState::Unconfirmed(_) | SyncState::BackBlocked { .. }
        );
        let held_back = self.held_back.clone().filter(|_| !asks);
        // Found at different moments, the two could tell of the same file. A reason that does is out
        // of date, and the look that is due finds what is left of it.
        let asked = held_back.as_ref().map(HeldBack::paths).unwrap_or_default();
        let mut left_out = self.left_out.clone();
        left_out.retain(|left| !left.paths.iter().any(|path| asked.contains(path)));
        let status = SyncStatus {
            state,
            unpushed: self.unpushed,
            last_synced: self.last_synced,
            note: self.note.clone(),
            conflicts,
            left_out,
            held_back,
            unsent: self.unsent.clone(),
            kept_here: self.kept_here.clone(),
            failed: self.told.shown(well).cloned(),
            waiting: self.waiting,
        };
        if self.last.as_ref() != Some(&status) {
            (self.on_status)(status.clone());
            self.last = Some(status);
        }
    }
}

/// The running reader: dropping `stop` ends it at its next wait. It is never joined.
struct Reader {
    stop: Option<Sender<()>>,
    handle: JoinHandle<()>,
}

/// The thread's side: the machine and everything a cycle or poll needs.
struct Driver {
    machine: Machine,
    binding: Binding,
    account: TeamAccount,
    insecure_http: bool,
    reader_config: ReaderConfig,
    reader: Option<Reader>,
    /// What a new reader sends its notices through.
    notices: Sender<Msg>,
    tokens: TimedTokenStore,
    paths: StatePaths,
    file: TeamFile,
    git: GitOptions,
    /// The viewer's yes, for the next cycle only.
    delete: Option<TeamDeletes>,
    /// The viewer's yes to files that a rule kept here, for the next cycle only.
    share: Option<HeldBack>,
    /// The question asked last, until it is answered or a cycle gets past it, whatever is shown
    /// meanwhile.
    asked: Option<TeamDeletes>,
    /// The failure the team file holds.
    recorded: Option<SyncFailure>,
    report: Report,
}

impl Driver {
    /// Runs until stopped or the handle is gone. Queued messages are taken before each step,
    /// so a stop is seen between steps and never waits behind a debounce.
    fn run(mut self, rx: &Receiver<Msg>) {
        // The first cycle tells of a store that cannot be read.
        let _ = self.list_conflicts();
        self.show();
        self.spawn_reader();
        loop {
            loop {
                match rx.try_recv() {
                    Ok(Msg::Stop) => return self.stop(),
                    Ok(msg) => self.take(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            self.machine.attend(
                !self.report.conflicts.is_empty()
                    || self.report.has_left_out()
                    || self.report.held_back.is_some(),
                self.report.told.may_be_over(),
            );
            let got = match self.machine.next(Instant::now()) {
                Action::Run(cycle) => {
                    self.cycle(cycle);
                    continue;
                }
                Action::Look => {
                    self.look();
                    self.look_for_left_out();
                    self.look_for_private();
                    self.look_for_missing();
                    continue;
                }
                Action::Poll => {
                    let ended = self.poll();
                    let ended = self.or_ask_again(ended);
                    self.end(ended);
                    self.look();
                    self.look_for_left_out();
                    self.look_for_private();
                    continue;
                }
                Action::Wait(Some(at)) => {
                    (self.delete, self.share) = (None, None);
                    match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                        Ok(msg) => msg,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                Action::Wait(None) => {
                    (self.delete, self.share) = (None, None);
                    match rx.recv() {
                        Ok(msg) => msg,
                        Err(_) => return,
                    }
                }
            };
            match got {
                Msg::Stop => return self.stop(),
                msg @ (Msg::Changed
                | Msg::Flush
                | Msg::Retry
                | Msg::Settle(..)
                | Msg::DeleteForEveryone(_)
                | Msg::BringBack
                | Msg::Share(_)
                | Msg::KeepHere
                | Msg::Notice(_)) => self.take(msg),
            }
        }
    }

    /// The last flush: at most one cycle, then the thread ends.
    fn stop(mut self) {
        self.machine.on(Input::Flush, Instant::now());
        if let Action::Run(cycle) = self.machine.next(Instant::now()) {
            self.cycle(cycle);
        }
    }

    fn take(&mut self, msg: Msg) {
        if !matches!(msg, Msg::Notice(_)) {
            self.report.choice = None;
            if let Msg::Changed = msg {
                self.report.told.changed(Instant::now());
            } else {
                self.report.told.seen();
            }
        }
        let input = match msg {
            Msg::Changed => Input::Changed,
            Msg::Flush => Input::Flush,
            Msg::Retry => {
                if *self.machine.state() == SyncState::SignedOut {
                    self.spawn_reader();
                }
                Input::Retry
            }
            Msg::Settle(rel, how) => return self.settle(rel, how),
            Msg::DeleteForEveryone(asked) => {
                self.delete = Some(asked);
                self.asked = None;
                Input::Answered
            }
            Msg::BringBack => match bring_back(&self.binding, &self.git) {
                Ok(back) => {
                    self.asked = None;
                    let note = back.note();
                    let note = note.map(|note| SyncFailure::new(SystemTime::now(), note));
                    self.report.told.brought_back(note, Instant::now());
                    Input::Answered
                }
                Err(e) => {
                    self.end(ended_by(&e));
                    self.record_failure();
                    return self.show();
                }
            },
            Msg::Share(held) => {
                self.share = Some(held);
                Input::Answered
            }
            Msg::KeepHere => {
                match keep_here(&self.binding, &self.git) {
                    Ok(kept) => {
                        self.list_held_back();
                        self.report.kept_here = kept;
                    }
                    Err(e) => {
                        self.end(ended_by(&e));
                        self.record_failure();
                    }
                }
                return self.show();
            }
            Msg::Notice(notice) => return self.notice(notice),
            Msg::Stop => return,
        };
        self.machine.on(input, Instant::now());
        self.record_failure();
        self.show();
    }

    fn show(&mut self) {
        if self.binding.role == Role::Read {
            // A reader sends nothing, so nothing is left out.
            self.report.left_out.clear();
            self.report.held_back = None;
            self.report.unsent = None;
            self.report.told.looked(None);
        }
        self.report.waiting = self.machine.waiting();
        self.report.show(self.machine.state().clone());
    }

    /// Tells the machine how a cycle or a poll ended, and keeps a failure for the user.
    fn end(&mut self, ended: Ended) {
        let now = SystemTime::now();
        let put_back = matches!(ended, Ended::PutBack(_));
        let failure = match &ended {
            Ended::Failed(why) | Ended::Blocked(why) => Some(SyncFailure::new(now, why.as_str())),
            // The driver goes on by itself, so the advice for a single sync does not hold here.
            Ended::PutBack(why) => Some(SyncFailure::new(now, why.replace(" Sync again.", ""))),
            Ended::Refused(refusal) => Some(SyncFailure::refused(now, refusal.clone())),
            Ended::Synced
            | Ended::ReadOnly
            | Ended::Busy
            | Ended::Offline
            | Ended::SignedOut
            | Ended::GitMissing
            | Ended::Unconfirmed(_)
            | Ended::BackBlocked(_)
            | Ended::PollSame => None,
        };
        if let Some(failure) = failure {
            self.report.told.failed(failure, put_back);
        }
        if let Ended::Unconfirmed(asked) = &ended {
            self.asked = Some(asked.clone());
        }
        self.machine.on(Input::Ended(ended), Instant::now());
    }

    /// Lists the conflicts again, as they are settled from elsewhere too. One that cannot be read
    /// is a failure, unless the sync has something else to tell.
    fn look(&mut self) {
        let listed = self.list_conflicts();
        let well = matches!(
            self.machine.state(),
            SyncState::Synced | SyncState::ReadOnly
        );
        if let (Err(why), true) = (listed, well) {
            self.end(Ended::Failed(why));
        }
        self.record_failure();
        self.show();
    }

    /// Works out afresh what stays on this machine. An error keeps the last list and is told by
    /// itself, as the sync went well; `Err` is for one that ends the sync all the same.
    fn list_left_out(&mut self) -> Result<(), Ended> {
        let failed = match left_out(&self.binding, &self.git, false) {
            Ok(left) => {
                self.report.left_out = left;
                None
            }
            Err(e) => {
                let ended = ended_by(&e);
                let Ended::Failed(why) = ended else {
                    return Err(ended);
                };
                let why = format!("cannot tell which files stay on this machine: {why}");
                Some(SyncFailure::of_look(SystemTime::now(), why))
            }
        };
        self.report.told.looked(failed);
        Ok(())
    }

    /// Looks again at what stayed on this machine, if anything did or that could not be told. A user
    /// may have hidden it in the exclude file, of which the folder watcher tells nothing.
    fn look_for_left_out(&mut self) {
        let well = *self.machine.state() == SyncState::Synced;
        if !well || !self.report.has_left_out() {
            return;
        }
        if let Err(ended) = self.list_left_out() {
            self.end(ended);
        }
        self.show();
    }

    /// Notes what git hides by now, so that a rule that goes without a sync frees nothing. The next
    /// sync tells of a note that cannot be used.
    fn look_for_private(&mut self) {
        let _ = look(&self.binding.dir, &self.git);
        self.list_held_back();
        self.show();
    }

    /// Works out afresh what waits for an answer whether it goes to the team, and what a yes has not
    /// sent yet. An error keeps the last list.
    fn list_held_back(&mut self) {
        if let Ok(held) = held_back(&self.binding, &self.git) {
            if held.is_some() {
                self.report.kept_here = None;
            }
            self.report.held_back = held;
        }
        if let Ok(unsent) = unsent(&self.binding, &self.git) {
            if unsent.is_some() {
                self.report.kept_here = None;
            }
            self.report.unsent = unsent;
        }
    }

    /// Lets a sync run once the missing files are back, as if the folder watcher had told. While the
    /// question stands it is shown as it is by now, unless a sync that asks anew is due. When that
    /// cannot be told, everything stays as it is.
    fn look_for_missing(&mut self) {
        if !self.machine.asking() {
            return;
        }
        match self.question_stands() {
            Some(false) => self.machine.on(Input::FilesBack, Instant::now()),
            Some(true) if !self.machine.scheduled() => {
                if let (SyncState::Unconfirmed(shown), Some(asked)) =
                    (self.machine.state(), &self.asked)
                    && shown != asked
                {
                    let asked = asked.clone();
                    self.end(Ended::Unconfirmed(asked));
                    self.show();
                }
            }
            Some(true) | None => {}
        }
    }

    /// What a poll that ended as `ended` comes to: the open question again rather than a sync while
    /// that stands, even if the server or the lock was in its place. A sync that a change or a move
    /// of the server's branch set off runs all the same, as it does without a poll.
    fn or_ask_again(&mut self, ended: Ended) -> Ended {
        let held = ended == Ended::PollSame
            && self.binding.role == Role::Write
            && !self.machine.scheduled()
            && self.question_stands() == Some(true);
        match &self.asked {
            Some(asked) if held => Ended::Unconfirmed(asked.clone()),
            _ => ended,
        }
    }

    /// Whether the question asked last still stands; `None` without one, or when that cannot be told
    /// now. It does until no file it named is missing: with only some of them back the rest can be
    /// too few to ask about, and no timer may delete those unasked. For the same reason it only stops
    /// naming those of the user's own files that were moved away. What became of a file that a rule
    /// keeps here under a new name takes a whole look, and that alone tells: with two the file could go
    /// in between.
    fn question_stands(&mut self) -> Option<bool> {
        let asked = self.asked.as_ref()?;
        let has_moved = asked.has_moved();
        if has_moved && let Some(now) = open_question(&self.binding, &self.git).ok()? {
            self.asked = Some(now);
            return Some(true);
        }
        if self.lacks(asked.not_moved()) {
            self.asked = Some(asked.without_moved(&self.binding.dir));
            return Some(true);
        }
        if has_moved {
            return Some(false);
        }
        let now = open_question(&self.binding, &self.git).ok()?;
        Some(now.as_ref() == Some(asked))
    }

    /// Whether the folder still lacks one of `paths`, or its text. One that the branch or the team
    /// has no more, or has empty as well, was settled by a save or by the team.
    fn lacks(&self, mut paths: Vec<String>) -> bool {
        let there = |path: &str| {
            let meta = std::fs::symlink_metadata(self.binding.dir.join(path));
            meta.ok().filter(std::fs::Metadata::is_file)
        };
        paths.retain(|path| there(path).is_none_or(|meta| meta.len() == 0));
        let team = format!("refs/remotes/origin/{}", self.binding.branch);
        for rev in ["HEAD", team.as_str()] {
            if paths.is_empty() {
                break;
            }
            // Without an answer from git the files count as missing.
            let list = ["ls-tree", "-r", "-l", "-z", rev];
            let Ok(list) = git_text(&list, &self.binding, &self.git) else {
                return true;
            };
            let sizes: HashMap<&str, &str> = list
                .split('\0')
                .filter_map(|entry| entry.split_once('\t'))
                .map(|(about, path)| (path, about.rsplit(' ').next().unwrap_or_default()))
                .collect();
            paths.retain(|path| match sizes.get(path.as_str()) {
                Some(&"0") => there(path).is_none(),
                Some(_) => true,
                None => false,
            });
        }
        !paths.is_empty()
    }

    /// Brings the team file up to date with a failure that came or went.
    fn record_failure(&mut self) {
        if self.report.told.failure() != self.recorded.as_ref() {
            self.record(false);
        }
    }

    /// Brings the team file up to date with the failure that stands, over one another process left,
    /// and, when the folder `matched` the server, with the time. The status keeps what the file
    /// cannot take, and tells of files that were put back once the sync went on.
    fn record(&mut self, matched: bool) {
        let failed = self.report.told.failure().cloned();
        let data = self.file.load().ok();
        let Some((folder, record)) = data.and_then(|d| d.binding_for(&self.binding.dir)) else {
            return;
        };
        if let Ok(record) = record_sync(&self.file, &folder, record, matched, failed.as_ref()) {
            self.recorded = failed;
            if matched {
                let at = record.last_synced.map(Duration::from_secs);
                self.report.last_synced = at.map(|at| UNIX_EPOCH + at);
            }
        }
    }

    /// Starts a notice reader, unless one is still running or there is no token. A reader stuck
    /// on a silent socket cannot be stopped, so none is started beside it; polls cover the gap.
    fn spawn_reader(&mut self) {
        if self
            .reader
            .as_ref()
            .is_some_and(|r| !r.handle.is_finished())
        {
            return;
        }
        self.reader = None;
        let Ok(Some(token)) = self.tokens.get(&self.account) else {
            return;
        };
        let Ok(client) = PotluckClient::new(&self.account.server, self.insecure_http) else {
            return;
        };
        let (stop, stop_rx) = mpsc::channel();
        let out = self.notices.clone();
        let spawned = spawn_reader(
            client,
            token,
            &self.binding.team,
            &self.binding.workspace,
            self.reader_config,
            stop_rx,
            move |n| out.send(Msg::Notice(n)).is_ok(),
        );
        if let Ok(handle) = spawned {
            self.reader = Some(Reader {
                stop: Some(stop),
                handle,
            });
        }
    }

    /// Feeds one notice to the machine. An opened stream rechecks the role, and a ref notice
    /// counts only for the bound branch at a tip other than the one last fetched.
    fn notice(&mut self, notice: Notice) {
        let now = Instant::now();
        match notice {
            Notice::Connected => {
                self.machine.on(Input::StreamUp, now);
                if let Ok(rec) = refresh_role(&self.tokens, &self.paths, &self.binding.dir) {
                    let role = rec.to_binding(&self.binding.dir).role;
                    if role != self.binding.role {
                        self.binding.role = role;
                        self.machine.on(Input::Role(role), now);
                    }
                }
            }
            Notice::Alive => self.machine.on(Input::StreamAlive, now),
            Notice::Ref { git_ref, sha } => {
                self.machine.on(Input::StreamAlive, now);
                let ours = git_ref == format!("refs/heads/{}", self.binding.branch);
                if ours && self.tracked_tip().as_deref() != Some(sha.as_str()) {
                    self.machine.on(Input::RemoteMoved, now);
                }
            }
            Notice::Down => self.machine.on(Input::StreamDown, now),
            Notice::SignedOut => self.machine.on(Input::SignedOut, now),
        }
        self.show();
    }

    /// Where the bound branch was at the last fetch.
    fn tracked_tip(&self) -> Option<String> {
        let tracked = format!("refs/remotes/origin/{}", self.binding.branch);
        git_text(
            &["rev-parse", "-q", "--verify", tracked.as_str()],
            &self.binding,
            &self.git,
        )
        .ok()
        .map(|s| s.trim().to_owned())
    }

    /// Asks the server why git failed: a rejected token signs out, a lost write role demotes
    /// the folder with its commits kept, and lost access or anything unexplained fails.
    fn diagnosed(&mut self, e: SyncError, token: &TeamToken) -> Ended {
        let SyncError::Git(git) = e else {
            return ended_by(&e);
        };
        // Nobody waits for the server's word on a git that is gone or was stopped.
        if let GitError::Missing | GitError::Cancelled = git {
            return ended_by(&SyncError::Git(git));
        }
        let failure = PotluckClient::new(&self.account.server, self.insecure_http)
            .map_or(GitFailure::Other, |client| {
                diagnose(&self.tokens, &self.paths, &self.binding.dir, &client, token)
            });
        match failure {
            GitFailure::SignedOut => {
                // The reader holds the refused token; once it ends, a retry starts a fresh one.
                if let Some(reader) = &mut self.reader {
                    reader.stop = None;
                }
                Ended::SignedOut
            }
            // Only a folder that could write is demoted; a reader's own failure stays an error.
            GitFailure::Demoted(_) if self.binding.role == Role::Write => {
                self.binding.role = Role::Read;
                self.machine.on(Input::Role(Role::Read), Instant::now());
                Ended::ReadOnly
            }
            GitFailure::NoAccess => Ended::Failed(NO_ACCESS.to_owned()),
            GitFailure::Offline => Ended::Offline,
            GitFailure::Demoted(_) | GitFailure::Other => {
                Ended::Failed(SyncError::Git(git).to_string())
            }
        }
    }

    /// Settles one conflict under the repo lock. One that cannot be settled now stays as it was,
    /// with the reason beside it; what keeps my side is synced at once.
    fn settle(&mut self, rel: String, how: Settle) {
        let settled = settle_path(&self.paths, &self.binding.dir, &rel, &how, &self.git);
        // Before what keeps my side is synced, as a failure would hold that back.
        if let Err(why) = self.list_conflicts() {
            self.end(Ended::Failed(why));
        }
        match settled {
            Ok(()) | Err(TeamResolveError::NoSavedCopy(_)) => {
                if !matches!(how.choice, Resolution::TakeTheirs) {
                    self.machine.on(Input::Flush, Instant::now());
                }
            }
            Err(TeamResolveError::PutBack(why)) => self.end(Ended::PutBack(why)),
            Err(e) => {
                self.report.choice = Some(FailedChoice {
                    rel,
                    copy: how.copy,
                    why: e.to_string(),
                });
            }
        }
        self.record_failure();
        self.show();
    }

    /// Lists the conflicts still waiting in the store, so they outlive the thread. A store that
    /// cannot be read is an error, never "no conflicts", and leaves the last list; a conflict that
    /// cannot be read is one as well, beside the others.
    fn list_conflicts(&mut self) -> Result<(), String> {
        let list = ConflictStore::open(&self.paths, &self.binding.dir, &self.git)
            .and_then(|store| store.list(&self.git))
            .map_err(|e| format!("cannot read the saved conflicts: {e}"))?;
        let problem = list.problem();
        self.report.conflicts = list.open;
        problem.map_or(Ok(()), Err)
    }

    /// Carries out one cycle, then recounts the unpushed commits, lists the conflicts and reports
    /// how it ended.
    fn cycle(&mut self, cycle: Cycle) {
        let (mut ended, matched) = self.carry_out(cycle);
        if let Ended::Synced | Ended::ReadOnly | Ended::Blocked(_) | Ended::Refused(_) = &ended {
            self.asked = None;
        }
        self.report.told.cycled(Instant::now());
        self.report.note = if let Ended::Blocked(why) = &ended {
            Some(why.clone())
        } else {
            None
        };
        if let Ok(n) = unpushed(&self.binding, &self.git) {
            self.report.unpushed = n;
        }
        self.list_held_back();
        let listed = self.list_conflicts();
        if let (Err(why), Ended::Synced | Ended::ReadOnly | Ended::Blocked(_)) = (listed, &ended) {
            ended = Ended::Failed(why);
        }
        if ended == Ended::Synced
            && let Err(failed) = self.list_left_out()
        {
            ended = failed;
        }
        let well = matches!(ended, Ended::Synced | Ended::ReadOnly);
        if well {
            self.report.told.went_well();
        }
        self.end(ended);
        if well || matched {
            self.record(matched);
        } else {
            self.record_failure();
        }
        self.show();
    }

    /// How the cycle ended, and whether the folder matched the server then.
    fn carry_out(&mut self, cycle: Cycle) -> (Ended, bool) {
        // An answer is for this cycle alone, even when it ends before it gets to use it.
        let mut git = self.git.clone();
        if let Some(held) = self.share.take() {
            git = git.share(held);
        }
        let save = git.clone();
        if let Some(asked) = self.delete.take() {
            git = git.delete_for_everyone(asked);
        }
        if let Err(GitError::Missing) = git_available_with(&git) {
            return (Ended::GitMissing, false);
        }
        // An open question stays in view while its files are looked at again.
        let open = matches!(
            self.machine.state(),
            SyncState::Unconfirmed(_) | SyncState::BackBlocked { .. }
        );
        let binding = match cycle {
            Cycle::CommitOnly => {
                return match self.commit_only(&save) {
                    Ok(()) => (Ended::SignedOut, false),
                    Err(e) => (ended_by(&e), false),
                };
            }
            Cycle::PullOnly => self.binding.clone().with_role(Role::Read),
            Cycle::Sync => self.binding.clone(),
        };
        let token = match self.tokens.get(&self.account) {
            Ok(Some(token)) => token,
            Ok(None) => return (Ended::SignedOut, false),
            Err(e) => return (Ended::Failed(e.to_string()), false),
        };
        let report = &mut self.report;
        let got = sync_steps(&binding, token.expose(), &self.paths, &git, &mut |s| {
            if !(open && s == SyncState::Pulling) {
                report.show(s);
            }
        });
        match got {
            // The conflicts it met are listed with those from before.
            Ok(SyncOutcome::Conflicted(_)) => (Ended::Synced, false),
            Ok(SyncOutcome::Synced) => (Ended::Synced, true),
            Ok(SyncOutcome::ReadOnly) => (Ended::ReadOnly, true),
            Ok(SyncOutcome::ReadOnlyBlocked(block)) => (Ended::Blocked(block.to_string()), false),
            Ok(SyncOutcome::Refused(refusal)) => (Ended::Refused(refusal), false),
            Err(e) => (self.diagnosed(e, &token), false),
        }
    }

    /// Signed out, local changes are still committed, under the lock, without the server. A save
    /// that would have to ask waits for the first sync after the next sign-in. Nothing is shown
    /// while another holds the lock.
    fn commit_only(&mut self, git: &GitOptions) -> Result<(), SyncError> {
        let _lock = repo_lock(&self.binding.dir, git)?;
        self.report.show(SyncState::Committing);
        ensure_on_branch(&self.binding, git)?;
        match commit_pending(&self.binding, SAVE_MESSAGE, git) {
            Ok(_) | Err(SyncError::Unconfirmed { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Asks the server where the bound branch is; a tip other than the one last fetched means
    /// a cycle should pull it.
    fn poll(&mut self) -> Ended {
        let token = match self.tokens.get(&self.account) {
            Ok(Some(token)) => token,
            Ok(None) => return Ended::SignedOut,
            Err(e) => return Ended::Failed(e.to_string()),
        };
        let opts = self
            .git
            .clone()
            .team_env(&self.binding.public_url, token.expose());
        match remote_tip(&self.binding, &opts) {
            Ok(Some(tip)) => {
                if self.tracked_tip().as_deref() != Some(tip.as_str()) {
                    self.machine.on(Input::RemoteMoved, Instant::now());
                }
                Ended::PollSame
            }
            Ok(None) => Ended::Failed(
                SyncError::BranchGone {
                    branch: self.binding.branch.clone(),
                }
                .to_string(),
            ),
            Err(e) => self.diagnosed(e, &token),
        }
    }
}

/// How a cycle that failed with `e` ends: a held lock or a racing server is worth a retry, and
/// a git that is gone waits for one. One that was stopped is nothing to tell the user.
pub(super) fn ended_by(e: &SyncError) -> Ended {
    match e {
        SyncError::Git(GitError::Missing) => Ended::GitMissing,
        SyncError::Unconfirmed { deletes, .. } => Ended::Unconfirmed(deletes.clone()),
        SyncError::BackBlocked { paths } => Ended::BackBlocked(paths.clone()),
        SyncError::PutBack { .. } => Ended::PutBack(e.to_string()),
        SyncError::Git(GitError::Cancelled)
        | SyncError::UnderWay
        | SyncError::Busy { .. }
        | SyncError::Raced { .. }
        | SyncError::Moving => Ended::Busy,
        SyncError::Git(_)
        | SyncError::WrongBranch { .. }
        | SyncError::Unfinished { .. }
        | SyncError::UnusableFolder { .. }
        | SyncError::LinkedFile { .. }
        | SyncError::InTheWay { .. }
        | SyncError::Unsaved { .. }
        | SyncError::NotSynced { .. }
        | SyncError::HeldInGit { .. }
        | SyncError::FlaggedRules { .. }
        | SyncError::PrivateNote { .. }
        | SyncError::TakesPlace { .. }
        | SyncError::SlowCheck { .. }
        | SyncError::InUse { .. }
        | SyncError::Locked { .. }
        | SyncError::Unrelated
        | SyncError::BrokenRecord { .. }
        | SyncError::Diverged { .. }
        | SyncError::WouldUndo { .. }
        | SyncError::BranchGone { .. }
        | SyncError::Io(_) => Ended::Failed(e.to_string()),
    }
}
