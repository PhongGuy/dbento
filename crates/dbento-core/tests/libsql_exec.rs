//! Statements on sqld: streamed rows, the server's errors and the transaction invariant.
#![cfg(feature = "libsql")]
use std::time::Duration;

use crate::support::{collect, failure, lq, one, run, text};
use dbento_core::{
    CellRef, Engine, ExecuteError, Limits, SessionOptions, Unguarded, WriteFate, Writes,
    statement_ranges,
};
use serde_json::json;

/// Past sqld's 10 s stream expiry (P7).
const IDLE: Duration = Duration::from_secs(11);

fn rw() -> serde_json::Value {
    json!({})
}

#[tokio::test]
async fn rows_stream_with_their_declared_types_and_counts() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let ran: Vec<_> = run(
        &mut s,
        "CREATE TABLE lq_exec_types(a INTEGER, b DATETIME, c); \
         INSERT INTO lq_exec_types VALUES (1, '2026-11-29 12:00:00', 3.5); \
         SELECT a, b, c, a + 1 FROM lq_exec_types",
        Limits::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert_eq!(ran[0].outcome.rows_affected, None, "DDL counts none");
    assert_eq!(ran[1].outcome.rows_affected, Some(1));
    let names = |n: &str, t: &str| (n.to_owned(), t.to_owned());
    assert_eq!(
        ran[2].columns,
        vec![
            names("a", "INTEGER"),
            names("b", "DATETIME"),
            names("c", ""),
            names("a + 1", "")
        ]
    );
    assert_eq!(
        ran[2].rows,
        [vec![
            text("1"),
            text("2026-11-29 12:00:00"),
            text("3.5"),
            text("2")
        ]]
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn statements_go_out_as_written() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let script = "select 1 as one ;\n  -- two\n  SELECT 'a;b' AS two";
    let want: Vec<String> = statement_ranges(Engine::Libsql, script)
        .into_iter()
        .map(|r| script[r].trim().to_owned())
        .collect();
    let sent: Vec<String> = run(&mut s, script, Limits::default())
        .await
        .into_iter()
        .map(|r| r.unwrap().sql)
        .collect();
    assert_eq!(sent, want);
}

#[tokio::test]
async fn classification_follows_the_server_describe() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_exec_class(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let mut script = s.script(
        "DELETE FROM lq_exec_class; WITH a AS (SELECT 1) DELETE FROM lq_exec_class WHERE x = 1; \
         SELECT x FROM lq_exec_class; BEGIN; ROLLBACK",
    );
    let mut seen = Vec::new();
    while let Some(p) = script.next().await {
        let p = p.unwrap();
        let c = p.classification().clone();
        seen.push((c.writes, c.unguarded, c.transaction_control));
        p.skip();
    }
    assert_eq!(
        seen[0],
        (Writes::Yes, vec![Unguarded::DeleteWithoutWhere], false)
    );
    assert_eq!(
        seen[1],
        (Writes::Yes, vec![], false),
        "a CTE DELETE writes (P4)"
    );
    assert_eq!(seen[2], (Writes::No, vec![], false));
    assert!(seen[3].2 && seen[4].2, "transaction control: {seen:?}");
}

#[tokio::test]
async fn server_errors_carry_hrana_codes_and_a_failure_in_autocommit_holds_nothing() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_exec_err(x UNIQUE); INSERT INTO lq_exec_err VALUES (1)")
        .await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let unique = failure(&mut s, "INSERT INTO lq_exec_err VALUES (1)").await;
    let ExecuteError::Database { code, message, .. } = &unique else {
        panic!("{unique:?}")
    };
    assert_eq!(code, "SQLITE_CONSTRAINT");
    assert!(message.contains("UNIQUE"), "{message}");
    let missing = failure(&mut s, "SELECT * FROM lq_exec_nope").await;
    let ExecuteError::Database { code, .. } = &missing else {
        panic!("{missing:?}")
    };
    assert_eq!(code, "SQLITE_UNKNOWN");
    // A baton held after a failure in autocommit would have expired by now.
    tokio::time::sleep(IDLE).await;
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM lq_exec_err",
            Limits::default()
        )
        .await
        .rows,
        [vec![text("1")]]
    );
}

/// sqld gives a FAIL rule and a plain duplicate key the same code, so both stay in doubt.
#[tokio::test]
async fn a_failed_write_is_proven_unsaved_only_when_sqld_never_ran_it() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_exec_fate(x INTEGER PRIMARY KEY)")
        .await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    for (sql, fate, left) in [
        (
            "INSERT INTO lq_exec_absent VALUES (1)",
            WriteFate::NotSaved,
            "0",
        ),
        (
            "INSERT INTO lq_exec_fate(nope) VALUES (1)",
            WriteFate::NotSaved,
            "0",
        ),
        (
            "INSERT INTO lq_exec_fate VALUES (1), (1)",
            WriteFate::Unknown,
            "0",
        ),
        (
            "INSERT OR FAIL INTO lq_exec_fate VALUES (1), (2), (1)",
            WriteFate::Unknown,
            "2",
        ),
    ] {
        let e = failure(&mut s, sql).await;
        assert!(matches!(e, ExecuteError::Database { .. }), "{sql}: {e:?}");
        assert_eq!(e.write_fate(Engine::Libsql, sql), fate, "{sql}: {e:?}");
        let doubt = e.unsure_write(Engine::Libsql, sql);
        assert_eq!(
            doubt.is_some(),
            fate == WriteFate::Unknown,
            "{sql}: {doubt:?}"
        );
        assert_eq!(
            fx.text("SELECT count(*) FROM lq_exec_fate").await,
            left,
            "{sql}"
        );
    }
}

#[tokio::test]
async fn an_unguarded_delete_confirmed_after_the_idle_limit_runs_in_autocommit() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_inv_one(x); INSERT INTO lq_inv_one VALUES (1), (2)")
        .await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let mut script = s.script("DELETE FROM lq_inv_one");
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(
        p.classification().unguarded,
        [Unguarded::DeleteWithoutWhere]
    );
    tokio::time::sleep(IDLE).await;
    assert_eq!(
        collect(p, Limits::default())
            .await
            .unwrap()
            .outcome
            .rows_affected,
        Some(2)
    );
    drop(script);
    assert_eq!(fx.text("SELECT count(*) FROM lq_inv_one").await, "0");
}

#[tokio::test]
async fn the_same_holds_for_the_second_statement_of_a_script() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_inv_two(x); INSERT INTO lq_inv_two VALUES (1), (2)")
        .await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let mut script = s.script("SELECT count(*) FROM lq_inv_two; DELETE FROM lq_inv_two");
    let first = script.next().await.unwrap().unwrap();
    assert_eq!(
        collect(first, Limits::default()).await.unwrap().rows,
        [vec![text("2")]]
    );
    let delete = script.next().await.unwrap().unwrap();
    tokio::time::sleep(IDLE).await;
    assert_eq!(
        collect(delete, Limits::default())
            .await
            .unwrap()
            .outcome
            .rows_affected,
        Some(2)
    );
    drop(script);
    assert_eq!(fx.text("SELECT count(*) FROM lq_inv_two").await, "0");
}

#[tokio::test]
async fn a_transaction_left_idle_past_the_limit_ends_the_session_and_keeps_every_row() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_inv_txn(x); INSERT INTO lq_inv_txn VALUES (1), (2)")
        .await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let mut script = s.script("BEGIN; DELETE FROM lq_inv_txn");
    collect(script.next().await.unwrap().unwrap(), Limits::default())
        .await
        .unwrap();
    let delete = script.next().await.unwrap().unwrap();
    tokio::time::sleep(IDLE).await;
    match collect(delete, Limits::default()).await {
        Err(ExecuteError::SessionEnded { reason }) => {
            assert!(reason.contains("10 s idle"), "{reason}");
        }
        Err(other) => panic!("{other:?}"),
        Ok(ran) => panic!("it ran: {:?}", ran.outcome),
    }
    drop(script);
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves once ended");
    assert_eq!(fx.text("SELECT count(*) FROM lq_inv_txn").await, "2");
}

#[tokio::test]
async fn a_describe_on_an_expired_transaction_ends_the_session() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    tokio::time::sleep(IDLE).await;
    let expired = failure(&mut s, "SELECT 1").await;
    let ExecuteError::SessionEnded { reason } = &expired else {
        panic!("{expired:?}")
    };
    assert!(reason.contains("10 s idle"), "{reason}");
    assert!(
        failure(&mut s, "SELECT 1").await.closes_session(),
        "the session stays ended"
    );
}

#[tokio::test]
async fn a_statement_the_server_cannot_prepare_keeps_the_open_transaction() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_prep(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    one(&mut s, "INSERT INTO lq_prep VALUES (1)", Limits::default()).await;
    for (sql, why) in [
        ("SELEC 1", "syntax error"),
        ("SELECT * FROM lq_prep_nope", "no such table"),
        ("SELECT nope FROM lq_prep", "no such column"),
        ("PRAGMA table_info(", "unexpected end of input"),
        ("PRAGMA table_info('lq_prep", "non-terminated literal"),
    ] {
        let e = failure(&mut s, sql).await;
        let ExecuteError::Database { code, message, .. } = &e else {
            panic!("{sql}: {e:?}")
        };
        assert!(
            !code.starts_with("HTTP"),
            "{sql}: the server's own code: {code}"
        );
        assert!(message.contains(why), "{sql}: {message}");
    }
    one(&mut s, "COMMIT", Limits::default()).await;
    assert_eq!(fx.text("SELECT count(*) FROM lq_prep").await, "1");
}

#[tokio::test]
async fn a_pragma_the_server_runs_is_not_refused_by_the_local_parser() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_pragma(x)").await;
    let mut refused = Vec::new();
    for sql in [
        "PRAGMA user_version",
        "PRAGMA main.user_version",
        "PRAGMA main.user_version;",
        "PRAGMA user_version = 0",
        "PRAGMA user_version = -1",
        "PRAGMA user_version = +0",
        "PRAGMA user_version(0)",
        "PRAGMA user_version = - 1",
        "PRAGMA user_version = 0x10",
        "PRAGMA 'main'.user_version",
        "PRAGMA foreign_keys = DELETE",
        "PRAGMA foreign_keys = DEFAULT",
        "PRAGMA foreign_keys = ON",
        "PRAGMA foreign_keys = 'on'",
        "PRAGMA foreign_keys = true;",
        "PRAGMA table_info(lq_pragma)",
        "PRAGMA table_info('lq_pragma');",
        "PRAGMA main.table_info(\"lq_pragma\")",
        "/* c */ pragma /* d */ table_info -- e\n (lq_pragma) /* f */ ;",
        "-- c\nPRAGMA user_version -- d",
        "EXPLAIN PRAGMA user_version",
        "EXPLAIN QUERY PLAN PRAGMA user_version",
    ] {
        // A session each, so one that sqld refuses with an HTTP status costs only itself.
        let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
        let ran = run(&mut s, sql, Limits::default());
        let ran = tokio::time::timeout(Duration::from_secs(20), ran);
        if let Err(e) = ran.await.expect("in time").remove(0) {
            refused.push(format!("{sql:?}: {e:?}"));
        }
    }
    assert!(refused.is_empty(), "{refused:#?}");
    // SQLite reads these, but sqld refuses both once they run, so they only have to prepare.
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    for sql in [
        "\u{feff}PRAGMA user_version",
        "PRAGMA \"main\".[user_version];",
    ] {
        let mut script = s.script(sql);
        let prepared = tokio::time::timeout(Duration::from_secs(20), script.next()).await;
        let e = prepared.expect("in time").unwrap().err();
        assert!(e.is_none(), "{sql:?}: {e:?}");
    }
}

#[tokio::test]
async fn a_failed_commit_keeps_its_transaction_so_rollback_still_reaches_it() {
    let fx = lq("").await;
    fx.exec(
        "CREATE TABLE lq_fk_p(id INTEGER PRIMARY KEY); \
         CREATE TABLE lq_fk_c(pid REFERENCES lq_fk_p(id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let ran = run(
        &mut s,
        "BEGIN; INSERT INTO lq_fk_c VALUES (9); COMMIT",
        Limits::default(),
    )
    .await;
    assert!(
        ran[0].is_ok() && ran[1].is_ok(),
        "{:?}",
        ran.iter().map(|r| r.as_ref().err()).collect::<Vec<_>>()
    );
    match &ran[2] {
        Err(ExecuteError::Database { message, .. }) => {
            assert!(message.contains("FOREIGN KEY"), "{message}");
        }
        other => panic!("{:?}", other.as_ref().err()),
    }
    // The check after the failed COMMIT found the transaction open and kept its baton.
    one(&mut s, "ROLLBACK", Limits::default()).await;
    assert_eq!(fx.text("SELECT count(*) FROM lq_fk_c").await, "0");
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}

#[tokio::test]
async fn an_infinite_float_fails_at_its_row_after_the_rows_before_it() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    {
        let mut script = s.script("WITH v(x) AS (VALUES (1.5), (1e999)) SELECT x FROM v");
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        let mut rows = Vec::new();
        let failed = loop {
            match stream.next_batch().await {
                Ok(Some(b)) => (0..b.len()).for_each(|r| {
                    if let CellRef::Text(t) = b.cell(r, 0) {
                        rows.push(t.to_owned());
                    }
                }),
                Ok(None) => panic!("it ended cleanly"),
                Err(e) => break e,
            }
        };
        assert_eq!(rows, ["1.5"]);
        let ExecuteError::Unreadable { reason, .. } = &failed else {
            panic!("{failed:?}")
        };
        assert!(reason.contains("CAST(col AS TEXT)"), "{reason}");
    }
    // A read with no baton held is abandoned without ending the session.
    assert_eq!(
        one(&mut s, "SELECT 2", Limits::default()).await.rows,
        [vec![text("2")]]
    );
}

#[tokio::test]
async fn invalid_utf8_text_is_an_incomplete_result_after_the_rows_before_it() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    {
        let mut script = s.script(
            "WITH v(x) AS (VALUES (1), (2), (3)) \
             SELECT CASE WHEN x = 2 THEN CAST(x'ff' AS TEXT) ELSE 'ok' END FROM v",
        );
        // sqld aborts at row 2 and drops what it has not flushed: 0 or 1 leading rows arrive, and
        // at times not even the columns, which `execute` tells as a result that never began.
        let p = script.next().await.unwrap().unwrap();
        match p.execute(Limits::default()).await {
            Err(ExecuteError::IncompleteResult {
                rows_delivered: 0,
                began: false,
            }) => {}
            Err(other) => panic!("{other:?}"),
            Ok(mut stream) => {
                let mut rows = Vec::new();
                let failed = loop {
                    match stream.next_batch().await {
                        Ok(Some(b)) => {
                            (0..b.len()).for_each(|r| rows.push(format!("{:?}", b.cell(r, 0))))
                        }
                        Ok(None) => panic!("it ended cleanly"),
                        Err(e) => break e,
                    }
                };
                assert!(rows.len() <= 1, "row 2 never arrives: {rows:?}");
                assert!(
                    rows.iter()
                        .all(|r| *r == format!("{:?}", CellRef::Text("ok"))),
                    "only the leading row precedes the cut, never a NULL: {rows:?}"
                );
                let ExecuteError::IncompleteResult {
                    rows_delivered,
                    began,
                } = failed
                else {
                    panic!("{failed:?}")
                };
                assert_eq!(
                    usize::try_from(rows_delivered).ok(),
                    Some(rows.len()),
                    "rows_delivered counts the rows the caller received"
                );
                assert!(began, "the columns arrived, so the statement began");
            }
        }
    }
    assert_eq!(
        one(&mut s, "SELECT 2", Limits::default()).await.rows,
        [vec![text("2")]],
        "an abandoned read"
    );
}

#[tokio::test]
async fn a_write_can_persist_unless_the_open_transaction_undoes_it() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let table = "CREATE TABLE IF NOT EXISTS held(a)";
    one(&mut s, table, Limits::default()).await;
    let sql = "INSERT INTO held VALUES (1); BEGIN; INSERT INTO held VALUES (2); SELECT 1; COMMIT";
    let mut script = s.script(sql);
    let mut told = Vec::new();
    while let Some(pending) = script.next().await {
        let pending = pending.unwrap();
        told.push(pending.can_persist());
        let mut stream = pending.execute(Limits::default()).await.unwrap();
        while stream.next_batch().await.unwrap().is_some() {}
    }
    // The BEGIN itself saves nothing; the COMMIT saves the block.
    assert_eq!(
        [told[0], told[2], told[3], told[4]],
        [true, false, false, true]
    );
}
