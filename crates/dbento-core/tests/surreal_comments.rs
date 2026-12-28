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

/// Puts the tables back to two records of `t` and one of `u`.
const SEED: &str = "REMOVE TABLE IF EXISTS t; REMOVE TABLE IF EXISTS u; \
                    CREATE t:1 SET a = 0; CREATE t:2 SET a = 0; CREATE u:1";

/// The `+1` after a comment counts only when the character before it ended that comment.
#[tokio::test]
async fn each_version_ends_a_comment_where_the_table_says() {
    for tag in [SURREAL_OLD_TAG, SURREAL_TAG, SURREAL_BETA_TAG] {
        let db = surreal_server(tag, &[]).await;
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
    let sql = "UPDATE t SET a=1 -- c\r WHERE id=t:1";
    {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let unguarded = &pending.classification().unguarded;
        assert_eq!(unguarded, &[Unguarded::UpdateWithoutWhere], "{sql:?}");
    }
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
    let db = surreal_server(SURREAL_BETA_TAG, &[]).await;
    asks_about_the_lost_condition(&db, 2).await;
    assert!(same_as_whole(&db).await >= 10);
}
