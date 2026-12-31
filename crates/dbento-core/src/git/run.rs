//! One git call: fixed flags and environment, a time limit, a cancel flag, and the raw result.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::{GitError, GitOptions, redact_token};
use crate::outside::{self, OutsideError};

/// Flags that keep every call from taking optional locks, reading pathspecs as globs, starting
/// an fsmonitor daemon, running an `ext::` helper or writing symlinks, whatever the config says.
/// `core.hooksPath` joins them per process, pointing at [`no_hooks`].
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

/// [`PREFIX`], the empty hooks folder and `args`.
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

/// An empty private folder for `core.hooksPath`, made once per process, so no hook a clone
/// planted (or a repo config points at) ever runs on this machine.
fn no_hooks() -> Result<&'static Path, GitError> {
    static NO_HOOKS: OnceLock<TempDir> = OnceLock::new();
    if let Some(dir) = NO_HOOKS.get() {
        return Ok(dir.path());
    }
    let made = tempfile::Builder::new()
        .prefix("dbento-no-hooks")
        .tempdir()?;
    // A racing thread's folder may win; the loser's is dropped and deleted.
    Ok(NO_HOOKS.get_or_init(|| made).path())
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
        set.push((INDEX.into(), index.into()));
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
