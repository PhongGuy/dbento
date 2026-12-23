//! ProxyCommand from the CLI: a command that never speaks SSH, resolved by the system ssh
//! from a temporary home, so no sshd or network is needed.
#![cfg(unix)]
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DB_SECRET: &str = "DBENTO_SECRET_PROXY_PG";

/// The system `ssh` from absolute PATH entries; CI must have one, elsewhere its absence skips.
pub(crate) fn system_ssh() -> Option<PathBuf> {
    let found = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("ssh"))
            .find(|p| p.is_file())
    });
    assert!(
        found.is_some() || std::env::var_os("CI").is_none(),
        "CI must have an OpenSSH client on PATH"
    );
    found
}

/// A workspace whose `pg` connection tunnels through `pxy`, whose ProxyCommand writes its pid
/// to `proxy_pid()`, never reads its input and never answers.
pub(crate) struct Stalled {
    pub(crate) ws: TempDir,
    pub(crate) home: TempDir,
    pub(crate) state: TempDir,
    pub(crate) ssh: PathBuf,
}

impl Stalled {
    /// `timeout` is the host's ConnectTimeout in seconds. `None` without ssh outside CI.
    pub(crate) fn new(timeout: u32) -> Option<Stalled> {
        // exec keeps the pid the one Dbento started.
        Stalled::with_script(timeout, "echo $$ > \"$1\"\nexec sleep 600\n")
    }

    /// Like [`Stalled::new`], but the command first starts a grandchild in its group and writes
    /// that pid to `grandchild_pid()`. Every program is named by absolute path, so it runs
    /// whatever PATH dbento has.
    pub(crate) fn with_grandchild(timeout: u32) -> Option<Stalled> {
        let sleep = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .expect("an absolute sleep");
        let script = format!(
            "{sleep} 600 &\necho $! > \"$1.grandchild\"\necho $$ > \"$1\"\nexec {sleep} 600\n"
        );
        Stalled::with_script(timeout, &script)
    }

    fn with_script(timeout: u32, script: &str) -> Option<Stalled> {
        let ssh = system_ssh()?;
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".ssh")).unwrap();
        std::fs::write(h.join("proxy.sh"), script).unwrap();
        // Bound then dropped: nothing answers a direct dial.
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = format!(
            "Host pxy\n  HostName 127.0.0.1\n  Port {dead}\n  User tunnel\n  ConnectTimeout {timeout}\n  ProxyCommand /bin/sh {} {}\n",
            h.join("proxy.sh").display(),
            h.join("proxy.pid").display()
        );
        std::fs::write(h.join(".ssh/config"), config).unwrap();
        let toml = format!(
            "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db.internal\"\nport = 5432\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"{DB_SECRET}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"pxy\"\nauth = \"password\"\n"
        );
        let ws = crate::common::write_tree(&[("dbento.toml", toml.as_str())]);
        Some(Stalled {
            ws,
            home,
            state: tempfile::tempdir().unwrap(),
            ssh,
        })
    }

    pub(crate) fn proxy_pid(&self) -> PathBuf {
        self.home.path().join("proxy.pid")
    }

    /// Written by [`Stalled::with_grandchild`]'s command before `proxy_pid()`.
    pub(crate) fn grandchild_pid(&self) -> PathBuf {
        self.home.path().join("proxy.pid.grandchild")
    }

    /// `dbento <args>` in the workspace with the test home and its ssh, no keychain, no agent.
    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("dbento"));
        cmd.args(args)
            .current_dir(self.ws.path())
            .env("DBENTO_TEST_SSH_HOME", self.home.path())
            .env("DBENTO_TEST_SSH_OPENSSH", &self.ssh)
            .env("HOME", self.home.path())
            .env("DBENTO_STATE_DIR", self.state.path())
            .env("DBENTO_TEST_NO_KEYCHAIN", "1")
            .env(DB_SECRET, "pw")
            .env(dbento_core::ssh_password_env_var("pg"), "pw")
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("DBENTO_TEST_ASSUME_TTY");
        cmd
    }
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
pub(crate) fn alive(pid: u32) -> bool {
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

#[test]
fn a_query_runs_its_proxycommand_through_the_test_hook_and_exit_stops_it() {
    let Some(st) = Stalled::new(2) else { return };
    let _kill = KillOnDrop(st.proxy_pid());
    let out = st
        .command(&["query", "pg", "SELECT 1"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let Some(pid) = pid_within(&st.proxy_pid(), Duration::ZERO) else {
        panic!(
            "the ProxyCommand never ran: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    };
    assert_ne!(out.status.code(), Some(0), "nothing answered the connect");
    gone_within(pid, Duration::from_secs(2), "the proxy outlived dbento");
}

#[test]
fn the_test_home_runs_its_proxycommand_under_bin_sh_whatever_shell_says() {
    let Some(st) = Stalled::new(2) else { return };
    let _kill = KillOnDrop(st.proxy_pid());
    // A login shell that cannot start: only /bin/sh can have run the command.
    let out = st
        .command(&["query", "pg", "SELECT 1"])
        .env("SHELL", "/nonexistent/shell")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        pid_within(&st.proxy_pid(), Duration::ZERO).is_some(),
        "the ProxyCommand never ran: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An initialize, its acknowledgement, then a query that hangs in the stalled connect.
const HANDSHAKE_AND_QUERY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"query","arguments":{"connection":"pg","sql":"SELECT 1"}}}"#,
    "\n"
);

/// A child killed and reaped on drop.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The child's exit status within `limit`, failing past it.
fn wait_at_most(child: &mut std::process::Child, limit: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "dbento did not exit within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn dbento_mcp_stops_its_proxycommand_on_term_hup_and_int() {
    use std::io::Write;
    for (signal, code) in [("TERM", 143), ("HUP", 129), ("INT", 130)] {
        let Some(st) = Stalled::new(60) else { return };
        let _kill = KillOnDrop(st.proxy_pid());
        let mut mcp = Reaped(
            st.command(&["mcp"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        // Stdin stays open: the client is still there when the signal comes.
        mcp.0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(HANDSHAKE_AND_QUERY.as_bytes())
            .unwrap();
        let pid = pid_within(&st.proxy_pid(), Duration::from_secs(10))
            .unwrap_or_else(|| panic!("SIG{signal}: the query never started its ProxyCommand"));
        assert!(
            Command::new("kill")
                .args([format!("-{signal}"), mcp.0.id().to_string()])
                .status()
                .unwrap()
                .success(),
            "kill delivers SIG{signal}"
        );
        let status = wait_at_most(&mut mcp.0, Duration::from_secs(5));
        assert_eq!(status.code(), Some(code), "SIG{signal}");
        gone_within(pid, Duration::from_secs(2), "the proxy outlived dbento mcp");
    }
}

/// `dbento <args>` through the stalled tunnel: once its ProxyCommand runs, SIG`signal` must
/// end dbento with `code` and take the ProxyCommand with it. `setup` adds files first.
fn a_signal_stops_the_proxy(args: &[&str], setup: impl Fn(&Stalled), signal: &str, code: i32) {
    let Some(st) = Stalled::new(60) else { return };
    setup(&st);
    let _kill = KillOnDrop(st.proxy_pid());
    let mut dbento = Reaped(
        st.command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = pid_within(&st.proxy_pid(), Duration::from_secs(10))
        .unwrap_or_else(|| panic!("{args:?}: the ProxyCommand never ran"));
    assert!(
        Command::new("kill")
            .args([format!("-{signal}"), dbento.0.id().to_string()])
            .status()
            .unwrap()
            .success(),
        "kill delivers SIG{signal}"
    );
    let status = wait_at_most(&mut dbento.0, Duration::from_secs(5));
    assert_eq!(status.code(), Some(code), "{args:?} on SIG{signal}");
    gone_within(pid, Duration::from_secs(2), "the proxy outlived dbento");
}

#[test]
fn query_stops_its_proxycommand_on_term_and_hup() {
    for (signal, code) in [("TERM", 143), ("HUP", 129)] {
        a_signal_stops_the_proxy(&["query", "pg", "SELECT 1"], |_| {}, signal, code);
    }
}

#[test]
fn run_stops_its_proxycommand_on_term_and_hup() {
    let saved = |st: &Stalled| {
        std::fs::create_dir_all(st.ws.path().join("queries/pg")).unwrap();
        std::fs::write(st.ws.path().join("queries/pg/one.sql"), "SELECT 1;\n").unwrap();
    };
    for (signal, code) in [("TERM", 143), ("HUP", 129)] {
        a_signal_stops_the_proxy(&["run", "queries/pg/one.sql"], saved, signal, code);
    }
}

#[test]
fn ssh_trust_stops_its_proxycommand_on_term_and_hup() {
    for (signal, code) in [("TERM", 143), ("HUP", 129)] {
        a_signal_stops_the_proxy(&["ssh", "trust", "pg"], |_| {}, signal, code);
    }
}

#[test]
fn term_stops_the_whole_proxy_group_when_path_finds_no_programs() {
    let Some(st) = Stalled::with_grandchild(60) else {
        return;
    };
    let _kill_leader = KillOnDrop(st.proxy_pid());
    let _kill_grandchild = KillOnDrop(st.grandchild_pid());
    let mut dbento = Reaped(
        st.command(&["query", "pg", "SELECT 1"])
            .env("PATH", "/nonexistent")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let leader =
        pid_within(&st.proxy_pid(), Duration::from_secs(10)).expect("the ProxyCommand never ran");
    let grandchild = pid_within(&st.grandchild_pid(), Duration::ZERO)
        .expect("the grandchild pid is written before the leader's");
    assert!(
        Command::new("kill")
            .args(["-TERM", &dbento.0.id().to_string()])
            .status()
            .unwrap()
            .success(),
        "kill delivers SIGTERM"
    );
    let status = wait_at_most(&mut dbento.0, Duration::from_secs(5));
    assert_eq!(status.code(), Some(143), "dbento on SIGTERM");
    gone_within(leader, Duration::from_secs(10), "the proxy outlived dbento");
    gone_within(
        grandchild,
        Duration::from_secs(10),
        "the proxy's grandchild outlived dbento",
    );
}
