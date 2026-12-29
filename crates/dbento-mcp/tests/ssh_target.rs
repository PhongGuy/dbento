//! An approval through an SSH tunnel is bound to the route the session really took.
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::common::{TestServer, text, unfence};
use dbento_core::{Decision, GrantState, SshEnv, SshHome, StatePaths};
use dbento_mcp::{ApprovedStep, McpOptions};
use dbento_testkit::{SECRET_VAR, SSH_KEY_USER, SshNet, ssh_net};
use rmcp::model::{CallToolResult, ServerResult};
use serde_json::{Value, json};
use tempfile::TempDir;

const DELETE: &str = "DELETE FROM route_t WHERE a = 1";

fn call() -> Value {
    json!({"connection": "pg", "sql": DELETE})
}

/// Postgres behind the bastion, reached through the alias `bastion` of a stand-in `~/.ssh/config`.
struct Tunnelled {
    server: TestServer,
    net: SshNet,
    home: TempDir,
    _state: TempDir,
}

impl Tunnelled {
    async fn start(configure: impl FnOnce(McpOptions) -> McpOptions) -> Tunnelled {
        let net = ssh_net().await;
        net.pg()
            .admin()
            .await
            .batch_execute("CREATE TABLE route_t(a int); INSERT INTO route_t VALUES (1), (2);")
            .await
            .unwrap();
        let (home, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
        let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
        std::fs::create_dir_all(known.parent().unwrap()).unwrap();
        // Both names reach the one bastion, so only the route tells them apart.
        let (port, key) = (net.ssh_port(), net.host_key());
        std::fs::write(
            &known,
            format!("[127.0.0.1]:{port} {key}\n[localhost]:{port} {key}\n"),
        )
        .unwrap();
        let env = SshEnv::new(SshHome::new(home.path(), "tester"), known);
        let toml = format!(
            "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"bastion\"\n",
            net.db_host(),
            net.db_port(),
            net.pg().database(),
            net.pg().user(),
        );
        let password = net.pg().password().to_owned();
        let server = TestServer::start_with(&toml, move |o| {
            configure(
                o.env_lookup(move |v| (v == SECRET_VAR).then(|| password.clone()))
                    .ssh_env(env),
            )
        })
        .await;
        let t = Tunnelled {
            server,
            net,
            home,
            _state: state,
        };
        t.route("127.0.0.1", "");
        t
    }

    fn config(&self) -> PathBuf {
        self.home.path().join(".ssh/config")
    }

    /// Points the alias at `host_name`, with `more` as further hosts.
    fn route(&self, host_name: &str, more: &str) {
        let text = format!(
            "Host bastion\n  HostName {host_name}\n  Port {}\n  User {SSH_KEY_USER}\n  IdentityFile {}\n{more}",
            self.net.ssh_port(),
            self.net.client_key("ed25519").display()
        );
        std::fs::write(self.config(), text).unwrap();
    }

    async fn rows(&self) -> Option<String> {
        self.net.pg().scalar("SELECT count(*) FROM route_t").await
    }
}

#[tokio::test]
async fn an_ssh_host_changed_after_the_approval_asks_again() {
    let t = Tunnelled::start(|o| o).await;
    let old = t.server.decided("pg", DELETE, Decision::Approve).await;
    t.route("localhost", "");
    let e = t.server.err("execute", call()).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let new = e["request_id"].as_str().unwrap().to_owned();
    assert_ne!(new, old);
    assert_eq!(t.rows().await.as_deref(), Some("2"), "the write ran");
    let shown = t.server.approvals().pending()[0]
        .target()
        .display()
        .to_owned();
    let route = format!(" through {SSH_KEY_USER}@localhost:{}", t.net.ssh_port());
    assert!(shown.ends_with(&route), "{shown}");
    // Asked once: the approval for the new route runs.
    t.server
        .approvals()
        .decide(&new, Decision::Approve)
        .unwrap();
    let out = t.server.ok("execute", call()).await;
    assert_eq!(out["rows_affected"], 1, "{out}");
}

#[tokio::test]
async fn an_unrelated_ssh_host_keeps_the_approval() {
    let t = Tunnelled::start(|o| o).await;
    t.server.decided("pg", DELETE, Decision::Approve).await;
    t.route("127.0.0.1", "Host other\n  HostName 192.0.2.1\n");
    let out = t.server.ok("execute", call()).await;
    assert_eq!(out["rows_affected"], 1, "{out}");
}

/// A waiting call approved once `change` was made, with its request's id and its answer.
async fn approved_while_waiting(
    change: impl FnOnce(&Tunnelled),
) -> (Tunnelled, String, CallToolResult) {
    let t = Tunnelled::start(|o| {
        o.approval_wait(Duration::from_secs(60))
            .approval_poll(Duration::from_millis(20))
    })
    .await;
    let handle = t.server.start_call("execute", call()).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let old = loop {
        if let Some(r) = t.server.approvals().pending().pop() {
            break r.id().to_owned();
        }
        assert!(Instant::now() < deadline, "the call filed no request");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    change(&t);
    t.server
        .approvals()
        .decide(&old, Decision::Approve)
        .unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(60), handle.await_response())
        .await
        .expect("the call ends")
        .expect("a response");
    let ServerResult::CallToolResult(r) = answer else {
        panic!("not a tool result");
    };
    (t, old, r)
}

/// `old`'s waiting call, and what `change` did while it waited: approved, it must fail.
async fn changed_while_waiting(change: impl FnOnce(&Tunnelled)) -> (Tunnelled, String, Value) {
    let (t, old, r) = approved_while_waiting(change).await;
    assert_eq!(r.is_error, Some(true), "it ran: {}", text(&r));
    let e = unfence(&text(&r)).1["error"].clone();
    assert_eq!(e["code"], "connection_changed", "{e}");
    assert_eq!(t.rows().await.as_deref(), Some("2"), "the write ran");
    (t, old, e)
}

#[tokio::test]
async fn an_unchanged_ssh_route_runs_the_waiting_call() {
    let (t, _, r) = approved_while_waiting(|_| {}).await;
    assert_ne!(r.is_error, Some(true), "failed: {}", text(&r));
    assert_eq!(t.rows().await.as_deref(), Some("1"));
}

/// Only the run's own session can tell a waiting call that the route changed, so the approval is
/// spent and a new request asks for the new route.
#[tokio::test]
async fn an_ssh_host_changed_while_a_call_waits_is_sent_nothing() {
    let (t, old, e) = changed_while_waiting(|t| t.route("localhost", "")).await;
    let new = e["request_id"].as_str().unwrap();
    assert_ne!(new, old);
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("is spent"), "{message}");
    assert_eq!(t.server.approvals().grant_state(&old), GrantState::NotRun);
    let pending = t.server.approvals().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id(), new);
}

/// The changed connection has a route no session has told yet, so there is nothing to file; the
/// retried call finds out and asks.
#[tokio::test]
async fn a_tunnelled_connection_edited_while_a_call_waits_asks_on_the_retry() {
    let (t, old, e) = changed_while_waiting(|t| {
        let toml = t.server.root().join("dbento.toml");
        let text = std::fs::read_to_string(&toml).unwrap();
        let edited = text.replace("tls = \"off\"", "tls = \"off\"\nstatement_timeout = \"5s\"");
        assert_ne!(edited, text);
        std::fs::write(&toml, edited).unwrap();
    })
    .await;
    assert_eq!(e["request_id"], Value::Null, "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("retry the identical call"), "{message}");
    assert!(t.server.approvals().pending().is_empty());
    assert_eq!(t.server.approvals().grant_state(&old), GrantState::Waiting);
}

/// Without its key the run cannot tell whether the route is the approved one.
#[tokio::test]
async fn a_key_the_run_cannot_read_sends_nothing() {
    let dir = Arc::new(OnceLock::<PathBuf>::new());
    let at = Arc::clone(&dir);
    let t = Tunnelled::start(move |o| {
        o.approved_step(move |step| {
            if step == ApprovedStep::Claimed {
                let key = at.get().expect("the folder is set").join("target.key");
                std::fs::remove_file(&key).unwrap();
                std::fs::create_dir(&key).unwrap();
            }
        })
    })
    .await;
    dir.set(t.server.approvals_dir()).unwrap();
    let old = t.server.decided("pg", DELETE, Decision::Approve).await;
    let e = t.server.err("execute", call()).await;
    assert_eq!(e["code"], "not_run", "{e}");
    assert_eq!(e["request_id"], old, "{e}");
    assert_eq!(t.rows().await.as_deref(), Some("2"), "the write ran");
    assert_eq!(t.server.approvals().grant_state(&old), GrantState::NotRun);
}
