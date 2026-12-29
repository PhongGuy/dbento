//! What only a replica set shows: change streams and read preference.
#![cfg(feature = "mongodb")]

use std::time::Duration;

use crate::support::{code_of, failure, one, read};
use bson::doc;
use dbento_core::{
    ExecuteError, IntrospectError, Limits, RelationRef, Session, SessionOptions, Workspace, Writes,
    connect,
};
use dbento_testkit::{MgReplicaSet, mongo_replica_set};

/// The set has no secondary, so a read that honours this fails selection, and fails fast.
const SECONDARY: &str = "readPreference=secondary&serverSelectionTimeoutMS=200";

/// A session on `set` with `query` in its URI; the workspace folder lives as long as the session.
async fn session(
    set: &MgReplicaSet,
    query: &str,
    o: SessionOptions,
) -> (tempfile::TempDir, Session) {
    let dir = tempfile::tempdir().unwrap();
    let uri = set.uri(query);
    let toml = format!("dbento = 1\n[connections.set]\nengine = \"mongodb\"\nuri = \"{uri}\"\n");
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let conn = ws.declared("set").unwrap();
    let session = connect(&ws, conn, None, o).await.unwrap();
    (dir, session)
}

// A change stream has no end of its own, and only the client-side deadline can stop one. The
// count takes the stream through its `pipeline` option.
#[tokio::test]
async fn a_change_stream_stops_at_the_statement_timeout() {
    let set = mongo_replica_set().await;
    set.run(doc! { "create": "t" }).await;
    let mut o = SessionOptions::default();
    o.statement_timeout = Some(Duration::from_millis(100));
    let (_dir, mut s) = session(&set, "retryReads=false", o).await;
    for statement in [
        "db.t.aggregate([{$changeStream: {}}])",
        "db.t.countDocuments({}, {pipeline: [{$changeStream: {}}]})",
    ] {
        let stopped = tokio::time::timeout(Duration::from_secs(6), failure(&mut s, statement))
            .await
            .unwrap_or_else(|_| panic!("{statement} outlived its timeout"));
        assert!(matches!(stopped, ExecuteError::Timeout), "{stopped:?}");
    }
}

#[tokio::test]
async fn a_read_goes_where_the_uri_says() {
    let set = mongo_replica_set().await;
    set.run(doc! { "insert": "t", "documents": [{ "_id": 1 }] })
        .await;
    for statement in [
        "db.t.find()",
        "db.t.aggregate([])",
        "db.runCommand({find: 't'})",
        "db.t.countDocuments()",
        "db.t.estimatedDocumentCount()",
        "db.t.distinct('_id')",
        "db.stats()",
    ] {
        // A lost server closes the session, so each statement needs its own.
        let (_dir, mut s) = session(&set, SECONDARY, SessionOptions::default()).await;
        let failed = failure(&mut s, statement).await;
        assert!(
            matches!(failed, ExecuteError::SessionClosed),
            "{statement}: {failed:?}"
        );
    }
    let (_dir, mut s) = session(
        &set,
        "readPreference=primaryPreferred&serverSelectionTimeoutMS=200",
        SessionOptions::default(),
    )
    .await;
    assert_eq!(read(&mut s, "db.t.find()").await.rows.len(), 1);
}

#[tokio::test]
async fn a_catalog_read_goes_where_the_uri_says() {
    let set = mongo_replica_set().await;
    let closed =
        |e: IntrospectError| matches!(e, IntrospectError::Execute(ExecuteError::SessionClosed));
    let t = RelationRef::new("app", "t");

    let (_dir, mut s) = session(&set, SECONDARY, SessionOptions::default()).await;
    assert!(closed(s.schemas().await.unwrap_err()));
    let (_dir, mut s) = session(&set, SECONDARY, SessionOptions::default()).await;
    assert!(closed(s.relations("app").await.unwrap_err()));
    let (_dir, mut s) = session(&set, SECONDARY, SessionOptions::default()).await;
    assert!(closed(s.columns(&t).await.unwrap_err()));
    let (_dir, mut s) = session(&set, SECONDARY, SessionOptions::default()).await;
    assert!(closed(s.relation_objects(&t).await.unwrap_err()));
}

#[tokio::test]
async fn a_write_stays_on_the_primary_whatever_the_uri_says() {
    let set = mongo_replica_set().await;
    let (_dir, mut s) = session(&set, SECONDARY, SessionOptions::default()).await;
    let inserted = one(&mut s, "db.t.insertOne({a: 1})", Limits::default()).await;
    assert_eq!(inserted.outcome.rows_affected, Some(1));
    let raw = "db.runCommand({insert: 't', documents: [{a: 2}]})";
    assert_eq!(read(&mut s, raw).await.rows.len(), 1);
    // `Unknown` may write, so it gets the default as well.
    let unknown = "db.runCommand({createRole: 'r', privileges: [], roles: []})";
    {
        let mut script = s.script(unknown);
        let p = script.next().await.unwrap().unwrap();
        assert_eq!(p.classification().writes, Writes::Unknown);
    }
    assert_eq!(read(&mut s, unknown).await.rows.len(), 1);
    let made = set.run(doc! { "rolesInfo": "r" }).await;
    assert_eq!(made.get_array("roles").unwrap().len(), 1);
}

/// A replica set whose `app.t` holds two documents.
async fn two_documents() -> MgReplicaSet {
    let set = mongo_replica_set().await;
    set.run(doc! { "insert": "t", "documents": [{ "_id": 1 }, { "_id": 2 }] })
        .await;
    set
}

async fn count(set: &MgReplicaSet, collection: &str) -> i32 {
    let reply = set.run(doc! { "count": collection }).await;
    reply.get_i32("n").unwrap()
}

// No set of one member can confirm five, so each write lands and its concern fails.
const CONCERN: &str = "writeConcern: {w: 5, wtimeout: 100}";

#[tokio::test]
async fn an_aggregate_that_writes_tells_its_write_concern_error() {
    let set = two_documents().await;
    let (_dir, mut s) = session(&set, "retryReads=false", SessionOptions::default()).await;
    for (into, statement) in [
        (
            "a",
            format!("db.t.aggregate([{{$merge: 'a'}}], {{{CONCERN}}})"),
        ),
        (
            "b",
            format!("db.t.aggregate([{{$out: 'b'}}], {{{CONCERN}}})"),
        ),
        (
            "c",
            format!(
                "db.runCommand({{aggregate: 't', pipeline: [{{$merge: {{into: 'c'}}}}], \
                 cursor: {{}}, {CONCERN}}})"
            ),
        ),
        (
            "d",
            format!(
                "db.getSiblingDB('app').runCommand({{aggregate: 't', pipeline: [{{$out: 'd'}}], \
                 cursor: {{}}, {CONCERN}}})"
            ),
        ),
        // With an empty first batch the server writes at the `getMore`, whose reply tells it.
        (
            "e",
            format!("db.t.aggregate([{{$merge: 'e'}}], {{batchSize: 0, {CONCERN}}})"),
        ),
        (
            "f",
            format!("db.t.countDocuments({{}}, {{pipeline: [{{$out: 'f'}}], {CONCERN}}})"),
        ),
    ] {
        let failed = failure(&mut s, &statement).await;
        assert!(failed.write_unconfirmed(), "{statement}: {failed:?}");
        let text = failed.to_string();
        assert!(
            text.contains("the server did not confirm the write concern")
                && text.contains("check the data before running it again"),
            "{statement}: {text}"
        );
        assert_eq!(code_of(failed), "UnsatisfiableWriteConcern", "{statement}");
        assert_eq!(count(&set, into).await, 2, "{statement}");
    }
    // The same failure of an insert, which can also say how much it wrote.
    let insert = format!("db.i.insertMany([{{}}], {{{CONCERN}}})");
    let failed = failure(&mut s, &insert).await;
    assert!(failed.write_unconfirmed(), "{failed:?}");
    assert_eq!(code_of(failed), "UnsatisfiableWriteConcern");
}

#[tokio::test]
async fn an_aggregate_that_writes_ends_with_no_rows() {
    let set = two_documents().await;
    let (_dir, mut s) = session(&set, "retryReads=false", SessionOptions::default()).await;
    let mut one_row = Limits::default();
    one_row.max_rows = Some(1);
    for (into, limits, statement) in [
        (
            "a",
            Limits::default(),
            "db.t.aggregate([{$merge: 'a'}], {writeConcern: {w: 1}})",
        ),
        ("b", one_row, "db.t.aggregate([{$out: 'b'}])"),
        (
            "c",
            Limits::default(),
            "db.t.aggregate([{$merge: 'c'}], {batchSize: 0})",
        ),
        (
            "d",
            one_row,
            "db.runCommand({aggregate: 't', pipeline: [{$out: 'd'}], cursor: {batchSize: 0}})",
        ),
    ] {
        let ran = one(&mut s, statement, limits).await;
        assert!(ran.rows.is_empty(), "{statement}");
        assert_eq!(ran.outcome.rows, 0, "{statement}");
        assert!(!ran.outcome.truncated, "{statement}");
        assert_eq!(count(&set, into).await, 2, "{statement}");
    }
}

#[tokio::test]
async fn an_aggregate_that_only_names_a_write_stage_returns_its_rows() {
    let set = two_documents().await;
    let (_dir, mut s) = session(&set, "retryReads=false", SessionOptions::default()).await;
    for stage in ["$out", "$merge"] {
        let read_only = format!(
            "db.t.aggregate([{{$project: {{a: {{$literal: {{{stage}: 'x'}}}}}}}}], {{{CONCERN}}})"
        );
        assert_eq!(read(&mut s, &read_only).await.rows.len(), 2, "{read_only}");
    }
    assert_eq!(count(&set, "x").await, 0);
}

#[tokio::test]
async fn a_stop_during_an_aggregate_that_writes_tells_its_failure_at_the_settle() {
    let set = two_documents().await;
    let (_dir, mut s) = session(&set, "retryReads=false", SessionOptions::default()).await;
    let handle = s.cancel_handle();
    let stop = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.cancel();
    });
    let slow = format!(
        "db.t.aggregate([{{$limit: 1}}, {{$match: {{$expr: {{$function: {{\
         body: 'function() {{ sleep(1500); return true; }}', args: [], lang: 'js'}}}}}}}}, \
         {{$merge: 'late'}}], {{{CONCERN}}})"
    );
    let stopped = failure(&mut s, &slow).await;
    assert!(matches!(stopped, ExecuteError::Cancelled), "{stopped:?}");
    stop.await.unwrap();
    let told = s.settle().await.unwrap_err();
    assert!(told.write_unconfirmed(), "{told:?}");
    assert_eq!(code_of(told), "UnsatisfiableWriteConcern");
    assert_eq!(count(&set, "late").await, 1);
}
