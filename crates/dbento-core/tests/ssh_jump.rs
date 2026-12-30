//! Chains of SSH sessions: the sshd fixture as the jump host and a second, unpublished sshd
//! as the final SSH server, which only the jump host can reach.
use crate::ssh_support::{passphrase, password, scalar};
use dbento_core::{
    ConnectError, ConnectionConfig, HostKeyStatus, MemoryEnvTargets, MemoryStore, ResolvedSsh,
    Secret, SecretKey, SecretStore, SessionOptions, SshChainCheck, SshEnv, SshHome, SshHop,
    SshSecrets, StatePaths, Workspace, connect, probe_host_key, resolve_ssh, resolve_ssh_secrets,
    trust_host_key,
};
use dbento_testkit::{
    InnerSshd, SSH_KEY_PASSPHRASE, SSH_KEY_USER, SSH_NOFWD_USER, SSH_PASSWORD, SSH_USER, SshNet,
    ssh_net, sshd_on,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Postgres's SSLRequest; the fixture runs ssl = on, so it answers the single byte `S`.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
const OTHER_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5";
/// The final SSH server as the target, signing in with the fixture password.
const TARGET: &str = "host = \"{INNER}\"\nport = 22\nuser = \"tunnel\"\nauth = \"password\"\n";

struct Chain {
    // Declared first so it drops before the network it joined.
    inner: InnerSshd,
    net: SshNet,
    _dir: TempDir,
    home: TempDir,
    state: TempDir,
    ws: Workspace,
}

/// `pg` on the fixture's database with `ssh` as its ssh table and `config` as the home's
/// `.ssh/config`; `{INNER}`, `{PORT}`, `{KEY}` and `{STRANGER}` stand for the inner alias, the
/// bastion's loopback port, and the ed25519 and unauthorized stranger1 client keys' paths.
async fn chain(ssh: &str, config: &str) -> Chain {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let fill = |t: &str| {
        t.replace("{INNER}", inner.alias())
            .replace("{PORT}", &net.ssh_port().to_string())
            .replace("{KEY}", &net.client_key("ed25519").display().to_string())
            .replace(
                "{STRANGER}",
                &net.client_key("stranger1").display().to_string(),
            )
    };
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
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    if !config.is_empty() {
        std::fs::write(home.path().join(".ssh/config"), fill(config)).unwrap();
    }
    let ws = Workspace::open(dir.path()).unwrap();
    Chain {
        inner,
        net,
        _dir: dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    }
}

impl Chain {
    fn paths(&self) -> StatePaths {
        StatePaths::in_dir(self.state.path())
    }
    fn env(&self) -> SshEnv {
        SshEnv::new(
            SshHome::new(self.home.path(), "tester"),
            self.paths().ssh_known_hosts,
        )
    }
    fn conn(&self) -> &ConnectionConfig {
        self.ws.declared("pg").unwrap()
    }
    fn bastion_line(&self) -> String {
        format!(
            "[127.0.0.1]:{} {}\n",
            self.net.ssh_port(),
            self.net.host_key()
        )
    }
    fn inner_line(&self) -> String {
        format!("{} {}\n", self.inner.alias(), self.inner.host_key())
    }
    fn trust(&self, lines: &[String]) {
        std::fs::write(self.paths().ssh_known_hosts, lines.concat()).unwrap();
    }
    fn hop_login(&self, user: &str) -> String {
        format!("{user}@127.0.0.1:{}", self.net.ssh_port())
    }
    fn hop(&self, user: &str, keys: Vec<PathBuf>) -> SshHop {
        SshHop::new(
            "bastion",
            "127.0.0.1",
            self.net.ssh_port(),
            user,
            keys,
            Duration::from_secs(15),
            true,
        )
    }
    fn keyed_hop(&self) -> SshHop {
        self.hop(SSH_KEY_USER, vec![self.net.client_key("ed25519")])
    }
    /// The connection's own resolution with `hops` set by hand.
    fn resolved(&self, hops: Vec<SshHop>) -> ResolvedSsh {
        let mut r = resolve_ssh(self.conn(), self.ws.dir(), self.env().home()).unwrap();
        r.jumps = hops;
        r
    }
    async fn open(&self, r: &ResolvedSsh, s: &SshSecrets) -> Result<SshChainCheck, ConnectError> {
        SshChainCheck::open(self.conn(), r, &self.env(), s).await
    }
}

async fn settles(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done().await {
        assert!(Instant::now() < deadline, "{what} never happened");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Runs one SSLRequest through `link` and asserts Postgres answered `S`.
async fn answers(c: &Chain, link: &SshChainCheck, what: &str) {
    let reply = link
        .exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    assert_eq!(reply.first(), Some(&b'S'), "{what}: {reply:?}");
}

/// Every `flag` in `message` is the jump-host form `flag --jump 1`.
fn only_jump_forms(message: &str, flag: &str) -> bool {
    message.matches(flag).count() == message.matches(&format!("{flag} --jump 1")).count()
}

#[tokio::test]
async fn two_trusted_hops_carry_bytes_to_the_database() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let link = c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
        .unwrap();
    let reply = link
        .exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    assert_eq!(
        reply.first(),
        Some(&b'S'),
        "Postgres answered through both hops: {reply:?}"
    );
    assert_eq!(
        c.inner.ssh_sessions().await,
        1,
        "one session on the inner sshd"
    );
}

#[tokio::test]
async fn dropping_the_chain_closes_every_session() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let link = c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
        .unwrap();
    link.exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    drop(link);
    settles("the inner session closes", async || {
        c.inner.ssh_sessions().await == 0
    })
    .await;
    settles("the bastion session closes", async || {
        c.net.ssh_sessions().await == 0
    })
    .await;
}

#[tokio::test]
async fn an_unknown_first_hop_key_names_the_hop_and_goes_no_further() {
    let c = chain(TARGET, "").await;
    match c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
    {
        Err(ConnectError::SshHostKeyUnknown { host, port, key }) => {
            assert_eq!(
                (host.as_str(), port),
                ("127.0.0.1", c.net.ssh_port()),
                "the jump host"
            );
            assert_eq!(
                key.fingerprint(),
                c.net.fingerprint(),
                "the jump host's key"
            );
            assert!(
                key.via().is_empty(),
                "the first hop is reached directly: {:?}",
                key.via()
            );
        }
        other => panic!("expected the jump host's unknown key: {other:?}"),
    }
    assert_eq!(
        c.inner.ssh_sessions().await,
        0,
        "the inner sshd is never contacted"
    );
    assert!(!c.paths().ssh_known_hosts.exists(), "nothing is trusted");
}

#[tokio::test]
async fn a_changed_first_hop_key_is_refused() {
    let c = chain(TARGET, "").await;
    c.trust(&[
        format!("[127.0.0.1]:{} {OTHER_KEY}\n", c.net.ssh_port()),
        c.inner_line(),
    ]);
    match c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
    {
        Err(ConnectError::SshHostKeyChanged {
            host,
            port,
            fingerprint,
            ..
        }) => {
            assert_eq!(
                (host.as_str(), port),
                ("127.0.0.1", c.net.ssh_port()),
                "the jump host"
            );
            assert_eq!(fingerprint, c.net.fingerprint(), "the presented key");
        }
        other => panic!("expected a changed key: {other:?}"),
    }
    assert_eq!(
        c.inner.ssh_sessions().await,
        0,
        "the inner sshd is never contacted"
    );
}

#[tokio::test]
async fn after_trusting_the_jump_host_the_final_unknown_key_names_its_route() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line()]);
    let e = c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
        .unwrap_err();
    let ConnectError::SshHostKeyUnknown { host, port, key } = &e else {
        panic!("expected the final host's unknown key: {e:?}");
    };
    assert_eq!(
        (host.as_str(), *port),
        (c.inner.alias(), 22),
        "the final SSH server"
    );
    assert_eq!(
        key.fingerprint(),
        c.inner.fingerprint(),
        "the inner sshd's own key"
    );
    assert_eq!(
        key.via(),
        [c.hop_login(SSH_KEY_USER)],
        "reached through the jump host"
    );
    let shown = format!("reached through {}", c.hop_login(SSH_KEY_USER));
    assert!(
        e.to_string().contains(&shown),
        "the message names the route: {e}"
    );
}

#[tokio::test]
async fn the_final_password_is_never_offered_to_a_jump_host() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    // The stored password is right for `tunnel` on the jump host too: only withholding it fails.
    let r = c.resolved(vec![c.hop(SSH_USER, Vec::new())]);
    match c.open(&r, &password(SSH_PASSWORD)).await {
        Err(ConnectError::SshAuth { message, .. }) => {
            let who = format!(
                "could not sign in as {} (jump host 1 of 1)",
                c.hop_login(SSH_USER)
            );
            assert!(message.contains(&who), "names the hop: {message}");
            let missing = format!("password: not stored for {}", c.hop_login(SSH_USER));
            assert!(
                message.contains(&missing),
                "the hop's own slot is empty: {message}"
            );
            assert!(
                message.contains("`dbento secret set --ssh-password --jump 1 pg`"),
                "points at the hop's slot: {message}"
            );
            assert!(
                only_jump_forms(&message, "--ssh-password"),
                "never the target's flag: {message}"
            );
            assert!(
                !message.contains("--ssh-key-passphrase"),
                "no key, no passphrase hint: {message}"
            );
            assert!(
                message.contains("ssh-agent"),
                "points at the agent: {message}"
            );
        }
        other => panic!("expected the hop's sign-in to fail: {other:?}"),
    }
    assert_eq!(
        c.inner.ssh_sessions().await,
        0,
        "the inner sshd is never contacted"
    );
}

#[tokio::test]
async fn the_shared_passphrase_opens_a_hop_key_and_a_wrong_one_points_at_the_hops_slot() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = c.resolved(vec![
        c.hop(SSH_KEY_USER, vec![c.net.client_key("ed25519_enc")]),
    ]);
    match c.open(&r, &passphrase("wrong")).await {
        Err(ConnectError::SshAuth { message, .. }) => {
            assert!(
                message.contains("unreadable with the stored passphrase"),
                "{message}"
            );
            assert!(
                message.contains("(jump host 1 of 1)"),
                "names the hop: {message}"
            );
            assert!(
                message.contains("`dbento secret set --ssh-key-passphrase --jump 1 pg`"),
                "points at the hop's passphrase slot: {message}"
            );
            for flag in ["--ssh-password", "--ssh-key-passphrase"] {
                assert!(
                    only_jump_forms(&message, flag),
                    "never the target's {flag}: {message}"
                );
            }
        }
        other => panic!("expected the hop key to stay locked: {other:?}"),
    }
    let mut both = passphrase(SSH_KEY_PASSPHRASE);
    both.password = Some(Secret::new(SSH_PASSWORD));
    let link = c.open(&r, &both).await.unwrap();
    let reply = link
        .exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    assert_eq!(
        reply.first(),
        Some(&b'S'),
        "one passphrase slot opened the hop key: {reply:?}"
    );
}

#[tokio::test]
async fn a_hops_passphrase_variable_opens_its_key_past_a_wrong_shared_one() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = c.resolved(vec![
        c.hop(SSH_KEY_USER, vec![c.net.client_key("ed25519_enc")]),
    ]);
    let store = MemoryStore::new();
    let target_key = SecretKey::ssh_password_for(&c.ws, c.conn(), &r.login());
    store.set(&target_key, &Secret::new(SSH_PASSWORD)).unwrap();
    // The connection's own passphrase is wrong; only the hop's variable can unlock its key.
    let env = |name: &str| match name {
        "DBENTO_SSH_KEY_PASSPHRASE_PG" => Some("wrong".to_owned()),
        "DBENTO_SSH_JUMP_KEY_PASSPHRASE_BASTION" => Some(SSH_KEY_PASSPHRASE.to_owned()),
        _ => None,
    };
    let s =
        resolve_ssh_secrets(&c.ws, c.conn(), &r, &store, &env, &MemoryEnvTargets::new()).unwrap();
    let link = c.open(&r, &s).await.unwrap();
    answers(&c, &link, "the hop's variable opened its key").await;
}

#[tokio::test]
async fn a_hop_ignores_the_connections_auth_and_identity_file() {
    // The target pins key auth with a key the server rejects; the hop must not inherit either.
    let stranger = "host = \"{INNER}\"\nport = 22\nuser = \"keyed\"\nauth = \"key\"\nidentity_file = \"{STRANGER}\"\n";
    let c = chain(stranger, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    match c
        .open(&c.resolved(vec![c.keyed_hop()]), &SshSecrets::default())
        .await
    {
        Err(ConnectError::SshAuth { message, .. }) => {
            let target = format!("could not sign in as keyed@{}:22", c.inner.alias());
            assert!(
                message.contains(&target),
                "the hop signed in with its own key: {message}"
            );
            assert!(
                !message.contains("(jump host"),
                "the failure is the target's: {message}"
            );
        }
        other => panic!("expected only the target's stranger key to fail: {other:?}"),
    }
}

#[tokio::test]
async fn a_middle_hop_that_dies_fails_the_next_exchange() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let link = c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
        .unwrap();
    link.exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    c.net.kill_ssh_sessions().await;
    let killed = Instant::now();
    settles("the chain reports the dead hop", async || {
        link.exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
            .await
            .is_err()
    })
    .await;
    assert!(
        killed.elapsed() < Duration::from_secs(31),
        "noticed within about 30 s: {:?}",
        killed.elapsed()
    );
}

#[tokio::test]
async fn a_jump_host_that_cannot_reach_the_next_hop_names_both() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line()]);
    // The inner sshd's network alias on a closed port: refused inside the network, no DNS leaves it.
    let mut r = c.resolved(vec![c.keyed_hop()]);
    r.port = 2;
    let next = format!("{}:2", c.inner.alias());
    match c.open(&r, &password(SSH_PASSWORD)).await {
        Err(ConnectError::SshConnect {
            address, message, ..
        }) => {
            assert_eq!(address, next, "the hop that could not be reached");
            let says = format!(
                "jump host {} would not open a channel to {next}",
                c.hop_login(SSH_KEY_USER)
            );
            assert!(message.contains(&says), "{message}");
        }
        other => panic!("expected a refused channel: {other:?}"),
    }
}

#[tokio::test]
async fn a_closed_first_hop_is_named_as_jump_host_1_of_1() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let text = "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.pg.ssh]\nhost = \"inner.internal\"\nuser = \"u\"\nauth = \"password\"\n";
    let ws = Workspace::from_text(
        PathBuf::from("/w"),
        std::path::Path::new("/w/dbento.toml"),
        text,
    )
    .unwrap();
    let (home, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let env = SshEnv::new(
        SshHome::new(home.path(), "tester"),
        StatePaths::in_dir(state.path()).ssh_known_hosts,
    );
    let conn = ws.declared("pg").unwrap();
    let mut r = resolve_ssh(conn, ws.dir(), env.home()).unwrap();
    r.jumps = vec![SshHop::new(
        "b",
        "127.0.0.1",
        closed,
        "u",
        Vec::new(),
        Duration::from_secs(5),
        true,
    )];
    match SshChainCheck::open(conn, &r, &env, &password("x")).await {
        Err(ConnectError::SshConnect {
            address, message, ..
        }) => {
            assert_eq!(
                address,
                format!("127.0.0.1:{closed}"),
                "the jump host's address"
            );
            assert!(message.contains("jump host 1 of 1"), "{message}");
        }
        other => panic!("expected the jump host to be unreachable: {other:?}"),
    }
}

/// Measures how long a stalled (paused, not closed) jump host takes to surface; run once with
/// `--ignored` and record the time.
#[tokio::test]
#[ignore = "measurement: time for a stalled jump host to surface"]
async fn a_stalled_jump_host_is_noticed_by_keepalive() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let link = c
        .open(&c.resolved(vec![c.keyed_hop()]), &password(SSH_PASSWORD))
        .await
        .unwrap();
    c.net.pause_sshd().await;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(300);
    while link
        .exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .is_ok()
    {
        assert!(Instant::now() < deadline, "no error within 300 s");
    }
    eprintln!("stalled jump host surfaced after {:?}", start.elapsed());
    c.net.unpause_sshd().await;
}

const CHAIN_CONFIG: &str = "Host inner\n  HostName {INNER}\n  User tunnel\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {PORT}\n  User keyed\n  IdentityFile {KEY}\n";

#[tokio::test]
async fn a_session_runs_through_two_hops_from_the_parsers_config() {
    let c = chain("host = \"inner\"\nauth = \"password\"\n", CHAIN_CONFIG).await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = resolve_ssh(c.conn(), c.ws.dir(), c.env().home()).unwrap();
    assert_eq!(
        r.jumps.iter().map(SshHop::login).collect::<Vec<_>>(),
        [c.hop_login(SSH_KEY_USER)],
        "one hop"
    );
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(c.env());
    opts.ssh_secrets = password(SSH_PASSWORD);
    let mut s = connect(
        &c.ws,
        c.conn(),
        Some(Secret::new(c.net.pg().password())),
        opts,
    )
    .await
    .unwrap();
    assert_eq!(
        scalar(&mut s, "SELECT 41 + 1").await,
        "42",
        "a query through both hops"
    );
    drop(s);
    settles("the chain closes with the session", async || {
        c.inner.ssh_sessions().await == 0
    })
    .await;
}

#[tokio::test]
async fn a_session_runs_through_two_hops_from_a_config_alias_via_ssh_g() {
    let Some(ssh) = crate::ssh_openssh_real::system_ssh() else {
        return;
    };
    let c = chain("host = \"inner\"\nauth = \"password\"\n", CHAIN_CONFIG).await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let home = SshHome::new(c.home.path(), "tester")
        .with_openssh(ssh, Some(c.home.path().join(".ssh/config")));
    let env = SshEnv::new(home, c.paths().ssh_known_hosts);
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(env);
    opts.ssh_secrets = password(SSH_PASSWORD);
    let mut s = connect(
        &c.ws,
        c.conn(),
        Some(Secret::new(c.net.pg().password())),
        opts,
    )
    .await
    .unwrap();
    assert_eq!(
        scalar(&mut s, "SELECT 41 + 1").await,
        "42",
        "a query through both hops, resolved by ssh -G"
    );
}

#[tokio::test]
async fn the_probe_walks_the_chain_to_the_first_untrusted_hop() {
    let c = chain("host = \"inner\"\nauth = \"password\"\n", CHAIN_CONFIG).await;
    let secrets = SshSecrets::default();
    let first = match probe_host_key(&c.ws, c.conn(), &c.env(), &secrets)
        .await
        .unwrap()
    {
        HostKeyStatus::Unknown(key) => key,
        other @ (HostKeyStatus::Trusted | HostKeyStatus::Changed { .. } | _) => {
            panic!("expected the jump host's key: {other:?}")
        }
    };
    assert_eq!(
        (first.host(), first.port(), first.fingerprint()),
        (
            "127.0.0.1",
            c.net.ssh_port(),
            c.net.fingerprint().to_owned()
        ),
        "the jump host first"
    );
    assert!(
        !c.paths().ssh_known_hosts.exists(),
        "a probe trusts nothing"
    );
    trust_host_key(&c.paths(), &first).unwrap();
    let second = match probe_host_key(&c.ws, c.conn(), &c.env(), &secrets)
        .await
        .unwrap()
    {
        HostKeyStatus::Unknown(key) => key,
        other @ (HostKeyStatus::Trusted | HostKeyStatus::Changed { .. } | _) => {
            panic!("expected the final host's key: {other:?}")
        }
    };
    assert_eq!(
        (second.host(), second.fingerprint()),
        (c.inner.alias(), c.inner.fingerprint().to_owned()),
        "then the final host"
    );
    assert_eq!(second.via(), [c.hop_login(SSH_KEY_USER)], "with its route");
    trust_host_key(&c.paths(), &second).unwrap();
    let status = probe_host_key(&c.ws, c.conn(), &c.env(), &secrets)
        .await
        .unwrap();
    assert_eq!(status, HostKeyStatus::Trusted, "every hop trusted");
    assert_eq!(
        std::fs::read_dir(c.home.path().join(".ssh"))
            .unwrap()
            .count(),
        1,
        "~/.ssh holds only the config"
    );
}

/// Opens a channel on `link` with the bastion frozen, thawing it before the caller asserts.
/// Returns the outcome and how long it took; a hang past 30 s is reported as `None`.
async fn exchange_while_paused(
    c: &Chain,
    link: &SshChainCheck,
) -> (Option<Result<Vec<u8>, ConnectError>>, Duration) {
    c.net.pause_sshd().await;
    let start = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        link.exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST),
    )
    .await
    .ok();
    let took = start.elapsed();
    c.net.unpause_sshd().await;
    (out, took)
}

#[tokio::test]
async fn a_stalled_jump_host_fails_a_channel_open_within_the_connect_timeout() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let mut r = c.resolved(vec![c.keyed_hop()]);
    r.connect_timeout = Duration::from_secs(4);
    let link = c.open(&r, &password(SSH_PASSWORD)).await.unwrap();
    link.exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    let (out, took) = exchange_while_paused(&c, &link).await;
    match out {
        Some(Err(ConnectError::SshTunnel { message, .. })) => {
            assert!(message.contains("no answer within 4 s"), "{message}");
            let hop = c.hop_login(SSH_KEY_USER);
            assert!(
                message.contains(&format!("via {hop}")),
                "names the route: {message}"
            );
        }
        other => panic!("expected the channel open to time out, after {took:?}: {other:?}"),
    }
    assert!(took < Duration::from_secs(12), "gave up near 4 s: {took:?}");
}

#[tokio::test]
async fn a_stalled_direct_ssh_server_fails_a_channel_open_within_the_connect_timeout() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line()]);
    // The bastion itself as the only SSH server, signing in as the password user.
    let mut r = c.resolved(Vec::new());
    r.host_name = "127.0.0.1".to_owned();
    r.port = c.net.ssh_port();
    r.connect_timeout = Duration::from_secs(4);
    let link = c.open(&r, &password(SSH_PASSWORD)).await.unwrap();
    link.exchange(c.net.db_host(), c.net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    let (out, took) = exchange_while_paused(&c, &link).await;
    match out {
        Some(Err(ConnectError::SshTunnel { message, .. })) => {
            assert!(message.contains("no answer within 4 s"), "{message}");
            assert!(
                !message.contains("via "),
                "no jump hosts to name: {message}"
            );
        }
        other => panic!("expected the channel open to time out, after {took:?}: {other:?}"),
    }
    assert!(took < Duration::from_secs(12), "gave up near 4 s: {took:?}");
}

#[tokio::test]
async fn a_hop_signs_in_with_the_password_stored_for_its_login() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = c.resolved(vec![c.hop(SSH_USER, Vec::new())]);
    let store = MemoryStore::new();
    let hop_key = SecretKey::ssh_jump_password_for(&c.ws, c.conn(), &c.hop_login(SSH_USER));
    store.set(&hop_key, &Secret::new(SSH_PASSWORD)).unwrap();
    let target_key = SecretKey::ssh_password_for(&c.ws, c.conn(), &r.login());
    store.set(&target_key, &Secret::new(SSH_PASSWORD)).unwrap();
    let s = resolve_ssh_secrets(
        &c.ws,
        c.conn(),
        &r,
        &store,
        &|_: &str| None,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    let link = c.open(&r, &s).await.unwrap();
    answers(&c, &link, "the hop signed in by password").await;
}

#[tokio::test]
async fn a_password_in_the_targets_slot_or_for_another_login_never_reaches_the_hop() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = c.resolved(vec![c.hop(SSH_USER, Vec::new())]);
    let hop = c.hop_login(SSH_USER);
    let target_slot = MemoryStore::new();
    target_slot
        .set(
            &SecretKey::ssh_password_for(&c.ws, c.conn(), &hop),
            &Secret::new(SSH_PASSWORD),
        )
        .unwrap();
    let other_login = MemoryStore::new();
    let nofwd = c.hop_login(SSH_NOFWD_USER);
    other_login
        .set(
            &SecretKey::ssh_jump_password_for(&c.ws, c.conn(), &nofwd),
            &Secret::new(SSH_PASSWORD),
        )
        .unwrap();
    for (what, store) in [
        ("the target's slot", target_slot),
        ("another login", other_login),
    ] {
        let s = resolve_ssh_secrets(
            &c.ws,
            c.conn(),
            &r,
            &store,
            &|_: &str| None,
            &MemoryEnvTargets::new(),
        )
        .unwrap();
        match c.open(&r, &s).await {
            Err(ConnectError::SshAuth { message, .. }) => assert!(
                message.contains(&format!("password: not stored for {hop}")),
                "{what}: {message}"
            ),
            other => panic!("{what}: expected the hop's sign-in to fail: {other:?}"),
        }
    }
    assert_eq!(
        c.inner.ssh_sessions().await,
        0,
        "the inner sshd is never contacted"
    );
}

#[tokio::test]
async fn a_hops_own_passphrase_is_tried_before_the_shared_one() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = c.resolved(vec![
        c.hop(SSH_KEY_USER, vec![c.net.client_key("ed25519_enc")]),
    ]);
    let login = c.hop_login(SSH_KEY_USER);
    let own = password(SSH_PASSWORD).with_hop(&login, None, Some(Secret::new(SSH_KEY_PASSPHRASE)));
    let mut wrong_shared = password(SSH_PASSWORD);
    wrong_shared.key_passphrase = Some(Secret::new("wrong"));
    let wrong_shared = wrong_shared.with_hop(&login, None, Some(Secret::new(SSH_KEY_PASSPHRASE)));
    let mut wrong_own =
        passphrase(SSH_KEY_PASSPHRASE).with_hop(&login, None, Some(Secret::new("wrong")));
    wrong_own.password = Some(Secret::new(SSH_PASSWORD));
    for (what, s) in [
        ("its own alone", own),
        ("a wrong shared one, the right own one", wrong_shared),
        ("a wrong own one, the right shared one", wrong_own),
    ] {
        let link = c
            .open(&r, &s)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e:?}"));
        answers(&c, &link, what).await;
    }
}

#[tokio::test]
async fn a_hop_known_to_refuse_passwords_gets_no_password_hint() {
    let c = chain(TARGET, "").await;
    c.trust(&[c.bastion_line(), c.inner_line()]);
    let r = c.resolved(vec![
        c.hop(SSH_KEY_USER, vec![c.net.client_key("stranger1")]),
    ]);
    match c.open(&r, &password(SSH_PASSWORD)).await {
        Err(ConnectError::SshAuth { message, .. }) => {
            assert!(message.contains("(jump host 1 of 1)"), "{message}");
            assert!(
                message.contains("The server accepts publickey"),
                "methods known: {message}"
            );
            assert!(!message.contains("password: not stored"), "{message}");
            assert!(!message.contains("--ssh-password"), "{message}");
            assert!(
                !message.contains("--ssh-key-passphrase"),
                "an unencrypted key: {message}"
            );
        }
        other => panic!("expected the stranger key to be refused: {other:?}"),
    }
}
