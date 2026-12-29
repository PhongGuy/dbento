use bson::doc;

use super::*;
use crate::mongo::parse::parse_script;

fn op(src: &str) -> MongoOp {
    parse_script(src).remove(0).unwrap().op
}

fn at_most(rows: u64) -> Limits {
    Limits {
        max_rows: Some(rows),
        ..Limits::default()
    }
}

#[test]
fn the_listed_shapes_are_cursors_and_an_explain_is_not() {
    for src in [
        "db.t.find()",
        "db.t.findOne()",
        "db.t.aggregate([])",
        "db.t.getIndexes()",
        "db.getCollectionNames()",
        "db.runCommand({find: 't'})",
        "db.runCommand({aggregate: 't', pipeline: [], cursor: {}})",
        "db.runCommand({listCollections: 1})",
        "db.runCommand({listIndexes: 't'})",
    ] {
        assert!(is_cursor(&op(src)), "{src}");
    }
    for src in [
        "use other",
        "db.t.insertOne({})",
        "db.t.countDocuments()",
        "db.t.aggregate([], {explain: true})",
        "db.runCommand({aggregate: 't', pipeline: [], explain: true})",
        "db.runCommand({ping: 1})",
        // Only the first key names a command.
        "db.runCommand({ping: 1, find: 't'})",
    ] {
        assert!(!is_cursor(&op(src)), "{src}");
    }
}

#[test]
fn a_small_row_limit_sets_batch_size_and_nothing_else() {
    let find = with_batch_size(doc! { "find": "t", "limit": 3 }, at_most(3));
    assert_eq!(find, doc! { "find": "t", "limit": 3, "batchSize": 4 });
    let aggregate = doc! { "aggregate": "t", "pipeline": [], "cursor": {} };
    let want = doc! { "aggregate": "t", "pipeline": [], "cursor": { "batchSize": 100 } };
    assert_eq!(with_batch_size(aggregate, at_most(99)), want);
}

#[test]
fn batch_size_stays_out_when_it_could_not_help_or_the_user_gave_one() {
    let unchanged = [
        (doc! { "find": "t" }, Limits::default()),
        (doc! { "find": "t" }, at_most(100)),
        (doc! { "find": "t" }, at_most(u64::MAX)),
        (doc! { "find": "t", "batchSize": 7 }, at_most(3)),
        // On `singleBatch` a `batchSize` caps the whole result, not just its first reply.
        (
            doc! { "find": "t", "limit": 50, "singleBatch": true },
            at_most(3),
        ),
        (
            doc! { "aggregate": "t", "cursor": { "batchSize": 7 } },
            at_most(3),
        ),
        // The server refuses an aggregate with no `cursor`, and that stays its answer.
        (doc! { "aggregate": "t", "pipeline": [] }, at_most(3)),
        (doc! { "listIndexes": "t", "cursor": {} }, at_most(3)),
        (doc! { "listCollections": 1, "nameOnly": true }, at_most(3)),
    ];
    for (command, limits) in unchanged {
        assert_eq!(with_batch_size(command.clone(), limits), command);
    }
}

#[test]
fn only_an_out_or_merge_in_the_last_stage_ends_in_a_write() {
    let command = |src: &str| match op(src) {
        MongoOp::Method { command, .. } | MongoOp::RunCommand(command) => command,
        MongoOp::Use(name) => panic!("use {name}"),
    };
    for src in [
        "db.t.aggregate([{$out: 'x'}])",
        "db.t.aggregate([{$match: {}}, {$merge: {into: 'x'}}], {batchSize: 0})",
        "db.runCommand({aggregate: 't', pipeline: [{$merge: 'x'}], cursor: {}})",
        "db.runCommand({aggregate: 1, pipeline: [{$currentOp: {}}, {$out: 'x'}], cursor: {}})",
        "db.t.countDocuments({}, {pipeline: [{$out: 'x'}]})",
    ] {
        assert!(ends_in_write(&command(src)), "{src}");
    }
    for src in [
        "db.t.aggregate([])",
        "db.t.aggregate([{$match: {}}])",
        "db.t.aggregate([{$project: {a: {$literal: {$out: 'x'}}}}])",
        "db.t.aggregate([{$facet: {a: [{$merge: 'x'}]}}])",
        "db.t.aggregate([{$out: 'x'}, {$match: {}}])",
        "db.t.aggregate([{$out: 'x'}], {explain: true})",
        "db.t.countDocuments()",
        "db.runCommand({aggregate: 't', pipeline: {$out: 'x'}, cursor: {}})",
        "db.runCommand({aggregate: 't', pipeline: ['$out'], cursor: {}})",
        "db.runCommand({aggregate: 't', cursor: {}})",
        // Only the first key names a command.
        "db.runCommand({find: 't', pipeline: [{$out: 'x'}]})",
    ] {
        assert!(!ends_in_write(&command(src)), "{src}");
    }
}

#[test]
fn a_writing_aggregate_is_sent_without_an_empty_first_batch() {
    let sent = |size: Bson| {
        writing_at_once(doc! {
            "aggregate": "t", "pipeline": [{ "$out": "x" }],
            "cursor": { "batchSize": size }, "maxTimeMS": 5,
        })
    };
    let bare = doc! {
        "aggregate": "t", "pipeline": [{ "$out": "x" }], "cursor": {}, "maxTimeMS": 5,
    };
    let decimal = |text: &str| Bson::Decimal128(text.parse().unwrap());
    for size in [
        Bson::Int32(0),
        Bson::Int64(0),
        Bson::Double(0.0),
        Bson::Double(0.5),
        decimal("0"),
        decimal("0.5"),
    ] {
        assert_eq!(sent(size.clone()), bare, "{size:?}");
    }
    // What the server refuses, or takes as it is, stays as typed.
    for size in [
        Bson::Int32(5),
        Bson::Int32(1),
        Bson::Int32(-1),
        Bson::Double(-1.0),
        Bson::Double(f64::NAN),
        decimal("5"),
        Bson::from("0"),
        Bson::Null,
        Bson::Boolean(false),
    ] {
        let command = sent(size.clone());
        let kept = command.get_document("cursor").unwrap().get("batchSize");
        assert_eq!(format!("{kept:?}"), format!("{:?}", Some(&size)));
    }
    for command in [
        doc! { "aggregate": "t", "pipeline": [{ "$out": "x" }], "cursor": {} },
        doc! { "aggregate": "t", "pipeline": [{ "$out": "x" }] },
        doc! { "aggregate": "t", "pipeline": [{ "$out": "x" }], "cursor": 0 },
    ] {
        assert_eq!(writing_at_once(command.clone()), command);
    }
}

#[test]
fn a_writing_aggregate_is_done_only_when_its_cursor_has_ended() {
    for id in [Bson::Int64(0), Bson::Int32(0)] {
        let ended = doc! { "ok": 1, "cursor": { "id": id, "ns": "app.t", "firstBatch": [] } };
        assert!(left_open(&ended).is_none(), "{ended}");
    }
    for reply in [
        doc! { "ok": 1, "cursor": { "id": 7_i64, "ns": "app.t", "firstBatch": [] } },
        doc! { "ok": 1, "cursor": { "id": "0", "ns": "app.t", "firstBatch": [] } },
        doc! { "ok": 1, "cursor": { "ns": "app.t", "firstBatch": [] } },
        doc! { "ok": 1 },
    ] {
        let failure = left_open(&reply).unwrap_or_else(|| panic!("{reply} is a success"));
        assert!(failure.write_unconfirmed(), "{reply}");
        let text = failure.to_string();
        assert!(text.contains("may or may not have been saved"), "{text}");
    }
}
