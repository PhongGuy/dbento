//! `dbento ssh trust|forget` and queries through the sshd fixture, with a temporary SSH
//! home (also `HOME`) and state folder, the keychain off and no agent.
use crate::common::{dbento, write_tree};
use dbento_testkit::{
    ConnectProxy, InnerSshd, KBD_OTP_USER, SECRET_VAR, SSH_KEY_USER, SSH_PASSWORD, SSH_USER,
    SshNet, kbd_sshd_on, ssh_net, sshd_on,
};
use std::net::{IpAddr, Ipv4Addr};
use std::process::Output;
use tempfile::TempDir;

const B: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5";

struct Cli {
    ws: TempDir,
    home: TempDir,
    state: TempDir,
}

fn cli(net: &SshNet) -> Cli {
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{SSH_USER}\"\nauth = \"password\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        net.ssh_port()
    );
    let home = TempDir::new().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    Cli {
        ws: write_tree(&[("dbento.toml", toml.as_str())]),
        home,
        state: TempDir::new().unwrap(),
    }
}

fn dbento_ssh(c: &Cli, net: &SshNet, args: &[&str], stdin: &str, tty: bool) -> Output {
    dbento_ssh_with(c, net, args, stdin, tty, &[])
}

/// [`dbento_ssh`] with `extra` environment variables set on top.
fn dbento_ssh_with(
    c: &Cli,
    net: &SshNet,
    args: &[&str],
    stdin: &str,
    tty: bool,
    extra: &[(&str, &str)],
) -> Output {
    let mut cmd = dbento();
    cmd.envs(extra.iter().copied());
    cmd.current_dir(c.ws.path())
        .env("DBENTO_TEST_SSH_HOME", c.home.path())
        .env("HOME", c.home.path())
        .env("DBENTO_STATE_DIR", c.state.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env(SECRET_VAR, net.pg().password())
        .env(dbento_core::ssh_password_env_var("pg"), SSH_PASSWORD)
        .env_remove("SSH_AUTH_SOCK");
    if tty {
        cmd.env("DBENTO_TEST_ASSUME_TTY", "1");
    }
    cmd.args(args).write_stdin(stdin).output().unwrap()
}

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn known(c: &Cli) -> String {
    std::fs::read_to_string(c.state.path().join("ssh_known_hosts")).unwrap_or_default()
}

#[tokio::test]
async fn an_unknown_key_stops_a_query_with_its_fingerprint_and_the_trust_command() {
    let net = ssh_net().await;
    let c = cli(&net);
    let out = dbento_ssh(&c, &net, &["query", "pg", "SELECT 1"], "", false);
    assert_eq!(out.status.code(), Some(3), "{}", err(&out));
    // The Postgres secret is supplied, and the hint still comes.
    let hint = format!(
        "hint: check {} with the server's admin, then run `dbento ssh trust pg`",
        net.fingerprint()
    );
    assert!(err(&out).contains(&hint), "{}", err(&out));
    assert_eq!(known(&c), "");
}

#[tokio::test]
async fn trust_needs_a_matching_fingerprint_without_a_terminal_then_queries_run() {
    let net = ssh_net().await;
    let c = cli(&net);
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "", false);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        err(&out).contains(net.fingerprint()) && err(&out).contains("--fingerprint"),
        "{}",
        err(&out)
    );
    let out = dbento_ssh(
        &c,
        &net,
        &["ssh", "trust", "pg", "--fingerprint", "SHA256:AAAA"],
        "",
        false,
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(err(&out).contains("does not match"), "{}", err(&out));
    assert_eq!(known(&c), "");
    let args = ["ssh", "trust", "pg", "--fingerprint", net.fingerprint()];
    let out = dbento_ssh(&c, &net, &args, "", false);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert_eq!(
        known(&c),
        format!("[127.0.0.1]:{} {}\n", net.ssh_port(), net.host_key())
    );
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "", false);
    assert_eq!(out.status.code(), Some(0));
    assert!(err(&out).contains("already trusted"), "{}", err(&out));
    let out = dbento_ssh(
        &c,
        &net,
        &["query", "pg", "SELECT 1", "--format", "json"],
        "",
        false,
    );
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["statements"][0]["rows"], serde_json::json!([["1"]]));
}

#[tokio::test]
async fn a_terminal_answer_trusts_or_declines() {
    let net = ssh_net().await;
    let c = cli(&net);
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "n\n", true);
    assert_eq!(out.status.code(), Some(2), "{}", err(&out));
    assert_eq!(known(&c), "");
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "y\n", true);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(known(&c).contains(net.host_key()));
}

#[tokio::test]
async fn forget_and_a_changed_key_point_at_the_right_remedy() {
    let net = ssh_net().await;
    let c = cli(&net);
    let id = format!("[127.0.0.1]:{}", net.ssh_port());
    std::fs::write(
        c.state.path().join("ssh_known_hosts"),
        format!("{id} {B}\n"),
    )
    .unwrap();
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "y\n", true);
    assert_eq!(out.status.code(), Some(3));
    let hint = format!(
        "hint: if the key was rotated, check {} with the server's admin, run `dbento ssh forget pg`, then `dbento ssh trust pg`",
        net.fingerprint()
    );
    assert!(err(&out).contains(&hint), "{}", err(&out));
    assert_eq!(known(&c), format!("{id} {B}\n"), "a refusal stores nothing");
    let out = dbento_ssh(&c, &net, &["ssh", "forget", "pg"], "", false);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(err(&out).contains("removed 1"), "{}", err(&out));
    let out = dbento_ssh(&c, &net, &["ssh", "forget", "pg"], "", false);
    assert!(err(&out).contains("no stored key"), "{}", err(&out));
    std::fs::write(
        c.home.path().join(".ssh/known_hosts"),
        format!("{id} {}\n", net.host_key()),
    )
    .unwrap();
    let out = dbento_ssh(&c, &net, &["ssh", "forget", "pg"], "", false);
    assert!(
        err(&out).contains(&format!("ssh-keygen -R '{id}'")),
        "{}",
        err(&out)
    );
}

#[tokio::test]
async fn trust_stores_nothing_over_any_refusal_and_names_its_remedy() {
    let net = ssh_net().await;
    let c = cli(&net);
    let (id, fp, key) = (
        format!("[127.0.0.1]:{}", net.ssh_port()),
        net.fingerprint(),
        net.host_key(),
    );
    let own = c.state.path().join("ssh_known_hosts");
    let cases = [
        (
            format!("{id} {B}\n"),
            String::new(),
            format!(
                "hint: if the key was rotated, check {fp} with the server's admin, run ssh-keygen -R '{id}', then `dbento ssh trust pg`"
            ),
        ),
        (
            format!("@revoked * {key}\n"),
            format!("{id} {key}\n"),
            "hint: a revoked key is never trusted; ask the server's admin why it was revoked"
                .to_owned(),
        ),
        (
            String::new(),
            format!("{id} ssh-ed25519 !!!\n"),
            format!(
                "hint: fix or delete line 1 of {}, then run `dbento ssh trust pg`",
                own.display()
            ),
        ),
    ];
    for (user, mine, hint) in cases {
        std::fs::write(c.home.path().join(".ssh/known_hosts"), &user).unwrap();
        std::fs::write(&own, &mine).unwrap();
        let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "y\n", true);
        assert_eq!(out.status.code(), Some(3), "{}", err(&out));
        assert!(
            err(&out).contains(&format!("({fp})")) && err(&out).contains("; refusing"),
            "{}",
            err(&out)
        );
        assert!(err(&out).contains(&hint), "{}", err(&out));
        assert!(!err(&out).contains("forget"), "{}", err(&out));
        assert_eq!(known(&c), mine, "a refusal stores nothing");
    }
}

/// `pg` routed through the fixture to a second sshd by the stand-in home's `.ssh/config`.
fn jump_cli(net: &SshNet, inner: &InnerSshd, hop_key: &str) -> Cli {
    let c = cli(net);
    let toml = std::fs::read_to_string(c.ws.path().join("dbento.toml")).unwrap();
    let head = toml.split("[connections.pg.ssh]\n").next().unwrap();
    let table = "[connections.pg.ssh]\nhost = \"inner\"\nauth = \"password\"\n";
    std::fs::write(c.ws.path().join("dbento.toml"), format!("{head}{table}")).unwrap();
    let config = format!(
        "Host inner\n  HostName {}\n  User {SSH_USER}\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_KEY_USER}\n  IdentityFile {}\n",
        inner.alias(),
        net.ssh_port(),
        net.client_key(hop_key).display()
    );
    std::fs::write(c.home.path().join(".ssh/config"), config).unwrap();
    c
}

#[tokio::test]
async fn trust_takes_one_fingerprint_per_hop_without_a_terminal() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let c = jump_cli(&net, &inner, "ed25519");
    let bastion = format!("127.0.0.1:{}", net.ssh_port());
    let route = format!(
        "reached through {SSH_KEY_USER}@127.0.0.1:{}",
        net.ssh_port()
    );
    let out = dbento_ssh(
        &c,
        &net,
        &["ssh", "trust", "pg", "--fingerprint", inner.fingerprint()],
        "",
        false,
    );
    assert_eq!(out.status.code(), Some(3), "{}", err(&out));
    assert!(
        err(&out).contains("does not match")
            && err(&out).contains(&bastion)
            && err(&out).contains(net.fingerprint()),
        "names the key it met: {}",
        err(&out)
    );
    assert_eq!(known(&c), "", "nothing trusted");
    let out = dbento_ssh(
        &c,
        &net,
        &["ssh", "trust", "pg", "--fingerprint", net.fingerprint()],
        "",
        false,
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "the next hop still needs its own: {}",
        err(&out)
    );
    assert!(
        err(&out).contains(inner.fingerprint())
            && err(&out).contains(&route)
            && err(&out).contains("--fingerprint"),
        "{}",
        err(&out)
    );
    assert_eq!(
        known(&c),
        format!("[127.0.0.1]:{} {}\n", net.ssh_port(), net.host_key()),
        "the jump host only"
    );
    let out = dbento_ssh(
        &c,
        &net,
        &["ssh", "trust", "pg", "--fingerprint", inner.fingerprint()],
        "",
        false,
    );
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert!(
        known(&c).contains(&format!("{} {}", inner.alias(), inner.host_key())),
        "{}",
        known(&c)
    );
    let out = dbento_ssh(
        &c,
        &net,
        &["query", "pg", "SELECT 1", "--format", "json"],
        "",
        false,
    );
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        doc["statements"][0]["rows"],
        serde_json::json!([["1"]]),
        "a query through both hops"
    );
}

#[tokio::test]
async fn a_terminal_confirms_each_hop_in_turn() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let c = jump_cli(&net, &inner, "ed25519");
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "y\ny\n", true);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    let route = format!(
        "reached through {SSH_KEY_USER}@127.0.0.1:{}",
        net.ssh_port()
    );
    assert!(
        err(&out).contains(net.fingerprint())
            && err(&out).contains(inner.fingerprint())
            && err(&out).contains(&route),
        "{}",
        err(&out)
    );
    assert_eq!(
        known(&c).lines().count(),
        2,
        "both keys stored: {}",
        known(&c)
    );
}

#[tokio::test]
async fn a_jump_hosts_failed_sign_in_names_no_secret_flag_and_a_changed_hop_key_names_its_line() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let c = jump_cli(&net, &inner, "stranger1");
    let lines = format!(
        "[127.0.0.1]:{} {}\n{} {}\n",
        net.ssh_port(),
        net.host_key(),
        inner.alias(),
        inner.host_key()
    );
    std::fs::write(c.state.path().join("ssh_known_hosts"), lines).unwrap();
    let out = dbento_ssh(&c, &net, &["query", "pg", "SELECT 1"], "", false);
    assert_ne!(out.status.code(), Some(0), "{}", err(&out));
    assert!(err(&out).contains("(jump host 1 of 1)"), "{}", err(&out));
    for flag in ["--ssh-password", "--ssh-key-passphrase"] {
        assert!(
            !err(&out).contains(flag),
            "never points at the target's secrets: {}",
            err(&out)
        );
    }
    std::fs::write(
        c.state.path().join("ssh_known_hosts"),
        format!("[127.0.0.1]:{} {B}\n", net.ssh_port()),
    )
    .unwrap();
    let out = dbento_ssh(&c, &net, &["ssh", "trust", "pg"], "", false);
    assert_ne!(out.status.code(), Some(0), "{}", err(&out));
    assert!(
        err(&out).contains("line 1 of") && !err(&out).contains("dbento ssh forget"),
        "forget clears only the final host: {}",
        err(&out)
    );
}

#[tokio::test]
async fn a_given_fingerprint_decides_one_key_even_at_a_terminal() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let c = jump_cli(&net, &inner, "ed25519");
    let args = ["ssh", "trust", "pg", "--fingerprint", net.fingerprint()];
    let out = dbento_ssh(&c, &net, &args, "y\n", true);
    assert_eq!(
        out.status.code(),
        Some(3),
        "the next key needs its own run: {}",
        err(&out)
    );
    assert!(
        err(&out).contains("one key per run") && !err(&out).contains("no terminal"),
        "says why, not that no terminal is attached: {}",
        err(&out)
    );
    assert!(
        err(&out).contains(inner.fingerprint()),
        "names the next key: {}",
        err(&out)
    );
    assert_eq!(
        known(&c).lines().count(),
        1,
        "the jump host only: {}",
        known(&c)
    );
}

#[tokio::test]
async fn a_direct_trust_never_reads_the_keychain() {
    let net = ssh_net().await;
    let c = cli(&net);
    let args = ["ssh", "trust", "pg", "--fingerprint", net.fingerprint()];
    let out = dbento_ssh_with(
        &c,
        &net,
        &args,
        "",
        false,
        &[("DBENTO_TEST_KEYCHAIN_FAILS", "1")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "no jump host needs a secret: {}",
        err(&out)
    );
    assert!(!err(&out).contains("keychain"), "{}", err(&out));
    assert_eq!(
        known(&c).lines().count(),
        1,
        "the key is stored: {}",
        known(&c)
    );
}

#[tokio::test]
async fn without_terminals_a_server_asking_questions_is_refused_with_where_to_go() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{KBD_OTP_USER}\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        kbd.ssh_port()
    );
    let home = TempDir::new().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let c = Cli {
        ws: write_tree(&[("dbento.toml", toml.as_str())]),
        home,
        state: TempDir::new().unwrap(),
    };
    std::fs::write(
        c.state.path().join("ssh_known_hosts"),
        format!("[127.0.0.1]:{} {}\n", kbd.ssh_port(), kbd.host_key()),
    )
    .unwrap();
    // `dbento_ssh` stores an SSH password (the main fixture's), so round one is answered from it
    // and round two, the code, needs a person. The test terminal seam is set and must not
    // count: stdin and stderr are pipes.
    let out = dbento_ssh(&c, &net, &["query", "pg", "SELECT 1"], "", true);
    assert_ne!(out.status.code(), Some(0), "{}", err(&out));
    assert!(
        err(&out).contains(
            "needs typed answers (keyboard-interactive) and nothing here can ask for them; run it in a terminal or open the connection in the Dbento app"
        ),
        "{}",
        err(&out)
    );
}

// The CLI runs as a blocking child, so the in-process proxy needs a thread of its own.
#[tokio::test(flavor = "multi_thread")]
async fn trust_reaches_the_ssh_server_through_the_proxy() {
    const PW: &str = "cli-ssh-proxy-Pw";
    let net = ssh_net().await;
    let proxy = ConnectProxy::start(
        Some(("alice", PW)),
        &[("bastion.invalid", IpAddr::V4(Ipv4Addr::LOCALHOST))],
    )
    .await;
    let c = cli(&net);
    let file = c.ws.path().join("dbento.toml");
    let toml = std::fs::read_to_string(&file).unwrap().replace(
        "[connections.pg.ssh]\nhost = \"127.0.0.1\"",
        "[connections.pg.ssh]\nhost = \"bastion.invalid\"",
    ) + &format!(
        "[connections.pg.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {}\nuser = \"alice\"\n",
        proxy.port()
    );
    std::fs::write(&file, toml).unwrap();
    let args = ["ssh", "trust", "pg", "--fingerprint", net.fingerprint()];
    let out = dbento_ssh(&c, &net, &args, "", false);
    assert_ne!(out.status.code(), Some(0), "no proxy password");
    assert!(
        err(&out).contains(&format!(
            "the proxy 127.0.0.1:{} refused the login",
            proxy.port()
        )),
        "{}",
        err(&out)
    );
    assert_eq!(known(&c), "");
    let pw = [("DBENTO_PROXY_PASSWORD_PG", PW)];
    let out = dbento_ssh_with(&c, &net, &args, "", false, &pw);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert_eq!(
        known(&c),
        format!("[bastion.invalid]:{} {}\n", net.ssh_port(), net.host_key())
    );
    let query = ["query", "pg", "SELECT 1", "--format", "json"];
    let out = dbento_ssh_with(&c, &net, &query, "", false, &pw);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    let want = format!("bastion.invalid:{}", net.ssh_port());
    let seen = proxy.targets();
    assert!(
        !seen.is_empty() && seen.iter().all(|t| *t == want),
        "{seen:?}"
    );
}
