//! One bounded call to an outside program: spawn it with a fixed environment, poll it against
//! a deadline and a cancel check, drain both pipes without blocking it, and stop it early when
//! its stdout passes a cap.
#![expect(dead_code, reason = "callers move over in the next commits")]

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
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
        .stdin(Stdio::null())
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

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(OutsideError::NotFound),
        Err(e) => return Err(OutsideError::Spawn(e)),
    };
    // Each pipe drains on its own thread, never joined: a grandchild may hold a pipe open
    // long after the program is gone.
    let stdout = drain_head(child.stdout.take(), call.stdout_cap.saturating_add(1));
    let stderr = drain_tail(child.stderr.take());

    // Poll the program and its stdout together, so an over-cap read is refused at once instead
    // of leaving the program blocked on a full pipe until the deadline.
    let mut early = None;
    let status = loop {
        if early.is_none()
            && let Ok(read) = stdout.try_recv()
        {
            match within_cap(read, call.stdout_cap) {
                Ok(bytes) => early = Some(bytes),
                Err(e) => {
                    stop(&mut child);
                    return Err(e);
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop(&mut child);
                return Err(OutsideError::Io(e));
            }
        }
        if call.cancel.is_some_and(|cancelled| cancelled()) {
            stop(&mut child);
            return Err(OutsideError::Cancelled);
        }
        if Instant::now() >= call.deadline {
            stop(&mut child);
            return Err(OutsideError::TimedOut);
        }
        thread::sleep(Duration::from_millis(5));
    };
    let stdout = match early {
        Some(bytes) => bytes,
        None => within_cap(collect(&stdout, call.deadline)?, call.stdout_cap)?,
    };
    let stderr = collect(&stderr, call.deadline)?;
    Ok(Finished {
        status,
        stdout,
        stderr: last_lines(&stderr, call.stderr_tail_lines).to_vec(),
    })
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

/// Kill the program and reap it.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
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
}
