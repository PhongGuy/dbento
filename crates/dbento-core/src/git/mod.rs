//! Team mode's git layer: one hardened runner for every git call, and reading what a Potluck
//! server says when it refuses a push.

mod ahead;
mod base;
mod clone;
mod commit;
mod deletes;
mod land;
mod left_out;
mod lock;
mod private;
mod push;
mod rebase;
mod refusal;
mod rules;
pub(crate) mod run;
mod scratch;
mod shape;
mod way;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(crate) use base::{InBranch, hold_on_disk, in_branch};
pub(crate) use clone::set_up;
pub use clone::{CloneError, clone};
pub use commit::commit_pending;
pub(crate) use commit::{ensure_on_branch, is_synced};
pub use deletes::{BroughtBack, TeamDeletes};
pub(crate) use deletes::{before_push, bring_back, open_question};
pub(crate) use land::{land, undo_landing};
pub use left_out::{LeftOut, LeftOutWhy};
pub(crate) use left_out::{by_name, left_out};
pub(crate) use lock::git_dir;
pub use lock::{RepoLock, repo_lock};
pub use private::{HeldBack, KeptHere, NoteTrouble, PrivateHold};
pub(crate) use private::{carry, held_back, keep_here, kept, look, pushed, stage, unsent};
pub use push::{PushOutcome, push, remote_tip, squash_unpushed, unpushed};
pub(crate) use push::{send, squash};
pub use rebase::{ConflictFile, ConflictKind, Pulled, pull_rebase};
pub(crate) use rebase::{Fetched, fetch_tips, pull};
pub use refusal::{Finding, Refusal, parse_refusal, redact_token, rule_text};
use scratch::{AsideIndex, PrivateFolder};
pub(crate) use shape::{folders_of, on_disk};
pub(crate) use way::few;

/// How a team sync calls git: extra environment, time limits and an optional cancel flag.
#[derive(Clone)]
#[non_exhaustive]
pub struct GitOptions {
    env: Vec<(OsString, OsString)>,
    timeout: Duration,
    network_timeout: Duration,
    lock_wait: Duration,
    cancel: Option<CancelFlag>,
    /// The index file a call uses in place of the repository's.
    index: Option<AsideIndex>,
    /// When every call has to be over, whatever its own limit.
    deadline: Option<Instant>,
    /// The files a sync may delete or empty for the whole team.
    delete: Option<Arc<TeamDeletes>>,
    /// The files a sync may send though a rule kept them here.
    share: Option<Arc<HeldBack>>,
}

// The env may carry a team token in an injected config value, so the debug form hides every
// config value and anything naming an auth header, and masks known tokens elsewhere.
impl fmt::Debug for GitOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: Vec<(&OsStr, String)> = self
            .env
            .iter()
            .map(|(key, value)| {
                let value = value.to_string_lossy();
                let hidden = key.to_string_lossy().starts_with("GIT_CONFIG_VALUE_")
                    || value.to_ascii_lowercase().contains("authorization");
                let shown = if hidden {
                    "<redacted>".to_owned()
                } else {
                    redact_token(&value)
                };
                (key.as_os_str(), shown)
            })
            .collect();
        f.debug_struct("GitOptions")
            .field("env", &env)
            .field("timeout", &self.timeout)
            .field("network_timeout", &self.network_timeout)
            .field("lock_wait", &self.lock_wait)
            .field("cancel", &self.cancel)
            .field("index", &self.index)
            .field("deadline", &self.deadline)
            .field("delete", &self.delete)
            .field("share", &self.share)
            .finish()
    }
}

impl Default for GitOptions {
    fn default() -> GitOptions {
        GitOptions {
            env: Vec::new(),
            timeout: Duration::from_secs(10),
            network_timeout: Duration::from_secs(60),
            lock_wait: Duration::from_secs(10),
            cancel: None,
            index: None,
            deadline: None,
            delete: None,
            share: None,
        }
    }
}

impl GitOptions {
    /// No extra environment, a 10 s local limit, a 60 s network limit, a 10 s lock wait and
    /// no cancel flag.
    pub fn new() -> GitOptions {
        GitOptions::default()
    }

    /// Set `key` in git's environment; a later call for the same key wins. The variables the
    /// runner always fixes, such as `LC_ALL`, cannot be overridden.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> GitOptions {
        self.env
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Stop each local git call after `limit`.
    pub fn timeout(mut self, limit: Duration) -> GitOptions {
        self.timeout = limit;
        self
    }

    /// Stop each git call that talks to the server after `limit`.
    pub fn network_timeout(mut self, limit: Duration) -> GitOptions {
        self.network_timeout = limit;
        self
    }

    /// Wait at most `wait` for another sync to release the repository.
    pub fn lock_wait(mut self, wait: Duration) -> GitOptions {
        self.lock_wait = wait;
        self
    }

    /// Stop a running call as soon as `flag` is cancelled.
    pub fn cancel(mut self, flag: CancelFlag) -> GitOptions {
        self.cancel = Some(flag);
        self
    }

    /// Answer yes to the question `asked`: a sync may delete or empty exactly these files for the
    /// whole team and send the private ones it named, and asks anew about any others. For one sync
    /// only.
    pub fn delete_for_everyone(mut self, asked: TeamDeletes) -> GitOptions {
        self.delete = Some(Arc::new(asked));
        self
    }

    /// Answers [`HeldBack`] with yes: a sync sends exactly these files. If others wait for an answer by
    /// then, or are kept here, it sends none of them and the question stands.
    pub fn share(mut self, held: HeldBack) -> GitOptions {
        self.share = Some(Arc::new(held));
        self
    }

    /// The same options for calls that work on the index in `folder` and leave the real one be.
    fn aside(&self, folder: &PrivateFolder) -> GitOptions {
        GitOptions {
            index: Some(folder.index()),
            ..self.clone()
        }
    }

    /// Send `token` as a bearer header to `public_url` only, with stored credentials and
    /// redirects off and git's traces redacted. The token goes through the environment, never
    /// the argv, where other users could read it.
    pub fn team_env(self, public_url: &str, token: &str) -> GitOptions {
        let header_key = format!("http.{}/.extraHeader", public_url.trim_end_matches('/'));
        let header = format!("Authorization: Bearer {token}");
        [
            ("GIT_CONFIG_COUNT", "3"),
            ("GIT_CONFIG_KEY_0", header_key.as_str()),
            ("GIT_CONFIG_VALUE_0", header.as_str()),
            ("GIT_CONFIG_KEY_1", "credential.helper"),
            ("GIT_CONFIG_VALUE_1", ""),
            ("GIT_CONFIG_KEY_2", "http.followRedirects"),
            ("GIT_CONFIG_VALUE_2", "false"),
            ("GIT_TRACE_REDACT", "1"),
        ]
        .into_iter()
        .fold(self, |opts, (key, value)| opts.env(key, value))
    }
}

/// A flag shared between a caller and a running git call; setting it stops the call.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    /// A flag that is not set.
    pub fn new() -> CancelFlag {
        CancelFlag::default()
    }

    /// Set the flag; a running call that watches it stops as soon as it next looks.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether `cancel` has been called on this flag or any clone of it.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The installed git's version, as `git --version` reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GitVersion {
    /// The first number, such as 2 in 2.56.1.
    pub major: u32,
    /// The second number; 0 when git printed none.
    pub minor: u32,
    /// The third number; 0 when git printed none.
    pub patch: u32,
    /// The whole first line git printed, such as `git version 2.39.3 (Apple Git-146)`.
    pub text: String,
}

/// Why one git call did not produce an output.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GitError {
    /// No `git` program on the `PATH` git was started with.
    #[error("git is not installed or not on PATH")]
    Missing,
    /// The call outlived this limit and was stopped.
    #[error("git took longer than {0:?} and was stopped; try again")]
    Timeout(Duration),
    /// The cancel flag was set while the call ran, and it was stopped.
    #[error("git was cancelled")]
    Cancelled,
    /// Git exited non-zero.
    #[error("{command} failed: {stderr}")]
    Failed {
        /// `git` and the arguments of the call, without the runner's fixed flags.
        command: String,
        /// The last 50 lines of git's stderr, trimmed, with tokens masked.
        stderr: String,
    },
    /// Git succeeded but printed something this client cannot read.
    #[error("unexpected git output: {0}")]
    Unexpected(String),
    /// Starting or talking to git failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The commit message of a sync's save.
pub const SAVE_MESSAGE: &str = "Save changes";

/// Why a step of a team sync did not finish.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SyncError {
    /// A git call failed.
    #[error(transparent)]
    Git(GitError),
    /// Git found one of its lock files: another git is at work, or one was killed and left it.
    /// Nobody but the user may tell which, so it is never removed.
    #[error(
        "Another program is using this folder's git data, or the last sync was interrupted. Sync \
         again in a minute. If this stays and no other program is using the folder, delete {} and \
         sync again.",
        lock.display()
    )]
    Locked {
        /// The lock file.
        lock: PathBuf,
    },
    /// The folder is not cleanly on the bound branch; nothing was written.
    #[error("{} Nothing was synced.", off_branch(expected, found.as_deref()))]
    WrongBranch {
        /// The bound branch.
        expected: String,
        /// The branch checked out; `None` when `HEAD` is detached or a rebase, merge or
        /// cherry-pick is under way.
        found: Option<String>,
    },
    /// Git waits for the user to settle a conflict, or to finish a revert or a cherry-pick; nothing
    /// was written.
    #[error("{}", unfinished(paths, *started, *reads))]
    Unfinished {
        /// The files with a conflict relative to the workspace, `/`-separated and sorted; empty when
        /// none is left.
        paths: Vec<String>,
        /// Whether a revert or a cherry-pick is under way.
        started: bool,
        /// Whether the member may only read.
        reads: bool,
    },
    /// The team has files below this folder, but here it is something else or cannot be read;
    /// nothing was written.
    #[error("\"{}\" {}", crate::display_key(path), unusable(path, *found))]
    UnusableFolder {
        /// The folder relative to the workspace, `/`-separated.
        path: String,
        /// What is there.
        found: Found,
    },
    /// The team has a regular file at this path, but here it is a link, a pipe, a device or a
    /// repository, or a folder in place of `dbento.toml` or `.gitignore` or with nothing to sync. Or
    /// it took the place of a file the user has just shared. Nothing was committed.
    #[error("{} {}", crate::display_key(path), no_file(*found))]
    LinkedFile {
        /// The path relative to the workspace, `/`-separated.
        path: String,
        /// What is there.
        found: Found,
    },
    /// Many of the team's files are missing or empty here, or its `.gitignore` is, and the sync would
    /// take them from everyone. Nothing was sent; `GitOptions::delete_for_everyone` and
    /// `team_bring_back` answer it.
    #[error("{deletes}{}", met_before(conflicts))]
    Unconfirmed {
        /// The files in question.
        deletes: TeamDeletes,
        /// The paths on which the same sync had met a conflict before that, still to be settled.
        conflicts: Vec<String>,
    },
    /// A `.gitignore` is gone or empty here, and git was told not to look at it. A sync would send
    /// the user's own files it kept here, and could neither ask about its loss nor bring it back;
    /// nothing was sent.
    #[error("{}", flagged_rules(rules, flags, follows, commands))]
    FlaggedRules {
        /// Each such `.gitignore` relative to the workspace, `/`-separated.
        rules: Vec<String>,
        /// The names git has for the flags they carry.
        flags: Vec<&'static str>,
        /// The user's own files, in the same form and sorted.
        follows: Vec<String>,
        /// The commands that take the flags off, for the workspace folder, in turn; none when a path
        /// is not safe in every shell.
        commands: Vec<String>,
    },
    /// The note of what git hides here cannot be read or written. Without it, a file that a rule kept on
    /// this machine could go to the team; nothing was sent.
    #[error("{}", private::told(path, why))]
    PrivateNote {
        /// The note, which must stay where it is.
        path: PathBuf,
        /// What is wrong with it.
        why: NoteTrouble,
    },
    /// A rename would put a file of this machine where the team still has another, and a sync would send
    /// the one for the other. Nothing was renamed or noted.
    #[error("{}", takes_place(paths, from, *by_sync))]
    TakesPlace {
        /// The team's files relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
        /// The folder to rename in the same form, with a `/` at its end.
        from: String,
        /// Whether a sync can settle it, which one of a member who only reads cannot.
        by_sync: bool,
    },
    /// The time for a rename was up before it was known whether the files go back to the team's own
    /// places. Nothing was renamed or noted, and another try takes as long.
    #[error(
        "The check whether {} still has what the team has in {} took too long. {}",
        crate::display_key(from),
        crate::display_key(to),
        way_out(*by_sync)
    )]
    SlowCheck {
        /// The folder to rename relative to the workspace, `/`-separated, with a `/` at its end.
        from: String,
        /// Its new name in the same form.
        to: String,
        /// Whether a sync can settle it, which one of a member who only reads cannot.
        by_sync: bool,
    },
    /// Something stands where files are to be brought back, or a log beside a database among them;
    /// nothing was overwritten.
    #[error(
        "{} {} in the way of the files to bring back. Move {} out of the workspace, then try again. \
         Nothing was overwritten.",
        few(paths),
        if paths.len() == 1 { "is" } else { "are" },
        if paths.len() == 1 { "it" } else { "them" }
    )]
    BackBlocked {
        /// What is in the way, relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
    },
    /// Files git does not hold, ignored ones included, stand where the server's commits have
    /// some; none was overwritten, and a save made before the pull stays a local commit.
    #[error("{}; your saved changes are sent after that.", in_the_way(paths))]
    InTheWay {
        /// The user's files relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
    },
    /// Files a sync saves were changed while it ran, and the server's commits change them too;
    /// nothing was overwritten, and the next sync saves them first.
    #[error("{} changed while syncing. Sync again.", few(paths))]
    Unsaved {
        /// Those files relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
    },
    /// The user and the server's commits both changed files no sync saves; nothing was
    /// overwritten. Without the user's file, a sync writes the team's.
    #[error(
        "You and the team both changed {}, which Dbento does not sync. Move yours out of the \
         workspace, then sync again to get the team's. Your saved queries are sent after that.",
        few(paths)
    )]
    NotSynced {
        /// Those files relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
    },
    /// The server's commits change files with a change staged by hand, or queries git was told not
    /// to look at; only git can settle it, and nothing was overwritten.
    #[error("{}", held_in_git(paths, false))]
    HeldInGit {
        /// Those files relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
    },
    /// The server's commits change a database whose log lies beside it, so some of its rows may
    /// be in the log alone; nothing was overwritten.
    #[error("{}", in_use(path, log))]
    InUse {
        /// The database relative to the workspace, `/`-separated.
        path: String,
        /// The log beside it.
        log: String,
    },
    /// The server's branch and the local one share no commit; a save made before the pull stays
    /// a local commit.
    #[error(
        "the team's history was replaced; join again in a new folder and copy your files over; \
         nothing was synced"
    )]
    Unrelated,
    /// A stopped pull was undone, and files git may have cut short, or the user shortened
    /// meanwhile, have their last saved version back. The next sync goes on as usual.
    #[error(
        "The last sync was interrupted. {} {} back to your last saved version, and a copy of what \
         was there is in {}. Sync again.{}",
        few(paths),
        if paths.len() == 1 { "is" } else { "are" },
        kept.display(),
        met_before(conflicts)
    )]
    PutBack {
        /// Those files relative to the workspace, `/`-separated and sorted.
        paths: Vec<String>,
        /// The folder that holds what was there, each file at its own path.
        kept: PathBuf,
        /// The paths on which the same sync had met a conflict before that, still to be settled.
        conflicts: Vec<String>,
    },
    /// The folder is halfway through a sync, so what is missing from it says nothing.
    #[error("a sync is running or was interrupted; run dbento team sync")]
    UnderWay,
    /// The record of a stopped pull is damaged, so what it wrote cannot be told from the user's
    /// own files; nothing was touched.
    #[error(
        "the record of a stopped sync cannot be read; check your files with git status, delete \
         {}, then sync again; nothing was synced",
        path.display()
    )]
    BrokenRecord {
        /// The file to delete.
        path: PathBuf,
    },
    /// Another sync held the repository lock for the whole wait.
    #[error("another Dbento is syncing this workspace; try again")]
    Busy {
        /// The lock file.
        lock: PathBuf,
    },
    /// The local branch is missing commits the server's branch has.
    #[error(
        "Another program changed branch {branch} of this folder during the sync. Nothing was sent. \
         Sync again."
    )]
    Diverged {
        /// The bound branch.
        branch: String,
    },
    /// What was about to be pushed lacks something of the team's that the user did not delete, or
    /// does not stand on the server's tip; nothing was pushed.
    #[error("{} Nothing was sent. Sync again.", undoing(paths))]
    WouldUndo {
        /// The files the team would lose, relative to the workspace, `/`-separated and sorted; empty
        /// when it is not a matter of deleted files.
        paths: Vec<String>,
    },
    /// Another program changed the repository each time a sync joined the unsent saves.
    #[error(
        "another program keeps changing this folder's git history; your saves are kept, sync again"
    )]
    Moving,
    /// The server's branch moved on every push attempt.
    #[error("the server kept moving, so your saves were not sent yet; sync again")]
    Raced {
        /// How many pushes the server turned down.
        pushes: u32,
    },
    /// The server no longer has the bound branch; nothing was pushed, so it is not recreated.
    #[error(
        "The server no longer has branch {branch}. Ask your team to put it back, then sync again. \
         Nothing was sent, and your files stay in this folder."
    )]
    BranchGone {
        /// The bound branch.
        branch: String,
    },
    /// Reading or writing a file failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl SyncError {
    /// This error of a sync that had met `met` before, which one that ends the sync at once has to
    /// tell as well.
    pub(crate) fn after(mut self, met: &[ConflictFile]) -> SyncError {
        if let SyncError::PutBack { conflicts, .. } | SyncError::Unconfirmed { conflicts, .. } =
            &mut self
        {
            *conflicts = met.iter().map(|f| f.path.clone()).collect();
        }
        self
    }
}

impl From<GitError> for SyncError {
    fn from(e: GitError) -> SyncError {
        if let GitError::Failed { stderr, .. } = &e
            && let Some(lock) = lock_in(stderr)
        {
            return SyncError::Locked { lock };
        }
        SyncError::Git(e)
    }
}

/// The lock file git says it could not make because it is there already. One the server's git
/// tells of is not on this machine.
fn lock_in(stderr: &str) -> Option<PathBuf> {
    let lines = stderr.lines().filter(|line| !line.starts_with("remote:"));
    lines
        .filter_map(|line| {
            line.split_once("Unable to create '")?
                .1
                .split_once("': File exists")
        })
        .map(|(lock, _)| PathBuf::from(lock))
        .find(|lock| lock.is_absolute() && lock.extension().is_some_and(|e| e == "lock"))
}

/// What stands where the team has something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Found {
    /// A link.
    Link,
    /// A regular file.
    File,
    /// A folder, or a repository.
    Folder,
    /// A folder that cannot be listed.
    Unreadable,
    /// A pipe, a device or the like.
    Other,
}

fn unusable(path: &str, found: Found) -> String {
    let is = match found {
        Found::Link => "is a link, not a folder",
        Found::File => "is a file, not a folder",
        Found::Folder | Found::Unreadable => {
            return "cannot be read. Allow access to it, then sync again. Nothing was synced."
                .to_owned();
        }
        Found::Other => "is not a folder",
    };
    let files = path.split('/').next().unwrap_or(path);
    format!(
        "{is}. Put the original folder with your {files} back, then sync again. Do not leave it \
         empty or missing: a sync deletes a few missing {files} for the team without asking. \
         Nothing was synced."
    )
}

fn no_file(found: Found) -> &'static str {
    match found {
        Found::Link => {
            "is a link. Replace it with a copy of what it points to, then sync again. Nothing was \
             synced."
        }
        Found::Folder | Found::Unreadable => {
            "is a folder. Put the file back, then sync again. Nothing was synced."
        }
        Found::File | Found::Other => {
            "is not a regular file. Put the file back, then sync again. Nothing was synced."
        }
    }
}

pub(crate) fn in_the_way(paths: &[String]) -> String {
    let both = few(paths);
    let what = if paths.len() == 1 {
        format!("The team added {both}, and you already have your own {both}.")
    } else {
        format!("The team added files where you have your own: {both}.")
    };
    // A sync leaves only its own kind of file untouched here: one that it never sends. Under another
    // name in the workspace it could be sent.
    format!("{what} Move yours out of the workspace, then sync again. Nothing was overwritten")
}

fn flagged_rules(
    rules: &[String],
    flags: &[&str],
    follows: &[String],
    commands: &[String],
) -> String {
    let (is, it, they) = if rules.len() == 1 {
        ("is", "it", "it")
    } else {
        ("are", "them", "they")
    };
    let help = if commands.is_empty() {
        "Take that off in git".to_owned()
    } else {
        let quoted = commands.iter().map(|command| {
            // Quotes of its own would end the double ones early.
            let mark = if command.contains('"') { '`' } else { '"' };
            format!("{mark}{command}{mark}")
        });
        let quoted: Vec<String> = quoted.collect();
        format!("In the workspace folder run {}", quoted.join(", then "))
    };
    format!(
        "{} {is} gone or empty here, but {} in git, so git does not look at {it}. Syncing would send \
         what {they} kept on this machine: {}. Nothing was sent. {help}, then sync again to be asked.",
        few(rules),
        flags.join(" and "),
        few(follows),
    )
}

fn met_before(conflicts: &[String]) -> String {
    let (there, it, has) = match conflicts {
        [] => return String::new(),
        [_] => ("is also a conflict", "it is", "it"),
        _ => ("are also conflicts", "they are", "them"),
    };
    format!(
        " There {there} on {}: here {it} now as the team has {has}, and your side is kept. dbento \
         team status says how to settle {has}.",
        few(conflicts)
    )
}

fn off_branch(expected: &str, found: Option<&str>) -> String {
    match found {
        Some(found) => format!(
            "This folder is on branch {found}. Switch back to {expected} in git, then sync again."
        ),
        None => format!(
            "This folder is not on branch {expected}, or a merge, rebase or cherry-pick is not \
             finished. Finish or undo it the way \"git status\" says, switch back to {expected}, \
             then sync again."
        ),
    }
}

fn unfinished(paths: &[String], started: bool, reads: bool) -> String {
    let (have, them) = if paths.len() == 1 {
        ("still has a conflict", "it")
    } else {
        ("still have conflicts", "each of them")
    };
    let what = match (paths.is_empty(), started) {
        (true, _) => "A revert or cherry-pick is not finished in this folder.".to_owned(),
        (false, true) => format!(
            "{} {have} from git, and a revert or cherry-pick is not finished.",
            few(paths)
        ),
        (false, false) => format!("{} {have} from git.", few(paths)),
    };
    // Finishing a revert makes a commit, and one of a reader's own would block every later update.
    let help = match (started, reads) {
        (false, _) => format!(
            "Settle {} and run \"git add\" on {them}, or undo what you started in git",
            if paths.len() == 1 { "it" } else { "them" }
        ),
        (true, true) => "You can only read here. Undo it the way \"git status\" says".to_owned(),
        (true, false) => "Finish or undo it the way \"git status\" says".to_owned(),
    };
    format!("{what} {help}, then sync again. Nothing was synced.")
}

/// `reads` for a member who may only read: a commit of theirs would block every later update.
pub(crate) fn held_in_git(paths: &[String], reads: bool) -> String {
    let (is, it) = if paths.len() == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    let help = if reads {
        "You can only read here. Undo that in git".to_owned()
    } else {
        format!("Commit {it}, or undo that in git")
    };
    format!(
        "{} {is} staged or flagged in git, and the team changed {it} too. {help}, then sync again.",
        few(paths)
    )
}

pub(crate) fn in_use(path: &str, log: &str) -> String {
    let (path, log) = (crate::display_key(path), crate::display_key(log));
    format!(
        "The team changed {path}, and yours is in use ({log}). Close it, move both files out of \
         the folder, then sync again."
    )
}

/// What ends the refusal of a rename.
fn way_out(by_sync: bool) -> &'static str {
    if by_sync {
        "Sync and answer what it asks, then rename again, or choose another name."
    } else {
        "You can only read the team's files, so a sync may not settle this. Choose another name."
    }
}

fn takes_place(paths: &[String], from: &str, by_sync: bool) -> String {
    // A folder may stand in the way as well as a file.
    let their = if paths.len() == 1 { "its" } else { "their" };
    let way = way_out(by_sync);
    format!(
        "The team still has {}, and something from {} would take {their} place. {way}",
        few(paths),
        crate::display_key(from)
    )
}

fn undoing(paths: &[String]) -> String {
    if paths.is_empty() {
        "Sending this would undo the team's changes.".to_owned()
    } else {
        let paths = few(paths);
        format!("Sending this would delete {paths}, which you did not delete.")
    }
}

/// [`git_available_with`] with [`GitOptions::new`].
pub fn git_available() -> Result<GitVersion, GitError> {
    git_available_with(&GitOptions::new())
}

/// The version of the git that `opts`' environment finds; `Missing` when there is none.
pub fn git_available_with(opts: &GitOptions) -> Result<GitVersion, GitError> {
    let out = run::git_ok(
        &["--version"],
        &std::env::temp_dir(),
        run::Reach::Local,
        opts,
    )?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim();
    parse_version(line).ok_or_else(|| GitError::Unexpected(line.to_owned()))
}

/// `git version X.Y.Z...` read as the leading digits of its first three dot-separated parts,
/// so vendor suffixes such as `.windows.1` or ` (Apple Git-146)` parse; a missing part is 0.
fn parse_version(line: &str) -> Option<GitVersion> {
    let rest = line.strip_prefix("git version ")?;
    let mut parts = rest.split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    });
    let major = parts.next().flatten()?;
    let minor = parts.next().flatten().unwrap_or(0);
    let patch = parts.next().flatten().unwrap_or(0);
    Some(GitVersion {
        major,
        minor,
        patch,
        text: line.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::lock_in;
    use super::{met_before, parse_version};
    #[cfg(unix)]
    use std::path::PathBuf;

    #[test]
    fn an_earlier_conflict_is_told_with_a_command_that_no_file_name_can_change() {
        for (paths, them) in [
            (&["queries/top 10.sql"][..], "it"),
            (&["queries/$(id).sql"], "it"),
            (&["queries/a.sql", "queries/b.sql"], "them"),
        ] {
            let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
            let said = met_before(&paths);
            let command = format!(" dbento team status says how to settle {them}.");
            assert!(said.ends_with(&command), "{said}");
        }
    }

    // Unix paths, since only those are absolute there.
    #[cfg(unix)]
    #[test]
    fn only_a_lock_on_this_machine_is_named() {
        let said = "fatal: Unable to create '/w/.git/index.lock': File exists.\n\nAnother git";
        assert_eq!(lock_in(said), Some(PathBuf::from("/w/.git/index.lock")));
        let quoted = "error: Unable to create '/it's/.git/HEAD.lock': File exists.";
        let quoted_lock = PathBuf::from("/it's/.git/HEAD.lock");
        assert_eq!(lock_in(quoted), Some(quoted_lock));
        for other in [
            "remote: fatal: Unable to create '/srv/x.git/main.lock': File exists.",
            "fatal: Unable to create '/w/.git/index.lock': Permission denied",
            "fatal: Unable to create '/w/notes.txt': File exists.",
            "fatal: not a git repository",
        ] {
            assert_eq!(lock_in(other), None, "{other}");
        }
    }

    #[test]
    fn vendor_versions_parse_and_other_text_does_not() {
        let triple = |l: &str| parse_version(l).map(|v| (v.major, v.minor, v.patch));
        assert_eq!(triple("git version 2.56.1"), Some((2, 56, 1)));
        assert_eq!(
            triple("git version 2.39.3 (Apple Git-146)"),
            Some((2, 39, 3))
        );
        assert_eq!(triple("git version 2.45.1.windows.1"), Some((2, 45, 1)));
        assert_eq!(triple("git version 3"), Some((3, 0, 0)));
        assert_eq!(triple("hub version 2.1"), None);
        assert_eq!(triple("git version x.1"), None);
    }
}
