//! What SQLite keeps of a write that fails: a FAIL rule, in the statement or in the schema, commits
//! the rows changed before the error; any other failure outside a transaction undoes them.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::support::{Fixture, pairs, run, sqlite_fixture, val};
use dbento_core::{
    ApplyError, Change, Engine, ExecuteError, Limits, OnTruncate, Session, SessionOptions,
    WriteFate,
};
#[cfg(unix)]
use dbento_core::{EditBatch, RelationRef, TxnError, Workspace, apply, connect};

/// The driver's words for a write that a FAIL rule may have cut short.
const DOUBT: &str = "a FAIL rule keeps the rows changed before the error, so part of it may have \
                     been saved; check before running it again";

const KEYED: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY)";
/// Its third row breaks the key of `KEYED`.
const OR_FAIL: &str = "INSERT OR FAIL INTO t VALUES (1), (2), (1)";
const COUNT: &str = "SELECT count(*) FROM t";

/// One failing write, and what of it stays in the file.
struct Case {
    what: &'static str,
    setup: &'static str,
    /// Run in the session first; these settings are not kept in the file.
    settings: &'static str,
    sql: &'static str,
    counts: &'static str,
    left: i64,
    /// Whether SQLite commits although the statement fails.
    commits: bool,
}

const fn undone(what: &'static str, setup: &'static str, sql: &'static str) -> Case {
    Case {
        what,
        setup,
        settings: "",
        sql,
        counts: COUNT,
        left: 0,
        commits: false,
    }
}

const fn kept(what: &'static str, setup: &'static str, sql: &'static str, left: i64) -> Case {
    Case {
        left,
        commits: true,
        ..undone(what, setup, sql)
    }
}

const FAMILY: &str = "CREATE TABLE p(a INTEGER PRIMARY KEY);
    CREATE TABLE t(a INTEGER REFERENCES p)";

const CASES: [Case; 15] = [
    undone(
        "a plain insert",
        KEYED,
        "INSERT INTO t VALUES (1), (2), (1)",
    ),
    Case {
        settings: "PRAGMA foreign_keys = ON",
        ..undone("a foreign key", FAMILY, "INSERT INTO t VALUES (1)")
    },
    Case {
        settings: "PRAGMA foreign_keys = ON",
        ..undone(
            "a deferred foreign key",
            "CREATE TABLE p(a INTEGER PRIMARY KEY);
             CREATE TABLE t(a INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO t VALUES (1)",
        )
    },
    undone(
        "an error while it runs",
        KEYED,
        "INSERT INTO t SELECT CASE column1 WHEN 3 THEN abs(-9223372036854775807 - 1) \
         ELSE column1 END FROM (VALUES (1), (2), (3))",
    ),
    Case {
        counts: "SELECT count(*) FROM log",
        ..undone(
            "a trigger that logs, then aborts",
            "CREATE TABLE t(a INTEGER); CREATE TABLE log(a INTEGER);
             CREATE TRIGGER tr AFTER INSERT ON t BEGIN
                 INSERT INTO log VALUES (new.a); SELECT RAISE(ABORT, 'no'); END",
            "INSERT INTO t VALUES (1)",
        )
    },
    kept("OR FAIL", KEYED, OR_FAIL, 2),
    kept(
        "a column declared ON CONFLICT FAIL",
        "CREATE TABLE t(a INTEGER UNIQUE ON CONFLICT FAIL)",
        "INSERT INTO t VALUES (1), (2), (1)",
        2,
    ),
    kept(
        "a trigger that fails in a harmless error's words",
        "CREATE TABLE t(a INTEGER);
         CREATE TRIGGER tr BEFORE INSERT ON t WHEN new.a = 3 BEGIN
             SELECT RAISE(FAIL, 'no such table: t'); END",
        "INSERT INTO t VALUES (1), (2), (3)",
        2,
    ),
    Case {
        counts: "SELECT count(*) FROM log",
        ..kept(
            "a trigger that logs, then fails",
            "CREATE TABLE t(a INTEGER); CREATE TABLE log(a INTEGER);
             CREATE TRIGGER tr BEFORE INSERT ON t BEGIN
                 INSERT INTO log VALUES (new.a); SELECT RAISE(FAIL, 'no'); END",
            "INSERT INTO t VALUES (1)",
            1,
        )
    },
    Case {
        counts: "SELECT count(*) FROM t WHERE a > 10",
        ..kept(
            "UPDATE OR FAIL",
            "CREATE TABLE t(a INTEGER UNIQUE, b); INSERT INTO t(a) VALUES (1), (2), (3)",
            "UPDATE OR FAIL t SET a = min(a + 10, 12)",
            2,
        )
    },
    kept(
        "a delete with a failing trigger",
        "CREATE TABLE t(a INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3);
         CREATE TRIGGER tr BEFORE DELETE ON t WHEN old.a = 3 BEGIN
             SELECT RAISE(FAIL, 'no'); END",
        "DELETE FROM t",
        1,
    ),
    // The change counter does not move here, although the row is gone.
    Case {
        settings: "PRAGMA recursive_triggers = ON",
        ..kept(
            "a REPLACE whose delete trigger fails",
            "CREATE TABLE t(a INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);
             CREATE TRIGGER tr AFTER DELETE ON t BEGIN SELECT RAISE(FAIL, 'no'); END",
            "INSERT OR REPLACE INTO t VALUES (1)",
            0,
        )
    },
    // Nothing was changed before the first row, so this doubt is for nothing, and safe.
    kept(
        "OR FAIL on its first row",
        "CREATE TABLE t(a INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)",
        "INSERT OR FAIL INTO t VALUES (1)",
        1,
    ),
    // The rows FAIL would keep break a foreign key, so SQLite undoes them after all.
    Case {
        settings: "PRAGMA foreign_keys = ON",
        ..undone(
            "OR FAIL over a broken foreign key",
            "CREATE TABLE p(a INTEGER PRIMARY KEY);
             CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER REFERENCES p)",
            "INSERT OR FAIL INTO t VALUES (1, 9), (1, 9)",
        )
    },
    Case {
        settings: "PRAGMA foreign_keys = ON",
        ..undone(
            "OR FAIL over a broken deferred foreign key",
            "CREATE TABLE p(a INTEGER PRIMARY KEY);
             CREATE TABLE t(a INTEGER PRIMARY KEY,
                 b INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
            "INSERT OR FAIL INTO t VALUES (1, 9), (1, 9)",
        )
    },
];

/// Where the case's tables live.
#[derive(Debug, Clone, Copy)]
enum Place {
    Main,
    Wal,
    Attached,
}

const PLACES: [Place; 3] = [Place::Main, Place::Wal, Place::Attached];

/// The case's fixture, the file its tables are in, and what a connection runs before the write.
fn laid_out(case: &Case, place: Place) -> (Fixture, PathBuf, String) {
    let settings = case.settings;
    match place {
        Place::Main => {
            let fx = sqlite_fixture(case.setup, "");
            let file = fx.db_path();
            (fx, file, settings.to_owned())
        }
        Place::Wal => {
            let fx = sqlite_fixture(case.setup, "");
            let file = fx.db_path();
            (fx, file, format!("PRAGMA journal_mode = WAL; {settings}"))
        }
        // The main file holds no table, so the bare names mean the attached one's.
        Place::Attached => {
            let fx = sqlite_fixture("", "");
            let file = fx.db_path().with_file_name("other.db");
            rusqlite::Connection::open(&file)
                .unwrap()
                .execute_batch(case.setup)
                .unwrap();
            let before = format!("ATTACH '{}' AS other; {settings}", file.display());
            (fx, file, before)
        }
    }
}

fn count(file: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(file)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

async fn all(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// The error the one statement `sql` ends in, under `limits`.
async fn failed_under(s: &mut Session, sql: &str, limits: Limits) -> ExecuteError {
    let mut ran = run(s, sql, limits).await;
    assert_eq!(ran.len(), 1, "{sql}");
    ran.remove(0)
        .map(|r| r.outcome)
        .expect_err("the write fails")
}

async fn failed(s: &mut Session, sql: &str) -> ExecuteError {
    failed_under(s, sql, Limits::default()).await
}

/// Whether the error leaves the write in doubt, which its mark, its text and the verdict must all
/// say alike.
fn doubts(e: &ExecuteError, sql: &str, what: &str) -> bool {
    let marked = e.write_unconfirmed();
    let said = e.to_string();
    assert_eq!(
        said.matches(DOUBT).count(),
        usize::from(marked),
        "{what}: {said}"
    );
    let fate = if marked {
        WriteFate::Unknown
    } else {
        WriteFate::NotSaved
    };
    assert_eq!(e.write_fate(Engine::Sqlite, sql), fate, "{what}: {e:?}");
    // The error says it itself, so no surface adds a second sentence.
    assert_eq!(e.unsure_write(Engine::Sqlite, sql), None, "{what}");
    assert!(!e.closes_session(), "{what}: {e:?}");
    marked
}

/// The premise, on SQLite itself: a failing statement calls the commit hook exactly when it
/// commits.
#[test]
fn sqlite_calls_the_commit_hook_for_a_failing_write_only_when_it_keeps_rows() {
    for case in &CASES {
        for place in PLACES {
            let what = format!("{}, {place:?}", case.what);
            let (fx, file, before) = laid_out(case, place);
            let mut conn = rusqlite::Connection::open(fx.db_path()).unwrap();
            let commits = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&commits);
            conn.commit_hook(Some(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                false
            }))
            .unwrap();
            conn.execute_batch(&before).unwrap();
            commits.store(0, Ordering::SeqCst);
            let e = conn.execute_batch(case.sql).expect_err(&what);
            assert_eq!(
                commits.load(Ordering::SeqCst),
                usize::from(case.commits),
                "{what}: {e}"
            );
            if case.commits {
                let code = e.sqlite_error_code();
                let constraint = Some(rusqlite::ErrorCode::ConstraintViolation);
                assert_eq!(code, constraint, "{what}: {e}");
            }
            drop(conn);
            assert_eq!(count(&file, case.counts), case.left, "{what}");
        }
    }
}

#[tokio::test]
async fn a_failed_write_is_in_doubt_exactly_when_a_fail_rule_committed_part_of_it() {
    for case in &CASES {
        for place in PLACES {
            let what = format!("{}, {place:?}", case.what);
            let (fx, file, before) = laid_out(case, place);
            let mut s = fx.session(SessionOptions::default()).await;
            all(&mut s, &before).await;
            let e = failed(&mut s, case.sql).await;
            assert!(matches!(e, ExecuteError::Database { .. }), "{what}: {e:?}");
            assert_eq!(doubts(&e, case.sql, &what), case.commits, "{what}: {e}");
            s.close().await.unwrap();
            assert_eq!(count(&file, case.counts), case.left, "{what}");
        }
    }
}

#[tokio::test]
async fn an_earlier_statements_commit_puts_no_later_failure_in_doubt() {
    let fx = sqlite_fixture(KEYED, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let plain = "INSERT INTO t VALUES (9), (1)";
    all(&mut s, "INSERT INTO t VALUES (1)").await;
    let e = failed(&mut s, plain).await;
    assert!(!doubts(&e, plain, "after a write that was saved"));
    let or_fail = "INSERT OR FAIL INTO t VALUES (2), (1)";
    let e = failed(&mut s, or_fail).await;
    assert!(doubts(&e, or_fail, "OR FAIL"));
    let e = failed(&mut s, plain).await;
    assert!(!doubts(&e, plain, "after a FAIL rule"));
    s.close().await.unwrap();
    assert_eq!(fx.count(COUNT), 2);
}

/// Inside a transaction nothing is saved yet: the caller still chooses.
#[tokio::test]
async fn a_fail_rule_inside_a_transaction_leaves_no_doubt() {
    for (end, left) in [("ROLLBACK", 0), ("COMMIT", 2)] {
        let fx = sqlite_fixture(KEYED, "");
        let mut s = fx.session(SessionOptions::default()).await;
        all(&mut s, "BEGIN").await;
        let e = failed(&mut s, OR_FAIL).await;
        assert!(!doubts(&e, OR_FAIL, end), "{end}: {e}");
        all(&mut s, end).await;
        s.close().await.unwrap();
        assert_eq!(fx.count(COUNT), left, "{end}");
    }
}

/// A reader keeps the commit from its exclusive lock, so SQLite undoes the write, FAIL rule or not.
#[tokio::test]
async fn a_commit_that_finds_the_file_busy_is_a_plain_failure() {
    for sql in ["INSERT INTO t VALUES (1)", OR_FAIL] {
        let fx = sqlite_fixture(KEYED, "");
        let mut opts = SessionOptions::default();
        opts.bounds.busy = Some(Duration::from_millis(300));
        let mut s = fx.session(opts).await;
        all(&mut s, COUNT).await;
        let reader = rusqlite::Connection::open(fx.db_path()).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM t")
            .unwrap();
        let e = failed(&mut s, sql).await;
        assert!(
            matches!(&e, ExecuteError::Database { code, .. } if code == "5"),
            "{sql}: {e:?}"
        );
        assert!(!doubts(&e, sql, sql), "{e}");
        drop(reader);
        s.close().await.unwrap();
        assert_eq!(fx.count(COUNT), 0, "{sql}");
    }
}

#[tokio::test]
async fn a_returning_write_cut_short_by_a_fail_rule_is_in_doubt() {
    let fx = sqlite_fixture(KEYED, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = format!("{OR_FAIL} RETURNING a");
    let e = failed(&mut s, &sql).await;
    assert!(doubts(&e, &sql, "RETURNING"), "{e}");
    s.close().await.unwrap();
    assert_eq!(fx.count(COUNT), 2);
}

/// The rows come first and the deferred key check fails the commit after them.
#[tokio::test]
async fn a_returning_write_that_fails_after_its_rows_is_a_plain_failure() {
    let mut cut = Limits::default();
    cut.max_rows = Some(1);
    let mut parked = cut;
    parked.on_truncate = OnTruncate::Park;
    for limits in [Limits::default(), cut] {
        let fx = sqlite_fixture(
            "CREATE TABLE p(a INTEGER PRIMARY KEY);
             CREATE TABLE t(a INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
            "",
        );
        let mut s = fx.session(SessionOptions::default()).await;
        all(&mut s, "PRAGMA foreign_keys = ON").await;
        let sql = "INSERT INTO t VALUES (1), (2), (3) RETURNING a";
        let e = failed_under(&mut s, sql, limits).await;
        assert!(!doubts(&e, sql, "a late failure"), "{e}");
        // Dropped while it is parked on its second row, it tells the same at settle.
        {
            let mut script = s.script(sql);
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(parked).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some());
        }
        let e = s.settle().await.expect_err("the commit failed");
        assert!(!doubts(&e, sql, "dropped"), "{e}");
        s.close().await.unwrap();
        assert_eq!(fx.count(COUNT), 0);
    }
}

/// Nobody hears the error of a write given up on, so the session tells it with its doubt.
#[tokio::test]
async fn a_dropped_write_that_a_fail_rule_cut_short_is_told_in_doubt_at_settle() {
    let fx = sqlite_fixture(KEYED, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "INSERT OR FAIL INTO t WITH RECURSIVE r(x) AS \
               (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 200000) \
               SELECT CASE WHEN x = 200000 THEN 1 ELSE x END FROM r";
    {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let gave_up =
            tokio::time::timeout(Duration::ZERO, pending.execute(Limits::default())).await;
        assert!(gave_up.is_err(), "it was still running");
    }
    let e = s.settle().await.expect_err("the write failed");
    assert!(doubts(&e, sql, "dropped"), "{e}");
    s.settle().await.expect("told once");
    s.close().await.unwrap();
    assert_eq!(fx.count(COUNT), 199_999);
}

#[tokio::test]
async fn a_read_only_session_still_refuses_a_fail_rule_write_and_leaves_no_doubt() {
    let fx = sqlite_fixture(KEYED, "read_only = true\n");
    let mut s = fx.session(SessionOptions::default()).await;
    let e = failed(&mut s, OR_FAIL).await;
    assert!(matches!(e, ExecuteError::ReadOnlyViolation { .. }), "{e:?}");
    assert!(!doubts(&e, OR_FAIL, "read-only"));
    s.close().await.unwrap();
    assert_eq!(fx.count(COUNT), 0);
}

/// A temporary table ends with the session and nothing else can be written, so nothing is saved.
#[tokio::test]
async fn a_fail_rule_on_a_temporary_table_of_a_read_only_session_leaves_no_doubt() {
    let fx = sqlite_fixture("", "read_only = true\n");
    let mut s = fx.session(SessionOptions::default()).await;
    all(&mut s, "CREATE TEMP TABLE t(a INTEGER PRIMARY KEY)").await;
    let e = failed(&mut s, OR_FAIL).await;
    assert!(matches!(e, ExecuteError::Database { .. }), "{e:?}");
    assert!(!doubts(&e, OR_FAIL, "temporary"), "{e}");
    s.close().await.unwrap();
}

/// Names the workspace of `child_fails_to_commit_across_files`, and how it commits.
#[cfg(unix)]
const TORN: (&str, &str) = ("DBENTO_TEST_TORN_DIR", "DBENTO_TEST_TORN_WAY");

/// Two WAL files commit one after the other, so when the second cannot be written the first stays
/// saved. A process of its own may not write past 256 KB of a file, and the second file's log is
/// longer than that already.
#[cfg(unix)]
#[test]
fn a_commit_that_fails_in_the_second_of_two_files_is_in_doubt() {
    for way in ["statement", "script", "session"] {
        let fx = sqlite_fixture("PRAGMA journal_mode = WAL; CREATE TABLE t(a INTEGER)", "");
        let other = fx.db_path().with_file_name("other.db");
        // Kept open, or closing it would empty the log.
        let log = rusqlite::Connection::open(&other).unwrap();
        log.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; CREATE TABLE u(a, b);
             INSERT INTO u VALUES (0, zeroblob(1000000))",
        )
        .unwrap();
        limited_child("child_fails_to_commit_across_files", &fx, way);
        assert_eq!(fx.count(COUNT), 1, "{way}: the first file keeps its row");
        assert_eq!(count(&other, "SELECT count(*) FROM u"), 1, "{way}");
    }
}

/// Runs the test `child` of this file on `fx` in a process that may not write past 256 KB of a file.
#[cfg(unix)]
fn limited_child(child: &str, fx: &Fixture, way: &str) {
    // Ignored, the signal of the limit becomes an error of the write.
    let out = std::process::Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 512; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .arg(format!("sqlite_fail::{child}"))
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(TORN.0, fx.dir.path())
        .env(TORN.1, way)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{way}: {told}");
}

#[cfg(unix)]
#[tokio::test]
async fn child_fails_to_commit_across_files() {
    let Some(dir) = std::env::var_os(TORN.0) else {
        return;
    };
    let way = std::env::var(TORN.1).unwrap();
    let test = async {
        let ws = Workspace::open(Path::new(&dir)).unwrap();
        let lite = ws.declared("lite").unwrap();
        let mut s = connect(&ws, lite, None, SessionOptions::default())
            .await
            .unwrap();
        let other = Path::new(&dir).join("data/other.db");
        all(&mut s, &format!("ATTACH '{}' AS other", other.display())).await;
        let both = "INSERT INTO t VALUES (1); INSERT INTO u VALUES (1, 0)";
        let (sql, e) = match way.as_str() {
            "statement" => {
                let trigger = "CREATE TEMP TRIGGER both AFTER INSERT ON main.t \
                               BEGIN INSERT INTO u VALUES (new.a, 0); END";
                all(&mut s, trigger).await;
                let sql = "INSERT INTO t VALUES (1)";
                (sql, failed(&mut s, sql).await)
            }
            "script" => {
                all(&mut s, &format!("BEGIN; {both}")).await;
                ("COMMIT", failed(&mut s, "COMMIT").await)
            }
            _ => {
                s.begin().await.unwrap();
                all(&mut s, both).await;
                match s.commit().await {
                    Err(TxnError::Session(e)) => ("COMMIT", e),
                    other => panic!("{other:?}"),
                }
            }
        };
        assert!(
            matches!(&e, ExecuteError::Database { code, .. } if code == "778"),
            "{way}: {e:?}"
        );
        assert!(e.write_unconfirmed(), "{way}: {e:?}");
        assert_eq!(e.write_fate(Engine::Sqlite, sql), WriteFate::Unknown);
        let said = e.to_string();
        let text = "part of it may have been saved; check before running it again";
        assert_eq!(said.matches(text).count(), 1, "{way}: {said}");
        assert!(
            !said.contains("FAIL rule") && !said.contains("journal"),
            "{said}"
        );
    };
    tokio::time::timeout(Duration::from_secs(60), test)
        .await
        .expect("it ends in time");
}

/// Staged edits commit on a session of their own, and must tell the same doubt as a tab's Commit.
#[cfg(unix)]
#[test]
fn a_commit_of_staged_edits_that_breaks_off_is_unknown() {
    let fx = sqlite_fixture("PRAGMA journal_mode = WAL; CREATE TABLE t(a INTEGER)", "");
    // Kept open, or closing it would empty the log, which must be longer than the child may write.
    let log = rusqlite::Connection::open(fx.db_path()).unwrap();
    log.execute_batch(
        "PRAGMA wal_autocheckpoint = 0; CREATE TABLE u(b); INSERT INTO u VALUES (zeroblob(1000000))",
    )
    .unwrap();
    limited_child("child_fails_to_commit_staged_edits", &fx, "staged");
}

#[cfg(unix)]
#[tokio::test]
async fn child_fails_to_commit_staged_edits() {
    let Some(dir) = std::env::var_os(TORN.0) else {
        return;
    };
    let test = async {
        let ws = Workspace::open(Path::new(&dir)).unwrap();
        let lite = ws.declared("lite").unwrap();
        let mut s = connect(&ws, lite, None, SessionOptions::default())
            .await
            .unwrap();
        let target = s.edit_target(&RelationRef::new("main", "t")).await.unwrap();
        s.close().await.unwrap();
        let values = pairs(&[("a", val("1"))]);
        let batch = EditBatch::new(target, vec![Change::Insert { values }]).unwrap();
        let applied = apply(&ws, lite, None, batch).await.unwrap();
        let e = applied.commit().await.expect_err("the commit fails");
        let ApplyError::CommitUnknown(cause) = &e else {
            panic!("{e:?}");
        };
        assert!(
            matches!(cause, ExecuteError::Database { code, .. } if code == "778"),
            "{cause:?}"
        );
        assert!(cause.write_unconfirmed(), "{cause:?}");
        let said = e.to_string();
        assert!(!said.contains("no answer"), "SQLite did answer: {said}");
        assert!(said.contains("part of it may have been saved"), "{said}");
    };
    tokio::time::timeout(Duration::from_secs(60), test)
        .await
        .expect("it ends in time");
}

/// SQLite refuses this COMMIT before it begins to write, so nothing of it can be saved.
#[tokio::test]
async fn a_refused_commit_of_staged_edits_says_that_nothing_was_committed() {
    let fx = sqlite_fixture(
        "CREATE TABLE p(a INTEGER PRIMARY KEY);
         CREATE TABLE t(a INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        "",
    );
    let target = fx.target("t").await;
    let values = pairs(&[("a", val("1"))]);
    let changes = vec![Change::Insert { values }];
    let applied = fx.apply_changes(&target, changes).await.unwrap();
    let e = applied.commit().await.expect_err("the key check fails");
    let ApplyError::CommitFailed(cause) = &e else {
        panic!("{e:?}");
    };
    assert!(!cause.write_unconfirmed(), "{cause:?}");
    assert_eq!(fx.count(COUNT), 0);
}
