use std::time::Duration;

use bson::{Bson, doc};
use mongodb::error::{CommandError, ErrorKind};

use super::*;
use crate::Engine;
use crate::mongo::parse::parse_script;
use crate::session::WriteFate;

fn op(src: &str) -> MongoOp {
    parse_script(src).remove(0).unwrap().op
}

fn ms(n: u64) -> Option<Duration> {
    Some(Duration::from_millis(n))
}

// `CommandError` is non-exhaustive, so the only way to one is the shape the server sends.
fn server_error(code: i32, name: &str) -> mongodb::error::Error {
    let reply = doc! { "code": code, "codeName": name, "errmsg": "refused" };
    let command: CommandError = bson::deserialize_from_document(reply).unwrap();
    ErrorKind::Command(command).into()
}

#[test]
fn an_insert_gets_ids_first_and_keeps_those_it_has() {
    let out = outgoing(&op("db.t.insertMany([{a: 1}, {_id: 7, a: 2}])"), None);
    let docs = out.get_array("documents").unwrap();
    let first = docs[0].as_document().unwrap();
    assert_eq!(first.keys().collect::<Vec<_>>(), ["_id", "a"]);
    assert!(first.get_object_id("_id").is_ok());
    assert_eq!(docs[1].as_document().unwrap(), &doc! { "_id": 7, "a": 2 });
}

#[test]
fn a_run_command_insert_goes_as_written() {
    let parsed = op("db.runCommand({insert: 't', documents: [{a: 1}]})");
    let MongoOp::RunCommand(written) = &parsed else {
        panic!()
    };
    assert_eq!(&outgoing(&parsed, None), written);
}

#[test]
fn the_timeout_becomes_max_time_ms_unless_the_command_has_a_smaller_one() {
    let at = |src: &str, t| outgoing(&op(src), t).get("maxTimeMS").cloned();
    assert_eq!(at("db.t.drop()", None), None);
    assert_eq!(at("db.t.drop()", ms(1500)), Some(Bson::Int64(1500)));
    let own = |n: i32| format!("db.runCommand({{find: 't', maxTimeMS: {n}}})");
    assert_eq!(at(&own(5), ms(1500)), Some(Bson::Int32(5)));
    assert_eq!(at(&own(9000), ms(1500)), Some(Bson::Int64(1500)));
    assert_eq!(at(&own(0), ms(1500)), Some(Bson::Int64(1500)));
    assert_eq!(at(&own(5), None), Some(Bson::Int32(5)));
}

#[test]
fn a_replaced_max_time_ms_keeps_its_place() {
    let src = "db.runCommand({find: 't', maxTimeMS: 9000, limit: 1})";
    let out = outgoing(&op(src), ms(1500));
    let keys: Vec<_> = out.keys().map(String::as_str).collect();
    assert_eq!(keys, ["find", "maxTimeMS", "limit"]);
}

// `maxTimeMS: 0` is no limit at all.
#[test]
fn a_sub_millisecond_timeout_is_still_a_limit() {
    let out = outgoing(&op("db.t.drop()"), Some(Duration::from_micros(500)));
    assert_eq!(out.get("maxTimeMS"), Some(&Bson::Int64(1)));
}

#[test]
fn rows_affected_reads_the_reply() {
    assert_eq!(rows_affected(&doc! { "n": 3, "ok": 1 }), 3);
    assert_eq!(rows_affected(&doc! { "n": 3, "nModified": 2, "ok": 1 }), 2);
    let upsert = doc! { "n": 1, "upserted": [{ "index": 0, "_id": 5 }], "nModified": 0, "ok": 1 };
    assert_eq!(rows_affected(&upsert), 1);
    assert_eq!(rows_affected(&doc! { "ok": 1 }), 0);
    assert_eq!(rows_affected(&doc! { "n": Bson::Int64(4), "ok": 1 }), 4);
    assert_eq!(rows_affected(&doc! { "n": 4.0, "ok": 1 }), 4);
}

fn code_of(e: &ExecuteError) -> &str {
    let ExecuteError::Database { code, .. } = e else {
        panic!("{e:?}");
    };
    code
}

/// `e` opens with `start`, says that the count may be off, asks for a check and is marked.
fn assert_partly_written(e: &ExecuteError, start: &str) {
    let text = e.to_string();
    assert!(text.starts_with(start), "{text}");
    assert!(
        text.contains("which may be inexact; check the data before running it again"),
        "{text}"
    );
    assert!(e.write_unconfirmed(), "{e:?}");
}

#[test]
fn a_write_error_in_an_ok_reply_is_a_failure() {
    assert!(reply_failure(&doc! { "n": 1, "ok": 1 }).is_none());
    let dup =
        doc! { "n": 1, "ok": 1, "writeErrors": [{ "index": 1, "code": 11000, "errmsg": "dup" }] };
    match reply_failure(&dup) {
        Some(e) => {
            assert_eq!(code_of(&e), "11000");
            assert_partly_written(&e, "dup; the server reported 1 document written");
        }
        other => panic!("{other:?}"),
    }
    let late = doc! { "ok": 1, "writeErrors": [{ "code": 50, "errmsg": "late" }] };
    assert!(matches!(reply_failure(&late), Some(ExecuteError::Timeout)));
    let wc = doc! { "n": 1, "ok": 1, "writeConcernError": { "code": 64, "codeName": "WriteConcernFailed", "errmsg": "wc" } };
    match reply_failure(&wc) {
        Some(ExecuteError::Database { code, .. }) => assert_eq!(code, "WriteConcernFailed"),
        other => panic!("{other:?}"),
    }
}

// A write concern fails after the write landed, so its code 50 is no statement timeout.
#[test]
fn a_write_concern_timeout_keeps_what_was_written() {
    let concern = doc! { "code": 50, "codeName": "MaxTimeMSExpired", "errmsg": "late" };
    let lagging = doc! { "n": 2, "ok": 1, "writeConcernError": concern.clone() };
    match reply_failure(&lagging) {
        Some(e) => {
            assert_eq!(code_of(&e), "MaxTimeMSExpired");
            assert_partly_written(&e, "late; the server reported 2 documents written");
        }
        other => panic!("{other:?}"),
    }
    match reply_failure(&doc! { "ok": 1, "writeConcernError": concern }) {
        Some(e) => {
            assert!(e.write_unconfirmed(), "{e:?}");
            assert!(
                e.to_string()
                    .starts_with("late; the server did not confirm the write"),
                "{e}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_timed_out_write_error_is_a_timeout_only_with_nothing_written() {
    let entry = doc! { "code": 50, "errmsg": "late" };
    let some = doc! { "n": 1, "ok": 1, "writeErrors": [entry.clone()] };
    match reply_failure(&some) {
        Some(e) => {
            assert_eq!(code_of(&e), "50");
            assert_partly_written(&e, "late; the server reported 1 document written");
        }
        other => panic!("{other:?}"),
    }
    let none = doc! { "n": 0, "ok": 1, "writeErrors": [entry] };
    assert!(matches!(reply_failure(&none), Some(ExecuteError::Timeout)));
}

// `n` on an update counts matched documents; only `nModified` were written.
#[test]
fn the_count_in_a_failure_is_the_one_a_success_reports() {
    let update = doc! { "n": 3, "nModified": 2, "ok": 1, "writeErrors": [{ "code": 11000, "errmsg": "dup" }] };
    match reply_failure(&update) {
        Some(e) => assert_partly_written(&e, "dup; the server reported 2 documents written"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_failure_with_nothing_written_is_told_as_it_is() {
    let first = doc! { "n": 0, "ok": 1, "writeErrors": [{ "code": 11000, "errmsg": "dup" }] };
    match reply_failure(&first) {
        Some(e) => {
            assert!(!e.write_unconfirmed(), "{e:?}");
            assert_eq!(e.to_string(), "dup (11000)");
        }
        other => panic!("{other:?}"),
    }
}

// A multi update can land documents and still reply `n: 0`, and only `updateMany` is that kind.
#[test]
fn a_failed_update_many_may_have_changed_documents_whatever_it_reports() {
    let reply = doc! {
        "n": 0, "nModified": 0, "ok": 1,
        "writeErrors": [{ "index": 0, "code": 11000, "errmsg": "dup" }],
    };
    let failure = |src: &str| write_failure(&op(src), &reply).unwrap();
    let many = failure("db.t.updateMany({}, {$set: {a: 1}})");
    assert!(many.write_unconfirmed(), "{many:?}");
    let text = many.to_string();
    assert!(
        text.starts_with("dup; the update may or may not have changed"),
        "{text}"
    );
    let one = failure("db.t.updateOne({}, {$set: {a: 1}})");
    assert!(!one.write_unconfirmed(), "{one:?}");
}

// The server parses the update before it reads a document; a validator or a unique index speaks
// only once documents are being changed.
#[test]
fn an_update_many_refused_by_the_parser_leaves_no_doubt() {
    let many = op("db.t.updateMany({}, {$foo: 1})");
    let failure = |code: i32| {
        let reply = doc! {
            "n": 0, "nModified": 0, "ok": 1,
            "writeErrors": [{ "index": 0, "code": code, "errmsg": "no" }],
        };
        write_failure(&many, &reply).unwrap()
    };
    let refused = failure(9);
    assert!(!refused.write_unconfirmed(), "{refused:?}");
    assert_eq!(refused.to_string(), "no (9)");
    for code in [121, 11000] {
        assert!(failure(code).write_unconfirmed(), "{code}");
    }
}

#[test]
fn a_failed_update_many_keeps_a_count_and_a_timeout() {
    let many = op("db.t.updateMany({}, {$set: {a: 1}})");
    let counted = doc! {
        "n": 2, "nModified": 2, "ok": 1, "writeErrors": [{ "code": 11000, "errmsg": "dup" }],
    };
    match write_failure(&many, &counted) {
        Some(e) => {
            assert_partly_written(&e, "dup; the server reported 2 documents written");
            assert!(!e.to_string().contains("may or may not"), "{e}");
        }
        other => panic!("{other:?}"),
    }
    let late = doc! { "ok": 1, "writeErrors": [{ "code": 50, "errmsg": "late" }] };
    assert!(matches!(
        write_failure(&many, &late),
        Some(ExecuteError::Timeout)
    ));
    assert!(write_failure(&many, &doc! { "n": 2, "ok": 1 }).is_none());
}

#[test]
fn a_network_failure_ends_the_session() {
    let e = mongodb::error::Error::from(std::io::ErrorKind::ConnectionReset);
    assert!(matches!(
        command_error(e, Writes::No, false),
        ExecuteError::SessionClosed
    ));
}

#[test]
fn a_write_cut_by_the_network_may_have_been_sent() {
    let e = mongodb::error::Error::from(std::io::ErrorKind::ConnectionReset);
    assert!(matches!(
        command_error(e, Writes::Yes, false),
        ExecuteError::SessionClosed
    ));
}

/// The driver's own error for a command that found no server.
async fn no_server() -> mongodb::error::Error {
    let uri = "mongodb://127.0.0.1:1/?directConnection=true&serverSelectionTimeoutMS=50";
    let client = mongodb::Client::with_uri_str(uri).await.unwrap();
    let db = client.database("test");
    db.run_command(doc! { "ping": 1 }).await.unwrap_err()
}

#[tokio::test]
async fn only_a_statement_that_may_write_says_it_was_not_sent() {
    for writes in [Writes::Yes, Writes::Unknown] {
        let e = command_error(no_server().await, writes, false);
        assert!(
            matches!(&e, ExecuteError::SessionEnded { reason } if reason
                == "no MongoDB server could be reached, so the statement was not sent"),
            "{writes:?}: {e:?}"
        );
    }
    let read = command_error(no_server().await, Writes::No, false);
    assert!(matches!(read, ExecuteError::SessionClosed), "{read:?}");
}

#[test]
fn a_timeout_is_a_timeout_on_any_statement() {
    let e = server_error(50, "MaxTimeMSExpired");
    assert!(matches!(
        command_error(e, Writes::Yes, false),
        ExecuteError::Timeout
    ));
}

#[test]
fn an_unauthorized_write_in_a_read_only_session_is_a_violation() {
    for writes in [Writes::Yes, Writes::Unknown] {
        match command_error(server_error(13, "Unauthorized"), writes, true) {
            ExecuteError::ReadOnlyViolation { message, .. } => assert_eq!(message, "refused"),
            other @ (ExecuteError::Database { .. }
            | ExecuteError::Timeout
            | ExecuteError::Cancelled
            | ExecuteError::Unsupported { .. }
            | ExecuteError::Unreadable { .. }
            | ExecuteError::UnboundParameters { .. }
            | ExecuteError::TransactionControl { .. }
            | ExecuteError::SessionClosed
            | ExecuteError::WriteUnconfirmed
            | ExecuteError::StoppedAtDrainCap
            | ExecuteError::ReadOnlyEscaped
            | ExecuteError::Syntax { .. }
            | ExecuteError::ResultExpired
            | ExecuteError::SessionEnded { .. }
            | ExecuteError::AnswerLost { .. }
            | ExecuteError::IncompleteResult { .. }) => panic!("{other:?}"),
        }
    }
}

#[test]
fn an_unauthorized_read_or_a_session_that_may_write_stays_a_database_error() {
    for (writes, read_only) in [(Writes::No, true), (Writes::Yes, false)] {
        match command_error(server_error(13, "Unauthorized"), writes, read_only) {
            ExecuteError::Database { code, message, .. } => {
                assert_eq!(
                    (code.as_str(), message.as_str()),
                    ("Unauthorized", "refused")
                );
            }
            other @ (ExecuteError::Timeout
            | ExecuteError::Cancelled
            | ExecuteError::ReadOnlyViolation { .. }
            | ExecuteError::Unsupported { .. }
            | ExecuteError::Unreadable { .. }
            | ExecuteError::UnboundParameters { .. }
            | ExecuteError::TransactionControl { .. }
            | ExecuteError::SessionClosed
            | ExecuteError::WriteUnconfirmed
            | ExecuteError::StoppedAtDrainCap
            | ExecuteError::ReadOnlyEscaped
            | ExecuteError::Syntax { .. }
            | ExecuteError::ResultExpired
            | ExecuteError::SessionEnded { .. }
            | ExecuteError::AnswerLost { .. }
            | ExecuteError::IncompleteResult { .. }) => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_reply_with_no_code_name_uses_the_number() {
    match command_error(server_error(11000, ""), Writes::Yes, false) {
        ExecuteError::Database { code, .. } => assert_eq!(code, "11000"),
        other @ (ExecuteError::Timeout
        | ExecuteError::Cancelled
        | ExecuteError::ReadOnlyViolation { .. }
        | ExecuteError::Unsupported { .. }
        | ExecuteError::Unreadable { .. }
        | ExecuteError::UnboundParameters { .. }
        | ExecuteError::TransactionControl { .. }
        | ExecuteError::SessionClosed
        | ExecuteError::WriteUnconfirmed
        | ExecuteError::StoppedAtDrainCap
        | ExecuteError::ReadOnlyEscaped
        | ExecuteError::Syntax { .. }
        | ExecuteError::ResultExpired
        | ExecuteError::SessionEnded { .. }
        | ExecuteError::AnswerLost { .. }
        | ExecuteError::IncompleteResult { .. }) => panic!("{other:?}"),
    }
}

#[test]
fn an_unreadable_reply_may_follow_a_write_but_not_a_read() {
    let unreadable =
        || -> mongodb::error::Error { ErrorKind::from(doc! {}.get_str("a").unwrap_err()).into() };
    let unsure = |writes| match command_error(unreadable(), writes, false) {
        ExecuteError::Database {
            code,
            message,
            unconfirmed,
            ..
        } => {
            assert_eq!(code, "driver");
            let says = message.contains("may or may not have been saved");
            assert_eq!(says, unconfirmed, "{message}");
            says
        }
        other @ (ExecuteError::Timeout
        | ExecuteError::Cancelled
        | ExecuteError::ReadOnlyViolation { .. }
        | ExecuteError::Unsupported { .. }
        | ExecuteError::Unreadable { .. }
        | ExecuteError::UnboundParameters { .. }
        | ExecuteError::TransactionControl { .. }
        | ExecuteError::SessionClosed
        | ExecuteError::WriteUnconfirmed
        | ExecuteError::StoppedAtDrainCap
        | ExecuteError::ReadOnlyEscaped
        | ExecuteError::Syntax { .. }
        | ExecuteError::ResultExpired
        | ExecuteError::SessionEnded { .. }
        | ExecuteError::AnswerLost { .. }
        | ExecuteError::IncompleteResult { .. }) => panic!("{other:?}"),
    };
    assert!(unsure(Writes::Yes) && unsure(Writes::Unknown));
    assert!(!unsure(Writes::No));
}

#[test]
fn any_other_driver_failure_names_the_driver() {
    let e = mongodb::error::Error::custom("odd");
    match command_error(e, Writes::No, false) {
        ExecuteError::Database { code, .. } => assert_eq!(code, "driver"),
        other @ (ExecuteError::Timeout
        | ExecuteError::Cancelled
        | ExecuteError::ReadOnlyViolation { .. }
        | ExecuteError::Unsupported { .. }
        | ExecuteError::Unreadable { .. }
        | ExecuteError::UnboundParameters { .. }
        | ExecuteError::TransactionControl { .. }
        | ExecuteError::SessionClosed
        | ExecuteError::WriteUnconfirmed
        | ExecuteError::StoppedAtDrainCap
        | ExecuteError::ReadOnlyEscaped
        | ExecuteError::Syntax { .. }
        | ExecuteError::ResultExpired
        | ExecuteError::SessionEnded { .. }
        | ExecuteError::AnswerLost { .. }
        | ExecuteError::IncompleteResult { .. }) => panic!("{other:?}"),
    }
}

/// What `src` proves about itself when the server answers it with `reply`, an `ok: 1` one.
fn fate(src: &str, reply: &Document) -> WriteFate {
    let e = write_failure(&op(src), reply).unwrap();
    e.write_fate(Engine::Mongodb, src)
}

/// A reply with nothing written and one `writeErrors` entry per code.
fn refusal(codes: &[i32]) -> Document {
    let errors: Vec<Bson> = codes
        .iter()
        .map(|code| Bson::Document(doc! { "index": 0, "code": code, "errmsg": "no" }))
        .collect();
    doc! { "n": 0, "ok": 1, "writeErrors": errors }
}

/// Every method that turns down a document whole or not at all.
const WHOLE: [&str; 5] = [
    "db.t.insertOne({a: 1})",
    "db.t.insertMany([{a: 1}, {a: 2}])",
    "db.t.updateOne({}, {$set: {a: 1}})",
    "db.t.replaceOne({}, {a: 1})",
    "db.t.deleteOne({a: 1})",
];

#[test]
fn a_refused_document_proves_that_nothing_was_saved() {
    for src in WHOLE {
        for code in [2, 9, 14, 52, 66, 121, 11000] {
            let got = fate(src, &refusal(&[code]));
            assert_eq!(got, WriteFate::NotSaved, "{src}: {code}");
        }
    }
}

#[test]
fn a_code_off_the_list_proves_nothing() {
    for src in WHOLE {
        // A step-down, a lost network, a script's own error, one nobody listed.
        for code in [189, 6, 139, 4242] {
            let got = fate(src, &refusal(&[code]));
            assert_eq!(got, WriteFate::Unknown, "{src}: {code}");
            let got = fate(src, &refusal(&[11000, code]));
            assert_eq!(got, WriteFate::Unknown, "{src}: 11000 and {code}");
        }
    }
}

#[test]
fn a_write_concern_error_or_a_written_document_beats_a_listed_code() {
    for src in WHOLE {
        let mut lagging = refusal(&[11000]);
        lagging.insert("writeConcernError", doc! { "code": 64, "errmsg": "wc" });
        assert_eq!(fate(src, &lagging), WriteFate::Unknown, "{src}");
        let mut one = refusal(&[11000]);
        one.insert("n", 1);
        assert_eq!(fate(src, &one), WriteFate::Unknown, "{src}");
        let mut uncounted = refusal(&[11000]);
        uncounted.remove("n");
        assert_eq!(fate(src, &uncounted), WriteFate::Unknown, "{src}");
    }
}

#[test]
fn only_a_parse_refusal_proves_anything_of_an_update_many() {
    let src = "db.t.updateMany({}, {$foo: 1})";
    assert_eq!(fate(src, &refusal(&[9])), WriteFate::NotSaved);
    for code in [2, 14, 52, 66, 121, 11000] {
        assert_eq!(fate(src, &refusal(&[code])), WriteFate::Unknown, "{code}");
    }
    let mut lagging = refusal(&[9]);
    lagging.insert("writeConcernError", doc! { "code": 64, "errmsg": "wc" });
    assert_eq!(fate(src, &lagging), WriteFate::Unknown);
}

// An expression runs once per document, and a date unit it reads from one is parsed only then.
#[test]
fn a_parse_error_of_an_update_many_that_evaluates_documents_proves_nothing() {
    for src in [
        "db.t.updateMany({}, [{$set: {a: 1}}])",
        "db.t.updateMany({$where: 'true'}, {$set: {a: 1}})",
        "db.t.updateMany({$and: [{b: 1}, {$expr: {$eq: ['$a', 1]}}]}, {$set: {a: 1}})",
    ] {
        assert_eq!(fate(src, &refusal(&[9])), WriteFate::Unknown, "{src}");
    }
}

#[test]
fn a_failed_delete_many_may_have_deleted_documents_whatever_it_reports() {
    let src = "db.t.deleteMany({a: 1})";
    for code in [2, 9, 139, 11000] {
        let e = write_failure(&op(src), &refusal(&[code])).unwrap();
        assert!(e.write_unconfirmed(), "{code}: {e:?}");
        let text = e.to_string();
        assert!(
            text.starts_with("no; the delete may or may not have removed some documents"),
            "{text}"
        );
        assert_eq!(text.matches("check the data").count(), 1, "{text}");
    }
}

/// Whether the refusal `code`, as the whole of the reply, proves that `src` saved nothing.
fn proves(src: &str, code: i32) -> bool {
    let reply = doc! { "ok": 0, "code": code, "errmsg": "no" };
    turned_down(&reply, proving_refusals(&op(src)))
}

#[test]
fn a_refused_command_proves_that_a_find_and_modify_saved_nothing() {
    for src in [
        "db.t.findOneAndUpdate({}, {$set: {a: 1}})",
        "db.t.findOneAndReplace({}, {a: 1})",
        "db.t.findOneAndDelete({a: 1})",
    ] {
        for code in [2, 9, 13, 14, 52, 66, 121, 11000] {
            assert!(proves(src, code), "{src}: {code}");
        }
        for code in [189, 6, 139, 4242] {
            assert!(!proves(src, code), "{src}: {code}");
        }
        let lagging = doc! {
            "ok": 0, "code": 11000, "errmsg": "no",
            "writeConcernError": { "code": 64, "errmsg": "wc" },
        };
        assert!(!turned_down(&lagging, proving_refusals(&op(src))), "{src}");
    }
}

// The server saves the document before it computes what it returns, and that can fail as well.
#[test]
fn a_find_and_modify_with_a_projection_is_proven_only_unauthorized() {
    let src = "db.t.findOneAndUpdate({}, {$set: {a: 1}}, {projection: {b: 1}})";
    assert!(proves(src, 13));
    for code in [2, 9, 14, 11000] {
        assert!(!proves(src, code), "{code}");
    }
}

#[test]
fn an_unauthorized_command_proves_only_a_write_method() {
    for src in WHOLE {
        assert!(proves(src, 13), "{src}");
        assert!(!proves(src, 11000), "{src}");
    }
    for src in [
        "db.t.updateMany({}, {$set: {a: 1}})",
        "db.t.deleteMany({a: 1})",
        "db.t.createIndex({a: 1})",
        "db.t.drop()",
        "db.t.aggregate([{$out: 'u'}])",
        "db.runCommand({insert: 't', documents: [{a: 1}]})",
    ] {
        for code in [2, 9, 13, 11000] {
            assert!(!proves(src, code), "{src}: {code}");
        }
    }
}

#[test]
fn a_command_that_cannot_be_encoded_saved_nothing() {
    let src = "db.t.insertOne({'a\\u0000b': 1})";
    let e = sendable(&op(src), None).unwrap_err();
    assert_eq!(e.write_fate(Engine::Mongodb, src), WriteFate::NotSaved);
}

// An upsert creates a missing collection before the server reads the rest of the update.
#[test]
fn a_refused_upsert_proves_nothing_but_an_unauthorized_one_does() {
    for src in [
        "db.t.updateOne({_id: 1}, {$set: {_id: 2}}, {upsert: true})",
        "db.t.replaceOne({_id: 1}, {_id: 2}, {upsert: true})",
        "db.t.updateMany({}, {$foo: 1}, {upsert: true})",
    ] {
        for code in [2, 9, 66, 11000] {
            let got = fate(src, &refusal(&[code]));
            assert_eq!(got, WriteFate::Unknown, "{src}: {code}");
        }
    }
    for src in [
        "db.t.findOneAndUpdate({_id: 1}, {$set: {_id: 2}}, {upsert: true})",
        "db.t.findOneAndReplace({_id: 1}, {_id: 2}, {upsert: true})",
    ] {
        for code in [2, 9, 66, 11000] {
            assert!(!proves(src, code), "{src}: {code}");
        }
        assert!(proves(src, 13), "{src}");
    }
    assert!(proves(
        "db.t.updateOne({}, {$set: {a: 1}}, {upsert: true})",
        13
    ));
}

#[test]
fn an_upsert_turned_off_keeps_the_proof() {
    let update = "db.t.updateOne({}, {$set: {a: 1}}, {upsert: false})";
    assert_eq!(fate(update, &refusal(&[11000])), WriteFate::NotSaved);
    let many = "db.t.updateMany({}, {$foo: 1}, {upsert: false})";
    assert_eq!(fate(many, &refusal(&[9])), WriteFate::NotSaved);
    let modify = "db.t.findOneAndUpdate({}, {$set: {a: 1}}, {upsert: false})";
    assert!(proves(modify, 11000));
}
