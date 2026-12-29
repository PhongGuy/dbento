//! MongoDB through `dbento query` and `dbento run`: each row's document in JSON, the
//! refusal reasons and syntax code, and the saved-file language check.
#![cfg(feature = "mongodb")]
use crate::common::{dbento, write_tree};
use dbento_testkit::{MG_SECRET_VAR, MgDb, MgUser, mongo_db, mongo_replica_set};
use serde_json::{Value, json};

fn workspace(db: &MgDb, user: MgUser, files: &[(&str, &str)]) -> tempfile::TempDir {
    let toml = format!("dbento = 1\n{}", db.connection_toml("mg", user, ""));
    let mut all = vec![("dbento.toml", toml.as_str())];
    all.extend_from_slice(files);
    write_tree(&all)
}

/// Exit code, stdout and stderr of `dbento <args>` in `ws`, logged in as `user`.
fn dbento_in(
    db: &MgDb,
    user: MgUser,
    ws: &tempfile::TempDir,
    args: &[&str],
) -> (i32, String, String) {
    let mut cmd = dbento();
    cmd.current_dir(ws.path()).args(args);
    if let Some(password) = db.password(user) {
        cmd.env(MG_SECRET_VAR, password);
    }
    let out = cmd.output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn statements(stdout: &str) -> Vec<Value> {
    let doc: Value = serde_json::from_str(stdout).unwrap();
    doc["statements"].as_array().unwrap().clone()
}

#[tokio::test]
async fn json_output_carries_each_rows_document() {
    let db = mongo_db().await;
    let ws = workspace(&db, MgUser::Writer, &[]);
    let w = |text: &str| {
        dbento_in(
            &db,
            MgUser::Writer,
            &ws,
            &["query", "mg", text, "--format", "json"],
        )
    };
    let (code, _, err) = w("db.shapes.insertMany([{_id: 1, a: null}, {_id: 2, b: NumberLong(5)}])");
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = w("db.shapes.find().sort({_id: 1})");
    assert_eq!(code, 0, "{err}");
    let s = statements(&out);
    let names: Vec<&str> = s[0]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["_id", "a", "b"], "{out}");
    assert_eq!(
        s[0]["rows"],
        json!([
            {"cells": ["1", null, null], "document": {"_id": 1, "a": null}},
            {"cells": ["2", null, "5"], "document": {"_id": 2, "b": 5}}
        ]),
        "{out}"
    );
}

#[tokio::test]
async fn empty_filter_writes_are_refused_by_reason_and_javascript_is_a_syntax_error() {
    let db = mongo_db().await;
    let ws = workspace(&db, MgUser::Writer, &[]);
    let run = |text: &str| {
        dbento_in(
            &db,
            MgUser::Writer,
            &ws,
            &["query", "mg", text, "--format", "json"],
        )
    };
    let (code, out, err) = run("db.many.deleteMany({})");
    assert_eq!(code, 2, "{err}");
    assert_eq!(
        statements(&out)[0]["reason"],
        "delete_all_documents",
        "{out}"
    );
    let (code, out, err) = run("db.many.updateMany({}, {$set: {x: 1}})");
    assert_eq!(code, 2, "{err}");
    assert_eq!(
        statements(&out)[0]["reason"],
        "update_all_documents",
        "{out}"
    );
    assert_eq!(db.count("many").await, 10_000);
    let (code, out, err) = run("let x = 1");
    assert_eq!(code, 1, "{err}");
    let s = statements(&out);
    assert_eq!(s[0]["error"]["code"], "syntax", "{out}");
    assert!(
        s[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("syntax error"),
        "{out}"
    );
}

#[tokio::test]
async fn json_tells_a_partial_insert_and_marks_it() {
    let db = mongo_db().await;
    let ws = workspace(&db, MgUser::Writer, &[]);
    let error = |text: &str| {
        let args = ["query", "mg", text, "--yes", "--format", "json"];
        let (code, out, err) = dbento_in(&db, MgUser::Writer, &ws, &args);
        assert_eq!(code, 1, "{err}");
        statements(&out)[0]["error"].clone()
    };
    let partial = error("db.w.insertMany([{_id: 1}, {_id: 2}, {_id: 1}])");
    let message = partial["message"].as_str().unwrap();
    assert!(
        message.contains("reported 2 documents written"),
        "{message}"
    );
    assert_eq!(partial["write_unconfirmed"], true, "{partial}");
    assert_eq!(db.count("w").await, 2);

    let refused = error("db.w.updateMany({}, {$foo: 1})");
    assert_eq!(refused["code"], "9", "{refused}");
    assert!(refused.get("write_unconfirmed").is_none(), "{refused}");
}

#[tokio::test]
async fn a_bulk_write_that_fails_inside_exits_with_its_error() {
    let db = mongo_db().await;
    let ws = workspace(&db, MgUser::Writer, &[]);
    let bulk = |first: i32| {
        let ops = [first, first + 1, first]
            .map(|id| format!("{{insert: 0, document: {{_id: {id}}}}}"))
            .join(", ");
        format!(
            "db.getSiblingDB('admin').runCommand({{bulkWrite: 1, ops: [{ops}], \
             nsInfo: [{{ns: '{}.w'}}]}})",
            db.database()
        )
    };
    let run = |text: &str, format: &str| {
        let args = ["query", "mg", text, "--yes", "--format", format];
        dbento_in(&db, MgUser::Writer, &ws, &args)
    };
    let (code, out, err) = run(&bulk(1), "table");
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("nErrors"), "the reply shows: {out}");
    assert!(err.contains("operation 3 of 3 failed: E11000"), "{err}");
    assert!(err.contains("reported 2 inserted"), "{err}");

    let (code, out, err) = run(&bulk(5), "json");
    assert_eq!(code, 1, "{err}");
    let error = &statements(&out)[0]["error"];
    assert_eq!(error["code"], "11000", "{out}");
    assert_eq!(error["write_unconfirmed"], true, "{out}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("reported 2 inserted"), "{message}");
    assert_eq!(db.count("w").await, 4);
}

#[tokio::test]
async fn a_bulk_write_that_deletes_a_whole_collection_needs_yes() {
    let db = mongo_db().await;
    let ws = workspace(&db, MgUser::Writer, &[]);
    let delete = format!(
        "db.getSiblingDB('admin').runCommand({{bulkWrite: 1, \
         ops: [{{delete: 0, filter: {{}}, multi: true}}], nsInfo: [{{ns: '{}.many'}}]}})",
        db.database()
    );
    let run = |more: &[&str]| {
        let mut args = vec!["query", "mg", delete.as_str(), "--format", "json"];
        args.extend_from_slice(more);
        dbento_in(&db, MgUser::Writer, &ws, &args)
    };
    let (code, out, err) = run(&[]);
    assert_eq!(code, 2, "{out}{err}");
    assert_eq!(
        statements(&out)[0]["reason"],
        "delete_all_documents",
        "{out}"
    );
    assert_eq!(db.count("many").await, 10_000);
    let (code, out, err) = run(&["--yes"]);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(db.count("many").await, 0);
}

#[tokio::test]
async fn a_saved_js_file_runs_and_a_sql_file_is_refused() {
    let db = mongo_db().await;
    let files = [
        ("queries/mg/seven.js", "db.many.find({_id: 7})\n"),
        ("queries/mg/old.sql", "SELECT 1\n"),
    ];
    let ws = workspace(&db, MgUser::Reader, &files);
    let (code, out, err) = dbento_in(
        &db,
        MgUser::Reader,
        &ws,
        &["run", "queries/mg/seven.js", "--format", "json"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        statements(&out)[0]["rows"][0]["cells"],
        json!(["7", "7", "row 7"]),
        "{out}"
    );
    let (code, _, err) = dbento_in(&db, MgUser::Reader, &ws, &["run", "queries/mg/old.sql"]);
    assert_eq!(code, 3, "{err}");
    assert!(
        err.contains("MongoDB shell") && err.contains(".js"),
        "{err}"
    );
}

#[tokio::test]
async fn an_unconfirmed_merge_exits_with_its_error() {
    let set = mongo_replica_set().await;
    let uri = set.uri("retryReads=false");
    let toml = format!("dbento = 1\n[connections.mg]\nengine = \"mongodb\"\nuri = \"{uri}\"\n");
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let merge = "db.t.aggregate([{$merge: 'm'}], {writeConcern: {w: 5, wtimeout: 100}})";
    let run = |text: &str| {
        let mut cmd = dbento();
        cmd.current_dir(ws.path());
        cmd.args(["query", "mg", text, "--yes", "--format", "json"])
            .output()
            .unwrap()
    };
    assert_eq!(run("db.t.insertOne({_id: 1})").status.code(), Some(0));
    let out = run(merge);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    let error = &statements(&stdout)[0]["error"];
    assert_eq!(error["code"], "UnsatisfiableWriteConcern", "{stdout}");
    assert_eq!(error["write_unconfirmed"], true, "{stdout}");
}
