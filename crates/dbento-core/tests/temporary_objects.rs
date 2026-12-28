//! What `makes_only_temporary` names leaves nothing behind: each form runs in one session, and
//! another session, also after the first has ended, sees the database as it was.
use crate::support::{Cell, ms_off, my_fixtures, pg_fixture, run, sqlite_fixture};
use dbento_core::{Engine, Limits, Session, SessionOptions, makes_only_temporary};
use dbento_testkit::MyFlavor;

/// Forms of one engine, run in order in one session.
struct Forms<'a> {
    engine: Engine,
    /// These must run.
    run: &'a [&'a str],
    /// The server may refuse these; run or not, they must leave nothing.
    may_fail: &'a [&'a str],
}

/// The rows of each of `reads`.
async fn seen(s: &mut Session, reads: &[&str]) -> Vec<Vec<Vec<Cell>>> {
    let mut out = Vec::new();
    for sql in reads {
        let ran = run(s, sql, Limits::default()).await.remove(0);
        out.push(ran.unwrap_or_else(|e| panic!("{sql}: {e}")).rows);
    }
    out
}

/// Runs `forms` in `mine` and checks after each that `other` reads what it did before the first,
/// which is returned for the check after `mine` has ended.
async fn leave_nothing(
    label: &str,
    forms: &Forms<'_>,
    reads: &[&str],
    mine: &mut Session,
    other: &mut Session,
) -> Vec<Vec<Vec<Cell>>> {
    let before = seen(other, reads).await;
    let must = forms.run.iter().map(|sql| (sql, true));
    for (sql, must_run) in must.chain(forms.may_fail.iter().map(|sql| (sql, false))) {
        let ran = run(mine, sql, Limits::default()).await.remove(0);
        if must_run {
            assert!(ran.is_ok(), "{label}: {sql}: {:?}", ran.err());
        }
        assert_eq!(seen(other, reads).await, before, "{label}: {sql}");
    }
    before
}

/// Checks that each form is one that is refused, last, so that what the engine does is told first.
fn all_named(label: &str, forms: &Forms<'_>) {
    for sql in forms.run.iter().chain(forms.may_fail) {
        let what = makes_only_temporary(forms.engine, sql);
        assert!(what.is_some(), "{label}: {sql}");
    }
}

#[tokio::test]
async fn temporary_objects_leave_nothing_on_sqlite() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a); INSERT INTO t VALUES (1); CREATE TABLE log(a)",
        "",
    );
    let forms = Forms {
        engine: Engine::Sqlite,
        run: &[
            "CREATE TEMP TABLE m1(a INTEGER PRIMARY KEY AUTOINCREMENT, b DEFAULT (random()), CHECK (b <> 0))",
            "CREATE TABLE temp.m2(a)",
            "CREATE TEMP VIEW m3 AS SELECT a, random() AS b FROM t",
            "CREATE VIEW temp.m4 AS SELECT a FROM t",
            "CREATE TEMP TRIGGER m5 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES (1); END",
            "CREATE TRIGGER temp.m6 AFTER INSERT ON t BEGIN INSERT INTO log VALUES (2); END",
            "CREATE TEMP TABLE t(a)",
        ],
        may_fail: &[],
    };
    let reads = [
        "SELECT type, name, sql FROM sqlite_master ORDER BY name",
        "SELECT count(*) FROM sqlite_temp_master",
        "SELECT a FROM t",
        "SELECT count(*) FROM log",
    ];
    let file = std::fs::read(fx.db_path()).unwrap();
    let mut mine = fx.session(SessionOptions::default()).await;
    let mut other = fx.session(SessionOptions::default()).await;
    let before = leave_nothing("sqlite", &forms, &reads, &mut mine, &mut other).await;
    assert!(
        std::fs::read(fx.db_path()).unwrap() == file,
        "the file changed"
    );
    // The triggers are those of the first session alone.
    seen(
        &mut other,
        &["INSERT INTO t VALUES (2)", "DELETE FROM t WHERE a = 2"],
    )
    .await;
    assert_eq!(seen(&mut other, &reads).await, before);
    mine.close().await.unwrap();
    assert_eq!(seen(&mut other, &reads).await, before);
    other.close().await.unwrap();
    all_named("sqlite", &forms);
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn temporary_objects_leave_nothing_on_libsql() {
    let fx = crate::support::lq("").await;
    fx.exec(
        "CREATE TABLE lq_temp_t(a); INSERT INTO lq_temp_t VALUES (1); CREATE TABLE lq_temp_log(a)",
    )
    .await;
    let forms = Forms {
        engine: Engine::Libsql,
        run: &[
            "CREATE VIEW temp.lq_temp_1 AS SELECT a FROM lq_temp_t",
            "CREATE TRIGGER temp.lq_temp_2 AFTER INSERT ON lq_temp_t BEGIN INSERT INTO lq_temp_log VALUES (1); END",
        ],
        // This sqld answers that it does not support these; one that does must keep them apart too.
        may_fail: &[
            "CREATE TEMP TABLE lq_temp_3(a INTEGER PRIMARY KEY, b DEFAULT (random()))",
            "CREATE TABLE temp.lq_temp_4(a)",
            "CREATE TEMP VIEW lq_temp_5 AS SELECT a FROM lq_temp_t",
            "CREATE TEMP TRIGGER lq_temp_6 AFTER INSERT ON main.lq_temp_t BEGIN INSERT INTO lq_temp_log VALUES (2); END",
            "CREATE TEMP TABLE lq_temp_t(a)",
        ],
    };
    let reads = [
        "SELECT type, name, sql FROM sqlite_master WHERE name LIKE 'lq_temp_%' ORDER BY name",
        "SELECT a FROM lq_temp_t",
        "SELECT count(*) FROM lq_temp_log",
    ];
    let rw = || fx.session("rw", serde_json::json!({}), SessionOptions::default());
    let (mut mine, mut other) = (rw().await, rw().await);
    let before = leave_nothing("libsql", &forms, &reads, &mut mine, &mut other).await;
    let fires = [
        "INSERT INTO lq_temp_t VALUES (2)",
        "DELETE FROM lq_temp_t WHERE a = 2",
    ];
    seen(&mut other, &fires).await;
    assert_eq!(seen(&mut other, &reads).await, before);
    mine.close().await.unwrap();
    assert_eq!(seen(&mut other, &reads).await, before);
    other.close().await.unwrap();
    all_named("libsql", &forms);
}

/// Sessions of one file share an instance here, so the second one is open all the while.
#[cfg(feature = "duckdb")]
#[tokio::test]
async fn temporary_objects_leave_nothing_on_duckdb() {
    let fx = crate::support::duckdb_fixture(
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1); CREATE SEQUENCE s",
        "",
    );
    let forms = Forms {
        engine: Engine::Duckdb,
        run: &[
            "CREATE TEMP TABLE m1(a INTEGER PRIMARY KEY DEFAULT 1, b DECIMAL(10, 2), CHECK (a > 0))",
            "CREATE OR REPLACE TEMPORARY TABLE m1(a INTEGER)",
            "CREATE TEMP SEQUENCE m2 START 5",
            "CREATE TEMP TABLE t(a INTEGER)",
            "CREATE TEMP SEQUENCE s START 7",
        ],
        may_fail: &[
            "CREATE TEMP TABLE m3(a BIGINT DEFAULT nextval('app.main.s'))",
            "CREATE TEMP TABLE m4(a BIGINT DEFAULT setval('app.main.s', 1000))",
            "CREATE TEMP TABLE m5(a DECIMAL(setval('app.main.s', 9), 2))",
            "CREATE TEMP TABLE m6(a BIGINT CHECK (a > setval('app.main.s', 1000)))",
            "CREATE TEMP TABLE m7(a BIGINT, b BIGINT AS (setval('app.main.s', 1000)))",
        ],
    };
    let reads = [
        "SELECT database_name, table_name FROM duckdb_tables() ORDER BY ALL",
        "SELECT database_name, sequence_name, last_value FROM duckdb_sequences() ORDER BY ALL",
        "SELECT a FROM t",
    ];
    let mut mine = fx.session(SessionOptions::default()).await;
    let mut other = fx.session(SessionOptions::default()).await;
    let before = leave_nothing("duckdb", &forms, &reads, &mut mine, &mut other).await;
    mine.close().await.unwrap();
    assert_eq!(seen(&mut other, &reads).await, before);
    other.close().await.unwrap();
    // The last session closed the instance, so this one reads what the file holds.
    let mut fresh = fx.session(SessionOptions::default()).await;
    assert_eq!(seen(&mut fresh, &reads).await, before);
    fresh.close().await.unwrap();
    all_named("duckdb", &forms);
}

#[tokio::test]
async fn temporary_objects_leave_nothing_on_postgres() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute(
            "CREATE TABLE t(a int); INSERT INTO t VALUES (1); CREATE TABLE log(a int); \
             CREATE SEQUENCE s; \
             CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS \
             $$ BEGIN INSERT INTO log VALUES (1); RETURN 1; END $$",
        )
        .await
        .unwrap();
    let forms = Forms {
        engine: Engine::Postgres,
        run: &[
            "CREATE TEMP TABLE m1(a int DEFAULT f(), b bigint DEFAULT nextval('s'), c serial, \
             d int GENERATED ALWAYS AS IDENTITY, CHECK (f() > 0), PRIMARY KEY (a))",
            "CREATE TABLE pg_temp.m2(a int)",
            "CREATE TEMPORARY TABLE m3(LIKE t)",
            "CREATE TEMP TABLE m4(a int) ON COMMIT DROP",
            "CREATE TEMP VIEW m5 AS SELECT f() AS a, nextval('s') AS b",
            "CREATE OR REPLACE TEMP VIEW m5 AS SELECT f() AS a, nextval('s') AS b",
            "CREATE VIEW pg_temp.m6 AS SELECT a FROM t",
            "CREATE TEMP SEQUENCE m7",
            "CREATE TEMP TABLE t(a int)",
            "CREATE TEMP SEQUENCE s",
        ],
        may_fail: &[],
    };
    let reads = [
        "SELECT c.oid::text, n.nspname, c.relname, c.xmin::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' ORDER BY c.oid",
        "SELECT to_regclass('m1') IS NULL, to_regclass('m5') IS NULL, to_regclass('m7') IS NULL",
        "SELECT a FROM t",
        "SELECT count(*) FROM log",
        "SELECT last_value, is_called FROM s",
    ];
    let mut mine = fx.session(SessionOptions::default()).await;
    let mut other = fx.session(SessionOptions::default()).await;
    let before = leave_nothing("postgres", &forms, &reads, &mut mine, &mut other).await;
    mine.close().await.unwrap();
    assert_eq!(seen(&mut other, &reads).await, before);
    other.close().await.unwrap();
    all_named("postgres", &forms);
}

#[tokio::test]
async fn temporary_objects_leave_nothing_on_mysql_and_mariadb() {
    for (label, fx) in my_fixtures("").await {
        for setup in [
            "CREATE TABLE t (a INT)",
            "INSERT INTO t VALUES (1)",
            "CREATE TABLE log_t (a INT)",
            "CREATE FUNCTION f() RETURNS INT DETERMINISTIC MODIFIES SQL DATA \
             BEGIN INSERT INTO log_t VALUES (1); RETURN 1; END",
        ] {
            fx.exec(setup).await;
        }
        let mut forms = Forms {
            engine: Engine::Mysql,
            run: &[
                "CREATE TEMPORARY TABLE m1 (a INT PRIMARY KEY AUTO_INCREMENT, b INT DEFAULT 7)",
                "CREATE TEMPORARY TABLE IF NOT EXISTS m2 (a INT)",
                "CREATE TEMPORARY TABLE t (a INT)",
            ],
            may_fail: &["CREATE TEMPORARY TABLE m3 (a INT DEFAULT (f()))"],
        };
        let mut reads = vec![
            "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME",
            "SELECT COUNT(*) FROM log_t",
            "SELECT a FROM t",
        ];
        if fx.db.flavor() == MyFlavor::Mariadb {
            fx.exec("CREATE SEQUENCE s").await;
            forms.may_fail = &[
                "CREATE TEMPORARY TABLE m3 (a INT DEFAULT (f()))",
                "CREATE OR REPLACE TEMPORARY TABLE t (a INT, b INT)",
                "CREATE TEMPORARY TABLE m4 (a BIGINT DEFAULT (NEXTVAL(s)))",
            ];
            reads.push("SELECT next_not_cached_value FROM s");
        }
        let mut mine = fx.session(SessionOptions::default()).await;
        let mut other = fx.session(SessionOptions::default()).await;
        let before = leave_nothing(&label, &forms, &reads, &mut mine, &mut other).await;
        mine.close().await.unwrap();
        assert_eq!(seen(&mut other, &reads).await, before, "{label}");
        other.close().await.unwrap();
        all_named(&label, &forms);
    }
}

#[tokio::test]
async fn temporary_objects_leave_nothing_on_sql_server() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut other = fx.session(SessionOptions::default()).await;
    seen(
        &mut other,
        &["CREATE TABLE dbo.t (a int)", "INSERT dbo.t VALUES (1)"],
    )
    .await;
    let forms = Forms {
        engine: Engine::Mssql,
        run: &[
            "CREATE TABLE #m1 (a int PRIMARY KEY DEFAULT (1), b decimal(10, 2), CHECK (a > 0))",
            "CREATE TABLE #t (a int);",
        ],
        may_fail: &[],
    };
    let reads = [
        "SELECT name, type FROM sys.objects WHERE is_ms_shipped = 0 ORDER BY name",
        "SELECT OBJECT_ID('tempdb..#m1'), OBJECT_ID('tempdb..#t')",
        "SELECT a FROM dbo.t",
    ];
    let mut mine = fx.session(SessionOptions::default()).await;
    let before = leave_nothing("sql server", &forms, &reads, &mut mine, &mut other).await;
    mine.close().await.unwrap();
    assert_eq!(seen(&mut other, &reads).await, before);
    other.close().await.unwrap();
    all_named("sql server", &forms);
}
