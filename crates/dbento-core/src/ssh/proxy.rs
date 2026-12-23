//! A ProxyCommand from the user's ssh config, run in place of the first TCP dial.
//!
//! The command runs as `<shell> -c "exec <cmd>"` leading its own process group, so a stop
//! reaches everything it started. One reaper thread owns the child and publishes its exit; a
//! process-wide registry of live groups lets [`stop_all`] end them all on quit; a proxy is
//! registered under the same lock hold that forks it, so no stop can miss one.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Display;
use std::io::Read;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::process::{ChildStdin, ChildStdout};

use super::openssh::{PIPE_GRACE, STDERR_CAP, tail};
use crate::group::{Delivery, GroupSignal, TERM_GRACE, drain_group, signal_group};

/// The live proxy groups, and whether [`stop_all`] has closed this process to new ones.
#[derive(Default)]
struct Registry {
    /// The groups whose leader the reaper has not yet seen through to an empty group.
    live: HashMap<u32, Arc<ProxyReport>>,
    /// Set by [`stop_all`] and never cleared outside tests: every caller is on its way out.
    closed: bool,
}

static LIVE: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

/// Added to the exit message when the shell could not find the command.
const NOT_FOUND_HINT: &str = " (the shell found no such command; an app started from the desktop may have a shorter PATH than your terminal)";

/// How long [`stop_all`] waits for the stopped groups before SIGKILL.
const STOP_ALL_GRACE: Duration = Duration::from_millis(500);

/// Serialises the lib tests that spawn a proxy, since [`stop_all`] reaches every live one.
#[cfg(test)]
pub(crate) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A pause, in milliseconds, each stderr drain takes before its first read, so a test can make
/// the drain lag the reaper on purpose. Set only under `SERIAL`.
#[cfg(test)]
static DRAIN_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A pause, in milliseconds, [`spawn`] takes right after the fork, so a test can land a stop
/// inside that window. Set only under `SERIAL`.
#[cfg(test)]
static FORK_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Makes [`spawn`]'s pipe conversion fail, so a test can reach that failure path.
#[cfg(test)]
static FAIL_CONVERT: AtomicBool = AtomicBool::new(false);

/// A running ProxyCommand as one byte stream: its stdout to read, its stdin to write.
pub(crate) struct ProxyStream {
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    pgid: u32,
    report: Arc<ProxyReport>,
}

/// What a ProxyCommand left behind: its exit status, its stderr, and whether Dbento stopped it.
pub(crate) struct ProxyReport {
    command: String,
    stderr: Mutex<Vec<u8>>,
    /// Set once the stderr drain has read its pipe to the end, so `stderr` holds all of it.
    drained: AtomicBool,
    status: OnceLock<ExitStatus>,
    signalled: AtomicBool,
}

/// A lock that outlives a panicked holder; every guarded value stays consistent between calls.
fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Signal `pgid` only while it is still registered, checked under the lock: the reaper removes
/// a group only after seeing it empty, so a registered pgid is never another process's group.
/// It may have just emptied, and then the signal returns `Gone` harmlessly.
fn signal_if_live(pgid: u32, signal: GroupSignal) -> Delivery {
    let registry = locked(&LIVE);
    if registry.live.contains_key(&pgid) {
        signal_group(pgid, signal)
    } else {
        Delivery::Gone
    }
}

/// Whether `done` holds within `limit`, checked every 20 ms.
fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Stops a proxy's group when dropped, after a grace in which a command that saw its input
/// close may exit by itself. Its owner holds it for as long as the command serves it, since
/// dropping the stream alone cannot stop the command once russh's session task holds it.
pub(crate) struct ProxyGuard {
    pgid: u32,
    report: Arc<ProxyReport>,
}

impl Drop for ProxyGuard {
    fn drop(&mut self) {
        stop_after_grace(self.pgid, Arc::clone(&self.report));
    }
}

impl ProxyStream {
    /// The process group the command leads (its pid).
    #[cfg(test)]
    pub(crate) fn pgid(&self) -> u32 {
        self.pgid
    }

    /// A guard that stops this command's group when dropped.
    pub(crate) fn guard(&self) -> ProxyGuard {
        ProxyGuard {
            pgid: self.pgid,
            report: Arc::clone(&self.report),
        }
    }
}

/// Unless the leader exits within a grace, stop its group on a thread of its own: marked
/// signalled first, SIGTERM, then SIGKILL if it ignores that. Never blocks the caller.
fn stop_after_grace(pgid: u32, report: Arc<ProxyReport>) {
    if report.status().is_some() {
        return;
    }
    thread::spawn(move || {
        if within(TERM_GRACE, || report.status().is_some()) {
            return;
        }
        // Marked before the signal, so the exit it causes reads as a close, not a failure.
        report.signalled.store(true, Ordering::SeqCst);
        if signal_if_live(pgid, GroupSignal::Term) == Delivery::Sent
            && !within(TERM_GRACE, || report.status().is_some())
        {
            signal_if_live(pgid, GroupSignal::Kill);
        }
    });
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_write(cx, buf),
            None => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    /// Closing the write half ends the command's input.
    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.stdin = None;
        Poll::Ready(Ok(()))
    }
}

impl Drop for ProxyStream {
    /// End of input first, which most commands take as the end; one that is still running a
    /// grace later is stopped with its group, and SIGKILLed if it ignores SIGTERM. Never blocks.
    fn drop(&mut self) {
        self.stdin = None;
        stop_after_grace(self.pgid, Arc::clone(&self.report));
    }
}

impl ProxyReport {
    /// The command's exit status, once the reaper has it.
    pub(crate) fn status(&self) -> Option<ExitStatus> {
        self.status.get().copied()
    }

    /// Whether the command ended by itself in failure: a non-zero exit, or a signal Dbento
    /// did not send. Then its report alone explains a failed connect.
    pub(crate) fn failed_by_itself(&self) -> bool {
        !self.signalled.load(Ordering::SeqCst) && self.status().is_some_and(|s| !s.success())
    }

    /// The last 20 stderr lines (`openssh::tail` of the rolling buffer).
    pub(crate) fn tail(&self) -> String {
        tail(&locked(&self.stderr))
    }

    /// Waits up to `openssh::PIPE_GRACE` for both a status and the end of stderr, so a command
    /// that exits right after its last line is explained with that line, then words the failure.
    /// A grandchild holding stderr open costs only the one grace; the wording uses what is there.
    pub(crate) async fn explain(&self) -> String {
        let deadline = Instant::now() + PIPE_GRACE;
        let settled = || self.status().is_some() && self.drained.load(Ordering::SeqCst);
        while !settled() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let cmd = &self.command;
        if self.signalled.load(Ordering::SeqCst) {
            return format!("ProxyCommand `{cmd}` closed the connection");
        }
        let tail = self.tail();
        let tail = if tail.is_empty() {
            String::new()
        } else {
            format!(": {tail}")
        };
        match self.status() {
            Some(status) => {
                let hint = if status.code() == Some(127) {
                    NOT_FOUND_HINT
                } else {
                    ""
                };
                format!("ProxyCommand `{cmd}` exited with {status}{hint}{tail}")
            }
            None => format!("ProxyCommand `{cmd}` closed the connection{tail}"),
        }
    }
}

/// The shell to run a ProxyCommand with: `var` when it is an absolute path, else `/bin/sh`.
pub(crate) fn shell_from(var: Option<&OsStr>) -> PathBuf {
    match var.map(Path::new) {
        Some(shell) if shell.is_absolute() => shell.to_path_buf(),
        Some(_) | None => PathBuf::from("/bin/sh"),
    }
}

/// The user's login shell from `$SHELL`, as [`shell_from`] reads it.
pub(crate) fn user_shell() -> PathBuf {
    shell_from(std::env::var_os("SHELL").as_deref())
}

/// Start `command` through `shell` in `home`, leading its own process group, and register it
/// so [`stop_all`] reaches it. Needs a tokio runtime, which owns the stream's pipes.
pub(crate) fn spawn(
    shell: &Path,
    command: &str,
    home: &Path,
) -> Result<(ProxyStream, Arc<ProxyReport>), String> {
    let fail = |e: &dyn Display| format!("ProxyCommand `{command}` could not start: {e}");
    let mut cmd = Command::new(shell);
    cmd.arg("-c")
        .arg(format!("exec {command}"))
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let report = Arc::new(ProxyReport {
        command: command.to_owned(),
        stderr: Mutex::default(),
        drained: AtomicBool::new(false),
        status: OnceLock::new(),
        signalled: AtomicBool::new(false),
    });
    // The check, the fork and the insert share one hold of the lock, so a proxy is either never
    // forked (a stop came first) or registered before any stop can take its snapshot.
    let mut child = {
        let mut registry = locked(&LIVE);
        if registry.closed {
            return Err(format!(
                "ProxyCommand `{command}` was not started: Dbento is shutting down"
            ));
        }
        let child = cmd.spawn().map_err(|e| fail(&e))?;
        #[cfg(test)]
        thread::sleep(Duration::from_millis(FORK_DELAY_MS.load(Ordering::SeqCst)));
        registry.live.insert(child.id(), Arc::clone(&report));
        child
    };
    let pgid = child.id();
    // A child that cannot be used is killed before it leaves the registry, so a stop never
    // loses sight of a live group.
    let give_up = |child: Child, why: &dyn Display| {
        abandon(child);
        locked(&LIVE).live.remove(&pgid);
        fail(why)
    };
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
        return Err(give_up(child, &"its pipes did not open"));
    };
    let converted =
        ChildStdin::from_std(stdin).and_then(|i| ChildStdout::from_std(stdout).map(|o| (i, o)));
    #[cfg(test)]
    let converted = converted.and_then(|pair| {
        if FAIL_CONVERT.load(Ordering::SeqCst) {
            Err(std::io::Error::other("forced conversion failure"))
        } else {
            Ok(pair)
        }
    });
    let (stdin, stdout) = match converted {
        Ok(pair) => pair,
        Err(e) => return Err(give_up(child, &e)),
    };
    // The reaper starts after the insert, so its removal always follows it.
    drain_stderr(stderr, Arc::clone(&report));
    reap(child, pgid, Arc::clone(&report));
    let stream = ProxyStream {
        stdin: Some(stdin),
        stdout,
        pgid,
        report: Arc::clone(&report),
    };
    Ok((stream, report))
}

/// Kill a child that started but cannot be used, and reap it; the child alone when its group
/// takes no signal.
fn abandon(mut child: Child) {
    if signal_group(child.id(), GroupSignal::Kill) != Delivery::Sent {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// Keep the newest `STDERR_CAP` bytes of stderr on a thread of its own, so a chatty command
/// never blocks on a full pipe.
fn drain_stderr(mut stderr: ChildStderr, report: Arc<ProxyReport>) {
    thread::spawn(move || {
        #[cfg(test)]
        thread::sleep(Duration::from_millis(DRAIN_DELAY_MS.load(Ordering::SeqCst)));
        let mut chunk = [0u8; 8192];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut kept = locked(&report.stderr);
                    kept.extend_from_slice(chunk.get(..n).unwrap_or_default());
                    let over = kept.len().saturating_sub(STDERR_CAP);
                    kept.drain(..over);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        report.drained.store(true, Ordering::SeqCst);
    });
}

/// The one owner of the child: wait for the leader, publish its status, then stop whatever it
/// left in its group (SIGTERM, then SIGKILL only to members still there after the grace) before
/// leaving the registry.
fn reap(mut child: Child, pgid: u32, report: Arc<ProxyReport>) {
    thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = report.status.set(status);
        }
        if signal_group(pgid, GroupSignal::Term) == Delivery::Sent {
            drain_group(pgid, Instant::now() + TERM_GRACE);
        }
        locked(&LIVE).live.remove(&pgid);
    });
}

/// Stop every live proxy group: SIGTERM now, SIGKILL to any still registered after 500 ms.
/// Closes the registry first, under the same lock, so no proxy starts after the snapshot.
pub(crate) fn stop_all() {
    let snapshot: Vec<(u32, Arc<ProxyReport>)> = {
        let mut registry = locked(&LIVE);
        registry.closed = true;
        registry
            .live
            .iter()
            .map(|(pgid, report)| (*pgid, Arc::clone(report)))
            .collect()
    };
    for (pgid, report) in &snapshot {
        // A leader that already exited keeps its own status; only its leftovers are stopped.
        if report.status().is_none() {
            report.signalled.store(true, Ordering::SeqCst);
        }
        signal_if_live(*pgid, GroupSignal::Term);
    }
    let deadline = Instant::now() + STOP_ALL_GRACE;
    let remaining = || {
        let registry = locked(&LIVE);
        snapshot
            .iter()
            .filter(|(pgid, _)| registry.live.contains_key(pgid))
            .map(|(pgid, _)| *pgid)
            .collect::<Vec<u32>>()
    };
    let mut left = remaining();
    while !left.is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
        left = remaining();
    }
    for pgid in left {
        signal_if_live(pgid, GroupSignal::Kill);
    }
}

/// The process groups now registered.
#[cfg(test)]
pub(crate) fn live_groups() -> Vec<u32> {
    locked(&LIVE).live.keys().copied().collect()
}

/// Lets proxies start again after a test's [`stop_all`].
#[cfg(test)]
pub(crate) fn reopen() {
    locked(&LIVE).closed = false;
}

/// Whether `pid` is a live process (`ps -o stat= -p <pid>`); a zombie counts as gone.
#[cfg(test)]
pub(crate) fn alive(pid: u32) -> bool {
    Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| {
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            out.status.success() && !stat.is_empty() && !stat.starts_with('Z')
        })
}

#[cfg(test)]
mod tests {
    use super::{
        DRAIN_DELAY_MS, FAIL_CONVERT, FORK_DELAY_MS, ProxyStream, SERIAL, alive, live_groups,
        reopen, shell_from, spawn, stop_all,
    };
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const SH: &str = "/bin/sh";

    /// Reopens the spawn latch on drop, so a failed assertion cannot leave it closed for the
    /// next test. Declare it after the `SERIAL` guard: it then drops, and reopens, first.
    struct Reopen;

    impl Drop for Reopen {
        fn drop(&mut self) {
            reopen();
        }
    }

    const SHUTTING_DOWN: &str = "was not started: Dbento is shutting down";

    /// Polls `done` every 20 ms, failing once `limit` has passed.
    async fn settles(what: &str, limit: Duration, done: impl Fn() -> bool) {
        let deadline = Instant::now() + limit;
        while !done() {
            assert!(Instant::now() < deadline, "{what} within {limit:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The pid a command wrote to `file`, once it is there.
    async fn pid_in(file: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(file)
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "no pid in {}", file.display());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A command that starts `sleep 60` in the background, records its pid in `file`, and
    /// then becomes `last`.
    fn with_child(file: &Path, last: &str) -> String {
        format!(
            "sh -c 'sleep 60 & echo $! > {}; exec {last}'",
            file.display()
        )
    }

    #[test]
    fn the_shell_is_an_absolute_shell_else_bin_sh() {
        assert_eq!(shell_from(None), PathBuf::from("/bin/sh"), "unset");
        assert_eq!(
            shell_from(Some(OsStr::new(""))),
            PathBuf::from("/bin/sh"),
            "empty"
        );
        assert_eq!(
            shell_from(Some(OsStr::new("zsh"))),
            PathBuf::from("/bin/sh"),
            "relative"
        );
        assert_eq!(
            shell_from(Some(OsStr::new("/usr/bin/zsh"))),
            PathBuf::from("/usr/bin/zsh"),
            "absolute"
        );
    }

    #[tokio::test]
    async fn cat_carries_bytes_both_ways() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let (mut stream, _report) = spawn(Path::new(SH), "cat", home.path()).unwrap();
        stream.write_all(b"SSH-2.0-probe\r\n").await.unwrap();
        let mut back = [0u8; 15];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut back))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&back, b"SSH-2.0-probe\r\n");
    }

    #[tokio::test]
    async fn the_command_replaces_the_shell_and_leads_its_own_group() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let (mut stream, _report) = spawn(Path::new(SH), "sh -c 'echo $$'", home.path()).unwrap();
        let pgid = stream.pgid();
        let mut out = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut out))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            out.trim().parse::<u32>().unwrap(),
            pgid,
            "exec: the command is the leader"
        );
    }

    #[tokio::test]
    async fn the_command_runs_in_the_given_home() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let (mut stream, report) = spawn(Path::new(SH), "pwd", home.path()).unwrap();
        let mut out = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut out))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            PathBuf::from(out.trim()).canonicalize().unwrap(),
            home.path().canonicalize().unwrap()
        );
        settles("the status", Duration::from_secs(5), || {
            report.status().is_some()
        })
        .await;
        assert!(report.status().unwrap().success());
    }

    #[tokio::test]
    async fn a_stderr_flood_never_blocks_and_the_tail_keeps_the_last_lines() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        // About 230 KiB of stderr, far past a pipe buffer, before the one stdout line.
        let cmd = "sh -c 'yes stderr-filler-line | head -n 12000 >&2; echo last-line >&2; echo ok'";
        let (mut stream, report) = spawn(Path::new(SH), cmd, home.path()).unwrap();
        let mut out = String::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_string(&mut out))
            .await
            .expect("the proxy blocked on a full stderr pipe")
            .unwrap();
        assert_eq!(out, "ok\n");
        settles("the last line drained", Duration::from_secs(5), || {
            report.tail().ends_with("last-line")
        })
        .await;
        assert!(report.tail().lines().count() <= 20, "{}", report.tail());
    }

    #[tokio::test]
    async fn a_missing_command_explains_its_exit_with_the_path_hint() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let cmd = "dbento-no-such-proxy-command";
        let (mut stream, report) = spawn(Path::new(SH), cmd, home.path()).unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        settles("the status", Duration::from_secs(5), || {
            report.status().is_some()
        })
        .await;
        settles("the shell's complaint", Duration::from_secs(5), || {
            report.tail().contains(cmd)
        })
        .await;
        let text = report.explain().await;
        assert!(
            text.starts_with(
                "ProxyCommand `dbento-no-such-proxy-command` exited with exit status: 127"
            ),
            "{text}"
        );
        assert!(text.contains("shorter PATH"), "{text}");
        assert!(
            text.matches(cmd).count() >= 2,
            "the shell's stderr follows: {text}"
        );
    }

    /// Puts the drain delay back to zero on drop, so a failed assertion cannot leave it set.
    struct NoDrainDelay;

    impl Drop for NoDrainDelay {
        fn drop(&mut self) {
            DRAIN_DELAY_MS.store(0, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_fast_exit_is_explained_with_the_stderr_the_drain_has_not_yet_read() {
        let _serial = SERIAL.lock().await;
        let _reset = NoDrainDelay;
        // The drain lags well inside the grace, so the status is published before the reason.
        DRAIN_DELAY_MS.store(100, Ordering::SeqCst);
        let home = tempfile::tempdir().unwrap();
        let (_stream, report) =
            spawn(Path::new(SH), "sh -c 'echo why >&2; exit 3'", home.path()).unwrap();
        settles("the status", Duration::from_secs(5), || {
            report.status().is_some()
        })
        .await;
        let text = report.explain().await;
        assert!(text.ends_with("exited with exit status: 3: why"), "{text}");
    }

    #[tokio::test]
    async fn a_proxy_dbento_stops_reads_as_closed_never_as_a_signal() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let (stream, report) = spawn(Path::new(SH), "sleep 30", home.path()).unwrap();
        let pgid = stream.pgid();
        let started = Instant::now();
        drop(stream);
        settles("the stop after the grace", Duration::from_secs(6), || {
            report.status().is_some()
        })
        .await;
        assert!(
            started.elapsed() >= Duration::from_millis(1800),
            "end of input first, then the grace: {:?}",
            started.elapsed()
        );
        assert_eq!(
            report.explain().await,
            "ProxyCommand `sleep 30` closed the connection"
        );
        settles(
            "the group leaves the registry",
            Duration::from_secs(5),
            || !live_groups().contains(&pgid),
        )
        .await;
        assert!(!alive(pgid));
    }

    #[tokio::test]
    async fn dropping_a_pending_read_inside_a_timeout_stops_the_whole_group() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("child.pid");
        let (stream, _report) =
            spawn(Path::new(SH), &with_child(&file, "sleep 60"), home.path()).unwrap();
        let pgid = stream.pgid();
        let child = pid_in(&file).await;
        let pending = async move {
            let mut s = stream;
            let mut b = [0u8; 1];
            s.read(&mut b).await
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(200), pending)
                .await
                .is_err(),
            "nothing answers"
        );
        settles(
            "the leader and its background child end",
            Duration::from_secs(8),
            || !alive(pgid) && !alive(child),
        )
        .await;
    }

    #[tokio::test]
    async fn a_child_left_by_a_leader_that_exits_on_end_of_input_is_stopped_too() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("child.pid");
        let (stream, report) =
            spawn(Path::new(SH), &with_child(&file, "cat"), home.path()).unwrap();
        let child = pid_in(&file).await;
        drop(stream);
        settles("cat exits on end of input", Duration::from_secs(5), || {
            report.status().is_some()
        })
        .await;
        assert!(report.status().unwrap().success(), "cat's own exit");
        settles(
            "the background child is stopped",
            Duration::from_secs(5),
            || !alive(child),
        )
        .await;
    }

    #[tokio::test]
    async fn stop_proxies_ends_every_live_proxy_within_its_bound() {
        let _serial = SERIAL.lock().await;
        let _reopen = Reopen;
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("child.pid");
        let (a, ra) = spawn(Path::new(SH), "sleep 30", home.path()).unwrap();
        let (b, rb) = spawn(Path::new(SH), &with_child(&file, "sleep 60"), home.path()).unwrap();
        let child = pid_in(&file).await;
        let (ga, gb) = (a.pgid(), b.pgid());
        let live = live_groups();
        assert!(
            live.contains(&ga) && live.contains(&gb),
            "registered while running: {live:?}"
        );
        let started = Instant::now();
        stop_all();
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "bounded: {:?}",
            started.elapsed()
        );
        settles(
            "both groups end and leave the registry",
            Duration::from_secs(3),
            || {
                let live = live_groups();
                !live.contains(&ga)
                    && !live.contains(&gb)
                    && !alive(ga)
                    && !alive(gb)
                    && !alive(child)
            },
        )
        .await;
        assert_eq!(
            ra.explain().await,
            "ProxyCommand `sleep 30` closed the connection"
        );
        assert!(rb.explain().await.ends_with("closed the connection"));
        drop((a, b));
    }

    #[tokio::test]
    async fn stop_proxies_keeps_the_own_exit_of_a_proxy_only_clearing_its_children() {
        let _serial = SERIAL.lock().await;
        let _reopen = Reopen;
        let home = tempfile::tempdir().unwrap();
        // The leader exits 3 by itself; its child ignores SIGTERM, so the reaper holds the
        // group registered through its grace while it clears it.
        let cmd = "sh -c 'trap \"\" TERM; sleep 60 & exit 3'";
        let (stream, report) = spawn(Path::new(SH), cmd, home.path()).unwrap();
        let pgid = stream.pgid();
        settles("the leader's own exit", Duration::from_secs(5), || {
            report.status().is_some()
        })
        .await;
        assert!(
            live_groups().contains(&pgid),
            "still registered while its child is cleared"
        );
        stop_all();
        let text = report.explain().await;
        assert!(text.contains("exited with exit status: 3"), "{text}");
        drop(stream);
    }

    #[tokio::test]
    async fn a_shell_that_cannot_start_says_so() {
        let _serial = SERIAL.lock().await;
        let home = tempfile::tempdir().unwrap();
        match spawn(Path::new("/nonexistent/dbento-shell"), "cat", home.path()) {
            Err(e) => assert!(e.starts_with("ProxyCommand `cat` could not start: "), "{e}"),
            Ok(_) => panic!("a missing shell started"),
        }
    }

    #[tokio::test]
    async fn after_stop_proxies_no_new_proxy_starts() {
        let _serial = SERIAL.lock().await;
        let _reopen = Reopen;
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("started.pid");
        stop_all();
        let cmd = format!("sh -c 'echo $$ > {}; exec cat'", file.display());
        match spawn(Path::new(SH), &cmd, home.path()) {
            Err(e) => assert_eq!(e, format!("ProxyCommand `{cmd}` {SHUTTING_DOWN}")),
            Ok(_) => panic!("a proxy started after stop_proxies"),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!file.exists(), "no process ran");
    }

    #[tokio::test]
    async fn stopping_proxies_returns_the_body_value_and_closes_the_latch() {
        let _serial = SERIAL.lock().await;
        let _reopen = Reopen;
        assert_eq!(crate::ssh::stopping_proxies(|| 7), 7);
        let home = tempfile::tempdir().unwrap();
        match spawn(Path::new(SH), "cat", home.path()) {
            Err(e) => assert_eq!(e, format!("ProxyCommand `cat` {SHUTTING_DOWN}")),
            Ok(_) => panic!("a proxy started after stopping_proxies"),
        }
    }

    #[tokio::test]
    async fn stopping_proxies_stops_them_when_its_body_panics() {
        let _serial = SERIAL.lock().await;
        let _reopen = Reopen;
        let home = tempfile::tempdir().unwrap();
        // Ignores SIGTERM and never reads its input, so only stop_all's SIGKILL ends it.
        let cmd = "sh -c 'trap \"\" TERM HUP; exec sleep 600'";
        // Held outside the body, as russh's session task holds a live stream: the stream's
        // own drop cannot be what stops the command.
        let held: std::sync::Mutex<Option<ProxyStream>> = std::sync::Mutex::new(None);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::ssh::stopping_proxies(|| {
                let (stream, _report) = spawn(Path::new(SH), cmd, home.path()).unwrap();
                *held.lock().unwrap() = Some(stream);
                panic!("the body panics");
            })
        }));
        let payload = unwound.expect_err("the panic resumes after the stop");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"the body panics"));
        let pgid = held
            .lock()
            .unwrap()
            .as_ref()
            .map(ProxyStream::pgid)
            .unwrap();
        settles(
            "the proxy is stopped by the unwind",
            Duration::from_secs(1),
            || !alive(pgid),
        )
        .await;
        drop(held);
    }

    /// Clears the fork delay and the forced conversion failure on drop, and SIGKILLs the
    /// group a test recorded, so a failed assertion leaves neither a hook set nor a proxy.
    struct ForkHooks {
        pgid: std::sync::Mutex<Option<u32>>,
    }

    impl ForkHooks {
        fn new() -> Self {
            Self {
                pgid: std::sync::Mutex::new(None),
            }
        }

        fn track(&self, pgid: u32) {
            *self.pgid.lock().unwrap() = Some(pgid);
        }
    }

    impl Drop for ForkHooks {
        fn drop(&mut self) {
            FORK_DELAY_MS.store(0, Ordering::SeqCst);
            FAIL_CONVERT.store(false, Ordering::SeqCst);
            if let Some(pgid) = self.pgid.lock().unwrap().take()
                && alive(pgid)
            {
                crate::group::signal_group(pgid, crate::group::GroupSignal::Kill);
            }
        }
    }

    #[tokio::test]
    async fn a_stop_that_lands_between_fork_and_registration_still_ends_the_proxy() {
        let _serial = SERIAL.lock().await;
        let _reopen = Reopen;
        let hooks = ForkHooks::new();
        FORK_DELAY_MS.store(3000, Ordering::SeqCst);
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("leader.pid");
        let cmd = format!("sh -c 'echo $$ > {}; exec sleep 30'", file.display());
        let dir = home.path().to_path_buf();
        let spawner = tokio::task::spawn_blocking(move || spawn(Path::new(SH), &cmd, &dir));
        let pid = pid_in(&file).await;
        hooks.track(pid);
        tokio::task::spawn_blocking(stop_all).await.unwrap();
        settles(
            "the proxy ends once stop_all returns",
            Duration::from_millis(200),
            || !alive(pid),
        )
        .await;
        match spawner.await.unwrap() {
            Ok((stream, _report)) => drop(stream),
            Err(e) => assert!(e.ends_with(SHUTTING_DOWN), "{e}"),
        }
        assert!(!alive(pid), "no live group after the spawner returns");
    }

    #[tokio::test]
    async fn a_failed_pipe_conversion_leaves_no_group_alive_or_registered() {
        let _serial = SERIAL.lock().await;
        let hooks = ForkHooks::new();
        // The delay lets the command record its pid before the failure kills it.
        FORK_DELAY_MS.store(300, Ordering::SeqCst);
        FAIL_CONVERT.store(true, Ordering::SeqCst);
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("leader.pid");
        let cmd = format!("sh -c 'echo $$ > {}; exec sleep 30'", file.display());
        let result = spawn(Path::new(SH), &cmd, home.path());
        let pid = pid_in(&file).await;
        hooks.track(pid);
        match result {
            Err(e) => assert!(e.contains("forced conversion failure"), "{e}"),
            Ok(_) => panic!("the forced conversion failure was ignored"),
        }
        assert!(!live_groups().contains(&pid), "not left registered");
        assert!(!alive(pid), "not left running");
    }
}
