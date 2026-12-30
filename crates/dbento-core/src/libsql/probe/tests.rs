use serde_json::json;

use super::{NOT_HRANA, Scope, probe, scope_of};
use crate::Secret;
use crate::libsql::client::{Client, HttpError, Origin, Pipeline, StreamResult};
use crate::libsql::fake::conn;
use crate::session::ConnectError;

fn origin() -> Origin {
    Origin::of("https://db.example").unwrap()
}

fn status(code: u16, body: &str, location: Option<&str>) -> Result<Pipeline, HttpError> {
    Err(HttpError::status(
        code,
        body.as_bytes(),
        location.map(str::to_owned),
        None,
    ))
}

fn piped(first: StreamResult) -> Result<Pipeline, HttpError> {
    Ok(Pipeline {
        baton: None,
        results: vec![first, StreamResult::Ok(json!({"type": "close"}))],
    })
}

fn open(answer: Result<Pipeline, HttpError>) -> String {
    match scope_of(answer, &origin()) {
        Err(ConnectError::Open { message, .. }) => message,
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_probe_answer_decides_the_scope() {
    let forbidden = r#"{"error":"Authorization forbidden: Current session doesn't not have Write permission to namespace default"}"#;
    assert_eq!(
        scope_of(status(403, forbidden, None), &origin()).unwrap(),
        Scope::ReadOnly
    );
    assert_eq!(
        scope_of(status(403, "<html>blocked</html>", None), &origin()).unwrap(),
        Scope::Unknown
    );
    let refused = StreamResult::Error {
        code: "SQLITE_UNKNOWN".into(),
        message: "table sqlite_master may not be modified".into(),
    };
    assert_eq!(
        scope_of(piped(refused), &origin()).unwrap(),
        Scope::ReadWrite
    );
    let ok = StreamResult::Ok(json!({"type": "execute", "result": {"cols": [], "rows": []}}));
    assert_eq!(scope_of(piped(ok), &origin()).unwrap(), Scope::ReadWrite);
}

#[test]
fn refusals_name_their_cause() {
    let m = open(status(
        401,
        r#"{"error":"Unauthorized: `The JWT is invalid`"}"#,
        None,
    ));
    assert!(
        m.contains("auth token") && m.contains("The JWT is invalid"),
        "{m}"
    );
    for code in [404, 405] {
        let m = open(status(code, "Not Found", None));
        assert!(
            m.contains(NOT_HRANA) && m.contains(&code.to_string()),
            "{m}"
        );
    }
    let m = open(status(308, "", Some("https://other.example/")));
    assert!(
        m.contains("https://other.example/") && m.contains("`url`"),
        "{m}"
    );
    let m = open(status(500, "boom", None));
    assert!(m.contains("500") && m.contains("boom"), "{m}");
    let m = open(status(400, &"y".repeat(900), None));
    assert!(m.contains("400") && m.matches('y').count() <= 200, "{m}");
    let m = open(Ok(Pipeline {
        baton: None,
        results: Vec::new(),
    }));
    assert!(!m.is_empty(), "an empty pipeline is no answer");
    let m = open(Err(HttpError::Protocol("not JSON".into())));
    assert!(m.contains("not JSON"), "{m}");
}

#[test]
fn socket_and_tls_failures_name_the_url_origin() {
    match scope_of(
        Err(HttpError::Io {
            refused: true,
            message: "connection refused".into(),
        }),
        &origin(),
    ) {
        Err(ConnectError::Refused { address, .. }) => assert_eq!(address, "db.example:443"),
        other => panic!("{other:?}"),
    }
    match scope_of(Err(HttpError::Tls("bad certificate".into())), &origin()) {
        Err(ConnectError::Tls { host, message }) => {
            assert_eq!(
                (host.as_str(), message.as_str()),
                ("db.example", "bad certificate")
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn sqld_reports_each_token_scope_and_refuses_bad_tokens_without_echoing_them() {
    let server = dbento_testkit::libsql_server().await;
    let c = conn(server.url());
    let scope = |token: Option<String>| {
        let client = Client::new(&c, token.map(Secret::new).as_ref(), None).unwrap();
        async move { probe(&client).await }
    };
    assert_eq!(
        scope(Some(server.mint(&json!({})))).await.unwrap(),
        Scope::ReadWrite
    );
    assert_eq!(
        scope(Some(server.mint(&json!({"a": "ro"})))).await.unwrap(),
        Scope::ReadOnly
    );
    let expired = server.mint(&json!({"exp": 1}));
    match scope(Some(expired.clone())).await {
        Err(ConnectError::Open { message, .. }) => {
            assert!(
                message.contains("expired") && !message.contains(&expired),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    match scope(None).await {
        Err(ConnectError::Open { message, .. }) => {
            assert!(message.contains("authorization header"), "{message}")
        }
        other => panic!("{other:?}"),
    }
}
