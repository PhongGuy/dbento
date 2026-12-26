//! ProxyCommand against the sshd fixture: this package's stdio-to-TCP bridge is the command,
//! resolved by the system ssh from a temporary config. The config's `Port` names a dead
//! loopback port and only the bridge knows sshd's, so a link that skipped the command fails.
use crate::ssh_openssh_real::system_ssh;
use crate::ssh_support::{password, scalar};
use dbento_core::{
    ApprovalStore, ConnectError, ConnectionConfig, HostKeyStatus, Secret, Session, SessionOptions,
    SshEnv, SshHome, SshLinks, SshSecrets, StatePaths, TargetMatch, Workspace, connect,
    probe_host_key, resolve_ssh,
};
use dbento_testkit::{InnerSshd, SSH_PASSWORD, SshNet, ssh_net, sshd_on};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BRIDGE: &str = env!("CARGO_BIN_EXE_dbento-test-bridge");
const DIRECT: &str = "Host pxy\n  HostName 127.0.0.1\n  Port {DEAD}\n  User tunnel\n  ProxyCommand {BRIDGE} %h {PORT} --pid-file {HOME}/bridge-%p.pids\n";
const DIRECT_SSH: &str = "host = \"pxy\"\nauth = \"password\"\n";
const FROZEN: &str = "Host pxy\n  HostName 127.0.0.1\n  Port {DEAD}\n  User tunnel\n  ProxyCommand {BRIDGE} %h {PORT} --pid-file {HOME}/bridge-%p.pids --freeze {HOME}/freeze\n";
const HOP: &str = "Host bastion\n  HostName 127.0.0.1\n  Port {DEAD}\n  User keyed\n  IdentityFile {KEY}\n  ProxyCommand {BRIDGE} %h {PORT} --pid-file {HOME}/bridge-%p.pids\n";
const HOP_SSH: &str =
    "host = \"{INNER}\"\nport = 22\nuser = \"tunnel\"\nauth = \"password\"\njump = [\"bastion\"]\n";

struct Proxied {
    // Declared first so it drops before the network it joined.
    inner: Option<InnerSshd>,
    net: SshNet,
    /// The config's `Port`: a loopback port nothing listens on, so only the bridge reaches sshd.
    dead: u16,
    _dir: TempDir,
    home: TempDir,
    state: TempDir,
    ws: Workspace,
}

/// `pg` through `ssh` with `config` as the home's ssh config; `{PORT}` (sshd), `{DEAD}`,
/// `{BRIDGE}`, `{HOME}`, `{KEY}` and `{INNER}` are filled in. `None` without ssh on the PATH outside CI.
async fn proxied(ssh: &str, config: &str, with_inner: bool) -> Option<Proxied> {
    system_ssh()?;
    let net = ssh_net().await;
    let inner = if with_inner {
        Some(sshd_on(net.network()).await)
    } else {
        None
    };
    let home = tempfile::tempdir().unwrap();
    // Bound then dropped, so the port is free and a direct dial to it is refused.
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let fill = |t: &str| {
        t.replace("{PORT}", &net.ssh_port().to_string())
            .replace("{DEAD}", &dead.to_string())
            .replace("{BRIDGE}", BRIDGE)
            .replace("{HOME}", &home.path().display().to_string())
            .replace("{KEY}", &net.client_key("ed25519").display().to_string())
            .replace("{INNER}", inner.as_ref().map_or("", InnerSshd::alias))
    };
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::write(home.path().join(".ssh/config"), fill(config)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\n[connections.pg.ssh]\n{}",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        fill(ssh)
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    Some(Proxied {
        inner,
        net,
        dead,
        _dir: dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    })
}

impl Proxied {
    fn env(&self) -> SshEnv {
        let home = SshHome::new(self.home.path(), "tester").with_openssh(
            system_ssh().unwrap(),
            Some(self.home.path().join(".ssh/config")),
        );
        SshEnv::new(home, StatePaths::in_dir(self.state.path()).ssh_known_hosts)
    }
    fn conn(&self) -> &ConnectionConfig {
        self.ws.declared("pg").unwrap()
    }
    fn trust(&self, lines: &[String]) {
        let file = StatePaths::in_dir(self.state.path()).ssh_known_hosts;
        std::fs::write(file, lines.concat()).unwrap();
    }
    /// sshd's key as known under the config's HostName and Port, the name a key is judged by.
    fn bastion_line(&self) -> String {
        format!("[127.0.0.1]:{} {}\n", self.dead, self.net.host_key())
    }
    fn inner_line(&self) -> String {
        let inner = self.inner.as_ref().unwrap();
        format!("{} {}\n", inner.alias(), inner.host_key())
    }
    fn pid_file(&self) -> std::path::PathBuf {
        self.home.path().join(format!("bridge-{}.pids", self.dead))
    }
    fn expanded(&self) -> String {
        format!(
            "{BRIDGE} 127.0.0.1 {} --pid-file {}",
            self.net.ssh_port(),
            self.pid_file().display()
        )
    }
    fn bridge_pids(&self) -> Vec<u32> {
        std::fs::read_to_string(self.pid_file())
            .unwrap_or_default()
            .lines()
            .map(|l| l.parse().unwrap())
            .collect()
    }
    async fn session(&self, links: Option<&SshLinks>) -> Result<Session, ConnectError> {
        let mut opts = SessionOptions::default();
        opts.ssh_env = Some(self.env());
        opts.ssh_secrets = password(SSH_PASSWORD);
        opts.ssh_links = links.cloned();
        connect(
            &self.ws,
            self.conn(),
            Some(Secret::new(self.net.pg().password())),
            opts,
        )
        .await
    }
}

fn alive(pid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

#[tokio::test]
async fn a_query_runs_through_a_proxycommand_with_its_tokens_expanded() {
    let Some(p) = proxied(DIRECT_SSH, DIRECT, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    let r = resolve_ssh(p.conn(), p.ws.dir(), p.env().home()).unwrap();
    assert_eq!(r.proxy_command, Some(p.expanded()), "%h and %p expanded");
    assert_eq!(
        (r.host_name.as_str(), r.port),
        ("127.0.0.1", p.dead),
        "the config names the dead port"
    );
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", p.dead)).is_err(),
        "nothing answers a direct dial"
    );
    let mut s = p.session(None).await.unwrap();
    assert_eq!(scalar(&mut s, "SELECT 41 + 1").await, "42");
    assert_eq!(p.bridge_pids().len(), 1, "one bridge for one link");
}

#[tokio::test]
async fn the_host_key_is_judged_under_hostname_and_names_the_proxy() {
    let Some(p) = proxied(DIRECT_SSH, DIRECT, false).await else {
        return;
    };
    let env = p.env();
    match probe_host_key(&p.ws, p.conn(), &env, &SshSecrets::default()).await {
        Ok(HostKeyStatus::Unknown(key)) => {
            assert_eq!(
                (key.host(), key.port()),
                ("127.0.0.1", p.dead),
                "HostName:Port from the config, not the port the bridge dials"
            );
            assert_eq!(key.fingerprint(), p.net.fingerprint());
            assert_eq!(key.proxy_command(), Some(p.expanded().as_str()));
            assert!(key.via().is_empty());
        }
        other => panic!("{other:?}"),
    }
    p.trust(&[p.bastion_line()]);
    let again = probe_host_key(&p.ws, p.conn(), &env, &SshSecrets::default()).await;
    assert!(matches!(again, Ok(HostKeyStatus::Trusted)), "{again:?}");
}

#[tokio::test]
async fn a_proxycommand_on_the_outermost_hop_reaches_the_inner_server() {
    let Some(p) = proxied(HOP_SSH, HOP, true).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    match probe_host_key(&p.ws, p.conn(), &p.env(), &SshSecrets::default()).await {
        Ok(HostKeyStatus::Unknown(key)) => {
            assert_eq!(
                key.host(),
                p.inner.as_ref().unwrap().alias(),
                "the inner key by its own name"
            );
            assert_eq!(key.via().len(), 1, "behind the bastion");
            assert_eq!(
                key.proxy_command(),
                Some(p.expanded().as_str()),
                "the route's command"
            );
        }
        other => panic!("{other:?}"),
    }
    p.trust(&[p.bastion_line(), p.inner_line()]);
    let mut s = p.session(None).await.unwrap();
    assert_eq!(scalar(&mut s, "SELECT 41 + 1").await, "42");
}

#[tokio::test]
async fn the_bridge_ends_with_the_session() {
    let Some(p) = proxied(DIRECT_SSH, DIRECT, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    let mut s = p.session(None).await.unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    let pid = p.bridge_pids()[0];
    assert!(alive(pid), "the bridge carries the session");
    drop(s);
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < deadline, "the bridge outlived its session");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn two_pooled_sessions_share_one_bridge() {
    let Some(p) = proxied(DIRECT_SSH, DIRECT, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    let links = SshLinks::default();
    let mut a = p.session(Some(&links)).await.unwrap();
    let mut b = p.session(Some(&links)).await.unwrap();
    assert_eq!(scalar(&mut a, "SELECT 1").await, "1");
    assert_eq!(scalar(&mut b, "SELECT 2").await, "2");
    assert_eq!(p.bridge_pids().len(), 1, "one command for the shared link");
    assert_eq!(p.net.ssh_sessions().await, 1, "one SSH connection");
}

/// A child killed and reaped on drop, so a failed test leaves no bridge behind.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The first connection to `listener` within 5 s.
fn accept_within(listener: &std::net::TcpListener) -> std::net::TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                return socket;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the bridge never dialled");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn a_frozen_bridge_relays_nothing_and_outlives_both_ends() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let dir = tempfile::tempdir().unwrap();
    let freeze = dir.path().join("freeze");
    let mut bridge = Reaped(
        Command::new(BRIDGE)
            .args([
                "127.0.0.1",
                port.as_str(),
                "--freeze",
                freeze.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut stdin = bridge.0.stdin.take().unwrap();
    let mut stdout = bridge.0.stdout.take().unwrap();
    let mut server = accept_within(&listener);
    // Before the freeze, bytes flow both ways.
    stdin.write_all(b"up\n").unwrap();
    let mut up = [0u8; 3];
    server.read_exact(&mut up).unwrap();
    assert_eq!(&up, b"up\n");
    server.write_all(b"down\n").unwrap();
    let mut down = [0u8; 5];
    stdout.read_exact(&mut down).unwrap();
    assert_eq!(&down, b"down\n");
    std::fs::write(&freeze, "").unwrap();
    stdin.write_all(b"lost\n").unwrap();
    server
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut buf = [0u8; 8];
    match server.read(&mut buf) {
        Err(e) => assert!(
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "{e}"
        ),
        Ok(n) => panic!("a frozen bridge relayed or closed: read {n} bytes"),
    }
    // End of input and the server's end: a frozen bridge exits on neither.
    drop(stdin);
    drop(server);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        bridge.0.try_wait().unwrap().is_none(),
        "a frozen bridge exited"
    );
}

/// SIGKILLs `pid` on drop if it still runs, so a failed test leaves no bridge behind.
struct KillOnDrop(u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if alive(self.0) {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &self.0.to_string()])
                .status();
        }
    }
}

#[tokio::test]
async fn a_link_dropped_during_a_key_exchange_still_stops_its_proxy() {
    let Some(p) = proxied(DIRECT_SSH, FROZEN, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    let mut s = p.session(None).await.unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    let pid = p.bridge_pids()[0];
    let _kill = KillOnDrop(pid);
    // From here the bridge drops what it reads and ignores the end of its input, so the
    // server never answers the key exchange and only a stop can end the bridge.
    std::fs::write(p.home.path().join("freeze"), "").unwrap();
    assert!(s.rekey_ssh().await, "the link took the rekey request");
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(s);
    let deadline = Instant::now() + Duration::from_secs(6);
    while alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the bridge outlived a link dropped mid key exchange"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// pxy behind a stand-in for a ProxyCommand that is slow to start, like an SSM session;
/// `{TIMEOUT}` is a whole `ConnectTimeout` line, or empty for OpenSSH's default.
const SLOW: &str = "Host pxy\n  HostName 127.0.0.1\n  Port {DEAD}\n  User tunnel\n{TIMEOUT}  ProxyCommand /bin/sh {HOME}/slow.sh %h {PORT}\n";

/// Writes the stand-in that records its pid, sleeps `delay` seconds and then becomes the
/// bridge; returns its pid file.
fn slow_start(p: &Proxied, delay: u32) -> std::path::PathBuf {
    let pid = p.home.path().join("slow.pid");
    let script = format!(
        "echo $$ > '{}'\nsleep {delay}\nexec {BRIDGE} \"$1\" \"$2\"\n",
        pid.display()
    );
    std::fs::write(p.home.path().join("slow.sh"), script).unwrap();
    pid
}

#[tokio::test]
async fn a_proxycommand_slower_than_nothing_but_inside_the_timeout_connects() {
    let config = SLOW.replace("{TIMEOUT}", "  ConnectTimeout 6\n");
    let Some(p) = proxied(DIRECT_SSH, &config, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    slow_start(&p, 2);
    let start = Instant::now();
    let mut s = p.session(None).await.unwrap();
    let took = start.elapsed();
    eprintln!("slow start: delay 2 s, ConnectTimeout 6 s, connected after {took:?}");
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1", "the session runs");
    assert!(
        took >= Duration::from_secs(2),
        "the delay was waited out: {took:?}"
    );
}

#[tokio::test]
async fn a_proxycommand_slower_than_the_timeout_fails_naming_it_and_is_stopped() {
    let config = SLOW.replace("{TIMEOUT}", "  ConnectTimeout 2\n");
    let Some(p) = proxied(DIRECT_SSH, &config, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    let pid_file = slow_start(&p, 8);
    let start = Instant::now();
    let got = p.session(None).await;
    let took = start.elapsed();
    eprintln!("slow start: delay 8 s, ConnectTimeout 2 s, failed after {took:?}");
    match got {
        Err(ConnectError::SshConnect { message, .. }) => {
            assert!(message.contains("no answer within 2 s"), "{message}");
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("a proxy past its timeout cannot connect"),
    }
    assert!(
        took < Duration::from_secs(4),
        "cut off near the timeout: {took:?}"
    );
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the stand-in outlived the failed connect"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn a_slow_proxycommand_under_the_default_timeout_connects() {
    let config = SLOW.replace("{TIMEOUT}", "");
    let Some(p) = proxied(DIRECT_SSH, &config, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    slow_start(&p, 5);
    let start = Instant::now();
    let mut s = p.session(None).await.unwrap();
    let took = start.elapsed();
    eprintln!("slow start: delay 5 s, default ConnectTimeout (15 s), connected after {took:?}");
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1", "the session runs");
    assert!(
        took >= Duration::from_secs(5),
        "the delay was waited out: {took:?}"
    );
}

#[tokio::test]
async fn an_approval_target_counts_the_proxy_command_and_shows_none_of_it() {
    let Some(p) = proxied(DIRECT_SSH, DIRECT, false).await else {
        return;
    };
    p.trust(&[p.bastion_line()]);
    let store = ApprovalStore::open(&p.state.path().join("approvals")).unwrap();
    let target = async || {
        let s = p.session(None).await.unwrap();
        let target = store.target_of(p.conn(), &s.reached()).unwrap();
        s.close().await.unwrap();
        target
    };
    let approved = target().await;
    let shown = approved.display();
    let route = format!(" through a ProxyCommand, tunnel@127.0.0.1:{}", p.dead);
    assert!(shown.ends_with(&route), "{shown}");
    assert_eq!(approved.compare(&target().await), TargetMatch::Same);
    let config = p.home.path().join(".ssh/config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace(".pids", ".other")).unwrap();
    assert_eq!(approved.compare(&target().await), TargetMatch::Different);
}
