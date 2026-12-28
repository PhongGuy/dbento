//! Read-only libsql sessions: the token's refusal, the keyword layer and the describe gate.
#![cfg(feature = "libsql")]
use crate::support::{failure, lq, one, text};
use dbento_core::export::{
    ExportCancel, ExportError, ExportFormat, ExportJob, ExportOptions, ExportRefusal,
    export_statement,
};
use dbento_core::{ExecuteError, Limits, ReadOnlyEnforcement, SessionOptions, Writes};
use serde_json::json;
use std::time::Duration;

/// Well past what one statement takes on the shared sqld.
const HANG: Duration = Duration::from_secs(60);

#[tokio::test]
async fn a_read_only_token_makes_a_read_write_config_read_only_and_refuses_writes_unsent() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_ro_tok(x); INSERT INTO lq_ro_tok VALUES (1)")
        .await;
    let mut s = fx
        .session("rw", json!({"a": "ro"}), SessionOptions::default())
        .await;
    assert_eq!(
        s.read_only_enforcement(),
        Some(ReadOnlyEnforcement::Database)
    );
    for sql in [
        "INSERT INTO lq_ro_tok VALUES (2)",
        "WITH a AS (SELECT 1) DELETE FROM lq_ro_tok",
        "DROP TABLE lq_ro_tok",
        "PRAGMA user_version = 5",
    ] {
        let e = failure(&mut s, sql).await;
        assert!(
            matches!(e, ExecuteError::ReadOnlyViolation { .. }),
            "{sql}: {e:?}"
        );
    }
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM lq_ro_tok", Limits::default())
            .await
            .rows,
        [vec![text("1")]]
    );
    for sql in ["BEGIN", "SAVEPOINT s1", "RELEASE s1", "ROLLBACK"] {
        one(&mut s, sql, Limits::default()).await;
    }
    assert_eq!(fx.text("SELECT count(*) FROM lq_ro_tok").await, "1");
}

#[tokio::test]
async fn a_read_only_config_on_a_writing_token_refuses_by_keyword_and_by_describe() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_ro_cfg(x); INSERT INTO lq_ro_cfg VALUES (1)")
        .await;
    let mut s = fx.session("ro", json!({}), SessionOptions::default()).await;
    assert_eq!(
        s.read_only_enforcement(),
        Some(ReadOnlyEnforcement::BestEffort)
    );
    let e = failure(&mut s, "PRAGMA user_version = 5").await;
    let ExecuteError::ReadOnlyViolation { message, .. } = e else {
        panic!("{e:?}")
    };
    assert!(message.contains("pragma_user_version"), "{message}");
    for sql in [
        "ATTACH 'x' AS y",
        "DETACH y",
        "WITH a AS (SELECT 1) DELETE FROM lq_ro_cfg",
        "UPDATE lq_ro_cfg SET x = 2",
    ] {
        let e = failure(&mut s, sql).await;
        assert!(
            matches!(e, ExecuteError::ReadOnlyViolation { .. }),
            "{sql}: {e:?}"
        );
    }
    let e = failure(&mut s, "SELEC 1").await;
    let ExecuteError::Database { code, .. } = e else {
        panic!("{e:?}")
    };
    assert_eq!(code, "SQL_INPUT_ERROR", "the describe's error");
    for sql in ["BEGIN", "SAVEPOINT s1", "RELEASE s1", "COMMIT"] {
        one(&mut s, sql, Limits::default()).await;
    }
    let e = failure(&mut s, "BEGIN IMMEDIATE").await;
    assert!(
        matches!(e, ExecuteError::ReadOnlyViolation { .. }),
        "BEGIN IMMEDIATE takes the write lock: {e:?}"
    );
    let cols = one(
        &mut s,
        "SELECT name FROM pragma_table_xinfo('lq_ro_cfg')",
        Limits::default(),
    )
    .await;
    assert_eq!(cols.rows, [vec![text("x")]]);
    assert_eq!(fx.text("SELECT max(x) FROM lq_ro_cfg").await, "1");
}

#[tokio::test]
async fn a_read_write_session_runs_what_describe_cannot_classify() {
    let fx = lq("").await;
    let mut s = fx.session("rw", json!({}), SessionOptions::default()).await;
    let mut script = s.script("SELEC 1");
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(p.classification().writes, Writes::Unknown);
    let ran = crate::support::collect(p, Limits::default()).await;
    let fate = ran
        .as_ref()
        .err()
        .map(|e| e.write_fate(dbento_core::Engine::Libsql, "SELEC 1"));
    assert_eq!(fate, Some(dbento_core::WriteFate::NotSaved), "nothing ran");
    match ran {
        // sqld's own parser refuses it on the cursor as an HTTP 500, not a step error.
        Err(ExecuteError::Database { code, message, .. }) => {
            assert_eq!(code, "SQL_PARSE_ERROR", "{message}");
            assert!(
                message.contains("SQL string could not be parsed"),
                "sqld's parser: {message}"
            );
        }
        Err(other) => panic!("{other:?}"),
        Ok(ran) => panic!("{:?}", ran.outcome),
    }
}

#[tokio::test]
async fn a_write_is_classified_in_a_read_only_session_and_changes_no_row_when_refused() {
    let test = async {
        let fx = lq("").await;
        fx.exec("CREATE TABLE lq_ro_gate(x); INSERT INTO lq_ro_gate VALUES (1)")
            .await;
        // The connection's own setting on a writing token: nothing but the gate stops a write.
        let mut s = fx.session("ro", json!({}), SessionOptions::default()).await;
        for sql in [
            "INSERT INTO lq_ro_gate VALUES (2)",
            "INSERT INTO lq_ro_gate VALUES (2) RETURNING x",
            "\u{feff}DELETE FROM lq_ro_gate",
        ] {
            let mut script = s.script(sql);
            let p = script.next().await.unwrap().unwrap();
            assert_eq!(p.classification().writes, Writes::Yes, "{sql:?}");
            let end = p.execute(Limits::default()).await.map(|_| ());
            assert!(
                matches!(end, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{sql:?}: {end:?}"
            );
            drop(script);
            assert_eq!(fx.text("SELECT count(*) FROM lq_ro_gate").await, "1");
        }
        s.close().await.unwrap();
        assert_eq!(fx.text("SELECT sum(x) FROM lq_ro_gate").await, "1");
    };
    tokio::time::timeout(HANG, test).await.expect("in time");
}

#[tokio::test]
async fn an_export_of_a_write_is_refused_and_changes_nothing() {
    let test = async {
        let fx = lq("").await;
        fx.exec("CREATE TABLE lq_ro_export(x); INSERT INTO lq_ro_export VALUES (1)")
            .await;
        // A read-only token reaches the write's class; the setting alone is never enforced enough.
        for (name, claims, want) in [
            ("rw", json!({"a": "ro"}), ExportRefusal::Writes),
            ("ro", json!({}), ExportRefusal::NotEnforced),
        ] {
            let mut s = fx.session(name, claims, SessionOptions::default()).await;
            let out = fx.dir.path().join("write.csv");
            let job = ExportJob::new(
                "INSERT INTO lq_ro_export VALUES (2) RETURNING x",
                ExportFormat::Csv,
                &out,
                ExportOptions::default(),
            );
            let r = export_statement(&mut s, job, &ExportCancel::new(), &|_| {}).await;
            assert!(
                matches!(&r, Err(ExportError::Refused(got)) if *got == want),
                "{name}: {r:?}"
            );
            assert!(!out.exists(), "{name}: no file is left");
        }
        assert_eq!(fx.text("SELECT count(*) FROM lq_ro_export").await, "1");
    };
    tokio::time::timeout(HANG, test).await.expect("in time");
}

#[tokio::test]
async fn an_unbound_placeholder_is_named_while_prepared() {
    let test = async {
        let fx = lq("").await;
        let mut s = fx.session("ro", json!({}), SessionOptions::default()).await;
        let e = failure(&mut s, "SELECT ?, :x, ?5").await;
        let ExecuteError::UnboundParameters { names } = e else {
            panic!("{e:?}")
        };
        assert_eq!(names, ["?1", ":x", "?3", "?4", "?5"]);
        one(&mut s, "EXPLAIN SELECT ?", Limits::default()).await;
    };
    tokio::time::timeout(HANG, test).await.expect("in time");
}
