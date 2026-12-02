//! ProxyCommand against the sshd fixture: this package's stdio-to-TCP bridge is the command,
//! resolved by the system ssh from a temporary config. The config's `Port` names a dead
//! loopback port and only the bridge knows sshd's, so a link that skipped the command fails.
use crate::ssh_openssh_real::system_ssh;
use crate::ssh_support::{password, scalar};
use dbento_core::{
    ConnectError, ConnectionConfig, HostKeyStatus, Secret, Session, SessionOptions, SshEnv,
    SshHome, SshLinks, SshSecrets, StatePaths, Workspace, connect, probe_host_key, resolve_ssh,
};
use dbento_testkit::{InnerSshd, SSH_PASSWORD, SshNet, ssh_net, sshd_on};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BRIDGE: &str = env!("CARGO_BIN_EXE_dbento-test-bridge");
const DIRECT: &str = "Host pxy\n  HostName 127.0.0.1\n  Port {DEAD}\n  User tunnel\n  ProxyCommand {BRIDGE} %h {PORT} --pid-file {HOME}/bridge-%p.pids\n";
const DIRECT_SSH: &str = "host = \"pxy\"\nauth = \"password\"\n";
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
