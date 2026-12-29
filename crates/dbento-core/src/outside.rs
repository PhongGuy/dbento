//! One bounded call to an outside program: spawn it with a fixed environment, poll it against
//! a deadline and a cancel check, drain both pipes without blocking it, and stop it early when
//! its stdout passes a cap.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::{ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The least time the pipe readers get after the program exits.
pub(crate) const PIPE_GRACE: Duration = Duration::from_millis(250);

/// The newest stderr bytes a call keeps before cutting to its last lines.
pub(crate) const STDERR_KEEP: usize = 64 * 1024;

/// What to run, where, and under which limits.
pub(crate) struct Call<'a> {
    pub(crate) program: &'a OsStr,
    pub(crate) args: &'a [OsString],
    pub(crate) cwd: &'a Path,
    /// What the program reads from its stdin; nothing when `None`.
    pub(crate) input: Option<File>,
    pub(crate) deadline: Instant,
    pub(crate) env: Env<'a>,
    /// The most stdout bytes accepted; more stops the program and is refused.
    pub(crate) stdout_cap: usize,
    /// The stderr lines [`Finished::stderr`] keeps.
    pub(crate) stderr_tail_lines: usize,
    /// Polled with the program; `true` stops it.
    pub(crate) cancel: Option<&'a dyn Fn() -> bool>,
}

/// Changes to the inherited environment, applied in field order.
#[derive(Clone, Copy, Default)]
pub(crate) struct Env<'a> {
    pub(crate) set: &'a [(OsString, OsString)],
    pub(crate) remove: &'a [&'a str],
    /// Set last, so neither the caller's environment nor `set` can override them.
    pub(crate) fixed: &'a [(&'a str, &'a str)],
}

/// A program that exited, whatever its status.
#[derive(Debug)]
pub(crate) struct Finished {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    /// Raw bytes: the newest [`STDERR_KEEP`] bytes, cut to their last lines.
    pub(crate) stderr: Vec<u8>,
}

/// Why a call produced no [`Finished`].
#[derive(Debug)]
pub(crate) enum OutsideError {
    NotFound,
    Spawn(io::Error),
    TimedOut,
    Cancelled,
    TooMuchOutput,
    Io(io::Error),
}

/// Run `call` to its end, or stop it at its deadline, its cancel or its stdout cap.
pub(crate) fn run(call: Call<'_>) -> Result<Finished, OutsideError> {
    // A missing cwd also spawns as NotFound; it must not read as the program being absent.
    if !call.cwd.is_dir() {
        return Err(OutsideError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not a folder", call.cwd.display()),
        )));
    }
    let mut cmd = Command::new(call.program);
    cmd.args(call.args)
        .current_dir(call.cwd)
        .stdin(call.input.map_or_else(Stdio::null, Stdio::from))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Set, then remove, then fixed: setting a key after its removal would undo the removal.
    for (key, value) in call.env.set {
        cmd.env(key, value);
    }
    for name in call.env.remove {
        cmd.env_remove(name);
    }
    cmd.envs(call.env.fixed.iter().copied());
    // Its own process group lets a stop reach whatever the program started; on Windows a job
    // object does that instead.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

    let mut running = match spawn(cmd) {
        Ok(running) => running,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(OutsideError::NotFound),
        Err(e) => return Err(OutsideError::Spawn(e)),
    };
    // Each pipe drains on its own thread, never joined: a grandchild may hold a pipe open
    // long after the program is gone.
    let (stdout, stderr) = take_pipes(&mut running);
    let stdout = drain_head(stdout, call.stdout_cap.saturating_add(1));
    let stderr = drain_tail(stderr);

    // Poll the program and its stdout together, so an over-cap read is refused at once instead
    // of leaving the program blocked on a full pipe until the deadline.
    // The first waits are short, since most calls are over within a millisecond or two and a sync
    // makes dozens of them.
    let mut early = None;
    let mut pause = Duration::from_micros(200);
    let status = loop {
        if early.is_none()
            && let Ok(read) = stdout.try_recv()
        {
            match within_cap(read, call.stdout_cap) {
                Ok(bytes) => early = Some(bytes),
                Err(e) => {
                    stop(&mut running);
                    return Err(e);
                }
            }
        }
        match try_wait(&mut running) {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop(&mut running);
                return Err(OutsideError::Io(e));
            }
        }
        if call.cancel.is_some_and(|cancelled| cancelled()) {
            stop(&mut running);
            return Err(OutsideError::Cancelled);
        }
        if Instant::now() >= call.deadline {
            stop(&mut running);
            return Err(OutsideError::TimedOut);
        }
        thread::sleep(pause);
        pause = (pause * 3 / 2).min(Duration::from_millis(5));
    };
    // A pipe still open past the grace, or still filling past the cap, is fed by something the
    // program started; stop its group so that writer does not outlive the call.
    let mut held = |e: OutsideError| {
        if matches!(e, OutsideError::TimedOut | OutsideError::TooMuchOutput) {
            stop_exited(&mut running);
        }
        e
    };
    let stdout = match early {
        Some(bytes) => bytes,
        None => within_cap(
            collect(&stdout, call.deadline).map_err(&mut held)?,
            call.stdout_cap,
        )
        .map_err(&mut held)?,
    };
    let stderr = collect(&stderr, call.deadline).map_err(&mut held)?;
    Ok(Finished {
        status,
        stdout,
        stderr: last_lines(&stderr, call.stderr_tail_lines).to_vec(),
    })
}

/// The running program: a process-group leader on Unix, a job on Windows. On Windows the job
/// lives until both pipes are collected, and dropping it ends any helper still inside.
#[cfg(unix)]
type Running = std::process::Child;
#[cfg(windows)]
type Running = crate::job::Job;

#[cfg(unix)]
fn spawn(mut cmd: Command) -> io::Result<Running> {
    cmd.spawn()
}

#[cfg(windows)]
fn spawn(cmd: Command) -> io::Result<Running> {
    crate::job::Job::spawn(cmd)
}

#[cfg(unix)]
fn take_pipes(child: &mut Running) -> (Option<ChildStdout>, Option<ChildStderr>) {
    (child.stdout.take(), child.stderr.take())
}

#[cfg(windows)]
fn take_pipes(job: &mut Running) -> (Option<ChildStdout>, Option<ChildStderr>) {
    (job.take_stdout(), job.take_stderr())
}

/// The program's own status; on Windows helpers left in its job do not hold it up.
#[cfg(unix)]
fn try_wait(child: &mut Running) -> io::Result<Option<ExitStatus>> {
    child.try_wait()
}

#[cfg(windows)]
fn try_wait(job: &mut Running) -> io::Result<Option<ExitStatus>> {
    job.try_wait_leader()
}

/// One pipe reader's result once the program has exited. A program that exits just before the
/// deadline still gets `PIPE_GRACE`; only a pipe held open past both is a timeout.
fn collect<T>(rx: &mpsc::Receiver<T>, deadline: Instant) -> Result<T, OutsideError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(remaining.max(PIPE_GRACE))
        .map_err(|_| OutsideError::TimedOut)
}

/// A finished stdout read, refused when it failed or passed `cap`.
fn within_cap(read: io::Result<Vec<u8>>, cap: usize) -> Result<Vec<u8>, OutsideError> {
    match read {
        Ok(bytes) if bytes.len() <= cap => Ok(bytes),
        Ok(_) => Err(OutsideError::TooMuchOutput),
        Err(e) => Err(OutsideError::Io(e)),
    }
}

/// Stop the program's whole group: TERM, then up to [`TERM_GRACE`] for the program to exit and
/// the group to empty, then KILL, then reap. A group that takes no signal falls back to
/// killing the program alone.
#[cfg(unix)]
fn stop(child: &mut Running) {
    use crate::group::{Delivery, GroupSignal, TERM_GRACE, drain_group, signal_group};
    if signal_group(child.id(), GroupSignal::Term) == Delivery::Sent {
        let deadline = Instant::now() + TERM_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                // Helpers share the grace: wait for the group to empty, then KILL any member
                // that ignored TERM.
                Ok(Some(_)) => {
                    drain_group(child.id(), deadline);
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        // The program is still unreaped here, so its pid still names the group it leads.
        if signal_group(child.id(), GroupSignal::Kill) != Delivery::Sent {
            let _ = child.kill();
        }
        let _ = child.wait();
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// End every process in the program's job, then reap the program.
#[cfg(windows)]
fn stop(job: &mut Running) {
    job.stop();
}

/// Stop what is left of the group the reaped program led; its pid still names that group.
#[cfg(unix)]
fn stop_exited(child: &mut Running) {
    stop_exited_group(child.id());
}

/// End whatever the reaped program left in its job.
#[cfg(windows)]
fn stop_exited(job: &mut Running) {
    job.stop_exited();
}

/// Stop what is left of the group an already reaped program led: TERM, up to [`TERM_GRACE`]
/// for it to empty, then KILL.
#[cfg(unix)]
fn stop_exited_group(pgid: u32) {
    use crate::group::{Delivery, GroupSignal, TERM_GRACE, drain_group, signal_group};
    if signal_group(pgid, GroupSignal::Term) == Delivery::Sent {
        drain_group(pgid, Instant::now() + TERM_GRACE);
    }
}

/// Read up to `keep` bytes of `pipe` on a new thread and send them once, then discard the
/// rest so the writer never blocks on a full pipe.
fn drain_head<R: Read + Send + 'static>(
    pipe: Option<R>,
    keep: usize,
) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            let _ = tx.send(Ok(Vec::new()));
            return;
        };
        let mut bytes = Vec::new();
        let limit = u64::try_from(keep).unwrap_or(u64::MAX);
        let read = (&mut pipe)
            .take(limit)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = tx.send(read);
        let _ = io::copy(&mut pipe, &mut io::sink());
    });
    rx
}

/// Read `pipe` to its end on a new thread, keeping only its newest [`STDERR_KEEP`] bytes, and
/// send them once. A read error ends the read with what was kept.
fn drain_tail<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => kept.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
                // Shift the window only once it has doubled, so a long stream moves each
                // byte a bounded number of times.
                if kept.len() > 2 * STDERR_KEEP {
                    kept.drain(..kept.len() - STDERR_KEEP);
                }
            }
        }
        if kept.len() > STDERR_KEEP {
            kept.drain(..kept.len() - STDERR_KEEP);
        }
        let _ = tx.send(kept);
    });
    rx
}

/// The bytes from the start of the last `lines` lines of `bytes`; a trailing newline does not
/// start a line of its own.
fn last_lines(bytes: &[u8], lines: usize) -> &[u8] {
    if lines == 0 {
        return &[];
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    body.iter()
        .enumerate()
        .rev()
        .filter(|&(_, &b)| b == b'\n')
        .nth(lines - 1)
        .and_then(|(at, _)| bytes.get(at + 1..))
        .unwrap_or(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Call, Env, Finished, OutsideError, run};
    use std::ffi::{OsStr, OsString};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// `/bin/sh -c body` in `cwd` with the given limit, env and cancel, a 1 KiB stdout cap and
    /// a 5-line stderr tail.
    fn sh_with(
        body: &str,
        cwd: &Path,
        limit: Duration,
        env: Env<'_>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Finished, OutsideError> {
        let args = [OsString::from("-c"), OsString::from(body)];
        run(Call {
            program: OsStr::new("/bin/sh"),
            args: &args,
            cwd,
            input: None,
            deadline: Instant::now() + limit,
            env,
            stdout_cap: 1024,
            stderr_tail_lines: 5,
            cancel,
        })
    }

    fn sh(body: &str, cwd: &Path, limit: Duration) -> Result<Finished, OutsideError> {
        sh_with(body, cwd, limit, Env::default(), None)
    }

    #[test]
    fn exit_stdout_and_cwd_come_back_with_stdin_closed() {
        let d = tempfile::tempdir().unwrap();
        let out = sh("cat; pwd -P; exit 3", d.path(), Duration::from_secs(10)).unwrap();
        assert_eq!(
            out.status.code(),
            Some(3),
            "a non-zero exit is not an error"
        );
        let want = format!("{}\n", d.path().canonicalize().unwrap().display());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), want);
    }

    #[test]
    fn a_missing_program_is_not_found() {
        let d = tempfile::tempdir().unwrap();
        let args: [OsString; 0] = [];
        let r = run(Call {
            program: OsStr::new("/nonexistent/dbento-no-such-program"),
            args: &args,
            cwd: d.path(),
            input: None,
            deadline: Instant::now() + Duration::from_secs(10),
            env: Env::default(),
            stdout_cap: 1024,
            stderr_tail_lines: 5,
            cancel: None,
        });
        assert!(matches!(r, Err(OutsideError::NotFound)), "{r:?}");
    }

    #[test]
    fn a_missing_cwd_is_io_not_a_missing_program() {
        let d = tempfile::tempdir().unwrap();
        let gone = d.path().join("gone");
        let r = sh("true", &gone, Duration::from_secs(10));
        let Err(OutsideError::Io(e)) = r else {
            panic!("a missing folder is an io error: {r:?}");
        };
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        assert!(e.to_string().contains("is not a folder"), "{e}");
    }

    #[test]
    fn env_is_set_then_removed_then_fixed() {
        let d = tempfile::tempdir().unwrap();
        let set = [
            (OsString::from("DBENTO_T_A"), OsString::from("set")),
            (OsString::from("DBENTO_T_B"), OsString::from("set")),
            (OsString::from("DBENTO_T_C"), OsString::from("set")),
            (OsString::from("DBENTO_T_D"), OsString::from("set")),
        ];
        let env = Env {
            set: &set,
            remove: &["DBENTO_T_B", "DBENTO_T_C"],
            fixed: &[("DBENTO_T_C", "fixed"), ("DBENTO_T_D", "fixed")],
        };
        let body = r#"printf '%s|%s|%s|%s' "${DBENTO_T_A-unset}" "${DBENTO_T_B-unset}" "${DBENTO_T_C-unset}" "${DBENTO_T_D-unset}""#;
        let out = sh_with(body, d.path(), Duration::from_secs(10), env, None).unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "set|unset|fixed|fixed",
            "set, then remove, then fixed"
        );
    }

    #[test]
    fn a_hung_call_stops_at_the_deadline() {
        let d = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let r = sh("sleep 5", d.path(), Duration::from_millis(300));
        assert!(matches!(r, Err(OutsideError::TimedOut)), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn oversized_stdout_is_refused_at_once() {
        let d = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let r = sh(
            "head -c 4096 /dev/zero; sleep 5",
            d.path(),
            Duration::from_secs(10),
        );
        assert!(matches!(r, Err(OutsideError::TooMuchOutput)), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn stdout_exactly_at_the_cap_is_kept() {
        let d = tempfile::tempdir().unwrap();
        let out = sh("head -c 1024 /dev/zero", d.path(), Duration::from_secs(10)).unwrap();
        assert_eq!(out.stdout.len(), 1024);
    }

    #[test]
    fn stderr_keeps_its_last_lines_past_the_window() {
        let d = tempfile::tempdir().unwrap();
        let body = "head -c 200000 /dev/zero | tr '\\0' x >&2; echo >&2; \
                    for i in 1 2 3 4 5 6 7; do echo line$i >&2; done";
        let out = sh(body, d.path(), Duration::from_secs(10)).unwrap();
        let text = String::from_utf8(out.stderr).unwrap();
        let lines: Vec<&str> = text.trim().lines().collect();
        assert_eq!(
            lines,
            ["line3", "line4", "line5", "line6", "line7"],
            "{text:?}"
        );
    }

    #[test]
    fn a_set_cancel_stops_the_call() {
        let d = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let after = move || start.elapsed() > Duration::from_millis(200);
        let r = sh_with(
            "sleep 5",
            d.path(),
            Duration::from_secs(10),
            Env::default(),
            Some(&after),
        );
        assert!(matches!(r, Err(OutsideError::Cancelled)), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }

    /// Whether `pid` still names a live process; polls up to 3 s for it to go.
    #[expect(
        clippy::unwrap_used,
        reason = "a test helper, outside the lint's allowance for test functions"
    )]
    fn gone_within_3s(pid: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            let alive = std::process::Command::new("kill")
                .args(["-0", pid])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn a_timeout_kills_the_backgrounded_grandchild() {
        let d = tempfile::tempdir().unwrap();
        let body = "sleep 30 >/dev/null 2>&1 & echo $! > pid; wait";
        let r = sh(body, d.path(), Duration::from_millis(500));
        assert!(matches!(r, Err(OutsideError::TimedOut)), "{r:?}");
        let pid = std::fs::read_to_string(d.path().join("pid")).unwrap();
        assert!(
            gone_within_3s(pid.trim()),
            "the grandchild {pid} outlived the stop"
        );
    }

    #[test]
    fn a_pipe_held_by_a_grandchild_times_out_and_the_grandchild_dies() {
        let d = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let r = sh(
            "sleep 30 & echo $! > pid; echo out",
            d.path(),
            Duration::from_millis(500),
        );
        assert!(
            matches!(r, Err(OutsideError::TimedOut)),
            "a pipe held past the limit: {r:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "{:?}",
            start.elapsed()
        );
        let pid = std::fs::read_to_string(d.path().join("pid")).unwrap();
        assert!(
            gone_within_3s(pid.trim()),
            "the grandchild {pid} still holds the pipe"
        );
    }

    #[test]
    fn oversized_stdout_after_exit_stops_the_writing_grandchild() {
        let d = tempfile::tempdir().unwrap();
        let r = sh(
            "(sleep 0.2; head -c 4096 /dev/zero; sleep 30) & echo $! > pid",
            d.path(),
            Duration::from_secs(10),
        );
        assert!(matches!(r, Err(OutsideError::TooMuchOutput)), "{r:?}");
        let pid = std::fs::read_to_string(d.path().join("pid")).unwrap();
        assert!(
            gone_within_3s(pid.trim()),
            "the grandchild {pid} outlived the refusal"
        );
    }

    #[test]
    fn a_term_ignoring_shell_is_killed_after_the_grace() {
        let d = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let r = sh(
            "trap '' TERM; while :; do sleep 0.1; done",
            d.path(),
            Duration::from_millis(300),
        );
        assert!(matches!(r, Err(OutsideError::TimedOut)), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "KILL follows TERM_GRACE: {:?}",
            start.elapsed()
        );
    }
}

#[cfg(test)]
mod last_lines_tests {
    use super::last_lines;

    #[test]
    fn last_lines_edge_cases() {
        assert_eq!(last_lines(b"a\nb\n", 0), b"", "zero lines keeps nothing");
        assert_eq!(last_lines(b"only", 3), b"only", "no newline is one line");
        assert_eq!(
            last_lines(b"a\nb\nc\n", 2),
            b"b\nc\n",
            "a trailing newline is not a line"
        );
        assert_eq!(
            last_lines(b"a\nb", 5),
            b"a\nb",
            "fewer lines than asked keeps all"
        );
        assert_eq!(last_lines(b"", 2), b"", "empty stays empty");
    }
}

// The Windows branch of the runner: exit codes, the deadline, the stdout cap, and stopping the
// whole tree.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::{Call, Env, Finished, OutsideError, run};
    use std::cell::Cell;
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    fn cmd(body: &str, limit: Duration) -> Result<Finished, OutsideError> {
        let args = [OsString::from("/C"), OsString::from(body)];
        run(Call {
            program: OsStr::new("cmd"),
            args: &args,
            cwd: &std::env::temp_dir(),
            input: None,
            deadline: Instant::now() + limit,
            env: Env::default(),
            stdout_cap: 1024,
            stderr_tail_lines: 5,
            cancel: None,
        })
    }

    #[test]
    fn exit_code_comes_back() {
        let out = cmd("exit 3", Duration::from_secs(30)).unwrap();
        assert_eq!(out.status.code(), Some(3), "{out:?}");
    }

    // ping stands in for a hang because timeout.exe refuses a null stdin.
    #[test]
    fn a_hung_call_stops_at_the_deadline() {
        let start = Instant::now();
        let r = cmd("ping -n 30 127.0.0.1 >nul", Duration::from_millis(500));
        assert!(matches!(r, Err(OutsideError::TimedOut)), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn oversized_stdout_is_refused() {
        let start = Instant::now();
        let r = cmd(
            "for /l %i in (1,1,2000) do @echo xxxxxxxxxxxxxxxx",
            Duration::from_secs(30),
        );
        assert!(matches!(r, Err(OutsideError::TooMuchOutput)), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{:?}",
            start.elapsed()
        );
    }

    /// Run a Windows PowerShell script in `cwd` under `limit`, optionally cancelled.
    fn ps_with_cancel(
        script: &str,
        cwd: &Path,
        limit: Duration,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Finished, OutsideError> {
        let args = [
            OsString::from("-NoProfile"),
            OsString::from("-NonInteractive"),
            OsString::from("-Command"),
            OsString::from(script),
        ];
        run(Call {
            program: OsStr::new("powershell"),
            args: &args,
            cwd,
            input: None,
            deadline: Instant::now() + limit,
            env: Env::default(),
            stdout_cap: 1024,
            stderr_tail_lines: 5,
            cancel,
        })
    }

    // A helper the program leaves running: a silent PowerShell sleep. With -NoNewWindow it
    // inherits the program's stdout pipe, with -WindowStyle Hidden it holds none of its pipes;
    // either way it starts inside the program's job.
    const HELPER: &str =
        "Start-Process powershell -ArgumentList '-NoProfile','-Command','Start-Sleep 60' -PassThru";
    const WRITE_PID: &str = "Set-Content -Encoding ascii -Path pid -Value $p.Id";

    /// The PID the script wrote to `pid` in `dir`.
    #[expect(
        clippy::unwrap_used,
        reason = "a test helper, outside the lint's allowance for test functions"
    )]
    fn pid_in(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("pid"))
            .unwrap()
            .trim()
            .to_owned()
    }

    /// Whether `pid` is gone within 3 s, asking tasklist.
    #[expect(
        clippy::unwrap_used,
        reason = "a test helper, outside the lint's allowance for test functions"
    )]
    fn gone_within_3s(pid: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            let out = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            let listed = String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""));
            if !listed {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// A cancel hook that never cancels. It notes the first poll that sees the pid file, and the
    /// last poll of all: `run` polls only while the leader runs, so that is about when the leader
    /// exited, or the deadline if it never did.
    struct Watch {
        dir: PathBuf,
        pid_at: Cell<Option<Instant>>,
        last_poll: Cell<Option<Instant>>,
    }

    impl Watch {
        fn new(dir: &Path) -> Self {
            Self {
                dir: dir.to_owned(),
                pid_at: Cell::new(None),
                last_poll: Cell::new(None),
            }
        }

        fn poll(&self) -> bool {
            let now = Instant::now();
            self.last_poll.set(Some(now));
            if self.pid_at.get().is_none()
                && std::fs::metadata(self.dir.join("pid")).is_ok_and(|m| m.len() > 0)
            {
                self.pid_at.set(Some(now));
            }
            false
        }
    }

    /// One watched run of a script: its result, when it returned, and its deadline.
    struct Attempt {
        dir: tempfile::TempDir,
        watch: Watch,
        deadline: Instant,
        returned: Instant,
        result: Result<Finished, OutsideError>,
    }

    /// Run `script` under a limit of 10, 20 and then 40 s until `reached` says the attempt got to
    /// the scenario under test. Cold PowerShell on a loaded runner can spend a whole limit before
    /// it writes the pid, so such an attempt proves nothing and the next one runs.
    #[expect(
        clippy::unwrap_used,
        reason = "a test helper, outside the lint's allowance for test functions"
    )]
    fn until_reached(test: &str, script: &str, reached: impl Fn(&Attempt) -> bool) -> Attempt {
        const LIMITS: [u64; 3] = [10, 20, 40];
        for secs in LIMITS {
            let dir = tempfile::tempdir().unwrap();
            let watch = Watch::new(dir.path());
            let limit = Duration::from_secs(secs);
            let deadline = Instant::now() + limit;
            let result = ps_with_cancel(script, dir.path(), limit, Some(&|| watch.poll()));
            let attempt = Attempt {
                dir,
                watch,
                deadline,
                returned: Instant::now(),
                result,
            };
            if reached(&attempt) {
                return attempt;
            }
        }
        panic!(
            "{test}: the scenario was never reached under limits of {LIMITS:?} s, because the \
             script never wrote its pid in time"
        );
    }

    #[test]
    fn a_timeout_kills_the_grandchild() {
        let script = format!("$p = {HELPER} -WindowStyle Hidden; {WRITE_PID}; Start-Sleep 60");
        let a = until_reached("a_timeout_kills_the_grandchild", &script, |a| {
            a.watch.pid_at.get().is_some()
        });
        assert!(
            matches!(a.result, Err(OutsideError::TimedOut)),
            "{:?}",
            a.result
        );
        let pid = pid_in(a.dir.path());
        assert!(
            gone_within_3s(&pid),
            "the grandchild {pid} outlived the stop"
        );
    }

    #[test]
    fn a_cancel_kills_the_grandchild() {
        let d = tempfile::tempdir().unwrap();
        let pid_file = d.path().join("pid");
        let cancel = move || std::fs::metadata(&pid_file).is_ok_and(|m| m.len() > 0);
        let script = format!("$p = {HELPER} -WindowStyle Hidden; {WRITE_PID}; Start-Sleep 60");
        let r = ps_with_cancel(&script, d.path(), Duration::from_secs(60), Some(&cancel));
        assert!(matches!(r, Err(OutsideError::Cancelled)), "{r:?}");
        let pid = pid_in(d.path());
        assert!(!pid.is_empty(), "cancel fired before the pid was written");
        assert!(
            gone_within_3s(&pid),
            "the grandchild {pid} outlived the cancel"
        );
    }

    // The leader must exit well before the deadline, so the timeout comes from the pipe the
    // grandchild holds and not from the leader still starting up. The pid file is read after the
    // call, since the leader exits too soon after writing it for a poll to catch it reliably.
    #[test]
    fn a_pipe_held_by_a_grandchild_times_out_and_the_grandchild_dies() {
        let script = format!("$p = {HELPER} -NoNewWindow; {WRITE_PID}; 'out'");
        let a = until_reached(
            "a_pipe_held_by_a_grandchild_times_out_and_the_grandchild_dies",
            &script,
            |a| {
                a.watch
                    .last_poll
                    .get()
                    .is_some_and(|t| t + Duration::from_secs(1) < a.deadline)
                    && std::fs::metadata(a.dir.path().join("pid")).is_ok_and(|m| m.len() > 0)
            },
        );
        assert!(
            matches!(a.result, Err(OutsideError::TimedOut)),
            "a pipe held past the limit: {:?}",
            a.result
        );
        let late = a.returned.saturating_duration_since(a.deadline);
        assert!(
            late < Duration::from_secs(10),
            "returned {late:?} after the deadline"
        );
        let pid = pid_in(a.dir.path());
        assert!(
            gone_within_3s(&pid),
            "the grandchild {pid} still holds the pipe"
        );
    }

    // Timed from the leader's exit rather than the start, so PowerShell's startup does not count
    // while any wait on the helper or the deadline still would.
    #[test]
    fn a_clean_exit_returns_promptly_and_ends_the_leftover_helper() {
        let d = tempfile::tempdir().unwrap();
        let watch = Watch::new(d.path());
        let script = format!("$p = {HELPER} -WindowStyle Hidden; {WRITE_PID}; 'done'; exit 4");
        let out = ps_with_cancel(
            &script,
            d.path(),
            Duration::from_secs(60),
            Some(&|| watch.poll()),
        )
        .unwrap();
        let returned = Instant::now();
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
        let exited = watch.last_poll.get();
        assert!(
            exited.is_some(),
            "the watch was never polled while the leader ran"
        );
        let after_exit = exited.map(|t| returned.saturating_duration_since(t));
        assert!(
            after_exit.is_some_and(|gap| gap < Duration::from_secs(5)),
            "returned {after_exit:?} after the leader exited"
        );
        let pid = pid_in(d.path());
        assert!(
            gone_within_3s(&pid),
            "the helper {pid} outlived the finished call"
        );
    }
}
