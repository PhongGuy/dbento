use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::dynamo::replay::{
    Replay, Reply, SECRET, TARGET, aws_error, described, orders, page, tables, test_settings,
};
use crate::introspect::RelationRef;
use crate::session::{
    ConnectError, Driver, ExecuteError, Flavor, Limits, OnTruncate, ReadOnlyEnforcement,
    ServerInfo, StreamItem, Writes,
};

async fn session(replay: &Replay, read_only: bool, consistent: bool) -> DynamoSession {
    DynamoSession::open(
        test_settings(read_only, None),
        TARGET.to_owned(),
        consistent,
        replay.http(),
    )
    .await
    .unwrap()
}

fn ping() -> Reply {
    Reply::ok(tables(&[], None))
}

/// Runs every statement of `text` to its end; the first error stops the script.
async fn run(s: &mut DynamoSession, text: &str) -> Result<Vec<Vec<String>>, ExecuteError> {
    let mut script = s.start_script(text);
    let mut names = Vec::new();
    while let Some(prepared) = DynamoSession::prepare_next(&mut script).await {
        prepared?;
        let (columns, mut stream) = DynamoSession::execute(&mut script, Limits::default()).await?;
        names.push(columns.iter().map(|c| c.name().to_owned()).collect());
        while let StreamItem::Batch(_) = DynamoSession::next_event(&mut stream).await? {}
    }
    Ok(names)
}

fn statements(replay: &Replay) -> Vec<Value> {
    replay
        .seen()
        .into_iter()
        .filter(|s| s.target == "ExecuteStatement")
        .map(|s| s.body)
        .collect()
}

#[tokio::test]
async fn open_pings_with_one_table_and_reports_the_api_version() {
    let replay = Replay::new(vec![ping()]);
    let s = session(&replay, false, false).await;
    assert_eq!(
        (replay.seen()[0].target.as_str(), &replay.seen()[0].body),
        ("ListTables", &json!({ "Limit": 1 }))
    );
    assert_eq!(
        s.server(),
        ServerInfo {
            flavor: Flavor::DynamoDb,
            version: (2012, 8, 10)
        }
    );
    assert_eq!(
        s.read_only_level(true),
        Some(ReadOnlyEnforcement::BestEffort)
    );
    assert_eq!(s.read_only_level(false), None);
}

#[tokio::test]
async fn a_bad_key_fails_open_without_the_secret_and_a_denied_ping_connects() {
    let bad = Replay::new(vec![Reply::error(
        400,
        aws_error("UnrecognizedClientException", "invalid token"),
    )]);
    match DynamoSession::open(
        test_settings(false, None),
        TARGET.to_owned(),
        false,
        bad.http(),
    )
    .await
    {
        Err(ConnectError::Open { message, .. }) => assert!(
            message.contains("UnrecognizedClientException") && !message.contains(SECRET),
            "{message}"
        ),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("connected with a bad key"),
    }
    let denied = Replay::new(vec![Reply::error(
        400,
        aws_error("AccessDeniedException", "no ListTables"),
    )]);
    session(&denied, false, false).await;
}

#[tokio::test]
async fn statements_are_sent_as_their_ranges_never_the_script() {
    let replay = Replay::new(vec![
        ping(),
        Reply::ok(page(&[], None, None)),
        Reply::ok(page(&[], None, None)),
    ]);
    let mut s = session(&replay, false, false).await;
    run(&mut s, "-- lead\nSELECT pk FROM \"t\";\n/* /* */ SELECT pk FROM \"t\" */ DELETE FROM \"t\" WHERE pk = 'a' ;").await.unwrap();
    let bodies = statements(&replay);
    let sent: Vec<&str> = bodies
        .iter()
        .map(|b| b["Statement"].as_str().unwrap())
        .collect();
    assert_eq!(
        sent,
        [
            "SELECT pk FROM \"t\"",
            "SELECT pk FROM \"t\" */ DELETE FROM \"t\" WHERE pk = 'a'"
        ]
    );
}

#[tokio::test]
async fn a_read_only_session_refuses_writes_and_unknown_before_sending() {
    let replay = Replay::new(vec![ping()]);
    let mut s = session(&replay, true, false).await;
    for (text, writes) in [
        ("INSERT INTO \"t\" VALUE {'pk': 'a'}", Writes::Yes),
        ("UPDATE \"t\" SET v = 1 WHERE pk = 'a'", Writes::Yes),
        ("DELETE FROM \"t\" WHERE pk = 'a'", Writes::Yes),
        (
            "EXISTS(SELECT * FROM \"t\" WHERE pk = 'a')",
            Writes::Unknown,
        ),
    ] {
        let mut script = s.start_script(text);
        let prepared = DynamoSession::prepare_next(&mut script)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prepared.classification.writes, writes, "{text}");
        match DynamoSession::execute(&mut script, Limits::default()).await {
            Err(e @ ExecuteError::ReadOnlyViolation { .. }) => {
                let told = e.unsure_write(crate::Engine::Dynamodb, text);
                assert_eq!(told, None, "it was never sent");
            }
            Err(other) => panic!("{text}: {other}"),
            Ok(_) => panic!("{text} ran"),
        }
    }
    assert_eq!(replay.seen().len(), 1, "only the ping was sent");
}

#[tokio::test]
async fn a_gated_script_on_a_writable_session_refuses_writes_before_sending() {
    let replay = Replay::new(vec![ping(), Reply::ok(page(&[], None, None))]);
    let mut s = session(&replay, false, false).await;
    for text in [
        "INSERT INTO \"t\" VALUE {'pk': 'a'}",
        "DELETE FROM \"t\" WHERE pk = 'a'",
        "EXISTS(SELECT * FROM \"t\" WHERE pk = 'a')",
    ] {
        let mut script = s.start_gated_script(text);
        DynamoSession::prepare_next(&mut script)
            .await
            .unwrap()
            .unwrap();
        match DynamoSession::execute(&mut script, Limits::default()).await {
            Err(e @ ExecuteError::ReadOnlyViolation { .. }) => {
                let told = e.unsure_write(crate::Engine::Dynamodb, text);
                assert_eq!(told, None, "it was never sent");
            }
            Err(other) => panic!("{text}: {other}"),
            Ok(_) => panic!("{text} ran"),
        }
    }
    assert_eq!(replay.seen().len(), 1, "only the ping was sent");
    run(&mut s, "SELECT pk FROM \"t\"").await.unwrap();
    assert!(!s.read_only, "the session stays writable");
}

#[tokio::test]
async fn consistent_read_goes_with_table_selects_only() {
    let empty = || Reply::ok(page(&[], None, None));
    let t = json!({ "TableName": "t", "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }],
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }] });
    // The insert has no projection, so its key lookup comes before it.
    let replay = Replay::new(vec![
        ping(),
        empty(),
        empty(),
        Reply::ok(described(t)),
        empty(),
    ]);
    let mut s = session(&replay, false, true).await;
    run(
        &mut s,
        "SELECT pk FROM \"t\"; SELECT pk FROM \"t\".\"i\"; INSERT INTO \"t\" VALUE {'pk': 'a'}",
    )
    .await
    .unwrap();
    let consistent: Vec<Option<bool>> = statements(&replay)
        .iter()
        .map(|b| b.get("ConsistentRead").and_then(Value::as_bool))
        .collect();
    assert_eq!(consistent, [Some(true), None, None]);
}

#[tokio::test]
async fn an_index_target_takes_its_tables_key_columns_from_one_lookup() {
    let item = json!({ "sk": { "N": "1" }, "pk": { "S": "a" }, "x": { "S": "v" } });
    let replay = Replay::new(vec![
        ping(),
        Reply::ok(described(orders())),
        Reply::ok(page(std::slice::from_ref(&item), None, None)),
        Reply::ok(page(&[item], None, None)),
    ]);
    let mut s = session(&replay, false, false).await;
    let names = run(
        &mut s,
        "SELECT * FROM \"orders\".\"by_status\"; SELECT * FROM \"orders\"",
    )
    .await
    .unwrap();
    assert_eq!(names, [vec!["pk", "sk", "x"], vec!["pk", "sk", "x"]]);
    let lookups: Vec<Value> = replay
        .seen()
        .into_iter()
        .filter(|s| s.target == "DescribeTable")
        .map(|s| s.body)
        .collect();
    assert_eq!(lookups, [json!({ "TableName": "orders" })]);
}

#[tokio::test]
async fn a_failed_key_lookup_still_runs_the_statement() {
    let item = json!({ "pk": { "S": "a" }, "b": { "S": "v" } });
    let replay = Replay::new(vec![
        ping(),
        Reply::error(400, aws_error("AccessDeniedException", "no DescribeTable")),
        Reply::ok(page(&[item], None, None)),
    ]);
    let mut s = session(&replay, false, false).await;
    assert_eq!(
        run(&mut s, "SELECT * FROM \"t\"").await.unwrap(),
        [vec!["b", "pk"]]
    );
}

#[tokio::test]
async fn a_failed_key_lookup_is_asked_again_by_the_next_statement() {
    let item = json!({ "pk": { "S": "a" }, "b": { "S": "v" } });
    let t = json!({ "TableName": "t", "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }],
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }] });
    let replay = Replay::new(vec![
        ping(),
        Reply::error(400, aws_error("AccessDeniedException", "no DescribeTable")),
        Reply::ok(page(std::slice::from_ref(&item), None, None)),
        Reply::ok(described(t)),
        Reply::ok(page(&[item], None, None)),
    ]);
    let mut s = session(&replay, false, false).await;
    run(&mut s, "SELECT * FROM \"t\"; SELECT * FROM \"t\"")
        .await
        .unwrap();
    let lookups = replay
        .seen()
        .into_iter()
        .filter(|s| s.target == "DescribeTable")
        .count();
    assert_eq!(lookups, 2, "the failed lookup must not be cached");
}

#[tokio::test]
async fn a_cancel_before_execute_sends_nothing_and_settle_spends_it() {
    let replay = Replay::new(vec![ping(), Reply::ok(page(&[], None, None))]);
    let mut s = session(&replay, false, false).await;
    let mut script = s.start_script("SELECT pk FROM \"t\"");
    DynamoSession::prepare_next(&mut script)
        .await
        .unwrap()
        .unwrap();
    s.cancel_handle().cancel();
    let stopped = DynamoSession::execute(&mut script, Limits::default()).await;
    assert!(matches!(stopped.err(), Some(ExecuteError::Cancelled)));
    assert!(statements(&replay).is_empty());
    s.settle().await.unwrap();
    run(&mut s, "SELECT pk FROM \"t\"").await.unwrap();
}

#[tokio::test]
async fn a_close_cut_ends_the_session() {
    let two = json!([{ "pk": { "S": "a" } }, { "pk": { "S": "b" } }]);
    let replay = Replay::new(vec![
        ping(),
        Reply::ok(page(two.as_array().unwrap(), None, None)),
    ]);
    let mut s = session(&replay, false, false).await;
    let mut script = s.start_script("SELECT pk FROM \"t\"; SELECT pk FROM \"t\"");
    DynamoSession::prepare_next(&mut script)
        .await
        .unwrap()
        .unwrap();
    let close = Limits {
        max_rows: Some(1),
        max_bytes: None,
        on_truncate: OnTruncate::Close,
    };
    let (_, mut stream) = DynamoSession::execute(&mut script, close).await.unwrap();
    while let StreamItem::Batch(_) = DynamoSession::next_event(&mut stream).await.unwrap() {}
    assert!(matches!(
        DynamoSession::prepare_next(&mut script).await,
        Some(Err(ExecuteError::SessionClosed))
    ));
    assert!(matches!(s.settle().await, Err(ExecuteError::SessionClosed)));
}

#[tokio::test]
async fn key_columns_come_from_one_describe_and_never_scan() {
    let replay = Replay::new(vec![ping(), Reply::ok(described(orders()))]);
    let mut s = session(&replay, false, false).await;
    let rel = RelationRef::new("eu-west-1", "orders");
    for _ in 0..2 {
        let got: Vec<(String, String, Option<u16>, bool)> = s
            .key_columns(&rel)
            .await
            .unwrap()
            .iter()
            .map(|c| {
                let (name, ty) = (c.name().to_owned(), c.type_name().to_owned());
                (name, ty, c.primary_key(), c.inferred())
            })
            .collect();
        assert_eq!(
            got,
            [
                ("pk".to_owned(), "S".to_owned(), Some(1), false),
                ("sk".to_owned(), "N".to_owned(), Some(2), false)
            ]
        );
    }
    let targets: Vec<String> = replay.seen().into_iter().map(|s| s.target).collect();
    assert_eq!(
        targets,
        ["ListTables", "DescribeTable"],
        "the second call is cached"
    );
}

#[tokio::test]
async fn keys_and_columns_of_another_region_or_a_missing_table_are_empty() {
    let missing = || {
        Reply::error(
            400,
            aws_error("ResourceNotFoundException", "Requested resource not found"),
        )
    };
    let replay = Replay::new(vec![ping(), missing(), missing()]);
    let mut s = session(&replay, false, false).await;
    let elsewhere = RelationRef::new("us-east-1", "orders");
    assert!(s.key_columns(&elsewhere).await.unwrap().is_empty());
    assert!(s.columns(&elsewhere).await.unwrap().is_empty());
    assert!(
        s.relation_objects(&elsewhere)
            .await
            .unwrap()
            .indexes()
            .is_empty()
    );
    let gone = RelationRef::new("eu-west-1", "gone");
    assert!(s.key_columns(&gone).await.unwrap().is_empty());
    assert!(s.columns(&gone).await.unwrap().is_empty());
    let lookups = replay
        .seen()
        .into_iter()
        .filter(|s| s.target == "DescribeTable")
        .count();
    assert_eq!(
        lookups, 2,
        "another region asks nothing; a missing table is not cached"
    );
}

const IMDS_CREDENTIALS: &str = r#"{"Code":"Success","LastUpdated":"2026-11-29T00:00:00Z","Type":"AWS-HMAC","AccessKeyId":"ASIAIMDS","SecretAccessKey":"imds-secret","Token":"imds-session","Expiration":"2099-01-01T00:00:00Z"}"#;
const ASSUME_ROLE: &str = "<AssumeRoleResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><AssumeRoleResult><AssumedRoleUser><AssumedRoleId>AROADBENTO:dbento</AssumedRoleId><Arn>arn:aws:sts::123456789012:assumed-role/dbento/dbento</Arn></AssumedRoleUser><Credentials><AccessKeyId>ASIAROLE</AccessKeyId><SecretAccessKey>role-secret</SecretAccessKey><SessionToken>role-session</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult><ResponseMetadata><RequestId>dbento</RequestId></ResponseMetadata></AssumeRoleResponse>";

#[tokio::test]
async fn credentials_resolve_on_the_direct_client_and_only_the_api_rides_the_tunnel() {
    use crate::Workspace;
    use crate::aws::replay::{RawReplay, RawReply};
    use crate::aws::tunnel::fake_server::{Dials, FakeServer, ca_roots, up};
    use crate::aws::tunnel::tunnelled_client_with;
    use crate::session::ConnectParams;

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("aws-config");
    std::fs::write(
        &config,
        "[profile ec2]\nrole_arn = arn:aws:iam::123456789012:role/dbento\ncredential_source = Ec2InstanceMetadata\n",
    )
    .unwrap();
    let ws = Workspace::from_text(
        dir.path().to_path_buf(),
        &dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.dy]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"https://dynamodb.test.invalid\"\nprofile = \"ec2\"\n",
    )
    .unwrap();
    let conn = ws.declared("dy").unwrap();
    let creds = RawReplay::new(vec![
        RawReply::status(200)
            .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
            .body("imds-token"),
        RawReply::status(200).body("dbento-role"),
        RawReply::status(200).body(IMDS_CREDENTIALS),
        RawReply::status(200).xml(ASSUME_ROLE),
    ]);
    let tls = dbento_testkit::named_tls(&["dynamodb.test.invalid"]);
    let server = FakeServer::start(Some(&tls), true, None).await;
    let dials = Dials::default();
    let api = tunnelled_client_with(dials.to(server.port), up(), ca_roots(&tls));
    let no_aws_env = |_: &str| -> Option<String> { None };
    let session = DynamoSession::connect_with(
        ConnectParams::for_tests(conn, None, dir.path()),
        &no_aws_env,
        &AwsFiles::Only(config),
        creds.http(),
        api,
    )
    .await
    .unwrap();
    assert_eq!(session.region, "eu-west-1");
    // A role's account comes with its first credentials, so a refresh within it stays silent.
    let role = AwsWho::Account("123456789012".to_owned());
    assert!(session.reached() == Some(("eu-west-1".to_owned(), role)));
    let uris: Vec<String> = creds.seen().into_iter().map(|s| s.uri).collect();
    assert_eq!(uris.len(), 4, "{uris:?}");
    assert!(
        uris[..3]
            .iter()
            .all(|u| u.starts_with("http://169.254.169.254/")),
        "instance metadata went to the direct client: {uris:?}"
    );
    assert!(
        uris[3].contains("sts."),
        "STS went to the direct client: {uris:?}"
    );
    let dialled = dials.dialled();
    assert!(!dialled.is_empty());
    assert!(
        dialled
            .iter()
            .all(|d| d == &("dynamodb.test.invalid".to_owned(), 443)),
        "only the DynamoDB endpoint went through the tunnel: {dialled:?}"
    );
    let api_seen = server.seen();
    assert_eq!(
        api_seen[0].target.as_deref(),
        Some("DynamoDB_20120810.ListTables")
    );
    assert!(
        api_seen[0]
            .authorization
            .as_deref()
            .is_some_and(|a| a.contains("Credential=ASIAROLE/")),
        "the ping was signed with the role's keys: {api_seen:?}"
    );
}

/// A settle or a close tells only of a write whose caller had gone, never what its caller heard.
#[tokio::test]
async fn a_lost_answer_is_told_by_its_statement_and_never_by_a_settle_or_a_close() {
    use crate::aws::tunnel::fake_server::FakeServer;
    use std::sync::{Arc, atomic::AtomicBool};
    tokio::time::timeout(Duration::from_secs(30), async {
        // The server answers the ping and drops the next request's connection unanswered.
        let dropped = Arc::new(AtomicBool::new(true));
        let server = FakeServer::start(None, true, Some((1, dropped))).await;
        let mut settings = test_settings(false, None);
        settings.endpoint = Some(format!("http://127.0.0.1:{}", server.port));
        let http = crate::aws::https_client();
        let mut s = DynamoSession::open(settings, TARGET.to_owned(), false, http)
            .await
            .unwrap();
        let r = run(&mut s, "INSERT INTO \"t\" VALUE {'pk': '1'}").await;
        assert!(
            matches!(
                r,
                Err(ExecuteError::AnswerLost {
                    session_open: true,
                    ..
                })
            ),
            "{r:?}"
        );
        let writes = server
            .seen()
            .into_iter()
            .filter(|s| s.target.as_deref() == Some("DynamoDB_20120810.ExecuteStatement"));
        assert_eq!(writes.count(), 1, "the write went out once");
        assert!(s.settle().await.is_ok());
        assert!(s.settle().await.is_ok());
        assert!(s.close().await.is_ok());
    })
    .await
    .expect("the test did not end within 30 s");
}

const DROPPED_WRITE: &str = "INSERT INTO \"t\" VALUE {'pk': 'a'}";

/// The answers to the ping, the write's key lookup, the write itself after a minute, and `then`.
fn slow_write(then: Vec<Reply>) -> Replay {
    let mut replies = vec![
        ping(),
        Reply::error(400, aws_error("AccessDeniedException", "no DescribeTable")),
        Reply::ok(page(&[], None, None)).after(Duration::from_secs(60)),
    ];
    replies.extend(then);
    Replay::new(replies)
}

/// Executes `text` and drops the call after a second, with its statement sent and unanswered.
async fn give_up(s: &mut DynamoSession, replay: &Replay, text: &str) {
    let before = statements(replay).len();
    let mut script = s.start_script(text);
    let prepared = DynamoSession::prepare_next(&mut script).await;
    prepared.unwrap().unwrap();
    let execute = DynamoSession::execute(&mut script, Limits::default());
    let gave_up = tokio::time::timeout(Duration::from_secs(1), execute).await;
    assert!(gave_up.is_err(), "answered before the drop");
    assert_eq!(statements(replay).len(), before + 1, "it was sent");
}

/// Whether `r` says that a dropped write's answer never came.
fn given_up<T>(r: &Result<T, ExecuteError>, open: bool) -> bool {
    matches!(r, Err(ExecuteError::AnswerLost { reason, session_open, .. })
        if reason.contains("given up") && *session_open == open)
}

#[tokio::test(start_paused = true)]
async fn a_write_dropped_before_its_answer_is_told_once_by_the_settle() {
    let replay = slow_write(vec![Reply::ok(page(&[], None, None))]);
    let mut s = session(&replay, false, false).await;
    give_up(&mut s, &replay, DROPPED_WRITE).await;
    let settled = s.settle().await;
    assert!(given_up(&settled, true), "{settled:?}");
    let again = s.settle().await;
    assert!(again.is_ok(), "told twice: {again:?}");
    run(&mut s, "SELECT pk FROM \"t\"").await.unwrap();
    assert!(s.close().await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_write_dropped_before_its_answer_is_told_by_the_close() {
    let replay = slow_write(Vec::new());
    let mut s = session(&replay, false, false).await;
    give_up(&mut s, &replay, DROPPED_WRITE).await;
    let closed = s.close().await;
    assert!(given_up(&closed, false), "{closed:?}");
}

/// Gives up a write, then ends the session with a SELECT cut under `Close` in the same script.
async fn dropped_then_closed() -> (DynamoSession, DynamoScript) {
    let two = [json!({ "pk": { "S": "a" } }), json!({ "pk": { "S": "b" } })];
    let replay = slow_write(vec![Reply::ok(page(&two, None, None))]);
    let mut s = session(&replay, false, false).await;
    give_up(&mut s, &replay, DROPPED_WRITE).await;
    let mut script = s.start_script("SELECT pk FROM \"t\"; SELECT pk FROM \"t\"");
    let prepared = DynamoSession::prepare_next(&mut script).await;
    prepared.unwrap().unwrap();
    let close = Limits {
        max_rows: Some(1),
        max_bytes: None,
        on_truncate: OnTruncate::Close,
    };
    let (_, mut stream) = DynamoSession::execute(&mut script, close).await.unwrap();
    while let StreamItem::Batch(_) = DynamoSession::next_event(&mut stream).await.unwrap() {}
    (s, script)
}

#[tokio::test(start_paused = true)]
async fn a_closed_session_still_tells_of_a_dropped_write_and_only_once() {
    let (mut s, mut script) = dropped_then_closed().await;
    let next = DynamoSession::prepare_next(&mut script).await.unwrap();
    assert!(given_up(&next.map(|_| ()), false));
    let settled = s.settle().await;
    assert!(
        matches!(settled, Err(ExecuteError::SessionClosed)),
        "told twice: {settled:?}"
    );

    let (mut s, _script) = dropped_then_closed().await;
    let settled = s.settle().await;
    assert!(given_up(&settled, false), "{settled:?}");
}

#[tokio::test(start_paused = true)]
async fn a_dropped_read_or_a_write_never_polled_leaves_nothing_to_tell() {
    let slow = Reply::ok(page(&[], None, None)).after(Duration::from_secs(60));
    let replay = Replay::new(vec![ping(), slow]);
    let mut s = session(&replay, false, false).await;
    give_up(&mut s, &replay, "SELECT pk FROM \"t\"").await;
    assert!(s.settle().await.is_ok(), "a read saves nothing");

    let mut script = s.start_script(DROPPED_WRITE);
    let prepared = DynamoSession::prepare_next(&mut script).await;
    prepared.unwrap().unwrap();
    drop(DynamoSession::execute(&mut script, Limits::default()));
    assert_eq!(statements(&replay).len(), 1, "the write was never sent");
    assert!(s.settle().await.is_ok());
    assert!(s.close().await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_stopped_write_whose_caller_heard_the_stop_is_not_told_again() {
    let replay = slow_write(Vec::new());
    let mut s = session(&replay, false, false).await;
    let cancel = s.cancel_handle();
    let stop = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
    };
    let (r, ()) = tokio::join!(run(&mut s, DROPPED_WRITE), stop);
    assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
    assert_eq!(statements(&replay).len(), 1, "it was sent");
    assert!(s.settle().await.is_ok());

    let replay = slow_write(Vec::new());
    let timed = test_settings(false, Some(Duration::from_secs(1)));
    let mut s = DynamoSession::open(timed, TARGET.to_owned(), false, replay.http())
        .await
        .unwrap();
    let r = run(&mut s, DROPPED_WRITE).await;
    assert!(matches!(r, Err(ExecuteError::Timeout)), "{r:?}");
    assert!(s.settle().await.is_ok());
}
