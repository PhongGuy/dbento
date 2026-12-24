use std::pin::pin;
use std::time::Duration;

use serde_json::json;

use super::{Client, HttpError, Origin, StreamResult, read_all};
use crate::Secret;
use crate::libsql::fake::{conn, gives_way, reply, serve};

fn body_of(request: &str) -> serde_json::Value {
    serde_json::from_str(&request[request.find("\r\n\r\n").unwrap() + 4..]).unwrap()
}

#[test]
fn an_origin_reads_scheme_host_port_and_prefix() {
    let o = Origin::of("libsql://App-Acme.turso.io").unwrap();
    assert_eq!(
        (o.tls, o.host.as_str(), o.port, o.prefix.as_str()),
        (true, "app-acme.turso.io", 443, "")
    );
    let o = Origin::of("https://db.example:8443/proxy/").unwrap();
    assert_eq!((o.tls, o.port, o.prefix.as_str()), (true, 8443, "/proxy"));
    let o = Origin::of("http://127.0.0.1:8080").unwrap();
    assert_eq!((o.tls, o.address()), (false, "127.0.0.1:8080".to_owned()));
    let o = Origin::of("http://[::1]:8080").unwrap();
    assert_eq!(
        (o.host.as_str(), o.address()),
        ("::1", "[::1]:8080".to_owned())
    );
    let o = Origin::of("libsql://db.example").unwrap();
    assert!(
        o.same_as("https://DB.example:443/other"),
        "same scheme, host and port"
    );
    assert!(!o.same_as("https://elsewhere.example"), "host");
    assert!(!o.same_as("http://db.example"), "scheme");
}

#[test]
fn an_origin_names_the_same_origin_as_the_workspace_canonical_form() {
    // These rows are plan A's `the_three_schemes_load_and_name_one_canonical_origin`.
    for (text, want) in [
        (
            "libsql://app-acme.turso.io",
            "https://app-acme.turso.io:443",
        ),
        (
            "LIBSQL://App-Acme.Turso.io/",
            "https://app-acme.turso.io:443",
        ),
        (
            "https://app-acme.turso.io:443",
            "https://app-acme.turso.io:443",
        ),
        (
            "https://db.example:8443/proxy/v1/",
            "https://db.example:8443/proxy/v1",
        ),
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("http://localhost:8080/", "http://localhost:8080"),
        ("http://[::1]:8080", "http://[::1]:8080"),
    ] {
        assert_eq!(
            Origin::of(text).map(|o| o.canonical()).as_deref(),
            Some(want),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_pipeline_posts_json_with_the_bearer_only_in_its_header() {
    let body = r#"{"baton":"b1","base_url":null,"results":[{"type":"ok","response":{"type":"get_autocommit","is_autocommit":true}},{"type":"error","error":{"message":"no such table: t","code":"SQLITE_UNKNOWN"}}]}"#;
    let fake = serve(vec![reply(
        "200 OK",
        "content-type: application/json\r\n",
        body,
    )])
    .await;
    let url = format!("{}/prefix", fake.url);
    let client = Client::new(&conn(&url), Some(&Secret::new("tok-123")), None).unwrap();
    let got = client
        .pipeline(Some("b0"), &[json!({"type": "get_autocommit"})])
        .await
        .unwrap();
    assert_eq!(got.baton.as_deref(), Some("b1"));
    assert!(matches!(&got.results[0], StreamResult::Ok(r) if r["is_autocommit"] == json!(true)));
    assert!(matches!(&got.results[1],
        StreamResult::Error { code, message } if code == "SQLITE_UNKNOWN" && message.contains("no such table")));
    let seen = fake.seen.await.unwrap();
    let lower = seen[0].to_ascii_lowercase();
    assert!(
        lower.starts_with("post /prefix/v3/pipeline http/1.1\r\n"),
        "{lower}"
    );
    assert!(
        lower.contains("\r\nauthorization: bearer tok-123\r\n"),
        "{lower}"
    );
    let host = fake.url.trim_start_matches("http://");
    assert!(lower.contains(&format!("\r\nhost: {host}\r\n")), "{lower}");
    assert_eq!(
        body_of(&seen[0]),
        json!({"baton": "b0", "requests": [{"type": "get_autocommit"}]})
    );
    assert_eq!(
        seen[0].matches("tok-123").count(),
        1,
        "the token goes only in the header"
    );
}

#[tokio::test]
async fn a_redirect_is_never_followed_and_names_its_target() {
    let location = "location: https://elsewhere.example/v3/pipeline\r\n";
    let fake = serve(vec![reply("307 Temporary Redirect", location, "")]).await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok-123")), None).unwrap();
    let e = client
        .pipeline(None, &[json!({"type": "close"})])
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&e,
        HttpError::Status { status: 307, location: Some(l), .. } if l.contains("elsewhere.example")),
        "{e:?}"
    );
    assert_eq!(
        fake.seen.await.unwrap().len(),
        1,
        "one request, none to the target"
    );
}

#[tokio::test]
async fn a_body_that_echoes_the_token_is_redacted_and_cut_short() {
    let long = format!(
        "you sent Bearer tok-123, which is wrong {}",
        "x".repeat(1000)
    );
    let fake = serve(vec![reply("400 Bad Request", "", &long)]).await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok-123")), None).unwrap();
    let e = client.pipeline(None, &[]).await.err().unwrap();
    let text = format!("{e:?}");
    assert!(
        !text.contains("tok-123") && text.contains("which is wrong"),
        "{text}"
    );
    let HttpError::Status {
        status, excerpt, ..
    } = e
    else {
        panic!("{text}")
    };
    assert_eq!(status, 400);
    assert!(excerpt.chars().count() <= 200, "{}", excerpt.len());
}

#[tokio::test]
async fn a_base_url_on_another_origin_is_refused_and_the_same_one_is_not() {
    let other = r#"{"baton":null,"base_url":"https://elsewhere.example","results":[]}"#;
    let fake = serve(vec![reply("200 OK", "", other)]).await;
    let client = Client::new(&conn(&fake.url), None, None).unwrap();
    let e = client.pipeline(None, &[]).await.err().unwrap();
    assert!(
        matches!(&e, HttpError::Protocol(m) if m.contains("another")),
        "{e:?}"
    );
    // The server's own address as base_url is accepted: bind first to learn the port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let same = format!(r#"{{"baton":null,"base_url":"{url}","results":[]}}"#);
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let _ = crate::libsql::fake::read_request(&mut s).await;
        tokio::io::AsyncWriteExt::write_all(&mut s, &reply("200 OK", "", &same))
            .await
            .unwrap();
    });
    let client = Client::new(&conn(&url), None, None).unwrap();
    assert!(client.pipeline(None, &[]).await.is_ok(), "same origin");
    server.await.unwrap();
}

#[test]
fn a_status_body_names_its_error_and_code() {
    let body = br#"{"message":"The stream has expired due to inactivity","code":"STREAM_EXPIRED"}"#;
    let e = HttpError::status(400, body, None, None);
    let HttpError::Status { error, code, .. } = e else {
        panic!("{e:?}")
    };
    assert_eq!(code.as_deref(), Some("STREAM_EXPIRED"));
    assert!(
        error.is_some_and(|m| m.contains("expired")),
        "`message` stands in for `error`"
    );
}

#[test]
fn a_refused_tls_ca_file_names_the_urls_host() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ca.pem"), "").unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.t]\nengine = \"libsql\"\nurl = \"https://db.example.com\"\n\
         secret = \"none\"\ntls_ca = \"ca.pem\"\n",
    )
    .unwrap();
    let ws = crate::Workspace::open(dir.path()).unwrap();
    let conn = ws.declared("t").unwrap();
    let ca = crate::ca::read_ca(conn).unwrap();
    let e = Client::new(conn, None, ca.as_ref()).err().expect("refused");
    let crate::ConnectError::TlsFile { host, setting, .. } = e else {
        panic!("{e:?}");
    };
    assert_eq!(host, "db.example.com");
    assert_eq!(setting, crate::TlsSetting::Ca);
}

#[tokio::test]
async fn an_answer_already_received_waits_for_the_tasks_next_turn() {
    let fake = serve(vec![reply("200 OK", "", "whole")]).await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok")), None).unwrap();
    let (_conn, response) = client.post("v3/pipeline", b"{}".to_vec()).await.unwrap();
    // The connection has read the whole body by then.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut read = pin!(read_all(response.into_body()));
    assert!(gives_way(read.as_mut()));
    assert_eq!(read.await.unwrap(), b"whole");
}
