//! A DynamoDB approval is bound to who signs. Its own binary: it points the process at temporary
//! AWS files, which the SDK reads from the environment.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::TestServer;
use dbento_core::Decision;
use serde_json::{Value, json};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DELETE: &str = "DELETE FROM \"h\" WHERE id = 'a'";
/// Another call, since the first one's unused approval stays live and would be found.
const OTHER: &str = "DELETE FROM \"h\" WHERE id = 'b'";

fn call(sql: &str) -> Value {
    json!({"connection": "dy", "sql": sql})
}

/// A stand-in for DynamoDB that accepts any signature.
async fn endpoint() -> MockServer {
    let server = MockServer::start().await;
    for (op, body) in [
        ("ListTables", json!({"TableNames": ["h"]})),
        ("ExecuteStatement", json!({"Items": []})),
    ] {
        Mock::given(method("POST"))
            .and(header("x-amz-target", format!("DynamoDB_20120810.{op}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.to_string(), "application/x-amz-json-1.0"),
            )
            .mount(&server)
            .await;
    }
    server
}

/// The access key id of each write the endpoint got, in order.
async fn writers(server: &MockServer) -> Vec<String> {
    let header = |r: &wiremock::Request, name: &str| {
        let value = r.headers.get(name).expect("the header");
        value.to_str().expect("text").to_owned()
    };
    server
        .received_requests()
        .await
        .expect("requests are recorded")
        .iter()
        .filter(|r| header(r, "x-amz-target").ends_with(".ExecuteStatement"))
        .map(|r| {
            let auth = header(r, "authorization");
            let (_, rest) = auth.split_once("Credential=").expect("a signature");
            rest.split('/').next().unwrap_or_default().to_owned()
        })
        .collect()
}

/// Profile `work` signing as `key`, with `more` lines.
fn sign_as(file: &Path, key: &str, more: &str) {
    let text =
        format!("[work]\naws_access_key_id = {key}\naws_secret_access_key = not-a-secret\n{more}");
    std::fs::write(file, text).unwrap();
}

#[test]
fn an_approval_runs_only_for_the_account_it_was_given_for() {
    let home = tempfile::tempdir().unwrap();
    let (config, credentials) = (home.path().join("config"), home.path().join("credentials"));
    std::fs::write(&config, "[profile work]\nregion = eu-west-1\n").unwrap();
    // SAFETY: this binary runs one test, and no other thread exists yet.
    unsafe {
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("AWS_") {
                std::env::remove_var(name);
            }
        }
        std::env::set_var("AWS_CONFIG_FILE", &config);
        std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", &credentials);
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario(&credentials));
}

async fn scenario(credentials: &Path) {
    let aws = endpoint().await;
    let toml = format!(
        "dbento = 1\n[connections.dy]\nengine = \"dynamodb\"\nendpoint = \"{}\"\nprofile = \"work\"\n",
        aws.uri()
    );
    let server = TestServer::start(&toml).await;

    // Another key in the same profile asks again, and nothing is written.
    sign_as(credentials, "AKIDONE", "");
    let old = server.decided("dy", DELETE, Decision::Approve).await;
    sign_as(credentials, "AKIDTWO", "");
    let e = server.err("execute", call(DELETE)).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let new = e["request_id"].as_str().unwrap().to_owned();
    assert_ne!(new, old, "the old request was named");
    assert!(writers(&aws).await.is_empty(), "a write was sent");
    server.approvals().decide(&new, Decision::Approve).unwrap();
    server.ok("execute", call(DELETE)).await;
    assert_eq!(writers(&aws).await, ["AKIDTWO"], "one write");

    // Fresh session keys of one account ask nobody.
    let session = |token: &str, account: &str| {
        format!("aws_session_token = {token}\naws_account_id = {account}\n")
    };
    sign_as(credentials, "ASIAONE", &session("first", "111122223333"));
    let e = server.err("execute", call(OTHER)).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    let id = e["request_id"].as_str().unwrap();
    server.approvals().decide(id, Decision::Approve).unwrap();
    sign_as(credentials, "ASIATWO", &session("second", "111122223333"));
    server.ok("execute", call(OTHER)).await;
    assert_eq!(
        writers(&aws).await,
        ["AKIDTWO", "ASIATWO"],
        "the refreshed keys sign"
    );

    // Session keys of another account do.
    server.decided("dy", OTHER, Decision::Approve).await;
    sign_as(credentials, "ASIATHREE", &session("third", "444455556666"));
    let e = server.err("execute", call(OTHER)).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    assert_eq!(writers(&aws).await.len(), 2, "a write was sent");
    // The account goes neither to the AI nor into a file as it is.
    let mut seen = e.to_string();
    for sub in ["inbox", "grants", "used", "decided"] {
        for entry in std::fs::read_dir(server.approvals_dir().join(sub)).unwrap() {
            seen.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
        }
    }
    for secret in ["111122223333", "444455556666", "ASIA", "AKID"] {
        assert!(!seen.contains(secret), "{secret}: {seen}");
    }
    assert!(seen.contains("eu-west-1 at http://"), "the region: {seen}");
}
