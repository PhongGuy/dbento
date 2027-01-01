//! ProxyCommand stop on fatal panics and signals. Each scenario runs in a child of this test
//! binary: a hook or signal watcher changes the whole process, and a stop is permanent.
#![cfg(unix)]
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::support::crash_child::leave_no_core;
use dbento_core::{SshEnv, SshHome, SshSecrets, StatePaths, Workspace, probe_host_key};

/// Names the child scenario to run; unset, every child test returns at once.
const CHILD: &str = "DBENTO_TEST_EXIT_CHILD";
/// The directory the parent prepared for the child.
const DIR: &str = "DBENTO_TEST_EXIT_DIR";

/// The system `ssh`; CI must have one, elsewhere its absence skips the test.
fn system_ssh() -> Option<PathBuf> {
    let found = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("ssh"))
            .find(|p| p.is_file())
    });
    assert!(
        found.is_some() || std::env::var_os("CI").is_none(),
        "CI must have ssh"
    );
    found
}

pub(crate) fn pid_file(dir: &Path) -> PathBuf {
    dir.join("proxy.pid")
}

/// A home whose `pxy` ProxyCommand writes its pid and stalls without reading its input, and
/// a workspace whose `pg` connection tunnels through it. Nothing answers a direct dial.
fn prepare(dir: &Path) {
    let home = dir.join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(dir.join("proxy.sh"), "echo $$ > \"$1\"\nexec sleep 600\n").unwrap();
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = format!(
        "Host pxy\n  HostName 127.0.0.1\n  Port {dead}\n  User tunnel\n  ConnectTimeout 60\n  ProxyCommand /bin/sh {} {}\n",
        dir.join("proxy.sh").display(),
        pid_file(dir).display()
    );
    std::fs::write(home.join(".ssh/config"), config).unwrap();
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::write(
        dir.join("ws/dbento.toml"),
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db.internal\"\nport = 5432\ndatabase = \"d\"\nuser = \"u\"\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"pxy\"\nauth = \"password\"\n",
    )
    .unwrap();
}

/// The pid in `file`, waiting up to `limit` for it.
pub(crate) fn pid_within(file: &Path, limit: Duration) -> Option<u32> {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(text) = std::fs::read_to_string(file)
            && let Ok(pid) = text.trim().parse()
        {
            return Some(pid);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether `pid` is a live process; a zombie counts as gone.
fn alive(pid: u32) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

/// Asserts `pid` ends within `limit`.
pub(crate) fn gone_within(pid: u32, limit: Duration, what: &str) {
    let deadline = Instant::now() + limit;
    while alive(pid) {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// SIGKILLs the proxy named in the pid file on drop if it still runs.
pub(crate) struct KillOnDrop(pub(crate) PathBuf);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = pid_within(&self.0, Duration::ZERO)
            && alive(pid)
        {
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }
}

/// A child killed and reaped on drop.
pub(crate) struct Reaped(pub(crate) Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs child test `name` of this file against the prepared `dir`.
fn spawn_child(name: &str, dir: &Path) -> Reaped {
    spawn_child_of("exit_stop", name, dir)
}

/// Runs child test `name` of test file `file` against the prepared `dir`, with
/// a home, XDG folders and no session bus of its own.
pub(crate) fn spawn_child_of(file: &str, name: &str, dir: &Path) -> Reaped {
    let child = Command::new(std::env::current_exe().unwrap())
        .arg(format!("{file}::{name}"))
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .env(DIR, dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/config"))
        .env("XDG_DATA_HOME", dir.join("home/data"))
        .env("XDG_STATE_HOME", dir.join("home/state"))
        .env("XDG_CACHE_HOME", dir.join("home/cache"))
        .env("XDG_RUNTIME_DIR", dir.join("home/run"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("SSH_AUTH_SOCK")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Reaped(child)
}

/// The child's status within `limit`, failing past it, with its stdout and stderr.
pub(crate) fn finish(child: &mut Reaped, limit: Duration) -> (ExitStatus, String) {
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the child did not exit within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut out = String::new();
    if let Some(mut s) = child.0.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.0.stderr.take() {
        let _ = s.read_to_string(&mut out);
    }
    (status, out)
}

/// The prepared directory when this process is the child for `name`, whose core dumps it turns off.
pub(crate) fn child_dir(name: &str) -> Option<PathBuf> {
    if std::env::var(CHILD).as_deref() != Ok(name) {
        return None;
    }
    leave_no_core();
    Some(std::env::var_os(DIR).unwrap().into())
}

/// Starts the host-key probe of `pg` on its own thread and runtime, which never returns
/// while the ProxyCommand stalls, and gives the ProxyCommand's pid once it wrote it.
pub(crate) fn start_proxy(dir: &Path) -> u32 {
    let ssh = system_ssh().unwrap();
    let at = dir.to_owned();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ws = Workspace::open(at.join("ws")).unwrap();
        let conn = ws.declared("pg").unwrap();
        let home = SshHome::new(at.join("home"), "tester")
            .with_openssh(ssh, Some(at.join("home/.ssh/config")));
        let env = SshEnv::new(home, StatePaths::in_dir(&at.join("state")).ssh_known_hosts);
        let _ = rt.block_on(probe_host_key(&ws, conn, &env, &SshSecrets::default()));
    });
    pid_within(&pid_file(dir), Duration::from_secs(10))
        .expect("the probe never started its ProxyCommand")
}

/// A fresh prepared directory, or `None` without a system ssh.
pub(crate) fn prepared() -> Option<tempfile::TempDir> {
    system_ssh()?;
    let dir = tempfile::tempdir().unwrap();
    prepare(dir.path());
    Some(dir)
}

fn fatal_panic() {
    panic!("a fatal panic on the installing thread");
}

#[test]
fn child_main_thread_panic() {
    let Some(dir) = child_dir("child_main_thread_panic") else {
        return;
    };
    dbento_app::exit::install_panic_hook(None);
    let pid = start_proxy(&dir);
    // Caught here, not by libtest, so the probe is still alive while the pid is checked.
    let caught = std::panic::catch_unwind(fatal_panic);
    assert!(caught.is_err(), "the closure panicked");
    gone_within(
        pid,
        Duration::from_secs(2),
        "a main-thread panic left the proxy running",
    );
}

#[test]
fn a_panic_on_the_installing_thread_stops_the_proxy() {
    let Some(dir) = prepared() else { return };
    let _kill = KillOnDrop(pid_file(dir.path()));
    let mut child = spawn_child("child_main_thread_panic", dir.path());
    let (status, out) = finish(&mut child, Duration::from_secs(30));
    assert!(status.success() && out.contains("1 passed"), "{out}");
}

#[test]
fn child_second_main_thread_panic() {
    let Some(dir) = child_dir("child_second_main_thread_panic") else {
        return;
    };
    dbento_app::exit::install_panic_hook(None);
    start_proxy(&dir);
    assert!(std::panic::catch_unwind(fatal_panic).is_err());
    panic!("a second one, not caught");
}

#[test]
fn a_second_panic_on_the_installing_thread_is_printed_and_no_proxy_is_left() {
    let Some(dir) = prepared() else { return };
    let _kill = KillOnDrop(pid_file(dir.path()));
    let mut child = spawn_child("child_second_main_thread_panic", dir.path());
    let (status, out) = finish(&mut child, Duration::from_secs(30));
    assert!(!status.success(), "{out}");
    for payload in [
        "a fatal panic on the installing",
        "a second one, not caught",
    ] {
        assert!(out.contains(payload), "{payload}: {out}");
    }
    let pid = pid_within(&pid_file(dir.path()), Duration::ZERO).expect("the proxy ran");
    gone_within(pid, Duration::from_secs(2), "the proxy is left running");
}

extern "C" fn cannot_unwind() {
    panic!("a panic inside an extern \"C\" function");
}

#[test]
fn child_extern_c_panic() {
    let Some(dir) = child_dir("child_extern_c_panic") else {
        return;
    };
    dbento_app::exit::install_panic_hook(None);
    start_proxy(&dir);
    // Another thread, so only the cannot-unwind rule can make this panic fatal.
    let _ = std::thread::spawn(cannot_unwind).join();
    panic!("the process outlived a panic that cannot unwind");
}

#[test]
fn a_panic_that_cannot_unwind_stops_the_proxy_before_the_abort() {
    let Some(dir) = prepared() else { return };
    let _kill = KillOnDrop(pid_file(dir.path()));
    let mut child = spawn_child("child_extern_c_panic", dir.path());
    let (status, out) = finish(&mut child, Duration::from_secs(30));
    assert_eq!(
        status.signal(),
        Some(libc::SIGABRT),
        "the child aborts: {out}"
    );
    let pid = pid_within(&pid_file(dir.path()), Duration::ZERO).expect("the proxy ran");
    gone_within(
        pid,
        Duration::from_secs(2),
        "the abort left the proxy running",
    );
}

async fn a_task_that_panics() -> u8 {
    panic!("a task panic the runtime catches")
}

#[test]
fn child_caught_task_panic() {
    let Some(dir) = child_dir("child_caught_task_panic") else {
        return;
    };
    dbento_app::exit::install_panic_hook(None);
    let pid = start_proxy(&dir);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let joined = rt.block_on(async { tokio::spawn(a_task_that_panics()).await });
    assert!(joined.is_err_and(|e| e.is_panic()), "the task panicked");
    // Longer than a stop takes, so a wrongly fatal hook would have ended the proxy by now.
    std::thread::sleep(Duration::from_secs(1));
    let survived = alive(pid);
    dbento_core::stop_proxies();
    assert!(survived, "a caught task panic stopped a live proxy");
}

#[test]
fn a_caught_task_panic_leaves_the_proxy_running() {
    let Some(dir) = prepared() else { return };
    let _kill = KillOnDrop(pid_file(dir.path()));
    let mut child = spawn_child("child_caught_task_panic", dir.path());
    let (status, out) = finish(&mut child, Duration::from_secs(30));
    assert!(status.success() && out.contains("1 passed"), "{out}");
}

/// Sends SIG`signal` to `pid` with kill(1).
fn kill(signal: &str, pid: u32) {
    assert!(
        Command::new("kill")
            .args([format!("-{signal}"), pid.to_string()])
            .status()
            .unwrap()
            .success(),
        "kill delivers SIG{signal}"
    );
}

#[test]
fn child_signal_watch() {
    let Some(dir) = child_dir("child_signal_watch") else {
        return;
    };
    let marker = dir.join("quit");
    // Like a GPUI main thread that never quits: request_quit only records the code.
    dbento_app::exit::watch_signals(move || {
        let code = dbento_app::exit::signalled().map_or("none".to_owned(), |c| c.to_string());
        let _ = std::fs::write(&marker, code);
    })
    .unwrap();
    start_proxy(&dir);
    std::thread::sleep(Duration::from_secs(30));
    panic!("no exit within 30 s of starting the proxy");
}

#[test]
fn term_hup_and_int_stop_the_proxy_at_the_backstop() {
    for (signal, code) in [("TERM", 143), ("HUP", 129), ("INT", 130)] {
        let Some(dir) = prepared() else { return };
        let _kill = KillOnDrop(pid_file(dir.path()));
        let mut child = spawn_child("child_signal_watch", dir.path());
        let pid = pid_within(&pid_file(dir.path()), Duration::from_secs(20))
            .unwrap_or_else(|| panic!("SIG{signal}: the child never started its ProxyCommand"));
        let sent = Instant::now();
        kill(signal, child.0.id());
        let (status, out) = finish(&mut child, Duration::from_secs(10));
        assert_eq!(status.code(), Some(code), "SIG{signal}: {out}");
        assert!(
            sent.elapsed() >= dbento_app::exit::BACKSTOP - Duration::from_millis(100),
            "SIG{signal}: exited before the backstop although nothing quit"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("quit")).ok(),
            Some(code.to_string()),
            "SIG{signal}: request_quit ran after the code was recorded"
        );
        gone_within(
            pid,
            Duration::from_secs(2),
            "the backstop left the proxy running",
        );
    }
}

#[test]
fn a_second_signal_exits_before_the_backstop_with_the_first_code() {
    let Some(dir) = prepared() else { return };
    let _kill = KillOnDrop(pid_file(dir.path()));
    let mut child = spawn_child("child_signal_watch", dir.path());
    let pid = pid_within(&pid_file(dir.path()), Duration::from_secs(20))
        .expect("the child started its ProxyCommand");
    let first = Instant::now();
    kill("TERM", child.0.id());
    let marker = dir.path().join("quit");
    while !marker.exists() {
        assert!(
            first.elapsed() < Duration::from_secs(1),
            "request_quit never ran"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Timed from the second signal: with the marker seen within 1 s, a child that waited
    // for the backstop would need at least BACKSTOP - 1 s from here.
    let second = Instant::now();
    kill("INT", child.0.id());
    let (status, out) = finish(&mut child, Duration::from_secs(10));
    assert!(
        second.elapsed() < dbento_app::exit::BACKSTOP - Duration::from_secs(1),
        "the second signal waited for the backstop: {out}"
    );
    assert_eq!(status.code(), Some(143), "the first signal's code: {out}");
    gone_within(
        pid,
        Duration::from_secs(2),
        "the second signal left the proxy running",
    );
}

#[test]
fn child_slow_quit() {
    let Some(dir) = child_dir("child_slow_quit") else {
        return;
    };
    // A quit request that takes most of the backstop before it returns.
    dbento_app::exit::watch_signals(|| std::thread::sleep(Duration::from_secs(2))).unwrap();
    std::fs::write(dir.join("ready"), "").unwrap();
    std::thread::sleep(Duration::from_secs(30));
    panic!("no exit within 30 s of watching");
}

#[test]
fn a_slow_quit_request_does_not_delay_the_backstop() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = spawn_child("child_slow_quit", dir.path());
    let ready = dir.path().join("ready");
    let started = Instant::now();
    while !ready.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the child never started watching"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let sent = Instant::now();
    kill("TERM", child.0.id());
    let (status, out) = finish(&mut child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(143), "{out}");
    assert!(
        sent.elapsed() < dbento_app::exit::BACKSTOP + Duration::from_secs(1),
        "the backstop waited for the quit request to return: {:?}",
        sent.elapsed()
    );
}

/// Waits for the child to write `ready` into `dir`.
pub(crate) fn wait_ready(dir: &Path) {
    let started = Instant::now();
    while !dir.join("ready").exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the child never got ready"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn child_that_never_quits() {
    let Some(dir) = child_dir("child_that_never_quits") else {
        return;
    };
    let kept = dir.join("kept").exists();
    let asked = dir.join("asked");
    dbento_app::exit::watch_signals(move || {
        if kept {
            dbento_app::exit::work_kept();
        }
        let _ = std::fs::write(&asked, "");
    })
    .unwrap();
    std::fs::write(dir.join("ready"), "").unwrap();
    std::thread::sleep(Duration::from_secs(30));
    panic!("no exit within 30 s of watching");
}

/// TERM, then HUP once the quit was asked for; the time from TERM to the exit, whose code must
/// be the first signal's.
fn term_then_hup(dir: &Path) -> Duration {
    let mut child = spawn_child("child_that_never_quits", dir);
    wait_ready(dir);
    let first = Instant::now();
    kill("TERM", child.0.id());
    while !dir.join("asked").exists() {
        assert!(first.elapsed() < Duration::from_secs(1), "no quit request");
        std::thread::sleep(Duration::from_millis(5));
    }
    kill("HUP", child.0.id());
    let (status, out) = finish(&mut child, Duration::from_secs(10));
    let took = first.elapsed();
    assert_eq!(status.code(), Some(143), "the first signal's code: {out}");
    took
}

#[test]
fn a_second_signal_leaves_unsaved_work_its_grace() {
    let dir = tempfile::tempdir().unwrap();
    let took = term_then_hup(dir.path());
    let grace = dbento_app::exit::SECOND_GRACE;
    assert!(
        took >= grace - Duration::from_millis(100),
        "the second signal cut the quit short after {took:?}"
    );
    assert!(
        took < dbento_app::exit::BACKSTOP,
        "the second signal waited for the backstop: {took:?}"
    );
}

#[test]
fn a_second_signal_ends_at_once_when_the_work_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("kept"), "").unwrap();
    let took = term_then_hup(dir.path());
    assert!(
        took < dbento_app::exit::SECOND_GRACE - Duration::from_millis(300),
        "nothing was left to wait for, yet it took {took:?}"
    );
}
