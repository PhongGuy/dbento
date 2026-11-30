//! A tunnelled Postgres connection over MCP: an unknown host key is refused with its own
//! code and never trusted; once the user trusts it, the same call runs.
use crate::common::TestServer;
use dbento_core::{SshEnv, SshHome, StatePaths, ssh_password_env_var};
use dbento_testkit::{
    KBD_OTP_USER, SECRET_VAR, SSH_KEY_USER, SSH_PASSWORD, SSH_USER, kbd_sshd_on, ssh_net, sshd_on,
};
use serde_json::json;

#[tokio::test]
async fn an_unknown_host_key_is_refused_with_its_own_code_and_never_trusted() {
    let net = ssh_net().await;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let state = tempfile::tempdir().unwrap();
    let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
    let env = SshEnv::new(SshHome::new(home.path(), "tester"), known.clone());
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{SSH_USER}\"\nauth = \"password\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        net.ssh_port()
    );
    let (pg_pw, ssh_var) = (net.pg().password().to_owned(), ssh_password_env_var("pg"));
    let server = TestServer::start_with(&toml, move |o| {
        o.env_lookup(move |v| {
            if v == SECRET_VAR {
                Some(pg_pw.clone())
            } else if v == ssh_var {
                Some(SSH_PASSWORD.to_owned())
            } else {
                None
            }
        })
        .ssh_env(env)
    })
    .await;
    let call = json!({"connection": "pg", "sql": "SELECT 1"});
    let e = server.err("query", call.clone()).await;
    assert_eq!(e["code"], "ssh_host_key", "{e}");
    assert!(
        e["message"].as_str().unwrap().contains(net.fingerprint()),
        "{e}"
    );
    assert!(!known.exists(), "MCP never trusts a key");
    let text = e.to_string();
    for dir in [home.path(), state.path()] {
        assert!(!text.contains(&*dir.to_string_lossy()), "{text}");
    }
    std::fs::write(
        &known,
        format!("[127.0.0.1]:{} {}\n", net.ssh_port(), net.host_key()),
    )
    .unwrap();
    let r = server.ok("query", call).await;
    assert_eq!(r["rows"], json!([["1"]]));
}

#[tokio::test]
async fn an_unknown_jump_host_key_is_refused_naming_the_hop_and_never_trusted() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let config = format!(
        "Host inner\n  HostName {}\n  User {SSH_USER}\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_KEY_USER}\n  IdentityFile {}\n",
        inner.alias(),
        net.ssh_port(),
        net.client_key("ed25519").display()
    );
    std::fs::write(home.path().join(".ssh/config"), config).unwrap();
    let state = tempfile::tempdir().unwrap();
    let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
    let env = SshEnv::new(SshHome::new(home.path(), "tester"), known.clone());
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"inner\"\nauth = \"password\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user()
    );
    let (pg_pw, ssh_var) = (net.pg().password().to_owned(), ssh_password_env_var("pg"));
    let server = TestServer::start_with(&toml, move |o| {
        o.env_lookup(move |v| {
            if v == SECRET_VAR {
                Some(pg_pw.clone())
            } else if v == ssh_var {
                Some(SSH_PASSWORD.to_owned())
            } else {
                None
            }
        })
        .ssh_env(env)
    })
    .await;
    let call = json!({"connection": "pg", "sql": "SELECT 1"});
    let e = server.err("query", call.clone()).await;
    assert_eq!(e["code"], "ssh_host_key", "{e}");
    assert!(
        e["message"].as_str().unwrap().contains(net.fingerprint()),
        "the jump host first: {e}"
    );
    std::fs::write(
        &known,
        format!("[127.0.0.1]:{} {}\n", net.ssh_port(), net.host_key()),
    )
    .unwrap();
    let e = server.err("query", call.clone()).await;
    let message = e["message"].as_str().unwrap();
    let route = format!(
        "reached through {SSH_KEY_USER}@127.0.0.1:{}",
        net.ssh_port()
    );
    assert_eq!(e["code"], "ssh_host_key", "{e}");
    assert!(
        message.contains(inner.fingerprint()) && message.contains(&route),
        "names the hop and route: {e}"
    );
    let text = e.to_string();
    for dir in [home.path(), state.path()] {
        assert!(
            !text.contains(&*dir.to_string_lossy()),
            "no local path: {text}"
        );
    }
    assert!(
        !std::fs::read_to_string(&known)
            .unwrap()
            .contains(inner.alias()),
        "MCP never trusts a key"
    );
    std::fs::write(
        &known,
        format!(
            "[127.0.0.1]:{} {}\n{} {}\n",
            net.ssh_port(),
            net.host_key(),
            inner.alias(),
            inner.host_key()
        ),
    )
    .unwrap();
    let r = server.ok("query", call).await;
    assert_eq!(
        r["rows"],
        json!([["1"]]),
        "the user trusted both, so the call runs"
    );
}

#[tokio::test]
async fn a_jump_host_without_a_stored_password_is_named_and_nothing_prompts() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    // The bastion user signs in by password only, and nothing stores one for it.
    let config = format!(
        "Host inner\n  HostName {}\n  User {SSH_USER}\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_USER}\n",
        inner.alias(),
        net.ssh_port()
    );
    std::fs::write(home.path().join(".ssh/config"), config).unwrap();
    let state = tempfile::tempdir().unwrap();
    let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
    std::fs::write(
        &known,
        format!(
            "[127.0.0.1]:{} {}\n{} {}\n",
            net.ssh_port(),
            net.host_key(),
            inner.alias(),
            inner.host_key()
        ),
    )
    .unwrap();
    let env = SshEnv::new(SshHome::new(home.path(), "tester"), known);
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"inner\"\nauth = \"password\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user()
    );
    let (pg_pw, ssh_var) = (net.pg().password().to_owned(), ssh_password_env_var("pg"));
    let server = TestServer::start_with(&toml, move |o| {
        o.env_lookup(move |v| {
            if v == SECRET_VAR {
                Some(pg_pw.clone())
            } else if v == ssh_var {
                Some(SSH_PASSWORD.to_owned())
            } else {
                None
            }
        })
        .ssh_env(env)
    })
    .await;
    let e = server
        .err("query", json!({"connection": "pg", "sql": "SELECT 1"}))
        .await;
    assert_eq!(e["code"], "ssh", "{e}");
    let message = e["message"].as_str().unwrap();
    let hop = format!("{SSH_USER}@127.0.0.1:{} (jump host 1 of 1)", net.ssh_port());
    assert!(message.contains(&hop), "names the hop: {e}");
    let text = e.to_string();
    for dir in [home.path(), state.path()] {
        assert!(
            !text.contains(&*dir.to_string_lossy()),
            "no local path: {text}"
        );
    }
    assert_eq!(
        inner.ssh_sessions().await,
        0,
        "the inner sshd is never contacted"
    );
}

#[tokio::test]
async fn a_server_asking_questions_is_refused_and_never_prompted() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let state = tempfile::tempdir().unwrap();
    let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    std::fs::write(
        &known,
        format!("[127.0.0.1]:{} {}\n", kbd.ssh_port(), kbd.host_key()),
    )
    .unwrap();
    let env = SshEnv::new(SshHome::new(home.path(), "tester"), known);
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{KBD_OTP_USER}\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        kbd.ssh_port()
    );
    let pg_pw = net.pg().password().to_owned();
    let server = TestServer::start_with(&toml, move |o| {
        o.env_lookup(move |v| (v == SECRET_VAR).then(|| pg_pw.clone()))
            .ssh_env(env)
    })
    .await;
    let e = server
        .err("query", json!({"connection": "pg", "sql": "SELECT 1"}))
        .await;
    assert_eq!(e["code"], "ssh", "{e}");
    assert_eq!(
        e["message"],
        "this connection's SSH server asks for typed answers, such as a one-time code, which an AI client can never give; open it in the Dbento app"
    );
}
