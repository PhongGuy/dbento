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
        let ssh = system_ssh()?;
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".ssh")).unwrap();
        // exec keeps the pid the one Dbento started.
        std::fs::write(h.join("proxy.sh"), "echo $$ > \"$1\"\nexec sleep 600\n").unwrap();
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
