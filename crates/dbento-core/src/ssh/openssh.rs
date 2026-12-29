//! The system OpenSSH client: finding it (Windows' own first, else on PATH), checking an alias
//! before it reaches ssh, and one bounded `ssh` call.

use crate::outside::{self, OutsideError};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The most stdout one call may print; more is refused, never truncated.
const STDOUT_CAP: usize = 256 * 1024;

/// How much stderr a reader keeps; the rest is drained so ssh never blocks on it.
#[cfg(unix)]
pub(super) const STDERR_CAP: usize = 64 * 1024;

/// The stderr lines an error message keeps.
const STDERR_LINES: usize = 20;

/// The least time the pipe readers get after ssh exits.
#[cfg(unix)]
pub(super) use crate::outside::PIPE_GRACE;

/// The client's file name in a PATH entry.
#[cfg(windows)]
const PROGRAM: &str = "ssh.exe";
#[cfg(not(windows))]
const PROGRAM: &str = "ssh";

/// The first absolute PATH entry holding an ssh: cfg(unix) `ssh`, a file with an exec bit;
/// cfg(windows) `ssh.exe`, a file. Relative entries are never searched.
pub(super) fn discover(path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(PROGRAM))
        .find(|candidate| runnable(candidate))
}

/// Windows' own client, `<system_root>\System32\OpenSSH\ssh.exe`, when `system_root` is
/// absolute and that file exists; else [`discover`] on `path`. An ssh.exe from another suite
/// (Git for Windows' MSYS build) may come first on PATH and read config and known_hosts
/// differently, so the system one wins. A relative or empty root is never searched.
pub(super) fn locate(system_root: Option<&OsStr>, path: Option<&OsStr>) -> Option<PathBuf> {
    system_root
        .map(Path::new)
        .filter(|root| root.is_absolute())
        .map(|root| root.join("System32").join("OpenSSH").join("ssh.exe"))
        .filter(|own| own.is_file())
        .or_else(|| discover(path))
}

#[cfg(unix)]
fn runnable(candidate: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(candidate)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(candidate: &Path) -> bool {
    candidate.is_file()
}

/// ASCII alphanumerics and `.-_:` only, non-empty, no leading `-`, so ssh can neither read
/// the alias as an option nor split a user or port out of it.
pub(super) fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && !alias.starts_with('-')
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// Why one call gave no output: it ran past its deadline, or it failed for the given reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RunError {
    TimedOut,
    Failed(String),
}

/// One `program args..` call in `cwd`, stdin null, stopped at `deadline`; stdout on exit 0.
///
/// A failure is text: "cannot start: ..", "exited with ..: <last 20 stderr lines>",
/// "printed more than 256 KiB". The caller words a timeout. A stop reaches ssh's whole process
/// group, so a `Match exec` helper does not outlive the call.
pub(super) fn run(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    deadline: Instant,
) -> Result<Vec<u8>, RunError> {
    let call = outside::Call {
        program: program.as_os_str(),
        args,
        cwd,
        input: None,
        deadline,
        env: outside::Env::default(),
        stdout_cap: STDOUT_CAP,
        stderr_tail_lines: STDERR_LINES,
        cancel: None,
    };
    match outside::run(call) {
        Ok(done) if done.status.success() => Ok(done.stdout),
        Ok(done) => Err(RunError::Failed(format!(
            "exited with {}: {}",
            done.status,
            tail(&done.stderr)
        ))),
        Err(OutsideError::TimedOut) => Err(RunError::TimedOut),
        Err(OutsideError::TooMuchOutput) => {
            Err(RunError::Failed("printed more than 256 KiB".to_owned()))
        }
        Err(OutsideError::NotFound) => Err(RunError::Failed("cannot start: not found".to_owned())),
        Err(OutsideError::Spawn(e)) => Err(RunError::Failed(format!("cannot start: {e}"))),
        Err(OutsideError::Io(e)) => Err(RunError::Failed(format!("cannot run it: {e}"))),
        Err(OutsideError::Cancelled) => Err(RunError::Failed("cancelled".to_owned())),
    }
}

/// The last [`STDERR_LINES`] lines of ssh's stderr, lossy and trimmed.
pub(super) fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(STDERR_LINES)..].join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use super::{RunError, discover, locate, run, valid_alias};
    use std::ffi::{OsStr, OsString};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[expect(
        clippy::unwrap_used,
        reason = "a fixture that cannot be written fails the test"
    )]
    fn script(dir: &Path, body: &str, mode: u32) -> PathBuf {
        let p = dir.join("ssh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    /// `run` with a deadline `limit` from each try, retried a few times while a sibling test's
    /// fork still holds the fresh script open.
    fn run_fresh(p: &Path, cwd: &Path, limit: Duration) -> Result<Vec<u8>, RunError> {
        let args: [OsString; 0] = [];
        let mut tries = 1;
        loop {
            let r = run(p, &args, cwd, Instant::now() + limit);
            let busy = matches!(&r, Err(RunError::Failed(e))
                if e.starts_with("cannot start:") && e.contains("Text file busy"));
            if !busy || tries == 10 {
                return r;
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn stdout_comes_back_with_stdin_closed_and_cwd_set() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "cat\npwd -P", 0o755);
        let out = run_fresh(&p, d.path(), Duration::from_secs(10)).unwrap();
        let want = format!("{}\n", d.path().canonicalize().unwrap().display());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            want,
            "stdin is empty and the call runs in cwd"
        );
    }

    #[test]
    fn a_hung_ssh_is_stopped_at_the_limit() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "sleep 5", 0o755);
        let start = Instant::now();
        let e = run_fresh(&p, d.path(), Duration::from_millis(300)).unwrap_err();
        assert_eq!(e, RunError::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "stopped at the limit: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_grandchild_holding_the_pipe_does_not_hold_the_call() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "sleep 5 &\necho hostname x", 0o755);
        let start = Instant::now();
        let r = run_fresh(&p, d.path(), Duration::from_millis(500));
        assert_eq!(
            r,
            Err(RunError::TimedOut),
            "a pipe held past the limit is a timeout"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "the drain is never joined: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn oversized_output_is_refused_without_waiting_out_the_limit() {
        let d = tempfile::tempdir().unwrap();
        let p = script(d.path(), "head -c 400000 /dev/zero\nsleep 5", 0o755);
        let start = Instant::now();
        let Err(RunError::Failed(e)) = run_fresh(&p, d.path(), Duration::from_secs(10)) else {
            panic!("an oversized output is a failure");
        };
        assert!(e.contains("printed more than 256 KiB"), "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "refused at the cap: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_failing_ssh_reports_its_exit_and_stderr_tail() {
        let d = tempfile::tempdir().unwrap();
        let p = script(
            d.path(),
            "for i in $(seq 1 30); do echo line$i >&2; done\nexit 255",
            0o755,
        );
        let Err(RunError::Failed(e)) = run_fresh(&p, d.path(), Duration::from_secs(10)) else {
            panic!("a non-zero exit is a failure");
        };
        assert!(e.starts_with("exited with"), "{e}");
        assert!(
            e.contains("line30") && e.contains("line11"),
            "the last 20 lines are kept: {e}"
        );
        assert!(!e.contains("line10"), "older lines are dropped: {e}");
    }

    #[test]
    fn a_long_stderr_reports_its_last_lines() {
        let d = tempfile::tempdir().unwrap();
        let p = script(
            d.path(),
            "head -c 100000 /dev/zero | tr '\\0' x >&2\necho >&2\nfor i in $(seq 1 25); do echo line$i >&2; done\nexit 255",
            0o755,
        );
        let Err(RunError::Failed(e)) = run_fresh(&p, d.path(), Duration::from_secs(10)) else {
            panic!("a non-zero exit is a failure");
        };
        assert!(
            e.contains("line25") && e.contains("line6"),
            "the last 20 lines: {e}"
        );
        assert!(
            !e.contains("line5\n") && !e.contains("xxxx"),
            "older output is dropped: {e}"
        );
    }

    #[test]
    fn discovery_takes_the_first_absolute_executable_ssh() {
        // A relative entry that climbs from the cwd to the root and back down to a tempdir
        // holding a good ssh, so only the relative-skip rule can refuse it.
        let rel = tempfile::tempdir().unwrap();
        script(rel.path(), "", 0o755);
        let cwd = std::env::current_dir().unwrap();
        let rel_entry = PathBuf::from("../".repeat(cwd.components().count()))
            .join(rel.path().strip_prefix("/").unwrap());
        assert!(
            rel_entry.is_relative() && rel_entry.join("ssh").is_file(),
            "the fixture reaches the script"
        );
        let not_exec = tempfile::tempdir().unwrap();
        script(not_exec.path(), "", 0o644);
        let a_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(a_dir.path().join("ssh")).unwrap();
        let good = tempfile::tempdir().unwrap();
        let ssh = script(good.path(), "", 0o755);
        let path =
            std::env::join_paths([&rel_entry, not_exec.path(), a_dir.path(), good.path()]).unwrap();
        assert_eq!(
            discover(Some(&path)),
            Some(ssh),
            "relative, non-executable and directory entries are skipped"
        );
        let only_rel = std::env::join_paths([&rel_entry]).unwrap();
        assert_eq!(
            discover(Some(&only_rel)),
            None,
            "a relative PATH entry is never searched"
        );
        assert_eq!(discover(None), None, "no PATH, no ssh");
    }

    #[expect(
        clippy::unwrap_used,
        reason = "a fixture that cannot be written fails the test"
    )]
    /// A SystemRoot temp dir and a PATH holding one executable ssh, which `discover` finds.
    fn system_root_and_path() -> (tempfile::TempDir, tempfile::TempDir, OsString, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let ssh = script(on_path.path(), "", 0o755);
        let path = std::env::join_paths([on_path.path()]).unwrap();
        (root, on_path, path, ssh)
    }

    fn system32_ssh(root: &Path) -> PathBuf {
        root.join("System32").join("OpenSSH").join("ssh.exe")
    }

    #[test]
    fn windows_own_openssh_wins_over_a_path_ssh() {
        let (root, _on_path, path, _) = system_root_and_path();
        let own = system32_ssh(root.path());
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, "").unwrap();
        assert_eq!(
            locate(Some(root.path().as_os_str()), Some(&path)),
            Some(own),
            "System32\\OpenSSH\\ssh.exe is preferred"
        );
    }

    #[test]
    fn a_missing_system32_ssh_falls_back_to_path() {
        let (root, _on_path, path, ssh) = system_root_and_path();
        assert_eq!(
            locate(Some(root.path().as_os_str()), Some(&path)),
            Some(ssh),
            "no System32 ssh, so PATH"
        );
    }

    #[test]
    fn an_empty_or_unset_system_root_falls_back_to_path() {
        let (_root, _on_path, path, ssh) = system_root_and_path();
        assert_eq!(
            locate(Some(OsStr::new("")), Some(&path)),
            Some(ssh.clone()),
            "an empty SystemRoot is ignored"
        );
        assert_eq!(
            locate(None, Some(&path)),
            Some(ssh),
            "no SystemRoot, so PATH"
        );
    }

    #[test]
    fn a_relative_system_root_is_never_searched() {
        // A relative root that climbs from the cwd to a tempdir holding a real System32 ssh,
        // so only the relative-skip rule can refuse it.
        let (root, _on_path, path, ssh) = system_root_and_path();
        let own = system32_ssh(root.path());
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, "").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let rel = PathBuf::from("../".repeat(cwd.components().count()))
            .join(root.path().strip_prefix("/").unwrap());
        assert!(
            rel.is_relative() && system32_ssh(&rel).is_file(),
            "the fixture reaches the System32 ssh"
        );
        assert_eq!(
            locate(Some(rel.as_os_str()), Some(&path)),
            Some(ssh),
            "a relative SystemRoot falls back to PATH"
        );
    }

    #[test]
    fn a_directory_named_ssh_exe_in_system32_falls_back_to_path() {
        let (root, _on_path, path, ssh) = system_root_and_path();
        std::fs::create_dir_all(system32_ssh(root.path())).unwrap();
        assert_eq!(
            locate(Some(root.path().as_os_str()), Some(&path)),
            Some(ssh),
            "only a file counts"
        );
    }

    #[test]
    fn no_system32_ssh_and_no_path_ssh_is_none() {
        let root = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();
        assert_eq!(
            locate(Some(root.path().as_os_str()), Some(&path)),
            None,
            "nothing anywhere"
        );
        assert_eq!(
            locate(Some(root.path().as_os_str()), None),
            None,
            "no PATH either"
        );
    }

    #[test]
    fn only_a_plain_host_name_or_alias_passes_the_alias_check() {
        for ok in ["jump", "db-1.example.com", "fe80::1", "host_x", "A9"] {
            assert!(valid_alias(ok), "{ok}");
        }
        for bad in [
            "",
            "ops@b",
            "ssh://ops@b:99",
            "-oProxyCommand=x",
            "-",
            "a b",
            "a/b",
            "a%h",
            "a\\b",
            "jump\n",
            "h\u{e9}",
        ] {
            assert!(!valid_alias(bad), "{bad:?}");
        }
    }
}
