//! A write that failed and may have been saved says so in the same words in the result panel and in
//! the history, and one that was surely undone never does.
use crate::support::{fixture, init_tokio, spec, wait_real};
use dbento_app::history::{HistoryLog, history_outcome};
use dbento_app::result_body::{ErrorView, code_label, error_view_timed};
use dbento_app::results::ResultStore;
use dbento_app::results_pane::summary;
use dbento_app::runner::StatementEnd;
use dbento_app::tab_model::{Aftermath, CountState, StatementResult, TabModel};
use dbento_core::{
    Engine, ExecuteError, History, HistoryFilter, HistoryOutcome, TransactionMode, Writes,
};
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::Arc;
use std::time::Duration;

/// The write `sql` that failed on `engine` with `e` while a stop there could leave changes behind.
fn failed(engine: Engine, sql: &str, e: ExecuteError) -> StatementResult {
    let end = StatementEnd::Failed(e);
    let after = Aftermath::of(&end, Some(engine), Some(Writes::Yes), true, sql);
    let mut store = ResultStore::new(Arc::from(Vec::new()));
    store.finish(end);
    StatementResult {
        stmt: 0,
        sql: sql.into(),
        engine: Some(engine),
        epoch: 0,
        store,
        elapsed: None,
        source: None,
        plan: None,
        writes: None,
        session_gen: 0,
        count: CountState::Idle,
        after,
        closed: false,
    }
}

fn panel(r: &StatementResult) -> ErrorView {
    error_view_timed(r, None).expect("the statement failed")
}

fn recorded(r: &StatementResult) -> String {
    let outcome = history_outcome(r.store.end().expect("an end"), r.engine, &r.after);
    let HistoryOutcome::Failed { message } = outcome else {
        panic!("{outcome:?}");
    };
    message
}

#[test]
fn the_panel_the_tab_and_the_history_tell_the_same_doubt() {
    let insert = "INSERT INTO t VALUES (1)";
    let database = ExecuteError::database;
    for (engine, sql, e, code) in [
        (Engine::Duckdb, insert, ExecuteError::Timeout, None),
        (Engine::Mysql, insert, ExecuteError::Timeout, None),
        (
            Engine::Mysql,
            insert,
            database("1062", "Duplicate entry '1' for key 'PRIMARY'"),
            Some("1062"),
        ),
        (Engine::Libsql, insert, ExecuteError::Timeout, None),
        (Engine::Mssql, insert, ExecuteError::Timeout, None),
        (Engine::Dynamodb, insert, ExecuteError::Timeout, None),
        (Engine::Redis, "SET a 1", ExecuteError::Timeout, None),
        (
            Engine::Duckdb,
            "CALL f()",
            ExecuteError::unreadable("a VARIANT", false),
            None,
        ),
        (Engine::Postgres, "CALL p()", ExecuteError::Timeout, None),
        (
            Engine::Postgres,
            "CALL p()",
            database("P0001", "stopped half way"),
            Some("P0001"),
        ),
        (
            Engine::Surrealdb,
            "CREATE t",
            database("reply", "the reply cannot be read"),
            Some("reply"),
        ),
        (
            Engine::Surrealdb,
            "CREATE t",
            database("-32700", "parse error"),
            Some("-32700"),
        ),
        (
            Engine::Surrealdb,
            "CREATE t",
            database("0", "refused"),
            Some("0"),
        ),
        (
            Engine::Mssql,
            insert,
            database("2627", "duplicate key"),
            Some("2627"),
        ),
        (
            Engine::Redis,
            "SET a 1",
            database("ERR", "refused"),
            Some("ERR"),
        ),
        // A server can refuse a write as read-only after the statement committed another.
        (
            Engine::Mysql,
            "CALL p()",
            ExecuteError::read_only("no"),
            None,
        ),
        (
            Engine::Postgres,
            "CALL p()",
            ExecuteError::read_only("no"),
            None,
        ),
    ] {
        let label = format!("{engine:?} {e}");
        let want = e.unsure_write(engine, sql).expect("a doubt");
        let r = failed(engine, sql, e);
        assert!(r.unsure(), "{label}");
        let v = panel(&r);
        assert_eq!(v.message, want, "{label}");
        assert_eq!(v.code.as_deref(), code, "{label}");
        let whole = code.map_or(want.clone(), |c| format!("{want} ({c})"));
        assert_eq!(recorded(&r), whole, "{label}");
        assert_eq!(summary(&r), whole, "{label}");
        assert_eq!(whole.matches("check before").count(), 1, "{whole}");
        // A configured timeout is named in the message, which must not push the doubt out.
        let timed = error_view_timed(&r, Some(Duration::from_secs(5))).unwrap();
        assert!(timed.message.contains("check before"), "{timed:?}");
    }
}

#[test]
fn a_doubted_error_keeps_its_parts_and_a_timeout_its_limit() {
    let r = failed(
        Engine::Postgres,
        "CALL p()",
        ExecuteError::database("P0001", "stopped half way"),
    );
    let label = code_label(Some(Engine::Postgres), &panel(&r));
    assert_eq!(label.as_deref(), Some("SQLSTATE P0001"));
    let r = failed(Engine::Duckdb, "DELETE FROM t", ExecuteError::Timeout);
    assert_eq!(
        error_view_timed(&r, Some(Duration::from_secs(5)))
            .unwrap()
            .message,
        "The statement timed out after 5 s, the connection's statement_timeout; the write may or \
         may not have committed, so check before running it again."
    );
}

#[test]
fn an_error_that_proves_the_outcome_adds_nothing() {
    let insert = "INSERT INTO t VALUES (1)";
    for (engine, e) in [
        (Engine::Duckdb, ExecuteError::unreadable("a VARIANT", true)),
        (
            Engine::Postgres,
            ExecuteError::database("23505", "duplicate key"),
        ),
        (
            Engine::Sqlite,
            ExecuteError::database("1555", "UNIQUE constraint failed"),
        ),
        (Engine::Postgres, ExecuteError::read_only("no")),
    ] {
        let plain = e.message_for(engine);
        let r = failed(engine, insert, e);
        assert_eq!(r.after, Aftermath::Plain);
        assert_eq!(recorded(&r), plain);
    }
}

/// The panel, the tab and a timeout's entry in the history say the same; a
/// cancelled entry has no words of its own.
#[test]
fn a_stopped_write_that_was_surely_undone_says_that_nothing_was_saved() {
    let insert = "INSERT INTO t VALUES (1)";
    let mut writes = vec![(Engine::Postgres, insert), (Engine::Sqlite, insert)];
    if cfg!(feature = "duckdb") {
        let with = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
        writes.push((Engine::Duckdb, with));
    }
    for (engine, sql) in writes {
        for (e, want) in [
            (
                ExecuteError::Cancelled,
                "the statement was cancelled; nothing it changed was saved",
            ),
            (
                ExecuteError::Timeout,
                "the statement timed out; nothing it changed was saved",
            ),
        ] {
            assert_eq!(e.undone_write(engine, sql).as_deref(), Some(want));
            let timeout = matches!(e, ExecuteError::Timeout);
            let r = failed(engine, sql, e);
            assert_eq!(r.after, Aftermath::NotSaved, "{engine:?}");
            assert!(!r.unsure(), "{engine:?}");
            assert_eq!(panel(&r).message, want, "{engine:?}");
            assert_eq!(summary(&r), want, "{engine:?}");
            if timeout {
                assert_eq!(recorded(&r), want, "{engine:?}");
                let timed = error_view_timed(&r, Some(Duration::from_secs(5))).unwrap();
                assert_eq!(
                    timed.message,
                    "The statement timed out after 5 s, the connection's statement_timeout; \
                     nothing it changed was saved."
                );
            } else {
                let end = r.store.end().expect("an end");
                let entry = history_outcome(end, r.engine, &r.after);
                assert_eq!(entry, HistoryOutcome::Cancelled);
            }
        }
    }
}

/// SQLite cannot undo what it stops once the rollback journal is off, in a transaction or not.
#[gpui_kit::test]
fn a_sqlite_write_stopped_without_a_rollback_journal_is_doubted(cx: &mut TestAppContext) {
    let setup = "CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER); INSERT INTO t VALUES (2, 0);";
    let sql = "UPDATE t SET b = (WITH RECURSIVE r(x) AS \
               (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT count(*) FROM r WHERE x < t.a) \
               WHERE a > 0";
    let (fx, dir) = (
        fixture(setup, "statement_timeout = \"500ms\""),
        tempfile::tempdir().unwrap(),
    );
    init_tokio(cx);
    for (n, mode) in [TransactionMode::Auto, TransactionMode::Manual]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(format!("history{n}.jsonl"));
        let log = cx.new(|_| HistoryLog::new(path.clone()));
        let m = cx.new(|_| TabModel::new(spec(&fx, "lite")));
        m.update(cx, |m, _| m.set_history(log));
        // A journal mode cannot change inside the block that Manual opens.
        m.update(cx, |m, cx| m.run("PRAGMA journal_mode = OFF".into(), cx));
        wait_real(cx, "the pragma", |cx| m.read_with(cx, |m, _| !m.running()));
        m.update(cx, |m, cx| {
            m.set_txn_mode(mode, cx);
            m.run(sql.into(), cx);
        });
        wait_real(cx, "the stop", |cx| m.read_with(cx, |m, _| !m.running()));
        let newest = || {
            let history = History::open(&path).ok()?;
            let entry = history
                .recent(&HistoryFilter::default(), 10)
                .first()?
                .clone();
            entry
                .sql()
                .starts_with("UPDATE")
                .then(|| entry.outcome().clone())
        };
        wait_real(cx, "the entry", |_| newest().is_some());
        let Some(HistoryOutcome::Failed { message }) = newest() else {
            panic!("{:?}", newest());
        };
        assert!(message.contains("timed out"), "{mode:?}: {message}");
        assert!(
            message.contains("may have been saved"),
            "{mode:?}: {message}"
        );
        m.read_with(cx, |m, _| {
            let shown = m.results().last().expect("a result");
            let said = panel(shown).message;
            assert!(said.contains("may have been saved"), "{mode:?}: {said}");
            assert!(!said.contains("nothing it changed"), "{mode:?}: {said}");
        });
        let _closing = m.update(cx, |m, cx| m.close(cx));
        cx.run_until_parked();
    }
}

#[cfg(feature = "duckdb")]
mod duck {
    use super::panel;
    use crate::support::{
        duck_spec, fixture, here, init_tokio, run_cmd, spec, until_event, wait_real,
    };
    use dbento_app::history::HistoryLog;
    use dbento_app::runner::Event;
    use dbento_app::tab_model::TabModel;
    use dbento_core::{History, HistoryFilter, HistoryOutcome, TransactionMode};
    use gpui_kit::{AppContext as _, TestAppContext};

    /// DuckDB undoes the write with the open transaction and applies it without one.
    #[gpui_kit::test]
    fn a_duckdb_write_past_its_timeout_is_doubted_only_outside_a_block(cx: &mut TestAppContext) {
        let duck = "[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n\
                    statement_timeout = \"300ms\"\n";
        let (fx, dir) = (fixture("", duck), tempfile::tempdir().unwrap());
        let file = fx.dir.path().join("data/app.duckdb");
        dbento_testkit::duckdb_file(&file, "CREATE TABLE t(x BIGINT);");
        init_tokio(cx);
        let path = dir.path().join("history.jsonl");
        let slow =
            "INSERT INTO t SELECT sum(a.range * b.range) FROM range(1000000) a, range(1000000) b";
        for (mode, doubted) in [
            (TransactionMode::Auto, true),
            (TransactionMode::Manual, false),
        ] {
            let log = cx.new(|_| HistoryLog::new(path.clone()));
            let m = cx.new(|_| TabModel::new(spec(&fx, "duck")));
            m.update(cx, |m, cx| {
                m.set_history(log);
                m.set_txn_mode(mode, cx);
                m.run(slow.into(), cx);
            });
            wait_real(cx, "the timeout", |cx| m.read_with(cx, |m, _| !m.running()));
            let entries = || {
                let history = History::open(&path);
                history.map_or(Vec::new(), |h| h.recent(&HistoryFilter::default(), 10))
            };
            let sought = if doubted { 1 } else { 2 };
            wait_real(cx, "the entry", |_| entries().len() == sought);
            let HistoryOutcome::Failed { message } = entries()[0].outcome().clone() else {
                panic!("{:?}", entries()[0].outcome());
            };
            assert_eq!(message.contains("may or may not"), doubted, "{message}");
            m.read_with(cx, |m, _| {
                assert_eq!(panel(&m.results()[0]).message, message, "{mode:?}");
            });
            let _closing = m.update(cx, |m, cx| m.close(cx));
            cx.run_until_parked();
        }
    }

    /// `Executing` tells whether a stop could leave changes behind, in and out of a block.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_in_an_open_block_cannot_persist() {
        let (_dir, spec) = duck_spec("CREATE TABLE t(x INT);");
        let r = dbento_app::runner::spawn_on(&here(), spec);
        let ev = r.events();
        let sql = "INSERT INTO t VALUES (1); BEGIN; INSERT INTO t VALUES (2); SELECT 1; COMMIT";
        r.send(run_cmd(1, sql, None));
        let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
        let told: Vec<bool> = (seen.iter())
            .filter_map(|e| {
                if let Event::Executing { can_persist, .. } = e {
                    Some(*can_persist)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(told, [true, false, false, false, true]);
    }
}

/// The parser calls a COMMIT no write, yet a stopped one decides over the whole transaction.
#[test]
fn a_stopped_postgres_commit_says_that_nothing_was_saved() {
    let after = |sql, can_persist| {
        let end = StatementEnd::Failed(ExecuteError::Cancelled);
        let pg = Some(Engine::Postgres);
        Aftermath::of(&end, pg, Some(Writes::No), can_persist, sql)
    };
    assert_eq!(after("COMMIT", true), Aftermath::NotSaved);
    assert!(matches!(
        after("COMMIT PREPARED 'x'", true),
        Aftermath::Unsure(_)
    ));
    assert_eq!(after("SELECT 1", false), Aftermath::Plain, "a read");
}
