//! Team mode: a workspace folder bound to one branch of a Potluck server's repository.

mod account;
mod api;
mod conflicts;
mod driver;
mod flows;
mod machine;
mod notice;
mod settle;
mod submodule;
mod team_file;
mod told;
mod toml_merge;

use std::collections::HashSet;
use std::path::PathBuf;

pub use account::{
    MemoryTokenStore, ServerUrl, ServerUrlError, TeamAccount, TeamToken, TimedTokenStore,
    TokenStore,
};
pub use api::{ApiError, PotluckClient, PotluckInfo, RemoteWorkspace, SignIn, public_url_of};
pub use conflicts::{ConflictList, ConflictStore, OpenConflict};
pub(crate) use conflicts::{Put, finish_moves};
pub use driver::{SyncConfig, TeamError, TeamSync};
pub use flows::{
    Credential, FolderSync, FolderSyncError, JoinError, LoginError, LogoutError, LogoutReport,
    RefreshError, Resolution, Settle, TeamResolveError, WorkspacesError, refresh_role,
    team_bring_back, team_carry_private, team_conflicts, team_held_back, team_join, team_keep_here,
    team_kept, team_kept_here, team_left_out, team_login, team_logout, team_question, team_resolve,
    team_sync, team_unsent, team_workspaces,
};
pub use machine::{SyncFailure, SyncState, SyncStatus};
pub use submodule::{SubmoduleMove, SubmoduleThere};
pub use team_file::{
    AccountRecord, BindingRecord, FailureRecord, TeamData, TeamFile, TeamFileError,
};
pub(crate) use toml_merge::merge_workspace_text;

use crate::git::run::{self, Reach};
use crate::git::{
    ConflictFile, Fetched, GitOptions, Pulled, PushOutcome, Refusal, SyncError, before_push,
    by_name, ensure_on_branch, fetch_tips, few, held_in_git, in_the_way, in_use, land, look, pull,
    pushed, repo_lock, send, squash, undo_landing,
};
use crate::paths::StatePaths;

/// The first round of pull and push plus three more, for when something moved meanwhile.
const MAX_ROUNDS: u32 = 4;

/// Which workspace folder syncs with which server, team, workspace and branch, as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Binding {
    /// The workspace folder, a clone of the team repository.
    pub dir: PathBuf,
    /// The server the account belongs to.
    pub server: String,
    /// The URL git talks to; the token is only ever sent to it.
    pub public_url: String,
    /// The account name, also the commit identity when git has none configured.
    pub username: String,
    /// The team's name on the server.
    pub team: String,
    /// The workspace's name within the team.
    pub workspace: String,
    /// The one branch this folder syncs.
    pub branch: String,
    /// What the account may do in this workspace.
    pub role: Role,
}

impl Binding {
    /// `dir` synced on `branch` at `public_url`, which is also the server, as user `dbento`
    /// with write access and no team or workspace name.
    pub fn new(
        dir: impl Into<PathBuf>,
        public_url: impl Into<String>,
        branch: impl Into<String>,
    ) -> Binding {
        let public_url = public_url.into();
        Binding {
            dir: dir.into(),
            server: public_url.clone(),
            public_url,
            username: "dbento".to_owned(),
            team: String::new(),
            workspace: String::new(),
            branch: branch.into(),
            role: Role::Write,
        }
    }

    /// The same binding for account `username` on `server`.
    pub fn account(mut self, server: impl Into<String>, username: impl Into<String>) -> Binding {
        self.server = server.into();
        self.username = username.into();
        self
    }

    /// The same binding naming its team and workspace.
    pub fn in_workspace(
        mut self,
        team: impl Into<String>,
        workspace: impl Into<String>,
    ) -> Binding {
        self.team = team.into();
        self.workspace = workspace.into();
        self
    }

    /// The same binding with `role`.
    pub fn with_role(mut self, role: Role) -> Binding {
        self.role = role;
        self
    }
}

/// An account's access to a team workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Role {
    /// May pull but never push.
    Read,
    /// May pull and push.
    Write,
}

/// How one sync cycle ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncOutcome {
    /// Local saves reached the server and the server's commits are local.
    Synced,
    /// The server's side won these paths; the local sides are kept in the conflict store. Every
    /// other change was synced.
    Conflicted(Vec<ConflictFile>),
    /// The server refused the push; the saves stay local, folded into one commit.
    Refused(Refusal),
    /// A read-only member followed the server and pushed nothing.
    ReadOnly,
    /// A read-only member did not follow the server, so local work is not overwritten.
    ReadOnlyBlocked(ReadBlock),
}

/// Why a read-only member's folder did not follow the server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadBlock {
    /// Local edits on paths the server changed, sorted.
    Edits(Vec<String>),
    /// Commits made before the demotion.
    Commits(u32),
    /// Files git ignores that stand where the server has files, sorted.
    InTheWay(Vec<String>),
    /// Changes staged by hand on paths the server changed, sorted.
    HeldInGit(Vec<String>),
    /// A database the server changed, whose log lies beside it.
    InUse {
        /// The database.
        path: String,
        /// The log.
        log: String,
    },
}

impl std::fmt::Display for ReadBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadBlock::Edits(paths) => {
                write!(
                    f,
                    "You changed {}, and so did the team. You can only read here. Move yours \
                     out of the workspace, then sync again.",
                    few(paths)
                )
            }
            ReadBlock::Commits(n) => {
                let (s, were) = if *n == 1 { ("", "was") } else { ("s", "were") };
                write!(
                    f,
                    "This folder has {n} commit{s} that {were} never sent, and you can only read \
                     now, so it no longer follows the team. Ask for write access and sync again, \
                     or join again in a new folder and copy your files over."
                )
            }
            ReadBlock::InTheWay(paths) => write!(f, "{}.", in_the_way(paths)),
            ReadBlock::HeldInGit(paths) => f.write_str(&held_in_git(paths, true)),
            ReadBlock::InUse { path, log } => f.write_str(&in_use(path, log)),
        }
    }
}

/// One locked cycle on `binding.dir`: commit pending changes, pull, squash the unpushed saves and
/// push, retrying when the server moved meanwhile. `base` carries the caller's options and
/// environment; the token is added here and sent to `public_url` only.
pub fn sync_once(
    binding: &Binding,
    token: &str,
    paths: &StatePaths,
    base: &GitOptions,
) -> Result<SyncOutcome, SyncError> {
    sync_steps(binding, token, paths, base, &mut |_| {})
}

/// [`sync_once`], telling `step` when it starts pulling and when it starts pushing.
pub(crate) fn sync_steps(
    binding: &Binding,
    token: &str,
    paths: &StatePaths,
    base: &GitOptions,
    step: &mut dyn FnMut(SyncState),
) -> Result<SyncOutcome, SyncError> {
    let opts = base.clone().team_env(&binding.public_url, token);
    let lock = repo_lock(&binding.dir, &opts)?;
    ensure_on_branch(binding, &opts)?;
    match binding.role {
        Role::Write => {}
        Role::Read => {
            step(SyncState::Pulling);
            return follow(binding, &opts);
        }
    }
    let store = ConflictStore::at(paths, &binding.dir, lock.git_dir())?;
    let mut conflicts = Vec::new();
    let mut pushes = 0;
    let mut why = SyncError::Moving;
    for _ in 0..MAX_ROUNDS {
        step(SyncState::Pulling);
        // Squash before every push so a refused blob is never offered again.
        let squashed = pull(binding, &store, &opts).and_then(|(pulled, tips)| {
            if let Pulled::Conflicted(files) = pulled {
                conflicts.retain(|c: &ConflictFile| files.iter().all(|f| f.path != c.path));
                conflicts.extend(files);
            }
            let squashed = squash(binding, &tips, &opts)?;
            if let Some(commit) = &squashed.send {
                before_push(binding, &tips, commit, &opts)?;
            }
            Ok(squashed)
        });
        let commit = match squashed {
            Ok(done) => done.send,
            // Something changed since this round saved and fetched, so the next one takes it in.
            Err(
                e @ (SyncError::Moving | SyncError::Diverged { .. } | SyncError::Unsaved { .. }),
            ) => {
                why = e;
                continue;
            }
            // No later sync would say where the copy is, and a question waits for its answer.
            Err(e @ (SyncError::PutBack { .. } | SyncError::Unconfirmed { .. })) => {
                return Err(e.after(&conflicts));
            }
            Err(e) => {
                why = e;
                break;
            }
        };
        let Some(commit) = commit else {
            return Ok(settled(conflicts));
        };
        step(SyncState::Pushing);
        match send(binding, &commit, &opts)? {
            PushOutcome::Pushed => {
                pushed(binding, &opts);
                return Ok(settled(conflicts));
            }
            PushOutcome::NonFastForward => {
                pushes += 1;
                why = SyncError::Raced { pushes };
            }
            PushOutcome::Refused(refusal) => return Ok(SyncOutcome::Refused(refusal)),
        }
    }
    // What the team's side already replaced here has to be told; the next sync goes on.
    if conflicts.is_empty() {
        Err(why)
    } else {
        Ok(settled(conflicts))
    }
}

/// A reader's cycle: never commit or push, only fast-forward to the server, and hold back
/// whenever that would bury commits from before a demotion or overwrite a local edit.
fn follow(binding: &Binding, opts: &GitOptions) -> Result<SyncOutcome, SyncError> {
    undo_landing(&binding.dir, opts)?;
    // They may write one day, and only a look now can tell what a rule that then is gone hid.
    look(&binding.dir, opts)?;
    let Fetched {
        mine,
        theirs,
        ahead,
        behind,
    } = fetch_tips(binding, opts)?;
    if behind == 0 {
        return Ok(SyncOutcome::ReadOnly);
    }
    if ahead > 0 {
        return Ok(SyncOutcome::ReadOnlyBlocked(ReadBlock::Commits(ahead)));
    }
    let block = match land(binding, &mine, &theirs, opts) {
        Ok(rules) => {
            if rules {
                look(&binding.dir, opts)?;
            }
            return Ok(SyncOutcome::ReadOnly);
        }
        Err(SyncError::NotSynced { paths }) => ReadBlock::Edits(paths),
        Err(SyncError::HeldInGit { paths }) => ReadBlock::HeldInGit(paths),
        Err(SyncError::InUse { path, log }) => ReadBlock::InUse { path, log },
        Err(SyncError::InTheWay { mut paths }) => {
            // One git would list as new is the reader's own edit, and so is a query that only the
            // name of its folder keeps out of that list.
            let untracked = ["ls-files", "--others", "--exclude-standard", "-z"];
            let new = git_text(&untracked, binding, opts)?;
            let mut new: HashSet<String> = new.split('\0').map(str::to_owned).collect();
            let named = by_name(&binding.dir, opts)?;
            new.extend(
                named
                    .iter()
                    .map(|p| String::from_utf8_lossy(p).into_owned()),
            );
            if paths.iter().any(|path| new.contains(path)) {
                paths.retain(|path| new.contains(path));
                ReadBlock::Edits(paths)
            } else {
                ReadBlock::InTheWay(paths)
            }
        }
        Err(e) => return Err(e),
    };
    Ok(SyncOutcome::ReadOnlyBlocked(block))
}

/// The stdout of a local git call in the folder, lossily decoded.
fn git_text(args: &[&str], binding: &Binding, opts: &GitOptions) -> Result<String, SyncError> {
    let out = run::git_ok(args, &binding.dir, Reach::Local, opts)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `Synced` when no path conflicted, else every conflict the cycle met.
fn settled(conflicts: Vec<ConflictFile>) -> SyncOutcome {
    if conflicts.is_empty() {
        SyncOutcome::Synced
    } else {
        SyncOutcome::Conflicted(conflicts)
    }
}
