//! Line comments that SurrealDB's versions end in different places, on a server of each kind.

use crate::support::{run, sr_root};
use dbento_core::{Engine, Limits, SessionOptions, Unguarded, line_comment_ends};
use dbento_testkit::{
    SURREAL_BETA_TAG, SURREAL_OLD_TAG, SURREAL_TAG, SrDb, surreal_db, surreal_server,
};

/// Line feed, carriage return, vertical tab, form feed, NEL and the two Unicode separators.
const CANDIDATES: [char; 7] = [
    '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
];

/// Version 4 reads a regex after the inner `}`; version 3 leaves the string open.
const PAST_UNDECIDED: &str = "RETURN function() { if (1) {} /\"/.test(1) }; DELETE t";
const LOST_PAST_UNDECIDED: &str =
    "RETURN function() { if (1) {} /a/.test(1) }; DELETE t -- c\r WHERE a = 5";

/// Lets a server of its own run scripts, as the shared one does.
const SCRIPTS: [(&str, &str); 1] = [("SURREAL_CAPS_ALLOW_ALL", "true")];

/// Puts the tables back to two records of `t` and one of `u`.
const SEED: &str = "REMOVE TABLE IF EXISTS t; REMOVE TABLE IF EXISTS u; \
                    CREATE t:1 SET a = 0; CREATE t:2 SET a = 0; CREATE u:1";

/// On version 3 the script ends at the second `}` and the first comment after it at the CR.
const LOST_PAST_NEL: &str = "UPDATE t SET a = function() { return 1 // \u{85}} WHERE id=t:1\n} \
                             -- c\r; SELECT * FROM t\n WHERE id=t:1";

/// The `+1` after a comment counts only when the character before it ended that comment.
#[tokio::test]
async fn each_version_ends_a_comment_where_the_table_says() {
    for tag in [SURREAL_OLD_TAG, SURREAL_TAG, SURREAL_BETA_TAG] {
        let db = surreal_server(tag, &SCRIPTS).await;
        // Version 4 keeps only the line feed; the table lists what ends one on any version.
        let ends = match tag {
            SURREAL_BETA_TAG => &['\n'],
            _ => line_comment_ends(Engine::Surrealdb),
        };
        for marker in ["--", "//", "#"] {
            for end in CANDIDATES {
                let ran = db.scalar(&format!("RETURN 1 {marker} c{end}+1")).await;
                let want = if ends.contains(&end) { 2 } else { 1 };
                assert_eq!(ran, want, "{tag} {marker} {end:?}");
            }
        }
    }
}

/// The script of the text ends at its first `}` only where the character before it ended the
/// comment there; else at the last one, and the second statement is never seen.
#[tokio::test]
async fn a_script_ends_its_comments_alike_on_every_version() {
    for tag in [SURREAL_OLD_TAG, SURREAL_TAG, SURREAL_BETA_TAG] {
        let db = surreal_server(tag, &SCRIPTS).await;
        for end in CANDIDATES {
            let sql = format!("RETURN function() {{ return 1 // c{end}}}; RETURN 2 /*\n}} /* */");
            let ends = matches!(end, '\n' | '\r' | '\u{2028}' | '\u{2029}');
            let want = if ends { 2 } else { 1 };
            let seen = db.answers(&sql).await.unwrap().len();
            assert_eq!(seen, want, "{tag} {end:?}");
        }
        // Only version 4 knows a regex there; the others take its quote for a string's.
        let sql = "RETURN function() { return /\"/ ? 1 : 0 }; RETURN 2 -- \" }";
        let seen = db.answers(sql).await.unwrap().len();
        let want = if tag == SURREAL_BETA_TAG { 2 } else { 1 };
        assert_eq!(seen, want, "{tag}");
        // Neither mark opens a comment in a script, whatever it does outside one.
        for mark in ["--", "#"] {
            let sql = format!("RETURN function() {{ {mark} }}; RETURN 2 -- \n}}");
            assert!(db.answers(&sql).await.is_err(), "{tag} {mark}");
        }
    }
}

async fn tables(db: &SrDb) -> String {
    let rows = db
        .admin("SELECT * FROM t ORDER BY id; SELECT * FROM u ORDER BY id")
        .await;
    format!("{rows:?}")
}

/// Runs each text whole on the server and then through a session: both must leave the same
/// tables, so no piece ran what that version reads as a comment.
async fn same_as_whole(db: &SrDb) -> usize {
    let mut s = sr_root(db, "", SessionOptions::default()).await;
    let mut compared = 0;
    for sql in [
        "UPDATE t SET a=1 -- c\r WHERE id=t:1",
        "UPDATE t SET a=1 // c\u{2028} WHERE id=t:1",
        "-- old\r1; DELETE t;",
        "# old\u{85}1; DELETE t;",
        "-- a\r/*\nDELETE t; -- */",
        "-- a\r/*\nDELETE t -- */",
        "-- a\r/*\nDELETE t;",
        "DELETE u; -- a\r1; DELETE t\n; CREATE u:9",
        "CREATE u:3; -- a\r1;\nDELETE t; CREATE u:4",
        "RETURN 1 -- a\r; DELETE t; RETURN 1\n; CREATE u:5",
        "RETURN 1 -- a\r'\n; DELETE t; -- '",
        "-- a\r1;\nBEGIN; DELETE t; THROW 'x'; COMMIT;",
        "-- a\rfoo\nBEGIN; DELETE t; THROW 'x'; COMMIT;",
        "-- a\rBEGIN;\nDELETE t; THROW 'x'; COMMIT;",
        "-- a\r1;\nLET $a = 7; UPDATE t SET a = $a;",
        "-- a\r\nDELETE t; -- b\r\nCREATE u:6",
        "RETURN function() { return 1 // x\r} -- c\r/*\n-- } /* */ ; CREATE t:9",
        "UPDATE t SET a = function() { return 1 // x\r} -- c\r WHERE id=t:1\n-- } WHERE id=t:1",
        LOST_PAST_NEL,
        "RETURN function() { return /\"/ ? 1 : 0 }; DELETE t -- \" }",
        "RETURN function() { return /}/ ? 1 : 0 }; DELETE t",
        PAST_UNDECIDED,
        LOST_PAST_UNDECIDED,
    ] {
        db.admin(SEED).await;
        let refused = db.answers(sql).await.is_err();
        let whole = tables(db).await;
        db.admin(SEED).await;
        run(&mut s, sql, Limits::default()).await;
        // A refusal is for the whole text, while a session sends the units ahead of it.
        if !refused {
            assert_eq!(tables(db).await, whole, "{sql:?}");
            compared += 1;
        }
        s.settle().await.ok();
    }
    compared
}

/// The text loses its condition on one of the versions, so both ask.
async fn asks_about_the_lost_condition(db: &SrDb, changed: usize) {
    db.admin(SEED).await;
    let mut s = sr_root(db, "", SessionOptions::default()).await;
    let (update, delete) = (Unguarded::UpdateWithoutWhere, Unguarded::DeleteWithoutWhere);
    for (sql, kind) in [
        ("UPDATE t SET a=1 -- c\r WHERE id=t:1", update),
        (
            "UPDATE t SET a = function() { return 1 // x\r} -- c\r WHERE id=t:1\n-- } WHERE id=t:1",
            update,
        ),
        (LOST_PAST_NEL, update),
        (PAST_UNDECIDED, delete),
        (LOST_PAST_UNDECIDED, delete),
    ] {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let unguarded = &pending.classification().unguarded;
        assert_eq!(unguarded, &[kind], "{sql:?}");
    }
    let sql = "UPDATE t SET a=1 -- c\r WHERE id=t:1";
    let ran = run(&mut s, sql, Limits::default()).await;
    assert_eq!(ran[0].as_ref().unwrap().rows.len(), changed, "{sql:?}");
}

#[tokio::test]
async fn the_oldest_supported_version_runs_no_comment_of_its_own() {
    let db = surreal_db().await;
    asks_about_the_lost_condition(&db, 1).await;
    assert!(same_as_whole(&db).await >= 10);
}

#[tokio::test]
async fn the_next_major_version_runs_no_comment_of_its_own() {
    let db = surreal_server(SURREAL_BETA_TAG, &SCRIPTS).await;
    let mut s = sr_root(&db, "", SessionOptions::default()).await;
    let moved = "RETURN function() { if (1) {} /\"/.test(1) }; USE DB other";
    let ran = run(&mut s, moved, Limits::default()).await;
    assert!(ran[0].is_err(), "a USE nobody could read stays refused");
    asks_about_the_lost_condition(&db, 2).await;
    assert!(same_as_whole(&db).await >= 10);
}
