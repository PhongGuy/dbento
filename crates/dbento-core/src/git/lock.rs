//! A per-repository advisory lock, `dbento-team.lock` in the git dir, held around a sync so
//! two Dbento processes never rewrite the same workspace at once.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::land::close_kept;
use super::{CancelFlag, GitError, GitOptions, SyncError, run};
use crate::team::finish_moves;

/// A held repository lock, released when dropped or when the process exits.
#[derive(Debug)]
#[non_exhaustive]
#[must_use]
pub struct RepoLock {
    _file: File,
    git_dir: PathBuf,
}

impl RepoLock {
    /// The absolute git dir of the locked repository.
    pub(crate) fn git_dir(&self) -> &Path {
        &self.git_dir
    }
}

/// Take the lock of the repository holding `dir`, retrying for up to the options' lock wait.
/// Another holder for the whole wait is `Busy`, and a cancel ends the wait. Any other failure is
/// an error, never an unlocked go-ahead. First it puts back the files that a stopped settling of a
/// conflict had taken out of the workspace `dir`, before anybody takes them for deleted, and closes
/// to others what an older version kept.
pub fn repo_lock(dir: &Path, opts: &GitOptions) -> Result<RepoLock, SyncError> {
    let git_dir = git_dir(dir, opts)?;
    let file = hold(&git_dir.join("dbento-team.lock"), opts)?;
    finish_moves(dir, &git_dir)?;
    close_kept(&git_dir);
    Ok(RepoLock {
        _file: file,
        git_dir,
    })
}

/// Holds the lock file `lock` for as long as the returned file is open, after waiting for it for up
/// to the options' lock wait. `Busy` and a cancel are as [`repo_lock`] has them.
pub(super) fn hold(lock: &Path, opts: &GitOptions) -> Result<File, SyncError> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)?;
    // Poll rather than block, so the wait stays bounded on every platform.
    let deadline = Instant::now() + opts.lock_wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(e)) => return Err(e.into()),
            Err(TryLockError::WouldBlock) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(SyncError::Busy {
                        lock: lock.to_owned(),
                    });
                }
                if opts.cancel.as_ref().is_some_and(CancelFlag::is_cancelled) {
                    return Err(SyncError::Git(GitError::Cancelled));
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
            }
        }
    }
}

/// The absolute git dir of the repository holding `dir`.
pub(crate) fn git_dir(dir: &Path, opts: &GitOptions) -> Result<PathBuf, SyncError> {
    let out = run::git_ok(
        &["rev-parse", "--absolute-git-dir"],
        dir,
        run::Reach::Local,
        opts,
    )?;
    let text = String::from_utf8(out.stdout)
        .map_err(|e| GitError::Unexpected(format!("git dir is not UTF-8: {e}")))?;
    Ok(PathBuf::from(text.trim_end_matches(['\n', '\r'])))
}
