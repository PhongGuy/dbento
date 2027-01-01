//! One git call: fixed flags and environment, a time limit, a cancel flag, and the raw result.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(any(not(unix), test))]
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[cfg(any(not(unix), test))]
use super::scratch::PrivateFolder;
use super::{GitError, GitOptions, redact_token};
use crate::outside::{self, OutsideError};

/// Flags that keep every call from taking optional locks, reading pathspecs as globs, starting
/// an fsmonitor daemon, running an `ext::` helper or writing symlinks, whatever the config says.
/// `core.hooksPath` joins them per call, pointing at [`no_hooks`].
const PREFIX: [&str; 8] = [
    "--no-optional-locks",
    "--literal-pathspecs",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "core.symlinks=false",
];

const INDEX: &str = "GIT_INDEX_FILE";

/// Variables that would point discovery away from the workspace or inject config. [`INDEX`]
/// comes first, so that a call with an index of its own can leave it out.
const SCRUBBED: [&str; 9] = [
    INDEX,
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG_PARAMETERS",
];

/// Set last, so neither the caller's environment nor `GitOptions::env` can override them.
const FIXED: [(&str, &str); 4] = [
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LC_ALL", "C"),
];

/// The most stderr lines a call keeps: enough for a full page of Potluck findings.
const STDERR_LINES: usize = 50;

/// The most stdout a call accepts: four times the largest query file a workspace reads.
const STDOUT_CAP: usize = 64 * 1024 * 1024;

/// Which limit a call runs under.
pub(crate) enum Reach {
    /// Only the repository on disk: [`GitOptions::timeout`].
    Local,
    /// Talks to the server: [`GitOptions::network_timeout`].
    Network,
}

/// What a finished git call produced.
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    /// Lossy, trimmed, cut to its last [`STDERR_LINES`] lines, tokens masked.
    pub(crate) stderr: String,
}

/// Run `git <PREFIX> <args>` in `cwd` and return whatever it exited with.
pub(crate) fn git<S: AsRef<OsStr>>(
    args: &[S],
    cwd: &Path,
    reach: Reach,
    opts: &GitOptions,
) -> Result<Output, GitError> {
    let limit = match reach {
        Reach::Local => opts.timeout,
        Reach::Network => opts.network_timeout,
    };
    spawn(&argv(args)?, cwd, limit, None, opts)
}

/// [`PREFIX`], the path without hooks and `args`.
fn argv<S: AsRef<OsStr>>(args: &[S]) -> Result<Vec<OsString>, GitError> {
    let mut argv: Vec<OsString> = PREFIX.iter().map(OsString::from).collect();
    let mut hooks = OsString::from("core.hooksPath=");
    hooks.push(no_hooks()?);
    argv.extend([OsString::from("-c"), hooks]);
    argv.extend(args.iter().map(|a| a.as_ref().to_owned()));
    Ok(argv)
}

/// [`git_ok`] on the repository alone, with `input` as its stdin.
pub(crate) fn git_fed(
    args: &[&str],
    cwd: &Path,
    input: File,
    opts: &GitOptions,
) -> Result<Output, GitError> {
    let out = git_reading(args, cwd, input, opts)?;
    succeeded(args, out)
}

/// [`git`] on the repository alone, with `input` as its stdin.
pub(crate) fn git_reading<S: AsRef<OsStr>>(
    args: &[S],
    cwd: &Path,
    input: File,
    opts: &GitOptions,
) -> Result<Output, GitError> {
    spawn(&argv(args)?, cwd, opts.timeout, Some(input), opts)
}

/// Like [`git`], with a non-zero exit turned into `Failed`.
pub(crate) fn git_ok<S: AsRef<OsStr>>(
    args: &[S],
    cwd: &Path,
    reach: Reach,
    opts: &GitOptions,
) -> Result<Output, GitError> {
    let out = git(args, cwd, reach, opts)?;
    succeeded(args, out)
}

fn succeeded<S: AsRef<OsStr>>(args: &[S], out: Output) -> Result<Output, GitError> {
    if out.status.success() {
        Ok(out)
    } else {
        Err(GitError::Failed {
            command: command_line(args),
            stderr: out.stderr,
        })
    }
}

/// `git` followed by `args`, for error messages.
pub(crate) fn command_line<S: AsRef<OsStr>>(args: &[S]) -> String {
    let mut line = String::from("git");
    for arg in args {
        line.push(' ');
        line.push_str(&arg.as_ref().to_string_lossy());
    }
    line
}

/// Where `core.hooksPath` points, so that git runs no hook from a hooks folder: the repository's,
/// a configured one or a template's. Nothing can be in a path that is no folder.
#[cfg(unix)]
fn no_hooks() -> std::io::Result<PathBuf> {
    Ok(PathBuf::from("/dev/null"))
}

/// The same, where no such path is always there.
#[cfg(not(unix))]
fn no_hooks() -> std::io::Result<PathBuf> {
    static NO_HOOKS: EmptyFolder = EmptyFolder(Mutex::new(None));
    NO_HOOKS.path()
}

/// A folder in the user's temporary folder that is made when it is first asked for.
#[cfg(any(not(unix), test))]
struct EmptyFolder(Mutex<Option<PrivateFolder>>);

#[cfg(any(not(unix), test))]
impl EmptyFolder {
    /// Its path. Each call looks whether it is still an empty folder and makes a new one if not.
    fn path(&self) -> std::io::Result<PathBuf> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(folder) = &*held
            && is_empty_folder(folder.path())
        {
            return Ok(folder.path().to_owned());
        }
        let made = PrivateFolder::named("dbento-no-hooks")?;
        let path = made.path().to_owned();
        // Dropping the old one would delete what is at its path by now.
        std::mem::forget(held.replace(made));
        Ok(path)
    }
}

/// Whether `path` is a folder, not a link to one, with nothing in it.
#[cfg(any(not(unix), test))]
fn is_empty_folder(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        && path
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_none())
}

/// Run git with the built `argv` under the fixed environment until it exits, the limit passes or
/// the cancel flag is set; the last two stop its whole process group.
fn spawn(
    argv: &[OsString],
    cwd: &Path,
    limit: Duration,
    input: Option<File>,
    opts: &GitOptions,
) -> Result<Output, GitError> {
    let cancelled = || opts.cancel.as_ref().is_some_and(|c| c.is_cancelled());
    let cancel: Option<&dyn Fn() -> bool> = opts.cancel.is_some().then_some(&cancelled);
    let (mut set, mut remove) = (opts.env.clone(), &SCRUBBED[..]);
    if let Some(index) = &opts.index {
        set.push((INDEX.into(), index.path().into()));
        remove = &SCRUBBED[1..];
    }
    let own = Instant::now() + limit;
    let call = outside::Call {
        program: OsStr::new("git"),
        args: argv,
        cwd,
        input,
        deadline: opts.deadline.map_or(own, |all| all.min(own)),
        env: outside::Env {
            set: &set,
            remove,
            fixed: &FIXED,
        },
        stdout_cap: STDOUT_CAP,
        stderr_tail_lines: STDERR_LINES,
        cancel,
    };
    match outside::run(call) {
        Ok(done) => Ok(Output {
            status: done.status,
            stdout: done.stdout,
            stderr: tidy_stderr(&done.stderr),
        }),
        Err(OutsideError::NotFound) => Err(GitError::Missing),
        Err(OutsideError::Spawn(e) | OutsideError::Io(e)) => Err(GitError::Io(e)),
        Err(OutsideError::TimedOut) => Err(GitError::Timeout(limit)),
        Err(OutsideError::Cancelled) => Err(GitError::Cancelled),
        Err(OutsideError::TooMuchOutput) => Err(GitError::Unexpected(
            "git printed more than 64 MiB".to_owned(),
        )),
    }
}

/// Git's stderr as text fit to show or log: trimmed, its last [`STDERR_LINES`] lines, tokens masked.
fn tidy_stderr(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.trim().lines().collect();
    let kept = &lines[lines.len().saturating_sub(STDERR_LINES)..];
    redact_token(&kept.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_without_hooks_is_made_anew_once_it_is_gone_or_not_empty() {
        let hooks = EmptyFolder(Mutex::new(None));
        let first = hooks.path().unwrap();
        assert_eq!(hooks.path().unwrap(), first, "one for all calls");

        std::fs::remove_dir(&first).unwrap();
        let second = hooks.path().unwrap();
        assert!(second != first && is_empty_folder(&second));

        let file = second.join("pre-commit");
        std::fs::write(&file, "mine").unwrap();
        let third = hooks.path().unwrap();
        assert!(third != second && is_empty_folder(&third));
        assert_eq!(std::fs::read(&file).unwrap(), b"mine", "it was deleted");

        std::fs::remove_dir_all(&second).unwrap();
        drop(hooks);
        assert!(!third.exists(), "the last one stays");
    }

    #[test]
    fn a_file_is_no_empty_folder() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(!is_empty_folder(file.path()));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_an_empty_folder_is_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("real"), &link).unwrap();
        assert!(!is_empty_folder(&link));
    }
}
