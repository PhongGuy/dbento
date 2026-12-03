use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::aws::identity::{STATIC_SOURCE, auth_hint};
use crate::aws::tunnel::fake_server::{Dials, FakeServer, alive, up};
use crate::aws::tunnel::{AliveFn, tunnelled_client_with};
use crate::dynamo::client::{CallError, DynamoClient, StatementRequest};
use crate::dynamo::ops::DynamoOp;
use crate::dynamo::replay::{Replay, Reply, SECRET, TARGET, aws_error, page, test_settings};
use crate::dynamo::statement::Kind;
use crate::session::{ConnectError, ExecuteError};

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
    execute_error(
        client
            .execute_statement(insert())
            .await
            .expect_err("an error"),
    )
}

async fn failed_with(reply: Reply) -> ExecuteError {
    failed(&Replay::new(vec![reply]).client(false)).await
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

#[tokio::test]
async fn a_body_that_is_not_json_keeps_the_http_status() {
    let e = failed_with(Reply::error(500, "<!doctype html><title>500</title>")).await;
    let (code, message, _) = database(e);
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
        ExecuteError::ReadOnlyViolation { message } => {
            assert!(message.contains("ExecuteStatement"), "{message}")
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
            Some(ConnectError::Open { message }) => {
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
async fn access_denied_on_the_ping_is_no_connect_error() {
    let denied = Reply::error(400, aws_error("AccessDeniedException", "not authorized"));
    assert!(ping(vec![denied]).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn an_html_reply_or_no_reply_names_the_endpoint() {
    let html = || Reply::error(500, "<html>boom</html>");
    match ping(vec![html(), html(), html()]).await {
        Some(ConnectError::Open { message }) => assert!(
            message.contains(TARGET) && message.contains("HTTP 500"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
    match ping(vec![]).await {
        Some(ConnectError::Open { message }) => {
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
        Some(ConnectError::Open { message }) => {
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
        Some(ConnectError::Open { message }) => assert!(
            message.contains(TARGET) && message.contains("timeout"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_failed_refresh_is_pinned_and_reads_as_a_credentials_error() {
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
    let replay = Replay::new(vec![]);
    let client = replay.client_with(crate::dynamo::client::ClientSettings {
        credentials: SharedCredentialsProvider::new(seeded),
        credential_source: "profile `dev`".into(),
        ..test_settings(false, None)
    });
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
        Some(ConnectError::Open { message }) => assert!(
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

#[tokio::test]
async fn a_refused_channel_is_ssh_at_connect_and_on_statements_and_only_reads_retry() {
    let server = FakeServer::start(None, false, None).await;
    let dials = Dials::default();
    dials.refuse.store(true, Ordering::SeqCst);
    let client = tunnelled(&dials, server.port, up());
    let e = client.list_tables(None, Some(1)).await.unwrap_err();
    match connect_error(e, TARGET, "hint") {
        Some(ConnectError::SshTunnel { message }) => assert!(
            message.contains("would not open a channel to dynamodb.test.invalid:8000"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
    assert!(dials.dialled().len() >= 2, "the ping is a read and retried");
    let before = dials.dialled().len();
    match execute_error(client.execute_statement(select()).await.unwrap_err()) {
        ExecuteError::Database { code, message, .. } => {
            assert_eq!(code, "ssh");
            assert!(message.contains("would not open a channel"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(dials.dialled().len() >= before + 2, "a select is retried");
    let before = dials.dialled().len();
    let e = execute_error(client.execute_statement(insert()).await.unwrap_err());
    assert!(
        matches!(&e, ExecuteError::Database { code, .. } if code == "ssh"),
        "{e:?}"
    );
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
        Some(ConnectError::SshTunnel { message }) => assert_eq!(
            message,
            "the SSH tunnel closed (the SSH server ended the connection)"
        ),
        other => panic!("{other:?}"),
    }
    let e = execute_error(client.execute_statement(select()).await.unwrap_err());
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
    let e = execute_error(client.execute_statement(select()).await.unwrap_err());
    assert!(matches!(&e, ExecuteError::SessionEnded { .. }), "{e:?}");
    assert_eq!(
        dials.dialled().len(),
        1,
        "the statement rode the pooled channel"
    );
    assert_eq!(server.seen().len(), 2, "and was not retried");
}

#[tokio::test]
async fn a_dead_pooled_channel_with_the_link_up_stays_transport() {
    // The server drops every request after the first unanswered; the link stays up.
    let unrelated = Arc::new(AtomicBool::new(true));
    let server = FakeServer::start(None, true, Some((1, unrelated))).await;
    let dials = Dials::default();
    let client = tunnelled(&dials, server.port, up());
    client.list_tables(None, Some(1)).await.unwrap();
    let e = execute_error(client.execute_statement(insert()).await.unwrap_err());
    assert!(
        matches!(&e, ExecuteError::Database { code, .. } if code == "transport"),
        "{e:?}"
    );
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
    match execute_error(client.execute_statement(insert()).await.unwrap_err()) {
        ExecuteError::Database { code, message, .. } => {
            assert_eq!(code, "proxy");
            assert!(message.contains(&address), "{message}");
        }
        other => panic!("{other:?}"),
    }
}
