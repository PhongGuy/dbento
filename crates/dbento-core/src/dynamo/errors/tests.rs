use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::Engine;
use crate::aws::identity::{STATIC_SOURCE, auth_hint};
use crate::aws::tunnel::fake_server::{Dials, FakeServer, REFUSAL_CAUSE, alive, up};
use crate::aws::tunnel::{AliveFn, tunnelled_client_with};
use crate::dynamo::client::{CallError, DynamoClient, StatementRequest};
use crate::dynamo::ops::DynamoOp;
use crate::dynamo::replay::{Replay, Reply, SECRET, TARGET, aws_error, page, test_settings};
use crate::dynamo::statement::Kind;
use crate::session::{ConnectCause, ConnectError, ExecuteError, WriteFate};

fn insert() -> StatementRequest<'static> {
    StatementRequest {
        kind: Kind::Insert,
        text: "x",
        next_token: None,
        consistent_read: false,
    }
}

/// The mapped error of one insert, which gets a single attempt.
async fn failed(client: &DynamoClient) -> ExecuteError {
    let e = client.execute_statement(insert()).await;
    statement_error(e.expect_err("an error"), Kind::Insert)
}

async fn failed_with(reply: Reply) -> ExecuteError {
    failed(&Replay::new(vec![reply]).client(false)).await
}

/// What `e` proves about the write that failed with it.
fn fate(e: &ExecuteError) -> WriteFate {
    e.write_fate(Engine::Dynamodb, "INSERT INTO \"t\" VALUE {'pk': 'a'}")
}

/// `e` must be a transport failure that proves the write never left; its message.
#[track_caller]
fn never_sent(e: ExecuteError) -> String {
    assert_eq!(fate(&e), WriteFate::NotSaved, "{e:?}");
    transport(e)
}

fn database(e: ExecuteError) -> (String, String, Option<String>) {
    match e {
        ExecuteError::Database {
            code,
            message,
            hint,
            ..
        } => (code, message, hint),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn json_error_bodies_keep_their_code_and_message() {
    for code in [
        "ValidationException",
        "AccessDeniedException",
        "DuplicateItemException",
        "ConditionalCheckFailedException",
        "ResourceNotFoundException",
    ] {
        let e = failed_with(Reply::error(400, aws_error(code, &format!("m-{code}")))).await;
        assert_eq!(
            database(e),
            (code.to_owned(), format!("m-{code}"), None),
            "{code}"
        );
    }
}

#[tokio::test]
async fn every_throttling_code_carries_the_capacity_hint() {
    for code in [
        "ProvisionedThroughputExceededException",
        "RequestLimitExceeded",
        "ThrottlingException",
    ] {
        let (got, _, hint) =
            database(failed_with(Reply::error(400, aws_error(code, "slow"))).await);
        assert_eq!(
            (got.as_str(), hint.as_deref()),
            (code, Some(THROTTLED_HINT)),
            "{code}"
        );
    }
}

const WRITES: [Kind; 4] = [Kind::Insert, Kind::Update, Kind::Delete, Kind::Other];

/// The mapped error of one statement of `kind` that always gets `reply`; a SELECT is tried
/// three times.
async fn answered(kind: Kind, reply: &Reply) -> ExecuteError {
    let client = Replay::new(vec![reply.clone(); 3]).client(false);
    let request = StatementRequest { kind, ..insert() };
    let e = client.execute_statement(request).await;
    statement_error(e.expect_err("an error"), kind)
}

#[tokio::test(start_paused = true)]
async fn a_write_answered_by_a_server_error_or_no_dynamodb_answer_is_in_doubt() {
    let html = "<!doctype html><title>oops</title>";
    let cases = [
        (
            Reply::error(500, aws_error("InternalServerError", "try later")),
            "InternalServerError",
        ),
        (
            Reply::error(503, aws_error("ServiceUnavailable", "busy")),
            "ServiceUnavailable",
        ),
        (Reply::error(502, html), "HTTP 502"),
        (Reply::error(500, html), "HTTP 500"),
        (Reply::ok(html), "HTTP 200"),
    ];
    for (reply, named) in &cases {
        for kind in WRITES {
            answer_lost(&answered(kind, reply).await, named, true);
        }
        let read = answered(Kind::Select, reply).await;
        assert!(!read.write_unconfirmed(), "{named}: {read:?}");
        assert_eq!(&database(read).0, named);
    }
}

#[tokio::test(start_paused = true)]
async fn a_dynamodb_refusal_proves_that_the_write_saved_nothing() {
    for code in [
        "ValidationException",
        "ConditionalCheckFailedException",
        "DuplicateItemException",
        "ResourceNotFoundException",
        "AccessDeniedException",
        "ProvisionedThroughputExceededException",
        "RequestLimitExceeded",
        "ThrottlingException",
    ] {
        let reply = Reply::error(400, aws_error(code, "no"));
        for kind in WRITES {
            let e = answered(kind, &reply).await;
            assert_eq!(fate(&e), WriteFate::NotSaved, "{code}: {e:?}");
            assert_eq!(database(e).0, code);
        }
        let read = answered(Kind::Select, &reply).await;
        assert!(!read.write_unconfirmed(), "{code}: {read:?}");
        assert_eq!(database(read).0, code);
    }
}

// A proxy can answer for a request it already passed on, and the SDK reads a `code` out of any
// JSON body.
#[tokio::test(start_paused = true)]
async fn a_4xx_that_is_not_dynamodbs_own_proves_nothing() {
    let cases = [
        (Reply::error(403, "<html>denied</html>"), "HTTP 403"),
        (Reply::error(408, "<html>late</html>"), "HTTP 408"),
        (
            Reply::error(408, r#"{"code": "upstream_timeout", "message": "late"}"#),
            "upstream_timeout",
        ),
        (
            Reply::error(400, aws_error("NobodyKnowsThisException", "no")),
            "NobodyKnowsThisException",
        ),
    ];
    for (reply, named) in &cases {
        for kind in WRITES {
            let e = answered(kind, reply).await;
            assert_eq!(fate(&e), WriteFate::Unknown, "{named}: {e:?}");
            assert_eq!(&database(e).0, named);
        }
        let read = answered(Kind::Select, reply).await;
        assert!(!read.write_unconfirmed(), "{named}: {read:?}");
        assert_eq!(&database(read).0, named);
    }
}

// The scripted client fails here without a hyper error, so nothing says whether it had sent.
#[tokio::test]
async fn a_transport_failure_that_does_not_say_where_it_happened_proves_nothing() {
    let e = failed(&Replay::new(vec![]).client(false)).await;
    assert_eq!(fate(&e), WriteFate::Unknown, "{e:?}");
    transport(e);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_is_not_json_keeps_the_http_status() {
    let html = Reply::error(500, "<!doctype html><title>500</title>");
    let (code, message, _) = database(answered(Kind::Select, &html).await);
    assert_eq!(code, "HTTP 500");
    assert!(
        message.contains("500") && message.contains("not DynamoDB JSON"),
        "{message}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_operation_timeout_is_a_timeout() {
    let replay = Replay::new(vec![
        Reply::ok(page(&[], None, None)).after(Duration::from_secs(30)),
    ]);
    let client = replay.client_with(test_settings(false, Some(Duration::from_secs(5))));
    assert!(matches!(failed(&client).await, ExecuteError::Timeout));
}

#[test]
fn a_refused_call_is_a_read_only_violation() {
    let refused: CallError<aws_sdk_dynamodb::operation::execute_statement::ExecuteStatementError> =
        CallError::Refused(DynamoOp::ExecuteStatement(Kind::Delete));
    match execute_error(refused) {
        ExecuteError::ReadOnlyViolation {
            message,
            saved_nothing,
            ..
        } => {
            assert!(message.contains("ExecuteStatement"), "{message}");
            assert!(saved_nothing, "it was never sent");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn only_a_validation_error_gains_the_stale_token_hint() {
    let stale = stale_token(ExecuteError::database("ValidationException", "bad token"));
    assert_eq!(database(stale).2.as_deref(), Some(STALE_TOKEN_HINT));
    let other = stale_token(ExecuteError::database("ThrottlingException", "slow"));
    assert_eq!(database(other).2, None);
}

async fn ping(replies: Vec<Reply>) -> Option<ConnectError> {
    let replay = Replay::new(replies);
    let e = replay
        .client(false)
        .list_tables(None, Some(1))
        .await
        .expect_err("an error");
    connect_error(e, TARGET, &auth_hint(STATIC_SOURCE))
}

#[tokio::test]
async fn an_auth_failure_names_its_code_and_never_the_secret() {
    for code in [
        "UnrecognizedClientException",
        "InvalidClientTokenId",
        "InvalidSignatureException",
        "ExpiredTokenException",
    ] {
        match ping(vec![Reply::error(
            400,
            aws_error(code, "The security token is invalid."),
        )])
        .await
        {
            Some(ConnectError::Open { message, .. }) => {
                assert!(
                    message.contains(code) && message.contains(TARGET),
                    "{message}"
                );
                assert!(
                    message.contains("access_key_id") && !message.contains(SECRET),
                    "{message}"
                );
            }
            other => panic!("{code}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn each_code_names_its_cause() {
    let auth = AUTH.map(|code| (code, ConnectCause::LoginRefused));
    let other = [("ValidationException", ConnectCause::Other)];
    for (code, cause) in auth.into_iter().chain(other) {
        let e = ping(vec![Reply::error(400, aws_error(code, "no"))]).await;
        assert_eq!(e.map(|e| e.cause()), Some(cause), "{code}");
    }
}

#[tokio::test]
async fn access_denied_on_the_ping_is_no_connect_error() {
    let denied = Reply::error(400, aws_error("AccessDeniedException", "not authorized"));
    assert!(ping(vec![denied]).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn an_html_reply_or_no_reply_names_the_endpoint() {
    let html = || Reply::error(500, "<html>boom</html>");
    match ping(vec![html(), html(), html()]).await {
        Some(ConnectError::Open { message, .. }) => assert!(
            message.contains(TARGET) && message.contains("HTTP 500"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
    match ping(vec![]).await {
        Some(ConnectError::Open { message, .. }) => {
            assert!(message.contains("cannot reach the endpoint"), "{message}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_failure_before_sending_is_other_and_not_unreachable() {
    let e: CallError<aws_sdk_dynamodb::operation::list_tables::ListTablesError> =
        SdkError::construction_failure("the request could not be built").into();
    match connect_error(e, TARGET, &auth_hint(STATIC_SOURCE)) {
        Some(ConnectError::Open { message, .. }) => {
            assert!(
                message.starts_with(TARGET) && message.contains("could not be built"),
                "{message}"
            );
            assert!(!message.contains("cannot reach"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_ping_that_times_out_in_dispatch_reports_the_timeout() {
    let replay = Replay::new(vec![Reply::dispatch_timeout(); 3]);
    let e = replay
        .client(false)
        .list_tables(None, Some(1))
        .await
        .expect_err("an error");
    match connect_error(e, TARGET, &auth_hint(STATIC_SOURCE)) {
        Some(ConnectError::Open { message, .. }) => assert!(
            message.contains(TARGET) && message.contains("timeout"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
}

/// A client on `replay` whose expired credentials cannot be refreshed.
fn expired(replay: &Replay) -> DynamoClient {
    use aws_sdk_dynamodb::config::{Credentials, SharedCredentialsProvider};
    use std::time::{Duration, SystemTime};
    let (fake, _) = crate::aws::fake::Fake::new(crate::aws::fake::Outcome::Fail(
        "the SSO token has expired and cannot be refreshed",
    ));
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let seeded = crate::aws::seeded::Seeded::new(
        Credentials::new("AKIDOLD", SECRET, None, Some(old), "test"),
        SharedCredentialsProvider::new(fake),
        "profile `dev`".into(),
        Some("dev".into()),
    );
    replay.client_with(crate::dynamo::client::ClientSettings {
        credentials: SharedCredentialsProvider::new(seeded),
        credential_source: "profile `dev`".into(),
        ..test_settings(false, None)
    })
}

#[tokio::test]
async fn a_write_whose_credentials_cannot_be_refreshed_saved_nothing() {
    let replay = Replay::new(vec![]);
    let e = failed(&expired(&replay)).await;
    assert!(replay.seen().is_empty(), "nothing goes out unsigned");
    assert_eq!(fate(&e), WriteFate::NotSaved, "{e:?}");
    assert_eq!(database(e).0, "credentials");
}

#[tokio::test]
async fn a_failed_refresh_is_pinned_and_reads_as_a_credentials_error() {
    let replay = Replay::new(vec![]);
    let client = expired(&replay);
    let err = client.list_tables(None, Some(1)).await.unwrap_err();
    // Q5: the SdkError variant an identity failure arrives as. Measured by this test; if it
    // fails here, pin the observed variant and say so in the commit body.
    match &err {
        crate::dynamo::client::CallError::Sdk(e) => {
            assert!(
                matches!(**e, aws_sdk_dynamodb::error::SdkError::DispatchFailure(_)),
                "{e:?}"
            )
        }
        crate::dynamo::client::CallError::Refused(op) => panic!("{op:?}"),
    }
    assert!(replay.seen().is_empty(), "nothing goes out unsigned");
    match execute_error(err) {
        ExecuteError::Database {
            code,
            message,
            hint,
            ..
        } => {
            assert_eq!(code, "credentials");
            assert!(
                message.contains("profile `dev`") && message.contains("SSO token has expired"),
                "{message}"
            );
            assert_eq!(hint.as_deref(), Some("run `aws sso login --profile dev`"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_auth_refusal_at_connect_names_the_credential_source() {
    let replay = Replay::new(vec![Reply::error(
        400,
        aws_error("UnrecognizedClientException", "bad token"),
    )]);
    let err = replay
        .client(false)
        .list_tables(None, Some(1))
        .await
        .unwrap_err();
    match connect_error(
        err,
        TARGET,
        &crate::aws::identity::auth_hint("profile `dev`"),
    ) {
        Some(ConnectError::Open { message, .. }) => assert!(
            message.contains("check the credentials from profile `dev`")
                && !message.contains("access_key_id"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
}

/// A client whose endpoint is reachable only through `dials`; `alive` says whether the link is up.
fn tunnelled(dials: &Dials, port: u16, alive: AliveFn) -> DynamoClient {
    let mut settings = test_settings(false, None);
    settings.endpoint = Some("http://dynamodb.test.invalid:8000".to_owned());
    DynamoClient::new(
        settings,
        tunnelled_client_with(dials.to(port), alive, Vec::new()),
    )
}

fn select() -> StatementRequest<'static> {
    StatementRequest {
        kind: Kind::Select,
        text: "SELECT pk FROM \"t\"",
        next_token: None,
        consistent_read: false,
    }
}

/// The mapped error of one select.
async fn selected(client: &DynamoClient) -> ExecuteError {
    let e = client.execute_statement(select()).await;
    statement_error(e.expect_err("an error"), Kind::Select)
}

#[tokio::test]
async fn a_refused_channel_is_ssh_at_connect_and_on_statements_and_only_reads_retry() {
    let server = FakeServer::start(None, false, None).await;
    let dials = Dials::default();
    dials.refuse.store(true, Ordering::SeqCst);
    let client = tunnelled(&dials, server.port, up());
    let e = client.list_tables(None, Some(1)).await.unwrap_err();
    match connect_error(e, TARGET, "hint") {
        Some(ConnectError::SshTunnel { message, cause }) => {
            assert!(
                message.contains("would not open a channel to dynamodb.test.invalid:8000"),
                "{message}"
            );
            assert_eq!(cause, REFUSAL_CAUSE);
        }
        other => panic!("{other:?}"),
    }
    assert!(dials.dialled().len() >= 2, "the ping is a read and retried");
    let before = dials.dialled().len();
    match selected(&client).await {
        ExecuteError::Database { code, message, .. } => {
            assert_eq!(code, "ssh");
            assert!(message.contains("would not open a channel"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(dials.dialled().len() >= before + 2, "a select is retried");
    let before = dials.dialled().len();
    let e = failed(&client).await;
    assert!(
        matches!(&e, ExecuteError::Database { code, .. } if code == "ssh"),
        "{e:?}"
    );
    assert_eq!(fate(&e), WriteFate::NotSaved, "{e:?}");
    assert_eq!(
        dials.dialled().len(),
        before + 1,
        "a write gets one attempt"
    );
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn with_the_link_down_connect_names_the_tunnel_and_a_statement_ends_the_session() {
    let dials = Dials::default();
    let flag = Arc::new(AtomicBool::new(false));
    let client = tunnelled(&dials, 1, alive(&flag));
    let e = client.list_tables(None, Some(1)).await.unwrap_err();
    match connect_error(e, TARGET, "hint") {
        Some(ConnectError::SshTunnel { message, .. }) => assert_eq!(
            message,
            "the SSH tunnel closed (the SSH server ended the connection)"
        ),
        other => panic!("{other:?}"),
    }
    let e = selected(&client).await;
    assert!(
        matches!(&e, ExecuteError::SessionEnded { reason } if reason == "the SSH tunnel closed; reconnect"),
        "{e:?}"
    );
    assert!(
        dials.dialled().is_empty(),
        "nothing dialled, nothing retried"
    );
}

#[tokio::test]
async fn a_link_that_dies_mid_statement_ends_the_session_without_a_retry() {
    let flag = Arc::new(AtomicBool::new(true));
    let server = FakeServer::start(None, true, Some((1, Arc::clone(&flag)))).await;
    let dials = Dials::default();
    let client = tunnelled(&dials, server.port, alive(&flag));
    client.list_tables(None, Some(1)).await.unwrap();
    let e = selected(&client).await;
    assert!(matches!(&e, ExecuteError::SessionEnded { .. }), "{e:?}");
    assert_eq!(
        dials.dialled().len(),
        1,
        "the statement rode the pooled channel"
    );
    assert_eq!(server.seen().len(), 2, "and was not retried");
}

#[tokio::test]
async fn a_dead_pooled_channel_with_the_link_up_loses_a_writes_answer() {
    within(async {
        // The server drops every request after the first unanswered; the link stays up.
        let unrelated = Arc::new(AtomicBool::new(true));
        let server = FakeServer::start(None, true, Some((1, unrelated))).await;
        let dials = Dials::default();
        let client = tunnelled(&dials, server.port, up());
        client.list_tables(None, Some(1)).await.unwrap();
        answer_lost(&failed(&client).await, "dispatch failure", true);
        transport(selected(&client).await);
    })
    .await;
}

#[tokio::test]
async fn a_proxy_refusal_stays_a_proxy_error_at_connect_and_on_statements() {
    use crate::aws::tunnel::dialer_client_with;
    use crate::proxy_route::{Protocol, ProxyRoute};
    use crate::ssh::Dialer;
    let proxy = dbento_testkit::ConnectProxy::start(Some(("alice", "pw")), &[]).await;
    let route = ProxyRoute::new(Protocol::Http, "127.0.0.1", proxy.port(), None, None);
    let mut settings = test_settings(false, None);
    settings.endpoint = Some("http://dynamodb.test.invalid:8000".to_owned());
    let http = dialer_client_with(Dialer::Proxy(Arc::new(route)), Vec::new());
    let client = DynamoClient::new(settings, http);
    let e = client.list_tables(None, Some(1)).await.unwrap_err();
    let address = format!("127.0.0.1:{}", proxy.port());
    match connect_error(e, TARGET, "hint") {
        Some(ConnectError::ProxyAuth { address: a }) => assert_eq!(a, address),
        other => panic!("{other:?}"),
    }
    let e = failed(&client).await;
    assert_eq!(fate(&e), WriteFate::NotSaved, "{e:?}");
    match e {
        ExecuteError::Database { code, message, .. } => {
            assert_eq!(code, "proxy");
            assert!(message.contains(&address), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

/// `e` must say that a write's answer was lost for `reason`.
#[track_caller]
fn answer_lost(e: &ExecuteError, reason: &str, open: bool) {
    assert!(
        matches!(e, ExecuteError::AnswerLost { reason: why, session_open, .. }
            if why.contains(reason) && *session_open == open),
        "{e:?}"
    );
    assert_eq!(fate(e), WriteFate::Unknown, "{e:?}");
}

/// `e` must be a plain transport failure; its message.
#[track_caller]
fn transport(e: ExecuteError) -> String {
    let (code, message, _) = database(e);
    assert_eq!(code, "transport", "{message}");
    message
}

async fn within<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), f)
        .await
        .expect("the test did not end within 30 s")
}

/// The SDK's own client, as an untunnelled connection uses it, on `endpoint`.
fn direct(endpoint: String) -> DynamoClient {
    let mut settings = test_settings(false, None);
    settings.endpoint = Some(endpoint);
    DynamoClient::new(settings, crate::aws::https_client())
}

/// A server that reads one request per connection, answers `head` and `body`, and closes.
async fn answering(status: u16, length: usize, body: &'static str) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let mut asked = Vec::new();
            // The whole request holds the statement's text, which only its body carries.
            while !String::from_utf8_lossy(&asked).contains("\"Statement\"") {
                if tcp.read_buf(&mut asked).await.unwrap_or(0) == 0 {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/x-amz-json-1.0\r\ncontent-length: {length}\r\n\r\n{body}"
            );
            let _ = tcp.write_all(head.as_bytes()).await;
            let _ = tcp.shutdown().await;
        }
    });
    port
}

#[tokio::test]
async fn a_write_that_never_found_its_server_is_not_in_doubt() {
    within(async {
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let tls = dbento_testkit::named_tls(&["localhost"]);
        let server = FakeServer::start(Some(&tls), true, None).await;
        for endpoint in [
            format!("http://127.0.0.1:{closed}"),
            "http://dynamodb.test.invalid:8000".to_owned(),
            // A certificate no root vouches for, so the handshake fails.
            format!("https://localhost:{}", server.port),
        ] {
            never_sent(failed(&direct(endpoint)).await);
        }
        let mut settings = test_settings(false, None);
        settings.endpoint = Some("https://localhost:8000".to_owned());
        let dials = Dials::default();
        let http = tunnelled_client_with(dials.to(server.port), up(), Vec::new());
        never_sent(failed(&DynamoClient::new(settings, http)).await);
        assert_eq!(dials.dialled().len(), 1);
        let to_closed = tunnelled(&Dials::default(), closed, up());
        never_sent(failed(&to_closed).await);
        assert!(server.seen().is_empty(), "a request went out after all");
    })
    .await;
}

#[test]
fn a_request_that_could_not_be_built_is_not_in_doubt() {
    let e: CallError<aws_sdk_dynamodb::operation::execute_statement::ExecuteStatementError> =
        SdkError::construction_failure("the request could not be built").into();
    never_sent(statement_error(e, Kind::Insert));
}

#[tokio::test]
async fn a_write_whose_connection_drops_before_its_answer_is_in_doubt() {
    within(async {
        let up = Arc::new(AtomicBool::new(true));
        let server = FakeServer::start(None, true, Some((0, up))).await;
        let client = direct(format!("http://127.0.0.1:{}", server.port));
        for kind in [Kind::Insert, Kind::Update, Kind::Delete, Kind::Other] {
            let request = StatementRequest { kind, ..insert() };
            let e = client.execute_statement(request).await.unwrap_err();
            answer_lost(&statement_error(e, kind), "dispatch failure", true);
        }
        assert_eq!(server.seen().len(), 4, "a write was sent twice");
        transport(selected(&client).await);
        let e = client.list_tables(None, Some(1)).await.unwrap_err();
        transport(execute_error(e));
    })
    .await;
}

#[tokio::test]
async fn a_write_whose_answer_was_cut_in_its_body_is_in_doubt_whatever_its_status() {
    within(async {
        for status in [200, 500] {
            let port = answering(status, 100, "{\"It").await;
            let client = direct(format!("http://127.0.0.1:{port}"));
            answer_lost(&failed(&client).await, "response error", true);
            let (code, message, _) = database(selected(&client).await);
            assert_eq!(code, format!("HTTP {status}"));
            assert!(message.contains("not DynamoDB JSON"), "{message}");
        }
        let port = answering(400, 100, "{\"__ty").await;
        let e = failed(&direct(format!("http://127.0.0.1:{port}"))).await;
        assert_eq!(fate(&e), WriteFate::Unknown, "{e:?}");
        assert_eq!(database(e).0, "HTTP 400");
    })
    .await;
}

#[tokio::test]
async fn a_write_is_in_doubt_only_when_the_tunnel_closed_after_it_was_sent() {
    within(async {
        let flag = Arc::new(AtomicBool::new(true));
        let server = FakeServer::start(None, true, Some((1, Arc::clone(&flag)))).await;
        let client = tunnelled(&Dials::default(), server.port, alive(&flag));
        client.list_tables(None, Some(1)).await.unwrap();
        answer_lost(&failed(&client).await, "the SSH tunnel closed", false);
        assert_eq!(server.seen().len(), 2, "the write went out once");
        // The link is known to be closed now, so this one is never sent.
        let e = failed(&client).await;
        assert!(matches!(&e, ExecuteError::SessionEnded { .. }), "{e:?}");
        assert_eq!(server.seen().len(), 2);
    })
    .await;
}

#[tokio::test]
async fn a_write_refused_by_a_link_that_just_died_was_never_sent() {
    within(async {
        let flag = Arc::new(AtomicBool::new(true));
        let dying = Arc::clone(&flag);
        let dial: crate::aws::tunnel::DialFn = Arc::new(move |host: String, port: u16| {
            dying.store(false, Ordering::SeqCst);
            let refused = crate::aws::tunnel::fake_server::refusal(&host, port);
            Box::pin(async move { Err(crate::ssh::stream::DialError::Route(refused)) })
        });
        let mut settings = test_settings(false, None);
        settings.endpoint = Some("http://dynamodb.test.invalid:8000".to_owned());
        let http = tunnelled_client_with(dial, alive(&flag), Vec::new());
        let e = failed(&DynamoClient::new(settings, http)).await;
        assert!(matches!(&e, ExecuteError::SessionEnded { .. }), "{e:?}");
    })
    .await;
}

/// The refresh outlasts its bound, so the SDK gives up before there is a request to send.
#[tokio::test(start_paused = true)]
async fn a_write_whose_credentials_never_came_was_never_sent() {
    use crate::aws::fake::{Fake, Outcome};
    use aws_sdk_dynamodb::config::SharedCredentialsProvider;
    within(async {
        let (hung, calls) = Fake::new(Outcome::Hang);
        let replay = Replay::new(vec![]);
        let client = replay.client_with(crate::dynamo::client::ClientSettings {
            credentials: SharedCredentialsProvider::new(hung),
            ..test_settings(false, None)
        });
        let message = transport(failed(&client).await);
        assert!(message.contains("identity resolver timed out"), "{message}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(replay.seen().is_empty(), "nothing goes out unsigned");
    })
    .await;
}

#[tokio::test]
async fn a_write_whose_endpoint_is_no_url_was_never_sent() {
    within(async {
        let mut settings = test_settings(false, None);
        settings.endpoint = Some("not a url".to_owned());
        let replay = Replay::new(vec![]);
        transport(failed(&replay.client_with(settings)).await);
        assert!(replay.seen().is_empty(), "a request went out after all");
    })
    .await;
}
