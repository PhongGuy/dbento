use std::time::Duration as Wait;

use serde_json::json;

use aws_sdk_dynamodb::config::{Credentials, SharedCredentialsProvider};

use super::*;
use crate::dynamo::ops::DynamoOp;
use crate::dynamo::replay::{Replay, Reply, aws_error, page, scanned, tables};
use crate::dynamo::statement::Kind;

fn req(kind: Kind, text: &str) -> StatementRequest<'_> {
    StatementRequest {
        kind,
        text,
        next_token: None,
        consistent_read: false,
    }
}

#[tokio::test]
async fn a_statement_is_sent_as_written_with_total_capacity_and_no_limit() {
    let replay = Replay::new(vec![Reply::ok(page(&[], None, None))]);
    let text = "SELECT * FROM \"t\" WHERE pk = 'a'";
    replay
        .client(false)
        .execute_statement(req(Kind::Select, text))
        .await
        .unwrap();
    let seen = replay.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].target, "ExecuteStatement");
    assert_eq!(
        seen[0].body,
        json!({ "Statement": text, "ReturnConsumedCapacity": "TOTAL" })
    );
}

#[tokio::test]
async fn a_next_token_and_consistent_read_ride_along_when_asked() {
    let replay = Replay::new(vec![Reply::ok(page(&[], None, None))]);
    let request = StatementRequest {
        kind: Kind::Select,
        text: "SELECT * FROM \"t\"",
        next_token: Some("tok-1"),
        consistent_read: true,
    };
    replay
        .client(false)
        .execute_statement(request)
        .await
        .unwrap();
    assert_eq!(
        replay.seen()[0].body,
        json!({ "Statement": "SELECT * FROM \"t\"", "ReturnConsumedCapacity": "TOTAL",
                "NextToken": "tok-1", "ConsistentRead": true })
    );
}

#[test]
fn reads_keep_three_attempts_and_their_connections() {
    let replay = Replay::new(vec![]);
    let client = replay.client(false);
    let retry = client
        .inner
        .config()
        .retry_config()
        .expect("a retry config");
    assert_eq!(
        retry.max_attempts(),
        3,
        "three attempts, not the SDK's four"
    );
    assert_eq!(retry.reconnect_mode(), ReconnectMode::ReuseAllConnections);
    assert!(
        retry
            .retry_spec()
            .is_some_and(|s| s.is_at_least(RetrySpec::V2_1)),
        "Retry Behavior 2.1"
    );
}

#[tokio::test(start_paused = true)]
async fn a_read_is_retried_but_a_write_or_unknown_statement_gets_one_attempt() {
    let failing = || -> Vec<Reply> {
        (0..4)
            .map(|_| Reply::error(500, aws_error("InternalServerError", "boom")))
            .collect()
    };
    let read = Replay::new(failing());
    assert!(
        read.client(false)
            .execute_statement(req(Kind::Select, "SELECT 1"))
            .await
            .is_err()
    );
    assert_eq!(read.seen().len(), 3, "the standard mode's three attempts");
    for kind in [Kind::Insert, Kind::Update, Kind::Delete, Kind::Other] {
        let once = Replay::new(failing());
        assert!(
            once.client(false)
                .execute_statement(req(kind, "x"))
                .await
                .is_err()
        );
        assert_eq!(once.seen().len(), 1, "{kind:?}");
    }
}

// A region no other test uses, so the drain cannot reach their retries even if quotas
// were shared per region.
#[tokio::test(start_paused = true)]
async fn draining_one_clients_retry_quota_leaves_another_clients_retries_alone() {
    let settings = || ClientSettings {
        region: "xx-quota-1".to_owned(),
        ..crate::dynamo::replay::test_settings(false, None)
    };
    let throttled = || Reply::error(400, aws_error("ThrottlingException", "slow down"));

    // Throttle the first client until a call goes out once with no retry: its quota is empty.
    let noisy = Replay::new((0..600).map(|_| throttled()).collect());
    let noisy_client = noisy.client_with(settings());
    let mut drained = false;
    for _ in 0..200 {
        let before = noisy.seen().len();
        let sent = noisy_client
            .execute_statement(req(Kind::Select, "SELECT 1"))
            .await;
        assert!(sent.is_err());
        if noisy.seen().len() - before == 1 {
            drained = true;
            break;
        }
    }
    assert!(drained, "the first client's retry quota never ran out");

    // A second client in the same region still retries its throttled read and succeeds.
    let quiet = Replay::new(vec![throttled(), Reply::ok(page(&[], None, None))]);
    let sent = quiet
        .client_with(settings())
        .execute_statement(req(Kind::Select, "SELECT 1"))
        .await;
    assert_eq!(quiet.seen().len(), 2, "the throttled read was retried");
    assert!(sent.is_ok());
}

#[tokio::test]
async fn a_read_only_client_refuses_writes_without_sending() {
    let replay = Replay::new(vec![]);
    let client = replay.client(true);
    for kind in [Kind::Insert, Kind::Update, Kind::Delete, Kind::Other] {
        match client.execute_statement(req(kind, "x")).await {
            Err(CallError::Refused(op)) => assert_eq!(op, DynamoOp::ExecuteStatement(kind)),
            Err(CallError::Sdk(_)) => panic!("{kind:?} reached the SDK"),
            Ok(_) => panic!("{kind:?} was sent"),
        }
    }
    assert!(replay.seen().is_empty());
}

#[tokio::test]
async fn a_read_only_view_refuses_writes_while_the_writable_client_still_sends_them() {
    let replay = Replay::new(vec![
        Reply::ok(page(&[], None, None)),
        Reply::ok(page(&[], None, None)),
    ]);
    let client = replay.client(false);
    let view = client.read_only_view();
    for kind in [Kind::Insert, Kind::Update, Kind::Delete, Kind::Other] {
        match view.execute_statement(req(kind, "x")).await {
            Err(CallError::Refused(op)) => assert_eq!(op, DynamoOp::ExecuteStatement(kind)),
            Err(CallError::Sdk(_)) => panic!("{kind:?} reached the SDK"),
            Ok(_) => panic!("{kind:?} was sent"),
        }
    }
    assert!(replay.seen().is_empty(), "the view sent a write");
    view.execute_statement(req(Kind::Select, "SELECT * FROM \"t\""))
        .await
        .unwrap();
    client
        .execute_statement(req(Kind::Insert, "INSERT INTO \"t\" VALUE {'pk': 'a'}"))
        .await
        .unwrap();
    assert_eq!(replay.seen().len(), 2, "both clients share one SDK client");
}

#[tokio::test]
async fn a_read_only_client_still_sends_catalog_calls_scans_and_selects() {
    let replay = Replay::new(vec![
        Reply::ok(tables(&[], None)),
        Reply::ok(r#"{"Table":{"TableName":"t"}}"#),
        Reply::ok(scanned(&[])),
        Reply::ok(page(&[], None, None)),
    ]);
    let client = replay.client(true);
    client.list_tables(None, Some(1)).await.unwrap();
    client.describe_table("t").await.unwrap();
    client.scan("t", 100).await.unwrap();
    client
        .execute_statement(req(Kind::Select, "SELECT * FROM \"t\""))
        .await
        .unwrap();
    let seen = replay.seen();
    let targets: Vec<&str> = seen.iter().map(|s| s.target.as_str()).collect();
    assert_eq!(
        targets,
        ["ListTables", "DescribeTable", "Scan", "ExecuteStatement"]
    );
    assert_eq!(seen[0].body, json!({ "Limit": 1 }));
    assert_eq!(seen[1].body, json!({ "TableName": "t" }));
    assert_eq!(seen[2].body, json!({ "TableName": "t", "Limit": 100 }));
}

fn identity(key: &str) -> crate::aws::identity::AwsIdentity {
    crate::aws::identity::AwsIdentity {
        region: "eu-west-1".into(),
        credentials: SharedCredentialsProvider::new(Credentials::new(key, "s", None, None, "test")),
        source: crate::aws::identity::STATIC_SOURCE.into(),
        who: crate::reached::AwsWho::Rotating,
    }
}

#[test]
fn settings_take_the_identity_and_the_endpoint_origin() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.a]\nengine = \"dynamodb\"\n\
        region = \"eu-west-1\"\nendpoint = \"http://LOCALHOST:5000/\"\nprofile = \"dev\"\n",
    )
    .unwrap();
    let ws = crate::workspace::Workspace::open(dir.path()).unwrap();
    let a = ClientSettings::from_identity(
        ws.declared("a").unwrap(),
        identity("AKIDA"),
        Some(Wait::from_secs(5)),
        true,
    )
    .unwrap();
    assert_eq!(
        (a.region.as_str(), a.endpoint.as_deref()),
        ("eu-west-1", Some("http://localhost:5000"))
    );
    assert_eq!(
        (a.operation_timeout, a.read_only, a.connect_timeout),
        (Some(Wait::from_secs(5)), true, CONNECT_TIMEOUT)
    );
    assert_eq!(a.credential_source, crate::aws::identity::STATIC_SOURCE);
}

#[tokio::test]
async fn the_client_asks_its_provider_once_across_calls() {
    let (fake, calls) = crate::aws::fake::Fake::new(crate::aws::fake::Outcome::Ok("AKIDNEXT"));
    let seeded = crate::aws::seeded::Seeded::new(
        Credentials::new("AKIDSEED", "s", None, None, "test"),
        SharedCredentialsProvider::new(fake),
        "profile `dev`".into(),
        Some("dev".into()),
    );
    let replay = Replay::new(vec![
        Reply::ok(tables(&["a"], None)),
        Reply::ok(tables(&["a"], None)),
    ]);
    let client = replay.client_with(ClientSettings {
        credentials: SharedCredentialsProvider::new(seeded),
        ..crate::dynamo::replay::test_settings(false, None)
    });
    client.list_tables(None, Some(1)).await.unwrap();
    client.list_tables(None, Some(1)).await.unwrap();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the seed served the first call, the cache the second"
    );
    assert_eq!(replay.seen().len(), 2);
}
