//! The sqld harness: minted tokens carry their scope, and foreign ones are refused.
#![cfg(feature = "libsql")]
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use dbento_testkit::{LIBSQL_SECRET_VAR, libsql_server};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// POSTs `body` to `path`, with `token` as the bearer unless empty; the status and the raw body.
async fn post(url: &str, path: &str, token: &str, body: &str) -> (u16, String) {
    let addr = url.strip_prefix("http://").unwrap();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("authorization: Bearer {token}\r\n")
    };
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: {addr}\r\n{auth}content-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text[9..12].parse().unwrap();
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn pipeline(statements: &[&str]) -> String {
    let mut requests: Vec<serde_json::Value> = statements
        .iter()
        .map(|sql| json!({"type": "execute", "stmt": {"sql": sql, "want_rows": true}}))
        .collect();
    requests.push(json!({"type": "close"}));
    json!({"baton": null, "requests": requests}).to_string()
}

#[tokio::test]
async fn a_read_write_token_writes_and_reads() {
    let server = libsql_server().await;
    let token = server.mint(&json!({}));
    let body = pipeline(&[
        "CREATE TABLE rw_probe(x)",
        "INSERT INTO rw_probe VALUES (42)",
        "SELECT x FROM rw_probe",
    ]);
    let (status, text) = post(server.url(), "/v3/pipeline", &token, &body).await;
    assert_eq!(status, 200, "{text}");
    assert!(!text.contains("\"type\":\"error\""), "{text}");
    assert!(text.contains("\"value\":\"42\""), "{text}");
}

#[tokio::test]
async fn a_read_only_token_reads_but_its_write_is_forbidden() {
    let server = libsql_server().await;
    let token = server.mint(&json!({"a": "ro"}));
    let (status, text) = post(
        server.url(),
        "/v3/pipeline",
        &token,
        &pipeline(&["SELECT 1"]),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let write = pipeline(&["CREATE TABLE ro_probe(x)"]);
    let (status, text) = post(server.url(), "/v3/pipeline", &token, &write).await;
    assert_eq!(status, 403, "{text}");
    assert!(text.contains("Authorization forbidden"), "{text}");
}

#[tokio::test]
async fn a_missing_tampered_or_expired_token_is_unauthorized() {
    let server = libsql_server().await;
    let body = pipeline(&["SELECT 1"]);
    let (status, _) = post(server.url(), "/v3/pipeline", "", &body).await;
    assert_eq!(status, 401, "no token");
    let token = server.mint(&json!({}));
    let parts: Vec<&str> = token.split('.').collect();
    let forged_claims = URL_SAFE_NO_PAD.encode(br#"{"a":"rw","x":1}"#);
    let forged = format!("{}.{forged_claims}.{}", parts[0], parts[2]);
    let (status, text) = post(server.url(), "/v3/pipeline", &forged, &body).await;
    assert_eq!(status, 401, "{text}");
    assert!(text.contains("invalid"), "{text}");
    let expired = server.mint(&json!({"exp": 1}));
    let (status, text) = post(server.url(), "/v3/pipeline", &expired, &body).await;
    assert_eq!(status, 401, "{text}");
    assert!(text.contains("expired"), "{text}");
}

#[tokio::test]
async fn the_toml_names_the_server_and_the_secret_variable() {
    let server = libsql_server().await;
    let toml = server.connection_toml("prod", "read_only = true");
    assert_eq!(
        toml,
        format!(
            "[connections.prod]\nengine = \"libsql\"\nurl = \"{}\"\n\
             secret = {{ env = \"{LIBSQL_SECRET_VAR}\" }}\nread_only = true\n",
            server.url()
        )
    );
}

#[tokio::test]
async fn run_writes_what_a_later_read_sees() {
    let server = libsql_server().await;
    server
        .run(&[
            "CREATE TABLE run_probe(x)",
            "INSERT INTO run_probe VALUES (7)",
        ])
        .await;
    let token = server.mint(&json!({"a": "ro"}));
    let (status, text) = post(
        server.url(),
        "/v3/pipeline",
        &token,
        &pipeline(&["SELECT x FROM run_probe"]),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("\"value\":\"7\""), "{text}");
}

#[tokio::test]
#[should_panic(expected = "no such table")]
async fn run_panics_on_an_error_result() {
    libsql_server()
        .await
        .run(&["INSERT INTO run_missing VALUES (1)"])
        .await;
}
