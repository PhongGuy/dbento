//! MongoDB through the MCP tools: documents beside rows, the syntax code, approval of a
//! write, and how the connection and the tools describe its language and level.
#![cfg(feature = "mongodb")]
use crate::common::TestServer;
use dbento_core::{Decision, GrantState, HistoryOutcome, Unguarded, Writes};
use dbento_testkit::{MgUser, mongo_db, mongo_replica_set};
use serde_json::{Value, json};

const MG: &str = "dbento = 1\n[connections.mg]\nengine = \"mongodb\"\n\
                  uri = \"mongodb://reader@db.invalid/app?authSource=admin\"\nread_only = true\n";

fn q(text: &str) -> Value {
    json!({"connection": "mg", "sql": text})
}

#[tokio::test]
async fn a_query_returns_each_rows_document_beside_its_cells() {
    let db = mongo_db().await;
    let server = TestServer::mongo(&db, MgUser::Reader, "").await;
    let r = server
        .ok("query", q("db.many.find({_id: {$lt: 2}}).sort({_id: 1})"))
        .await;
    assert_eq!(
        r["rows"],
        json!([["0", "0", "row 0"], ["1", "1", "row 1"]]),
        "{r}"
    );
    let docs: Vec<Value> = r["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| serde_json::from_str(d.as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(
        docs,
        [
            json!({"_id": 0, "n": 0, "s": "row 0"}),
            json!({"_id": 1, "n": 1, "s": "row 1"})
        ]
    );
    assert_eq!(r["read_only_enforcement"], "database", "{r}");
    let big = "db.many.aggregate([{$match: {_id: 0}}, {$project: {pad: {$range: [0, 3000]}}}])";
    let r = server.ok("query", q(big)).await;
    let cut = &r["documents"][0];
    assert_eq!(cut["cut"], true, "{r}");
    assert!(cut["text"].as_str().unwrap().len() <= 4096, "{r}");
}

#[tokio::test]
async fn javascript_is_a_syntax_error_and_a_write_waits_for_approval() {
    let db = mongo_db().await;
    let server = TestServer::mongo(&db, MgUser::Writer, "").await;
    let e = server.err("query", q("let x = 1")).await;
    assert_eq!(e["code"], "syntax", "{e}");
    let e = server
        .err("execute", q("db.many.deleteOne({_id: 1})"))
        .await;
    assert_eq!(e["code"], "approval_required", "{e}");
    assert_eq!(
        db.count("many").await,
        10_000,
        "nothing ran before approval"
    );
}

#[tokio::test]
async fn a_bulk_write_on_a_whole_collection_says_so_in_its_request() {
    let db = mongo_db().await;
    let server = TestServer::mongo(&db, MgUser::Writer, "").await;
    let delete = format!(
        "db.getSiblingDB('admin').runCommand({{bulkWrite: 1, \
         ops: [{{delete: 0, filter: {{}}, multi: true}}], nsInfo: [{{ns: '{}.many'}}]}})",
        db.database()
    );
    let e = server.err("execute", q(&delete)).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    let filed = server.approvals().pending();
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].writes(), Writes::Yes);
    assert_eq!(filed[0].unguarded(), [Unguarded::DeleteAllDocuments]);
    assert_eq!(
        db.count("many").await,
        10_000,
        "nothing ran before approval"
    );
}

#[tokio::test]
async fn a_partial_insert_tells_its_count_and_is_not_recorded_as_failed() {
    let db = mongo_db().await;
    let server = TestServer::mongo(&db, MgUser::Writer, "").await;
    let insert = "db.w.insertMany([{_id: 1}, {_id: 2}, {_id: 1}])";
    let id = server.decided("mg", insert, Decision::Approve).await;
    let e = server.err("execute", q(insert)).await;
    assert_eq!(db.count("w").await, 2);
    assert_eq!(server.approvals().grant_state(&id), GrantState::Started);
    let HistoryOutcome::Failed { message } = server.recorded(insert).await else {
        panic!("the insert is recorded as a success");
    };
    for text in [e["message"].as_str().unwrap(), &message] {
        assert!(text.contains("reported 2 documents written"), "{text}");
        assert_eq!(text.matches("check the data").count(), 1, "{text}");
        assert!(!text.contains("may or may not"), "{text}");
    }
}

#[tokio::test]
async fn a_bulk_write_that_fails_inside_is_an_error_that_tells_what_was_written() {
    let db = mongo_db().await;
    let server = TestServer::mongo(&db, MgUser::Writer, "").await;
    let bulk = format!(
        "db.getSiblingDB('admin').runCommand({{bulkWrite: 1, ops: [\
         {{insert: 0, document: {{_id: 1}}}}, {{insert: 0, document: {{_id: 1}}}}], \
         nsInfo: [{{ns: '{}.w'}}]}})",
        db.database()
    );
    let (message, state) = failed(&server, &bulk).await;
    assert_eq!(db.count("w").await, 1);
    assert_eq!(state, GrantState::Started, "{message}");
    assert!(
        message.contains("operation 2 of 2 failed: E11000"),
        "{message}"
    );
    assert!(message.contains("reported 1 inserted"), "{message}");
    let HistoryOutcome::Failed { message } = server.recorded(&bulk).await else {
        panic!("the bulkWrite is recorded as a success");
    };
    assert!(message.contains("reported 1 inserted"), "{message}");
}

/// Approves and runs `sql`, which must fail: the call's message and what became of the grant.
async fn failed(server: &TestServer, sql: &str) -> (String, GrantState) {
    let id = server.decided("mg", sql, Decision::Approve).await;
    let e = server.err("execute", q(sql)).await;
    assert_eq!(e["code"], "database", "{e}");
    let message = e["message"].as_str().unwrap().to_owned();
    (message, server.approvals().grant_state(&id))
}

#[tokio::test]
async fn a_refused_insert_is_recorded_as_failed_and_a_broken_delete_many_is_not() {
    let db = mongo_db().await;
    let server = TestServer::mongo(&db, MgUser::Writer, "").await;
    let (message, state) = failed(&server, "db.many.insertOne({_id: 1})").await;
    assert_eq!(state, GrantState::Failed, "{message}");
    assert!(!message.contains("check"), "{message}");
    // The server deletes in batches, so the script fails well past the first one.
    let delete = "db.many.deleteMany({$where: 'function() { if (this._id == 9000) \
                  { throw new Error(\"stop\"); } return true; }'})";
    let (message, state) = failed(&server, delete).await;
    assert!(db.count("many").await < 10_000, "{message}");
    assert_eq!(state, GrantState::Started, "{message}");
    assert_eq!(message.matches("check the data").count(), 1, "{message}");
    assert_eq!(
        message.matches("before running it again").count(),
        1,
        "{message}"
    );
}

#[tokio::test]
async fn sql_results_carry_no_documents() {
    let server = TestServer::sqlite("CREATE TABLE t(x)", "").await;
    let r = server
        .ok("query", json!({"connection": "lite", "sql": "SELECT 1"}))
        .await;
    assert!(r.get("documents").is_none(), "{r}");
}

#[tokio::test]
async fn the_listing_and_the_tools_speak_of_the_connections_language() {
    let server = TestServer::start(MG).await;
    let list = server.ok("list_connections", json!({})).await;
    let c = &list["connections"][0];
    assert_eq!(
        (&c["engine"], &c["language"], &c["read_only_enforcement"]),
        (
            &json!("mongodb"),
            &json!("MongoDB shell"),
            &json!("unknown")
        )
    );
    let text = c["session"].as_str().unwrap();
    for word in [
        "privileges",
        "after connecting",
        "`database`",
        "`best_effort`",
    ] {
        assert!(text.contains(word), "{word}: {text}");
    }
    let tools = server.tools().await;
    let tool = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    let about = |name: &str| tool(name).description.as_deref().unwrap().to_owned();
    assert!(about("query").contains("query language") && about("query").contains("documents"));
    assert!(about("explain").contains("MongoDB"));
    assert!(about("list_saved_queries").contains(".js"));
    assert!(about("read_saved_query").contains(".js"));
    for name in ["query", "execute"] {
        let schema = serde_json::to_value(&*tool(name).input_schema).unwrap();
        let says = schema["properties"]["sql"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(says.contains("query language"), "{name}: {says}");
    }
}

#[tokio::test]
async fn an_unconfirmed_merge_is_an_error_and_not_recorded_as_failed() {
    let set = mongo_replica_set().await;
    let uri = set.uri("retryReads=false");
    let server = TestServer::start(&format!(
        "dbento = 1\n[connections.mg]\nengine = \"mongodb\"\nuri = \"{uri}\"\n"
    ))
    .await;
    let merge = "db.t.aggregate([{$merge: 'm'}], {writeConcern: {w: 5, wtimeout: 100}})";
    let insert = "db.t.insertOne({_id: 1})";
    server.decided("mg", insert, Decision::Approve).await;
    server.ok("execute", q(insert)).await;
    let (message, state) = failed(&server, merge).await;
    assert_eq!(state, GrantState::Started, "{message}");
    assert!(
        message.contains("the server did not confirm the write concern"),
        "{message}"
    );
}
