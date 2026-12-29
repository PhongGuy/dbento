//! Writes through a session: ids, counts, timeouts and the errors of an ok reply.
#![cfg(feature = "mongodb")]

use std::time::Duration;

use crate::support::{code_of, failure, mg, one, read, run};
use bson::{DateTime, Document, RawDocumentBuf, doc};
use dbento_core::{Engine, ExecuteError, Limits, Session, SessionOptions, WriteFate};
use dbento_testkit::{
    MgDb,
    MgUser::{Reader, Root, Writer},
};

async fn affected(s: &mut Session, text: &str) -> Option<u64> {
    let ran = one(s, text, Limits::default()).await;
    assert!(ran.columns.is_empty(), "{text}");
    ran.outcome.rows_affected
}

async fn all(db: &MgDb, collection: &str) -> Vec<Document> {
    let reply = db
        .run(doc! { "find": collection, "sort": { "_id": 1 } })
        .await;
    let batch = reply
        .get_document("cursor")
        .unwrap()
        .get_array("firstBatch")
        .unwrap();
    batch
        .iter()
        .map(|d| d.as_document().unwrap().clone())
        .collect()
}

fn timed(ms: u64) -> SessionOptions {
    let mut o = SessionOptions::default();
    o.statement_timeout = Some(Duration::from_millis(ms));
    o
}

#[tokio::test]
async fn an_insert_assigns_an_id_and_counts_its_documents() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    assert_eq!(affected(&mut s, "db.w.insertOne({a: 1})").await, Some(1));
    assert_eq!(
        affected(&mut s, "db.w.insertMany([{a: 2}, {a: 3}])").await,
        Some(2)
    );
    let docs = all(&fx.db, "w").await;
    assert_eq!(docs.len(), 3);
    assert!(docs.iter().all(|d| d.get_object_id("_id").is_ok()));
}

#[tokio::test]
async fn updates_count_modified_plus_upserted_and_deletes_count_n() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    affected(
        &mut s,
        "db.w.insertMany([{_id: 1, a: 1}, {_id: 2, a: 1}, {_id: 3, a: 1}])",
    )
    .await;
    assert_eq!(
        affected(&mut s, "db.w.updateMany({}, {$set: {a: 2}})").await,
        Some(3)
    );
    assert_eq!(
        affected(&mut s, "db.w.updateMany({}, {$set: {a: 2}})").await,
        Some(0)
    );
    assert_eq!(
        affected(
            &mut s,
            "db.w.updateOne({_id: 9}, {$set: {a: 9}}, {upsert: true})"
        )
        .await,
        Some(1)
    );
    assert_eq!(
        affected(&mut s, "db.w.replaceOne({_id: 1}, {b: 1})").await,
        Some(1)
    );
    assert_eq!(affected(&mut s, "db.w.deleteOne({a: 2})").await, Some(1));
    assert_eq!(affected(&mut s, "db.w.deleteMany({})").await, Some(3));
}

#[tokio::test]
async fn array_filters_reach_the_server_in_the_statement() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    affected(&mut s, "db.w.insertOne({_id: 1, g: [1, 5, 9]})").await;
    let update = "db.w.updateOne({_id: 1}, {$set: {'g.$[e]': 0}}, {arrayFilters: [{e: {$gt: 4}}]})";
    assert_eq!(affected(&mut s, update).await, Some(1));
    assert_eq!(all(&fx.db, "w").await[0], doc! { "_id": 1, "g": [1, 0, 0] });
}

#[tokio::test]
async fn ddl_methods_report_no_rows() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    assert_eq!(
        affected(&mut s, "db.createCollection('made')").await,
        Some(0)
    );
    assert_eq!(
        affected(&mut s, "db.made.createIndex({a: 1})").await,
        Some(0)
    );
    assert_eq!(affected(&mut s, "db.made.dropIndex('a_1')").await, Some(0));
    assert_eq!(affected(&mut s, "db.made.drop()").await, Some(0));
}

#[tokio::test]
async fn a_statement_can_name_its_database_and_use_switches_it() {
    let fx = mg("").await;
    let mut s = fx.session(Root, SessionOptions::default()).await;
    affected(
        &mut s,
        "db.getSiblingDB('elsewhere_w').w.insertOne({_id: 1})",
    )
    .await;
    read(&mut s, "use elsewhere_w").await;
    assert_eq!(affected(&mut s, "db.w.insertOne({_id: 2})").await, Some(1));
    assert_eq!(fx.db.count("w").await, 0);
    let elsewhere = fx.db.client(Root).await.database("elsewhere_w");
    let n = elsewhere.run_command(doc! { "count": "w" }).await.unwrap();
    assert_eq!(n.get_i32("n").unwrap(), 2);
    elsewhere
        .run_command(doc! { "dropDatabase": 1 })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_slow_write_stops_at_the_statement_timeout() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, timed(50)).await;
    // 10,000 documents at 10 ms each need 100 s, so 50 ms always fires first.
    let update = "db.many.updateMany({$where: 'sleep(10) || true'}, {$set: {z: 1}})";
    let delete = "db.many.deleteMany({$where: 'sleep(10) || true'})";
    for statement in [update, delete] {
        assert!(matches!(
            failure(&mut s, statement).await,
            ExecuteError::Timeout
        ));
    }
}

#[tokio::test]
async fn a_failed_update_many_says_it_may_have_changed_documents() {
    let fx = mg("").await;
    fx.db
        .run(doc! { "insert": "w", "documents": [{ "_id": 1, "a": 1 }, { "_id": 2, "a": 2 }] })
        .await;
    fx.db
        .run(doc! {
            "createIndexes": "w",
            "indexes": [{ "key": { "a": 1 }, "name": "a_1", "unique": true }],
        })
        .await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let update = "db.w.updateMany({}, {$set: {a: 5}})";
    match run(&mut s, update, Limits::default()).await.remove(0) {
        Err(e @ ExecuteError::Database { .. }) => {
            assert!(e.write_unconfirmed(), "{e:?}");
            let text = e.to_string();
            assert!(text.contains("may or may not have changed some"), "{text}");
            assert!(text.ends_with(" (11000)"), "{text}");
        }
        other => panic!("{:?}", other.map(|r| r.outcome)),
    }
    assert_eq!(all(&fx.db, "w").await[0], doc! { "_id": 1, "a": 5 });
}

#[tokio::test]
async fn an_update_many_the_server_cannot_parse_leaves_no_doubt() {
    let fx = mg("").await;
    let seeded = doc! { "_id": 1, "a": 1 };
    fx.db
        .run(doc! { "insert": "w", "documents": [seeded.clone()] })
        .await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let e = failure(&mut s, "db.w.updateMany({}, {$foo: 1})").await;
    assert!(!e.write_unconfirmed(), "{e:?}");
    assert!(e.to_string().ends_with(" (9)"), "{e}");
    assert_eq!(all(&fx.db, "w").await, [seeded]);
}

// The validator accepts the first document's new value and refuses the second's.
#[tokio::test]
async fn an_update_many_a_validator_stops_keeps_its_doubt() {
    let fx = mg("").await;
    fx.db
        .run(doc! { "create": "w", "validator": { "a": { "$lt": 10 } } })
        .await;
    fx.db
        .run(doc! { "insert": "w", "documents": [{ "_id": 1, "a": 1 }, { "_id": 2, "a": 9 }] })
        .await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let e = failure(&mut s, "db.w.updateMany({}, {$inc: {a: 1}})").await;
    assert!(e.write_unconfirmed(), "{e:?}");
    assert!(e.to_string().ends_with(" (121)"), "{e}");
    assert_eq!(all(&fx.db, "w").await[0], doc! { "_id": 1, "a": 2 });
}

// The write lands, and only then does the driver fail to decode the reply holding the document.
#[tokio::test]
async fn an_unreadable_reply_to_a_write_says_it_may_have_landed() {
    let fx = mg("").await;
    // {_id: 1, a: "\xff"}: length, int `_id`, string `a` of length 2, the byte, NUL, end.
    let bytes = [
        23, 0, 0, 0, 0x10, b'_', b'i', b'd', 0, 1, 0, 0, 0, 2, b'a', 0, 2, 0, 0, 0, 0xff, 0, 0,
    ];
    let stored = RawDocumentBuf::from_bytes(bytes.to_vec()).unwrap();
    fx.db
        .client(Root)
        .await
        .database(fx.db.database())
        .collection::<RawDocumentBuf>("bad")
        .insert_one(stored)
        .await
        .unwrap();
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let update = "db.bad.findOneAndUpdate({_id: 1}, {$set: {b: 1}})";
    match run(&mut s, update, Limits::default()).await.remove(0) {
        Err(e @ ExecuteError::Database { .. }) => {
            assert!(e.write_unconfirmed(), "{e:?}");
            let text = e.to_string();
            assert!(text.contains("the reply could not be read"), "{text}");
            assert!(text.ends_with(" (driver)"), "{text}");
        }
        other => panic!("{:?}", other.map(|r| r.outcome)),
    }
    let landed = fx
        .db
        .run(doc! { "count": "bad", "query": { "b": 1 } })
        .await;
    assert_eq!(landed.get_i32("n").unwrap(), 1);
}

// A key holding NUL cannot be encoded, so the driver fails before anything reaches the server.
async fn unsent(statement: &str) {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    match run(&mut s, statement, Limits::default()).await.remove(0) {
        Err(ExecuteError::Database { code, detail, .. }) => {
            assert_eq!(code, "driver", "the driver, not the server, fails");
            assert_eq!(
                detail.as_deref(),
                Some("the command could not be encoded, so nothing was sent"),
                "the error says nothing was sent"
            );
        }
        other => panic!("{:?}", other.map(|r| r.outcome)),
    }
}

#[tokio::test]
async fn a_write_that_cannot_be_encoded_says_nothing_was_sent() {
    unsent("db.w.insertOne({'a\\u0000b': 1})").await;
}

#[tokio::test]
async fn an_out_aggregate_that_cannot_be_encoded_says_nothing_was_sent() {
    unsent("db.many.aggregate([{$match: {'a\\u0000b': 1}}, {$out: 'c'}])").await;
}

#[tokio::test]
async fn a_duplicate_key_fails_and_says_what_was_written_first() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let many = "db.w.insertMany([{_id: 1}, {_id: 2}, {_id: 1}, {_id: 3}])";
    match run(&mut s, many, Limits::default()).await.remove(0) {
        Err(e @ ExecuteError::Database { .. }) => {
            assert!(e.write_unconfirmed(), "{e:?}");
            let text = e.to_string();
            assert!(text.contains("E11000"), "{text}");
            assert!(text.contains("reported 2 documents written"), "{text}");
            assert!(text.ends_with(" (11000)"), "{text}");
        }
        other => panic!("{:?}", other.map(|r| r.outcome)),
    }
    assert_eq!(fx.db.count("w").await, 2);
}

#[tokio::test]
async fn a_server_refusal_carries_its_code_name() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    assert_eq!(
        code_of(failure(&mut s, "db.many.dropIndex('nope')").await),
        "IndexNotFound"
    );
}

// Outside a read-only session nothing is a read-only violation, so the server's word stands.
#[tokio::test]
async fn a_reader_outside_read_only_gets_the_servers_refusal() {
    let fx = mg("").await;
    let mut s = fx.session(Reader, SessionOptions::default()).await;
    assert_eq!(
        code_of(failure(&mut s, "db.many.insertOne({a: 1})").await),
        "Unauthorized"
    );
    assert_eq!(fx.db.count("many").await, 10_000);
}

/// The error of `statement` and what it proves.
async fn judged(s: &mut Session, statement: &str) -> (ExecuteError, WriteFate) {
    let e = failure(s, statement).await;
    let fate = e.write_fate(Engine::Mongodb, statement);
    (e, fate)
}

/// `w` with a unique index on `a`, a validator that wants `a` under 100, and two documents.
async fn guarded(db: &MgDb) {
    db.run(doc! { "create": "w", "validator": { "a": { "$not": { "$gte": 100 } } } })
        .await;
    db.run(doc! {
        "createIndexes": "w",
        "indexes": [{ "key": { "a": 1 }, "name": "a_1", "unique": true }],
    })
    .await;
    let documents = [
        doc! { "_id": 1, "a": 1, "s": "x" },
        doc! { "_id": 2, "a": 2, "s": "y" },
    ];
    db.run(doc! { "insert": "w", "documents": documents.to_vec() })
        .await;
}

// Each listed code on each method that can meet it, the documents compared before and after.
#[tokio::test]
async fn a_refused_document_leaves_the_collection_as_it_was() {
    const DUPLICATE: [&str; 2] = ["11000", "DuplicateKey"];
    const INVALID: [&str; 2] = ["121", "DocumentValidationFailure"];
    const IMMUTABLE: [&str; 2] = ["66", "ImmutableField"];
    const TYPE: [&str; 2] = ["14", "TypeMismatch"];
    const BAD: [&str; 2] = ["2", "BadValue"];
    const PARSE: [&str; 2] = ["9", "FailedToParse"];
    const DOLLAR: [&str; 2] = ["52", "DollarPrefixedFieldName"];
    let cases = [
        ("db.w.insertOne({_id: 1, a: 50})", DUPLICATE),
        ("db.w.insertOne({_id: 9, a: 100})", INVALID),
        ("db.w.insertOne({_id: {$x: 1}, a: 50})", DOLLAR),
        (
            "db.w.insertMany([{_id: 1, a: 50}, {_id: 9, a: 51}])",
            DUPLICATE,
        ),
        (
            "db.w.insertMany([{_id: 1, a: 50}, {_id: 2, a: 51}], {ordered: false})",
            DUPLICATE,
        ),
        ("db.w.updateOne({_id: 1}, {$set: {a: 2}})", DUPLICATE),
        ("db.w.updateOne({_id: 1}, {$set: {a: 100}})", INVALID),
        ("db.w.updateOne({_id: 1}, {$set: {_id: 5}})", IMMUTABLE),
        ("db.w.updateOne({_id: 1}, {$inc: {s: 1}})", TYPE),
        ("db.w.updateOne({_id: 1}, {$push: {s: 1}})", BAD),
        ("db.w.updateOne({_id: 1}, {$foo: 1})", PARSE),
        ("db.w.replaceOne({_id: 1}, {a: 2})", DUPLICATE),
        ("db.w.replaceOne({_id: 1}, {a: 100})", INVALID),
        ("db.w.replaceOne({_id: 1}, {_id: 5, a: 1})", IMMUTABLE),
        ("db.w.deleteOne({a: {$foo: 1}})", BAD),
        ("db.w.findOneAndUpdate({_id: 1}, {$set: {a: 2}})", DUPLICATE),
        ("db.w.findOneAndUpdate({_id: 1}, {$set: {a: 100}})", INVALID),
        (
            "db.w.findOneAndUpdate({_id: 1}, {$set: {_id: 5}})",
            IMMUTABLE,
        ),
        ("db.w.findOneAndUpdate({_id: 1}, {$inc: {s: 1}})", TYPE),
        ("db.w.findOneAndUpdate({_id: 1}, {$push: {s: 1}})", BAD),
        ("db.w.findOneAndUpdate({_id: 1}, {$foo: 1})", PARSE),
        ("db.w.findOneAndReplace({_id: 1}, {a: 2})", DUPLICATE),
        ("db.w.findOneAndReplace({_id: 1}, {a: 100})", INVALID),
        (
            "db.w.findOneAndReplace({_id: 1}, {_id: 5, a: 1})",
            IMMUTABLE,
        ),
        ("db.w.findOneAndDelete({a: {$foo: 1}})", BAD),
    ];
    let fx = mg("").await;
    guarded(&fx.db).await;
    let before = all(&fx.db, "w").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    // Every case is told at once, since each one decides on its own whether a code may prove.
    let mut wrong = Vec::new();
    for (statement, codes) in cases {
        let (e, fate) = judged(&mut s, statement).await;
        let text = format!("{statement}: {e:?}");
        assert_eq!(all(&fx.db, "w").await, before, "changed by {text}");
        if fate != WriteFate::NotSaved || !codes.contains(&code_of(e).as_str()) {
            wrong.push(format!("{fate:?}, {text}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn an_unauthorized_write_method_saved_nothing() {
    let fx = mg("").await;
    let mut s = fx.session(Reader, SessionOptions::default()).await;
    let first = fx
        .db
        .run(doc! { "find": "many", "filter": { "_id": 1 } })
        .await;
    for statement in [
        "db.many.insertOne({a: 1})",
        "db.many.insertMany([{a: 1}, {a: 2}])",
        "db.many.updateOne({_id: 1}, {$set: {n: 7}})",
        "db.many.replaceOne({_id: 1}, {n: 7})",
        "db.many.deleteOne({_id: 1})",
        "db.many.findOneAndUpdate({_id: 1}, {$set: {n: 7}})",
        "db.many.findOneAndReplace({_id: 1}, {n: 7})",
        "db.many.findOneAndDelete({_id: 1})",
    ] {
        let (e, fate) = judged(&mut s, statement).await;
        assert_eq!(fate, WriteFate::NotSaved, "{statement}: {e:?}");
        assert_eq!(code_of(e), "Unauthorized", "{statement}");
    }
    assert_eq!(fx.db.count("many").await, 10_000);
    let after = fx
        .db
        .run(doc! { "find": "many", "filter": { "_id": 1 } })
        .await;
    assert_eq!(
        after.get_document("cursor").unwrap(),
        first.get_document("cursor").unwrap()
    );
}

/// Three documents with a date, a unit and a counter; the unit of the third is no unit.
async fn dated(db: &MgDb) {
    let at = DateTime::from_millis(0);
    let documents: Vec<Document> = [(1, "day"), (2, "hour"), (3, "fortnight")]
        .into_iter()
        .map(|(id, unit)| doc! { "_id": id, "a": 0, "d": at, "u": unit })
        .collect();
    db.run(doc! { "insert": "w", "documents": documents }).await;
}

async fn changed(db: &MgDb) -> usize {
    let docs = all(db, "w").await;
    docs.iter()
        .filter(|d| matches!(d.get_i32("a"), Ok(1)))
        .count()
}

// The unit is read from each document, so its parse error comes after others were changed.
#[tokio::test]
async fn an_update_many_can_fail_to_parse_after_it_changed_documents() {
    let fx = mg("").await;
    dated(&fx.db).await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let update = "db.w.updateMany({}, [{$set: {a: 1, \
                  d: {$dateAdd: {startDate: '$d', unit: '$u', amount: 1}}}}])";
    let (e, fate) = judged(&mut s, update).await;
    assert_eq!(changed(&fx.db).await, 2, "{e:?}");
    assert_eq!(fate, WriteFate::Unknown, "{e:?}");
    assert_eq!(code_of(e), "9");
}

#[tokio::test]
async fn a_filter_expression_can_fail_to_parse_after_documents_were_changed() {
    let fx = mg("").await;
    dated(&fx.db).await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let update = "db.w.updateMany({$expr: {$gt: [{$dateAdd: \
                  {startDate: '$d', unit: '$u', amount: 1}}, '$d']}}, {$set: {a: 1}})";
    let (e, fate) = judged(&mut s, update).await;
    assert_eq!(changed(&fx.db).await, 2, "{e:?}");
    assert_eq!(fate, WriteFate::Unknown, "{e:?}");
    assert_eq!(code_of(e), "9");
}

// Whatever code the script's own error gets, the write before it stays unknown.
#[tokio::test]
async fn a_script_that_throws_a_chosen_code_proves_nothing() {
    let fx = mg("").await;
    dated(&fx.db).await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let update = "db.w.updateMany({$where: 'function() { if (this._id == 3) \
                  { throw {code: 9, codeName: \"FailedToParse\"}; } return true; }'}, \
                  {$set: {a: 1}})";
    let (e, fate) = judged(&mut s, update).await;
    assert_eq!(changed(&fx.db).await, 2, "{e:?}");
    assert_eq!(fate, WriteFate::Unknown, "{e:?}");
    let code = code_of(e);
    assert_ne!(code, "9", "a script can forge the parser's code");
}

// The server deletes in batches, so the script fails well past the first one.
#[tokio::test]
async fn a_failed_delete_many_may_have_deleted_documents() {
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let delete = "db.many.deleteMany({$where: 'function() { if (this._id == 9000) \
                  { throw new Error(\"stop\"); } return true; }'})";
    let (e, fate) = judged(&mut s, delete).await;
    let left = fx.db.count("many").await;
    assert!((1..10_000).contains(&left), "{left} left: {e:?}");
    assert_eq!(fate, WriteFate::Unknown, "{e:?}");
    assert!(e.write_unconfirmed(), "{e:?}");
    let refused = "db.many.deleteMany({a: {$foo: 1}})";
    let (e, fate) = judged(&mut s, refused).await;
    assert_eq!(fate, WriteFate::Unknown, "{e:?}");
}

// The update is saved before the returned document is computed.
#[tokio::test]
async fn a_find_and_modify_can_fail_on_its_projection_after_it_saved() {
    let fx = mg("").await;
    dated(&fx.db).await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let update = "db.w.findOneAndUpdate({_id: 3}, {$set: {a: 1}}, {projection: \
                  {x: {$dateAdd: {startDate: '$d', unit: '$u', amount: 1}}}})";
    let (e, fate) = judged(&mut s, update).await;
    assert_eq!(changed(&fx.db).await, 1, "{e:?}");
    assert_eq!(fate, WriteFate::Unknown, "{e:?}");
}

#[tokio::test]
async fn ddl_a_merge_an_out_and_a_run_command_prove_nothing() {
    let fx = mg("").await;
    guarded(&fx.db).await;
    for (to, documents) in [
        (
            "twins",
            [doc! { "_id": 1, "a": 1 }, doc! { "_id": 2, "a": 1 }],
        ),
        ("target", [doc! { "_id": 2 }, doc! { "_id": 3 }]),
    ] {
        fx.db
            .run(doc! { "insert": to, "documents": documents.to_vec() })
            .await;
    }
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    for statement in [
        "db.twins.createIndex({a: 1}, {unique: true})",
        "db.w.aggregate([{$merge: {into: 'target', whenMatched: 'fail'}}])",
        "db.twins.aggregate([{$out: 'w'}])",
        "db.runCommand({findAndModify: 'w', query: {_id: 1}, update: {$set: {a: 2}}})",
    ] {
        let (e, fate) = judged(&mut s, statement).await;
        assert_eq!(fate, WriteFate::Unknown, "{statement}: {e:?}");
        let told = e.unsure_write(Engine::Mongodb, statement);
        assert!(
            told.is_some() || e.write_unconfirmed(),
            "{statement}: {e:?}"
        );
    }
}

async fn exists(db: &MgDb, collection: &str) -> bool {
    let reply = db
        .run(doc! { "listCollections": 1, "filter": { "name": collection } })
        .await;
    let found = reply.get_document("cursor").unwrap();
    !found.get_array("firstBatch").unwrap().is_empty()
}

// The server creates the collection first and only then finds the update at fault.
#[tokio::test]
async fn a_refused_upsert_can_leave_a_new_collection_behind() {
    let cases = [
        (
            "up1",
            "db.up1.updateOne({_id: 1}, {$set: {_id: 2}}, {upsert: true})",
        ),
        (
            "up2",
            "db.up2.updateOne({_id: 1}, {$foo: 1}, {upsert: true})",
        ),
        ("up3", "db.up3.updateMany({}, {$foo: 1}, {upsert: true})"),
        (
            "up4",
            "db.up4.replaceOne({_id: 1}, {_id: 2}, {upsert: true})",
        ),
        (
            "up5",
            "db.up5.findOneAndUpdate({_id: 1}, {$set: {_id: 2}}, {upsert: true})",
        ),
        (
            "up6",
            "db.up6.findOneAndUpdate({_id: 1}, {$foo: 1}, {upsert: true})",
        ),
        (
            "up7",
            "db.up7.findOneAndReplace({_id: 1}, {_id: 2}, {upsert: true})",
        ),
    ];
    let fx = mg("").await;
    let mut s = fx.session(Writer, SessionOptions::default()).await;
    let mut unlike = Vec::new();
    for (collection, statement) in cases {
        let (e, fate) = judged(&mut s, statement).await;
        assert_eq!(fate, WriteFate::Unknown, "{statement}: {e:?}");
        if !exists(&fx.db, collection).await {
            unlike.push(format!("no collection after {statement}: {e:?}"));
        }
    }
    assert!(unlike.is_empty(), "{}", unlike.join("\n"));
}

#[tokio::test]
async fn an_unauthorized_upsert_leaves_no_collection() {
    let fx = mg("").await;
    let mut s = fx.session(Reader, SessionOptions::default()).await;
    for statement in [
        "db.up.updateOne({_id: 1}, {$set: {a: 1}}, {upsert: true})",
        "db.up.findOneAndUpdate({_id: 1}, {$set: {a: 1}}, {upsert: true})",
    ] {
        let (e, fate) = judged(&mut s, statement).await;
        assert_eq!(fate, WriteFate::NotSaved, "{statement}: {e:?}");
        assert_eq!(code_of(e), "Unauthorized", "{statement}");
    }
    assert!(!exists(&fx.db, "up").await);
}

// Which operations ask first rests on these answers, so a server that changes one fails here.
#[tokio::test]
async fn the_server_reads_a_bulk_write_and_a_rename_as_the_classifier_does() {
    let fx = mg("").await;
    let mut s = fx.session(Root, SessionOptions::default()).await;
    let db = fx.db.database();
    for collection in ["a", "b"] {
        let documents = vec![doc! { "_id": 1 }, doc! { "_id": 2 }, doc! { "_id": 3 }];
        fx.db
            .run(doc! { "insert": collection, "documents": documents })
            .await;
    }
    let bulk = |op: &str| {
        format!(
            "db.getSiblingDB('admin').runCommand({{bulkWrite: 1, ops: [{op}], \
             nsInfo: [{{ns: '{db}.a'}}]}})"
        )
    };
    let set = "updateMods: {$set: {z: 1}}";
    for (op, code) in [
        ("{delete: 0, multi: true}".to_owned(), "IDLFailedToParse"),
        (
            "{delete: 0, filter: null, multi: true}".to_owned(),
            "IDLFailedToParse",
        ),
        (
            format!("{{update: 0, {set}, multi: true}}"),
            "IDLFailedToParse",
        ),
        (
            "{delete: 0, filter: {}, multi: 1}".to_owned(),
            "TypeMismatch",
        ),
        (
            format!("{{update: 0, filter: {{}}, {set}, multi: 1}}"),
            "TypeMismatch",
        ),
        (
            "{filter: {}, multi: true, delete: 0}".to_owned(),
            "IDLUnknownField",
        ),
    ] {
        let failed = failure(&mut s, &bulk(&op)).await;
        assert_eq!(code_of(failed), code, "{op}");
    }
    let untouched = [doc! { "_id": 1 }, doc! { "_id": 2 }, doc! { "_id": 3 }];
    assert_eq!(all(&fx.db, "a").await, untouched);

    read(
        &mut s,
        &bulk(&format!("{{update: 0, filter: {{}}, {set}, multi: null}}")),
    )
    .await;
    let changed = fx.db.run(doc! { "count": "a", "query": { "z": 1 } }).await;
    assert_eq!(changed.get_i32("n").unwrap(), 1, "a null multi changes one");
    read(&mut s, &bulk("{delete: 0, filter: {}, multi: null}")).await;
    assert_eq!(fx.db.count("a").await, 2, "a null multi deletes one");

    let rename = |target: &str| {
        format!(
            "db.getSiblingDB('admin').runCommand({{renameCollection: '{db}.a', to: '{db}.b', \
             dropTarget: {target}}})"
        )
    };
    for (target, code) in [
        ("1", "TypeMismatch"),
        ("null", "TypeMismatch"),
        ("false", "NamespaceExists"),
    ] {
        let failed = failure(&mut s, &rename(target)).await;
        assert_eq!(code_of(failed), code, "{target}");
    }
    assert_eq!(fx.db.count("b").await, 3);
    let listed = fx
        .db
        .run(doc! { "listCollections": 1, "filter": { "name": "b" } })
        .await;
    let target = listed
        .get_document("cursor")
        .and_then(|c| c.get_array("firstBatch"))
        .unwrap()[0]
        .as_document()
        .and_then(|c| c.get_document("info").ok())
        .and_then(|info| info.get("uuid"));
    let Some(bson::Bson::Binary(uuid)) = target else {
        panic!("{listed:?}");
    };
    let uuid = uuid.to_uuid().unwrap();
    read(&mut s, &rename(&format!("UUID('{uuid}')"))).await;
    assert_eq!(fx.db.count("b").await, 2, "the renamed one took its place");
    assert_eq!(fx.db.count("a").await, 0);
}
