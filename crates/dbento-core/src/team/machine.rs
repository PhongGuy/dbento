//! The sync state machine: given what happened, it decides when the next cycle or poll runs.
//! It is pure; the caller passes the time in and carries out the steps.

use std::time::{Duration, Instant, SystemTime};

use super::OpenConflict;
use super::Role;
use crate::git::{HeldBack, KeptHere, LeftOut, Refusal, TeamDeletes};

/// Where a bound folder's sync stands.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncState {
    /// Local saves are on the server and the server's commits are local.
    Synced,
    /// Saving local changes as a commit.
    Committing,
    /// Bringing the server's commits in.
    Pulling,
    /// Sending local commits to the server.
    Pushing,
    /// The server cannot be reached; saves stay local.
    Offline,
    /// The account may only read; the folder follows the server.
    ReadOnly,
    /// The server refused the token; saves are committed locally until the next sign-in.
    SignedOut,
    /// No usable git was found.
    GitMissing,
    /// The repository was locked or the server kept moving; the next trigger or poll retries.
    Busy,
    /// The server refused the push; the saves stay local until they change.
    Refused(Refusal),
    /// The cycle failed for this reason; the next trigger or poll retries.
    Failed(String),
    /// The sync would delete these files for the whole team, so it waits for an answer; nothing is
    /// sent until then, or until the files are back.
    Unconfirmed(TeamDeletes),
    /// The files could not be brought back, as these paths are in the way; the next cycle that has
    /// to ask is `Unconfirmed` again.
    BackBlocked {
        /// What is in the way, relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
    },
}

/// What a bound folder's sync reports to its viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyncStatus {
    /// Where the sync stands.
    pub state: SyncState,
    /// Local commits not yet on the server.
    pub unpushed: u32,
    /// When the folder last matched the server.
    pub last_synced: Option<SystemTime>,
    /// Why a read-only folder is not following the server, when it is not.
    pub note: Option<String>,
    /// The conflicts that wait for the user's choice, by path and newest first, whatever the state.
    pub conflicts: Vec<OpenConflict>,
    /// The files that stay on this machine though the user may not know, as the last sync that ended
    /// well or a later look found them; what [`team_left_out`](crate::team_left_out) tells.
    pub left_out: Vec<LeftOut>,
    /// The files that stay here as the rule that hid them is gone, until the user says whether they go
    /// to the team; what [`team_held_back`](crate::team_held_back) tells. Not told while `state` is a
    /// question of its own.
    pub held_back: Option<HeldBack>,
    /// The files that the user has shared and that no sync has sent yet; what
    /// [`team_unsent`](crate::team_unsent) tells, whatever the state.
    pub unsent: Option<HeldBack>,
    /// What the user has kept here last, until other files wait for an answer.
    pub kept_here: Option<KeptHere>,
    /// The last failure, until a sync ends well. Files that were put back are told until the user
    /// has asked for something or saved a file as well.
    pub failed: Option<SyncFailure>,
    /// Whether the folder has changes that no sync has saved yet.
    pub waiting: bool,
}

/// Why a sync failed, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyncFailure {
    /// When it failed.
    pub at: SystemTime,
    /// The reason, for the user.
    pub text: String,
    /// What the server refused, when that is the reason and it was in this run.
    pub refusal: Option<Refusal>,
    /// Whether the sync itself went well, and only which files stay on this machine cannot be told.
    pub look: bool,
}

impl SyncFailure {
    /// A failure at `at` for the reason `text`.
    pub fn new(at: SystemTime, text: impl Into<String>) -> SyncFailure {
        SyncFailure {
            at,
            text: text.into(),
            refusal: None,
            look: false,
        }
    }

    /// What stays on this machine could not be told at `at` for the reason `text`.
    pub(crate) fn of_look(at: SystemTime, text: String) -> SyncFailure {
        SyncFailure {
            look: true,
            ..SyncFailure::new(at, text)
        }
    }

    /// The server's refusal of a push at `at`.
    pub fn refused(at: SystemTime, refusal: Refusal) -> SyncFailure {
        let what = if refusal.is_server_error() {
            "the server could not take the push"
        } else {
            "the server refused the push"
        };
        SyncFailure {
            at,
            text: format!("{what}: {}", refusal.rows().join("; ")),
            refusal: Some(refusal),
            look: false,
        }
    }
}

/// The machine's intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    /// How long the folder must stay quiet after a change before a cycle runs.
    pub(crate) debounce: Duration,
    /// How often the server is polled when no notice says it moved.
    pub(crate) poll_every: Duration,
    /// How long an open notice stream may stay silent before polls resume.
    pub(crate) silence: Duration,
}

/// Something the machine is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Input {
    /// A file in the folder changed.
    Changed,
    /// The viewer asked to sync now.
    Flush,
    /// The viewer answered the question of `Unconfirmed`.
    Answered,
    /// A look found the missing files back in the folder.
    FilesBack,
    /// The viewer asked to retry whatever held the sync.
    Retry,
    /// The server's branch moved.
    RemoteMoved,
    /// The notice stream opened.
    StreamUp,
    /// The notice stream showed it is still open.
    StreamAlive,
    /// The notice stream closed.
    StreamDown,
    /// The notice stream was refused the token.
    SignedOut,
    /// The account's role changed.
    Role(Role),
    /// The running cycle or poll ended.
    Ended(Ended),
}

/// How a cycle or poll ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    Synced,
    ReadOnly,
    /// A reader's folder did not follow the server, for this reason.
    Blocked(String),
    Refused(Refusal),
    Busy,
    Offline,
    SignedOut,
    GitMissing,
    Failed(String),
    /// It failed as well, and put files back that the user has to be told of.
    PutBack(String),
    Unconfirmed(TeamDeletes),
    BackBlocked(Vec<String>),
    /// A poll found the server's branch where it was.
    PollSame,
}

/// Which steps a cycle runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cycle {
    /// Commit, pull and push.
    Sync,
    /// Follow the server and never commit.
    PullOnly,
    /// Commit locally and talk to no server.
    CommitOnly,
}

/// What the caller should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Run(Cycle),
    Poll,
    /// Only list the conflicts and what stays here, and see whether an open question still stands,
    /// without the server.
    Look,
    /// Nothing until this time, or until the next input when `None`.
    Wait(Option<Instant>),
}

/// What stops cycles from running on their own after an end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    None,
    Refused,
    SignedOut,
    GitMissing,
    Failed,
}

/// Which trigger arrived, since holds release on different ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Change,
    Retry,
    Remote,
}

/// What is running now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Running {
    Idle,
    Cycle,
    Poll,
}

/// The sync state machine for one bound folder.
#[derive(Debug)]
pub(crate) struct Machine {
    role: Role,
    timing: Timing,
    state: SyncState,
    hold: Hold,
    running: Running,
    /// The folder has changes no cycle has committed yet.
    dirty: bool,
    /// The folder changed after the running cycle started, so its end leaves it dirty.
    dirtied_while_running: bool,
    /// A cycle runs as soon as the machine is asked.
    due_now: bool,
    /// A cycle runs at this time, once the folder has been quiet long enough.
    debounce_at: Option<Instant>,
    stream_up: bool,
    last_alive: Instant,
    next_poll: Instant,
    /// A conflict is listed, or a file that stays on this machine.
    listed: bool,
    /// A failure stands that a retry may end.
    failing: bool,
    next_look: Instant,
}

impl Machine {
    /// A machine in `Pulling` with its first cycle due at once.
    pub(crate) fn new(role: Role, timing: Timing, now: Instant) -> Machine {
        Machine {
            role,
            timing,
            state: SyncState::Pulling,
            hold: Hold::None,
            running: Running::Idle,
            dirty: false,
            dirtied_while_running: false,
            due_now: true,
            debounce_at: None,
            stream_up: false,
            last_alive: now,
            next_poll: now + timing.poll_every,
            listed: false,
            failing: false,
            next_look: now + timing.poll_every,
        }
    }

    /// Where the sync stands.
    pub(crate) fn state(&self) -> &SyncState {
        &self.state
    }

    /// Whether the folder has changes no cycle has committed yet.
    pub(crate) fn waiting(&self) -> bool {
        self.dirty
    }

    /// Told before each step whether a conflict or a file that stays here is listed and whether a
    /// failure stands that a retry may end. The one is looked at and the other retried at the poll's
    /// pace, however alive the notice stream is.
    pub(crate) fn attend(&mut self, listed: bool, failing: bool) {
        self.listed = listed;
        self.failing = failing;
    }

    /// Take in one input at `now`.
    pub(crate) fn on(&mut self, input: Input, now: Instant) {
        match input {
            // One that already waits is left alone, or looks could push it on for good.
            Input::FilesBack if self.scheduled() => {}
            Input::Changed | Input::FilesBack => {
                self.mark_dirty();
                if self.trigger(Trigger::Change) {
                    self.debounce_at = Some(now + self.timing.debounce);
                }
            }
            Input::Flush => {
                self.mark_dirty();
                if self.trigger(Trigger::Change) {
                    self.due_now = true;
                }
            }
            Input::Answered => {
                self.mark_dirty();
                if self.trigger(Trigger::Change) {
                    self.state = SyncState::Committing;
                    self.due_now = true;
                }
            }
            Input::Retry => {
                if self.trigger(Trigger::Retry) {
                    self.due_now = true;
                }
            }
            Input::RemoteMoved => {
                if self.trigger(Trigger::Remote) {
                    self.due_now = true;
                }
            }
            Input::StreamUp => {
                self.stream_up = true;
                self.last_alive = now;
            }
            Input::StreamAlive => self.last_alive = now,
            Input::StreamDown => self.stream_up = false,
            Input::SignedOut => {
                self.hold = Hold::SignedOut;
                self.state = SyncState::SignedOut;
            }
            Input::Role(role) => self.set_role(role),
            Input::Ended(ended) => {
                let retried = matches!(
                    ended,
                    Ended::Failed(_)
                        | Ended::PutBack(_)
                        | Ended::Blocked(_)
                        | Ended::Busy
                        | Ended::Offline
                );
                let ran = self.running == Running::Cycle;
                self.end(ended);
                if retried {
                    // A try that took long is not followed by the next one at once.
                    let next = now + self.timing.poll_every;
                    self.next_poll = self.next_poll.max(next);
                    if ran && self.hold == Hold::SignedOut {
                        // No poll runs while signed out, so the commit that failed waits here.
                        self.debounce_at.get_or_insert(next);
                    }
                }
            }
        }
    }

    /// The next step at `now`. A returned `Run` or `Poll` is marked running until its `Ended`.
    pub(crate) fn next(&mut self, now: Instant) -> Action {
        if self.running != Running::Idle {
            return Action::Wait(None);
        }
        let cycle = self.allowed_cycle();
        if cycle.is_none() {
            self.due_now = false;
            self.debounce_at = None;
        }
        let poll_at = self.poll_at();
        if let Some(cycle) = cycle
            && (self.due_now || self.debounce_at.is_some_and(|at| at <= now))
        {
            self.due_now = false;
            self.debounce_at = None;
            self.running = Running::Cycle;
            self.dirtied_while_running = false;
            self.next_look = now + self.timing.poll_every;
            return Action::Run(cycle);
        }
        if let Some(at) = poll_at
            && at <= now
        {
            self.next_poll = now + self.timing.poll_every;
            self.next_look = self.next_poll;
            self.running = Running::Poll;
            return Action::Poll;
        }
        let look_at = self.look_at();
        if look_at.is_some_and(|at| at <= now) {
            self.next_look = now + self.timing.poll_every;
            return Action::Look;
        }
        let wake = [self.debounce_at, poll_at, look_at];
        Action::Wait(wake.into_iter().flatten().min())
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        if self.running == Running::Cycle {
            self.dirtied_while_running = true;
        }
    }

    /// Whether a trigger of this kind schedules a cycle; one that a hold drops does not.
    fn trigger(&mut self, trigger: Trigger) -> bool {
        let releases = match self.hold {
            Hold::None | Hold::Failed => true,
            Hold::Refused => trigger != Trigger::Remote,
            Hold::GitMissing => trigger == Trigger::Retry,
            // Signed out, local changes still commit; only a retry goes back to the server.
            Hold::SignedOut if trigger == Trigger::Change => return true,
            Hold::SignedOut => trigger == Trigger::Retry,
        };
        if releases {
            self.hold = Hold::None;
        }
        releases
    }

    /// The cycle the current hold and role allow, if any.
    fn allowed_cycle(&self) -> Option<Cycle> {
        match (self.hold, self.role) {
            (Hold::None, Role::Read) => Some(Cycle::PullOnly),
            (Hold::None, Role::Write) => Some(Cycle::Sync),
            (Hold::SignedOut, Role::Write) if self.dirty => Some(Cycle::CommitOnly),
            _ => None,
        }
    }

    /// When the next poll is due, or `None` while polls are stopped.
    fn poll_at(&self) -> Option<Instant> {
        match self.hold {
            Hold::SignedOut | Hold::GitMissing => None,
            Hold::None | Hold::Refused | Hold::Failed if self.stream_up && !self.retrying() => {
                Some(self.next_poll.max(self.last_alive + self.timing.silence))
            }
            Hold::None | Hold::Refused | Hold::Failed => Some(self.next_poll),
        }
    }

    /// Whether only another try tells that what stopped the last one is over: no notice does. An
    /// open question waits for its answer, whatever failed before it.
    fn retrying(&self) -> bool {
        let stopped = matches!(self.state, SyncState::Busy | SyncState::Offline);
        stopped || (self.failing && !self.asking())
    }

    /// Whether a cycle is due already, now or once the folder went quiet.
    pub(crate) fn scheduled(&self) -> bool {
        self.due_now || self.debounce_at.is_some()
    }

    /// When what is listed and the missing files are looked at next, which needs git but no server.
    fn look_at(&self) -> Option<Instant> {
        let any = self.listed || self.asking();
        (any && self.hold != Hold::GitMissing).then_some(self.next_look)
    }

    fn set_role(&mut self, role: Role) {
        let was = self.role;
        self.role = role;
        match role {
            Role::Read => {
                if self.state == SyncState::Synced {
                    self.state = SyncState::ReadOnly;
                } else if self.asking() && self.trigger(Trigger::Remote) {
                    // A reader deletes nothing for the team, so there is nothing left to ask.
                    self.state = SyncState::ReadOnly;
                    self.due_now = true;
                }
            }
            Role::Write => {
                let promoted = was == Role::Read && self.state == SyncState::ReadOnly;
                if promoted && self.trigger(Trigger::Remote) {
                    self.due_now = true;
                }
            }
        }
    }

    /// Whether missing files wait for the viewer.
    pub(crate) fn asking(&self) -> bool {
        matches!(
            self.state,
            SyncState::Unconfirmed(_) | SyncState::BackBlocked { .. }
        )
    }

    fn end(&mut self, ended: Ended) {
        let was = std::mem::replace(&mut self.running, Running::Idle);
        let keeps_dirty = matches!(
            ended,
            Ended::Busy
                | Ended::Offline
                | Ended::GitMissing
                | Ended::Failed(_)
                | Ended::PutBack(_)
                | Ended::Unconfirmed(_)
                | Ended::BackBlocked(_)
                | Ended::PollSame
        );
        if was == Running::Cycle && !keeps_dirty {
            self.dirty = self.dirtied_while_running;
        }
        // A signed-out commit that fails or meets a lock is still signed out.
        let still_signed_out = self.hold == Hold::SignedOut
            && matches!(
                ended,
                Ended::Busy | Ended::Failed(_) | Ended::PutBack(_) | Ended::BackBlocked(_)
            );
        let (state, hold) = match ended {
            Ended::PollSame => {
                if self.retrying() || self.asking() || matches!(self.state, SyncState::Failed(_)) {
                    // What it failed for may have passed, and the missing files may be back,
                    // without the folder watcher having told. A change that waits for the folder
                    // to go quiet brings the retry with it.
                    self.hold = Hold::None;
                    self.due_now |= self.debounce_at.is_none();
                }
                return;
            }
            Ended::Synced => (SyncState::Synced, Hold::None),
            Ended::ReadOnly | Ended::Blocked(_) => (SyncState::ReadOnly, Hold::None),
            // Signed out is what the user can do something about; the commit is tried again.
            Ended::Busy if still_signed_out => (SyncState::SignedOut, Hold::SignedOut),
            Ended::Busy => (SyncState::Busy, Hold::None),
            Ended::Offline => (SyncState::Offline, Hold::None),
            Ended::SignedOut => (SyncState::SignedOut, Hold::SignedOut),
            Ended::Refused(refusal) => (SyncState::Refused(refusal), Hold::Refused),
            Ended::GitMissing => (SyncState::GitMissing, Hold::GitMissing),
            Ended::Failed(why) | Ended::PutBack(why) => (SyncState::Failed(why), Hold::Failed),
            Ended::Unconfirmed(asked) => (SyncState::Unconfirmed(asked), Hold::Failed),
            Ended::BackBlocked(paths) => (SyncState::BackBlocked { paths }, Hold::Failed),
        };
        // A change made while the cycle ran would have released a refused or failed hold.
        let released = was == Running::Cycle && self.dirtied_while_running;
        let hold = if still_signed_out {
            Hold::SignedOut
        } else if released && matches!(hold, Hold::Refused | Hold::Failed) {
            Hold::None
        } else {
            hold
        };
        // A hold drops what was scheduled before it; only a releasing trigger re-arms a cycle.
        if matches!(hold, Hold::Refused | Hold::GitMissing | Hold::Failed) {
            self.due_now = false;
            self.debounce_at = None;
        }
        self.state = state;
        self.hold = hold;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::parse_refusal;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }
    fn timing() -> Timing {
        Timing {
            debounce: s(4),
            poll_every: s(60),
            silence: s(45),
        }
    }
    /// A machine whose first cycle ran and ended as `end` at `t0`.
    fn after_start(role: Role, end: Ended) -> (Machine, Instant) {
        let t0 = Instant::now();
        let mut m = Machine::new(role, timing(), t0);
        assert!(
            matches!(m.next(t0), Action::Run(_)),
            "a first cycle runs at start"
        );
        m.on(Input::Ended(end), t0);
        (m, t0)
    }

    #[test]
    fn the_first_cycle_runs_at_start_then_the_machine_waits_for_the_poll() {
        let t0 = Instant::now();
        let mut m = Machine::new(Role::Write, timing(), t0);
        assert_eq!(m.state(), &SyncState::Pulling);
        assert_eq!(m.next(t0), Action::Run(Cycle::Sync));
        assert_eq!(m.next(t0), Action::Wait(None), "one cycle at a time");
        m.on(Input::Ended(Ended::Synced), t0);
        assert_eq!(m.state(), &SyncState::Synced);
        assert_eq!(m.next(t0), Action::Wait(Some(t0 + s(60))));
    }

    #[test]
    fn a_change_waits_for_four_quiet_seconds_and_flush_skips_the_wait() {
        let (mut m, t0) = after_start(Role::Write, Ended::Synced);
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(3)), Action::Wait(Some(t0 + s(4))));
        m.on(Input::Changed, t0 + s(3));
        assert_eq!(m.next(t0 + s(6)), Action::Wait(Some(t0 + s(7))));
        assert_eq!(m.next(t0 + s(7)), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Synced), t0 + s(7));
        m.on(Input::Flush, t0 + s(8));
        assert_eq!(m.next(t0 + s(8)), Action::Run(Cycle::Sync));
    }

    #[test]
    fn a_reader_only_pulls_and_a_demotion_makes_a_reader() {
        let (mut m, t0) = after_start(Role::Read, Ended::ReadOnly);
        assert_eq!(m.state(), &SyncState::ReadOnly);
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(4)), Action::Run(Cycle::PullOnly));
        let (mut w, t1) = after_start(Role::Write, Ended::Synced);
        w.on(Input::Role(Role::Read), t1);
        assert_eq!(w.state(), &SyncState::ReadOnly);
        w.on(Input::Flush, t1);
        assert_eq!(w.next(t1), Action::Run(Cycle::PullOnly));
    }

    #[test]
    fn a_refusal_holds_until_a_change_or_a_retry() {
        let refusal = parse_refusal(
            "remote: potluck-reject secret_value refs/heads/main dbento.toml password",
        )
        .unwrap();
        let (mut m, t0) = after_start(Role::Write, Ended::Refused(refusal.clone()));
        assert_eq!(m.state(), &SyncState::Refused(refusal.clone()));
        m.on(Input::RemoteMoved, t0);
        assert_eq!(
            m.next(t0),
            Action::Wait(Some(t0 + s(60))),
            "a notice does not retry a refused push"
        );
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(4)), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Refused(refusal)), t0 + s(4));
        m.on(Input::Retry, t0 + s(5));
        assert_eq!(m.next(t0 + s(5)), Action::Run(Cycle::Sync));
    }

    #[test]
    fn signed_out_commits_locally_and_pushes_only_after_a_retry() {
        let (mut m, t0) = after_start(Role::Write, Ended::SignedOut);
        assert_eq!(m.state(), &SyncState::SignedOut);
        m.on(Input::RemoteMoved, t0);
        assert_eq!(
            m.next(t0),
            Action::Wait(None),
            "no pull and no poll while signed out"
        );
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(4)), Action::Run(Cycle::CommitOnly));
        m.on(Input::Ended(Ended::SignedOut), t0 + s(4));
        assert_eq!(m.next(t0 + s(500)), Action::Wait(None));
        m.on(Input::Flush, t0 + s(500));
        assert_eq!(
            m.next(t0 + s(500)),
            Action::Run(Cycle::CommitOnly),
            "flush marks the folder dirty"
        );
        m.on(Input::Ended(Ended::SignedOut), t0 + s(500));
        m.on(Input::Retry, t0 + s(501));
        assert_eq!(m.next(t0 + s(501)), Action::Run(Cycle::Sync));
        let (mut n, t1) = after_start(Role::Write, Ended::Synced);
        n.on(Input::SignedOut, t1);
        assert_eq!(n.state(), &SyncState::SignedOut, "the stream signs out too");
        assert_eq!(n.next(t1 + s(120)), Action::Wait(None));
    }

    #[test]
    fn busy_reruns_on_a_notice_and_offline_on_a_poll_that_reaches_the_server() {
        let (mut m, t0) = after_start(Role::Write, Ended::Busy);
        assert_eq!(m.state(), &SyncState::Busy);
        m.on(Input::RemoteMoved, t0);
        assert_eq!(m.next(t0), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Offline), t0);
        assert_eq!(m.state(), &SyncState::Offline);
        assert_eq!(m.next(t0 + s(60)), Action::Poll);
        m.on(Input::Ended(Ended::PollSame), t0 + s(60));
        assert_eq!(m.next(t0 + s(60)), Action::Run(Cycle::Sync));
    }

    #[test]
    fn polls_run_while_the_stream_is_down_or_silent() {
        let (mut m, t0) = after_start(Role::Write, Ended::Synced);
        assert_eq!(m.next(t0 + s(60)), Action::Poll);
        m.on(Input::Ended(Ended::PollSame), t0 + s(60));
        assert_eq!(m.state(), &SyncState::Synced);
        assert_eq!(m.next(t0 + s(60)), Action::Wait(Some(t0 + s(120))));
        m.on(Input::StreamUp, t0 + s(61));
        m.on(Input::StreamAlive, t0 + s(100));
        assert_eq!(m.next(t0 + s(125)), Action::Wait(Some(t0 + s(145))));
        assert_eq!(m.next(t0 + s(145)), Action::Poll);
    }

    #[test]
    fn git_missing_waits_for_a_retry_and_a_failure_reruns_on_any_trigger() {
        let (mut m, t0) = after_start(Role::Write, Ended::GitMissing);
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(10)), Action::Wait(None));
        m.on(Input::Retry, t0 + s(10));
        assert_eq!(m.next(t0 + s(10)), Action::Run(Cycle::Sync));
        let (mut f, t1) = after_start(Role::Write, Ended::Failed("off main".into()));
        assert_eq!(f.state(), &SyncState::Failed("off main".into()));
        f.on(Input::RemoteMoved, t1);
        assert_eq!(f.next(t1), Action::Run(Cycle::Sync));
    }

    #[test]
    fn a_failure_reruns_on_a_poll_that_reaches_the_server() {
        let (mut m, t0) = after_start(Role::Write, Ended::Failed("off main".into()));
        assert_eq!(m.next(t0), Action::Wait(Some(t0 + s(60))));
        assert_eq!(m.next(t0 + s(60)), Action::Poll);
        m.on(Input::Ended(Ended::Failed("still".into())), t0 + s(60));
        assert_eq!(m.next(t0 + s(60)), Action::Wait(Some(t0 + s(120))));
        assert_eq!(m.next(t0 + s(120)), Action::Poll);
        m.on(Input::Ended(Ended::PollSame), t0 + s(120));
        assert_eq!(m.next(t0 + s(120)), Action::Run(Cycle::Sync));
    }

    #[test]
    fn a_change_waits_until_a_cycle_has_saved_it() {
        let (mut m, t0) = after_start(Role::Write, Ended::Synced);
        assert!(!m.waiting());
        m.on(Input::Changed, t0);
        assert!(m.waiting());
        assert_eq!(m.next(t0 + s(4)), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Offline), t0 + s(4));
        assert!(m.waiting(), "nothing was saved");
        m.on(Input::RemoteMoved, t0 + s(5));
        assert_eq!(m.next(t0 + s(5)), Action::Run(Cycle::Sync));
        m.on(Input::Changed, t0 + s(5));
        m.on(Input::Ended(Ended::Synced), t0 + s(6));
        assert!(m.waiting(), "it came after the save");
        assert_eq!(m.next(t0 + s(9)), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Synced), t0 + s(9));
        assert!(!m.waiting());
    }

    #[test]
    fn a_change_made_while_a_cycle_runs_survives_a_refused_or_failed_end() {
        let refusal = parse_refusal(
            "remote: potluck-reject secret_value refs/heads/main dbento.toml password",
        )
        .unwrap();
        for end in [Ended::Refused(refusal), Ended::Failed("off main".into())] {
            let t0 = Instant::now();
            let mut m = Machine::new(Role::Write, timing(), t0);
            assert_eq!(
                m.next(t0),
                Action::Run(Cycle::Sync),
                "a first cycle runs at start"
            );
            m.on(Input::Changed, t0 + s(1));
            m.on(Input::Ended(end.clone()), t0 + s(2));
            assert_eq!(
                m.next(t0 + s(2)),
                Action::Wait(Some(t0 + s(5))),
                "{end:?} keeps the debounce"
            );
            assert_eq!(
                m.next(t0 + s(5)),
                Action::Run(Cycle::Sync),
                "{end:?} reruns the change"
            );
        }
    }

    #[test]
    fn a_busy_or_failed_local_commit_stays_signed_out() {
        for end in [Ended::Busy, Ended::Failed("disk full".into())] {
            let (mut m, t0) = after_start(Role::Write, Ended::SignedOut);
            m.on(Input::Changed, t0);
            assert_eq!(
                m.next(t0 + s(4)),
                Action::Run(Cycle::CommitOnly),
                "signed out commits locally"
            );
            m.on(Input::Ended(end.clone()), t0 + s(4));
            m.on(Input::RemoteMoved, t0 + s(5));
            assert_eq!(
                m.next(t0 + s(5)),
                Action::Wait(Some(t0 + s(64))),
                "{end:?} keeps the sign-out hold"
            );
            m.on(Input::Changed, t0 + s(5));
            assert_eq!(
                m.next(t0 + s(9)),
                Action::Run(Cycle::CommitOnly),
                "{end:?} still only commits"
            );
        }
    }

    #[test]
    fn a_local_commit_that_meets_a_lock_is_tried_again_and_shows_signed_out() {
        let (mut m, t0) = after_start(Role::Write, Ended::SignedOut);
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(4)), Action::Run(Cycle::CommitOnly));
        m.on(Input::Ended(Ended::Busy), t0 + s(14));
        assert_eq!(m.state(), &SyncState::SignedOut);
        assert_eq!(m.next(t0 + s(14)), Action::Wait(Some(t0 + s(74))));
        assert_eq!(m.next(t0 + s(74)), Action::Run(Cycle::CommitOnly));
        // A save made while it runs keeps its own, shorter wait.
        m.on(Input::Changed, t0 + s(75));
        m.on(Input::Ended(Ended::Busy), t0 + s(76));
        assert_eq!(m.next(t0 + s(79)), Action::Run(Cycle::CommitOnly));
        m.on(Input::Ended(Ended::SignedOut), t0 + s(79));
        assert!(!m.waiting());
        assert_eq!(m.next(t0 + s(500)), Action::Wait(None));
    }

    #[test]
    fn looks_faster_than_the_debounce_never_push_it_on() {
        let t0 = Instant::now();
        let fast = Timing {
            poll_every: s(2),
            ..timing()
        };
        let mut m = Machine::new(Role::Write, fast, t0);
        assert_eq!(m.next(t0), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Unconfirmed(asked())), t0);
        m.on(Input::StreamUp, t0);
        m.on(Input::StreamAlive, t0 + s(1000));
        for n in [2, 4] {
            assert_eq!(m.next(t0 + s(n)), Action::Look);
            m.on(Input::FilesBack, t0 + s(n));
        }
        assert_eq!(m.next(t0 + s(6)), Action::Run(Cycle::Sync));
    }

    /// A machine whose stream shows it is alive until `t0 + 1000 s`.
    fn on_a_live_stream(end: Ended) -> (Machine, Instant) {
        let (mut m, t0) = after_start(Role::Write, end);
        m.on(Input::StreamUp, t0);
        m.on(Input::StreamAlive, t0 + s(1000));
        (m, t0)
    }

    #[test]
    fn listed_conflicts_are_looked_at_at_the_poll_s_pace_on_a_live_stream() {
        let (mut m, t0) = on_a_live_stream(Ended::Synced);
        m.attend(false, false);
        let quiet = Action::Wait(Some(t0 + s(1045)));
        assert_eq!(m.next(t0 + s(300)), quiet, "nothing extra runs");
        m.attend(true, false);
        for n in [300, 360] {
            assert_eq!(m.next(t0 + s(n)), Action::Look);
            assert_eq!(m.next(t0 + s(n)), Action::Wait(Some(t0 + s(n + 60))));
        }
        m.attend(false, false);
        assert_eq!(m.next(t0 + s(420)), quiet, "the last one was settled");
        // Without the server they can still be settled elsewhere.
        m.on(Input::SignedOut, t0 + s(420));
        assert_eq!(m.next(t0 + s(500)), Action::Wait(None));
        m.attend(true, false);
        assert_eq!(m.next(t0 + s(500)), Action::Look);
    }

    #[test]
    fn a_poll_looks_as_well_so_no_look_follows_it() {
        let (mut m, t0) = after_start(Role::Write, Ended::Synced);
        m.attend(true, false);
        assert_eq!(m.next(t0 + s(60)), Action::Poll);
        m.on(Input::Ended(Ended::PollSame), t0 + s(60));
        assert_eq!(m.next(t0 + s(60)), Action::Wait(Some(t0 + s(120))));
    }

    #[test]
    fn a_failure_is_retried_at_the_poll_s_pace_on_a_live_stream() {
        for end in [
            Ended::Failed("off main".into()),
            Ended::Blocked("why".into()),
        ] {
            let (mut m, t0) = on_a_live_stream(end.clone());
            m.attend(false, true);
            // A retry that takes longer than the pace is not followed by the next one at once.
            for (n, ended) in [(60, 60), (120, 200), (260, 260)] {
                assert_eq!(
                    m.next(t0 + s(n - 1)),
                    Action::Wait(Some(t0 + s(n))),
                    "{end:?}"
                );
                assert_eq!(m.next(t0 + s(n)), Action::Poll, "{end:?}");
                m.on(Input::Ended(Ended::PollSame), t0 + s(n));
                assert_eq!(m.next(t0 + s(n)), Action::Run(Cycle::Sync), "{end:?}");
                m.on(Input::Ended(end.clone()), t0 + s(ended));
                m.attend(false, true);
            }
            m.on(Input::RemoteMoved, t0 + s(270));
            assert_eq!(m.next(t0 + s(270)), Action::Run(Cycle::Sync));
            m.on(Input::Ended(Ended::Synced), t0 + s(270));
            m.attend(false, false);
            assert_eq!(m.next(t0 + s(500)), Action::Wait(Some(t0 + s(1045))));
        }
    }

    #[test]
    fn busy_and_offline_are_tried_again_at_the_poll_s_pace_on_a_live_stream() {
        for (end, shows) in [
            (Ended::Busy, SyncState::Busy),
            (Ended::Offline, SyncState::Offline),
        ] {
            let (mut m, t0) = on_a_live_stream(Ended::Synced);
            // The last poll is long ago by now, which must not make the first retry due at once.
            m.on(Input::Flush, t0 + s(300));
            assert_eq!(m.next(t0 + s(300)), Action::Run(Cycle::Sync));
            m.on(Input::Ended(end.clone()), t0 + s(310));
            for (n, ended) in [(370, 370), (430, 510), (570, 570)] {
                assert_eq!(
                    m.next(t0 + s(n - 1)),
                    Action::Wait(Some(t0 + s(n))),
                    "{end:?}"
                );
                assert_eq!(m.next(t0 + s(n)), Action::Poll, "{end:?}");
                assert_eq!(m.state(), &shows);
                m.on(Input::Ended(Ended::PollSame), t0 + s(n));
                assert_eq!(m.state(), &shows);
                assert_eq!(m.next(t0 + s(n)), Action::Run(Cycle::Sync), "{end:?}");
                m.on(Input::Ended(end.clone()), t0 + s(ended));
            }
            // A server that is not reached is asked again after a whole pace, not at once.
            assert_eq!(m.next(t0 + s(630)), Action::Poll);
            m.on(Input::Ended(Ended::Offline), t0 + s(700));
            assert_eq!(m.next(t0 + s(700)), Action::Wait(Some(t0 + s(760))));
            assert_eq!(m.next(t0 + s(760)), Action::Poll);
            m.on(Input::Ended(Ended::PollSame), t0 + s(760));
            assert_eq!(m.next(t0 + s(760)), Action::Run(Cycle::Sync));
            m.on(Input::Ended(Ended::Synced), t0 + s(760));
            assert_eq!(m.next(t0 + s(900)), Action::Wait(Some(t0 + s(1045))));
        }
    }

    #[test]
    fn a_retry_leaves_a_change_its_quiet_seconds() {
        for end in [
            Ended::Busy,
            Ended::Offline,
            Ended::Failed("off main".into()),
        ] {
            let (mut m, t0) = after_start(Role::Write, end.clone());
            m.on(Input::Changed, t0 + s(58));
            assert_eq!(m.next(t0 + s(60)), Action::Poll);
            m.on(Input::Ended(Ended::PollSame), t0 + s(60));
            assert_eq!(
                m.next(t0 + s(60)),
                Action::Wait(Some(t0 + s(62))),
                "{end:?}"
            );
            assert_eq!(m.next(t0 + s(62)), Action::Run(Cycle::Sync), "{end:?}");
        }
    }

    #[test]
    fn an_open_question_is_only_looked_at_on_a_live_stream() {
        for (end, shows) in [
            (Ended::Unconfirmed(asked()), SyncState::Unconfirmed(asked())),
            (
                Ended::BackBlocked(blocked()),
                SyncState::BackBlocked { paths: blocked() },
            ),
        ] {
            let (mut m, t0) = on_a_live_stream(end);
            // A failure from before stands until a sync ends well, which none can before the answer.
            m.attend(false, true);
            for n in [60, 120, 180] {
                assert_eq!(m.next(t0 + s(n - 1)), Action::Wait(Some(t0 + s(n))));
                assert_eq!(m.next(t0 + s(n)), Action::Look);
                assert_eq!(m.state(), &shows);
            }
            m.on(Input::FilesBack, t0 + s(180));
            assert_eq!(m.next(t0 + s(184)), Action::Run(Cycle::Sync));
            m.on(Input::Ended(Ended::Synced), t0 + s(184));
            m.attend(false, false);
            assert_eq!(m.next(t0 + s(500)), Action::Wait(Some(t0 + s(1045))));
        }
    }

    fn asked() -> TeamDeletes {
        TeamDeletes::for_tests(&["queries/a.sql", "queries/b.sql"], &[])
    }

    #[test]
    fn a_question_waits_for_a_trigger_and_a_poll_looks_at_the_files_again() {
        let question = SyncState::Unconfirmed(asked());
        let (mut m, t0) = after_start(Role::Write, Ended::Unconfirmed(asked()));
        assert_eq!(m.state(), &question);
        assert_eq!(m.next(t0), Action::Wait(Some(t0 + s(60))));
        assert_eq!(m.next(t0 + s(60)), Action::Poll);
        m.on(Input::Ended(Ended::PollSame), t0 + s(60));
        assert_eq!(m.state(), &question);
        assert_eq!(
            m.next(t0 + s(60)),
            Action::Run(Cycle::Sync),
            "the folder watcher may have missed that they are back"
        );
        m.on(Input::Ended(Ended::Unconfirmed(asked())), t0 + s(60));
        assert_eq!(m.state(), &question);
        m.on(Input::RemoteMoved, t0 + s(61));
        assert_eq!(m.next(t0 + s(61)), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Synced), t0 + s(61));
        assert_eq!(m.state(), &SyncState::Synced);
    }

    #[test]
    fn an_answer_takes_the_question_away_and_runs_at_once() {
        let (mut m, t0) = after_start(Role::Write, Ended::Unconfirmed(asked()));
        m.on(Input::Answered, t0);
        assert_eq!(m.state(), &SyncState::Committing);
        assert_eq!(m.next(t0), Action::Run(Cycle::Sync));
    }

    #[test]
    fn a_question_goes_when_the_folder_can_no_longer_send_anything() {
        let (mut m, t0) = after_start(Role::Write, Ended::Unconfirmed(asked()));
        m.on(Input::Role(Role::Read), t0);
        assert_eq!(m.state(), &SyncState::ReadOnly);
        assert_eq!(m.next(t0), Action::Run(Cycle::PullOnly));
        m.on(Input::Ended(Ended::ReadOnly), t0);
        m.on(Input::Role(Role::Write), t0);
        assert_eq!(m.next(t0), Action::Run(Cycle::Sync), "asks a writer again");

        let (mut m, t0) = after_start(Role::Write, Ended::Unconfirmed(asked()));
        m.on(Input::SignedOut, t0);
        assert_eq!(m.state(), &SyncState::SignedOut);
        for (poll, shows) in [
            (Ended::Offline, SyncState::Offline),
            (Ended::Failed("why".into()), SyncState::Failed("why".into())),
        ] {
            let (mut m, t0) = after_start(Role::Write, Ended::Unconfirmed(asked()));
            assert_eq!(m.next(t0 + s(60)), Action::Poll);
            m.on(Input::Ended(poll), t0 + s(60));
            assert_eq!(m.state(), &shows);
        }
    }

    fn blocked() -> Vec<String> {
        vec!["queries/a.sql".into()]
    }

    #[test]
    fn a_blocked_bring_back_is_told_until_a_cycle_asks_again() {
        let told = SyncState::BackBlocked { paths: blocked() };
        let (mut m, t0) = after_start(Role::Write, Ended::Unconfirmed(asked()));
        m.on(Input::Ended(Ended::BackBlocked(blocked())), t0);
        assert_eq!(m.state(), &told);
        assert_eq!(m.next(t0), Action::Wait(Some(t0 + s(60))));
        assert_eq!(m.next(t0 + s(60)), Action::Poll);
        m.on(Input::Ended(Ended::PollSame), t0 + s(60));
        assert_eq!(m.state(), &told);
        assert_eq!(m.next(t0 + s(60)), Action::Run(Cycle::Sync));
        m.on(Input::Ended(Ended::Unconfirmed(asked())), t0 + s(60));
        assert_eq!(m.state(), &SyncState::Unconfirmed(asked()));

        m.on(Input::Ended(Ended::BackBlocked(blocked())), t0 + s(61));
        m.on(Input::Role(Role::Read), t0 + s(61));
        assert_eq!(m.state(), &SyncState::ReadOnly);
        assert_eq!(m.next(t0 + s(61)), Action::Run(Cycle::PullOnly));
    }

    #[test]
    fn a_blocked_bring_back_keeps_a_signed_out_folder_signed_out() {
        let (mut m, t0) = after_start(Role::Write, Ended::SignedOut);
        m.on(Input::Ended(Ended::BackBlocked(blocked())), t0);
        m.on(Input::Changed, t0);
        assert_eq!(m.next(t0 + s(4)), Action::Run(Cycle::CommitOnly));
    }
}
