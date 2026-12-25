//! The duckdb crate behaviours the driver relies on, pinned at =1.20001.0 (libduckdb v2.0.1).
//! A failure here after a crate bump means the driver's premises moved: re-plan, do not patch.
#![cfg(feature = "duckdb")]

use duckdb::arrow::array::Array;
use duckdb::arrow::datatypes::DataType;
use duckdb::{AccessMode, Config, Connection};

fn config() -> Config {
    Config::default().enable_autoload_extension(false).unwrap()
}

fn fresh() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let conn = Connection::open_with_flags(dir.path().join("a.duckdb"), config()).unwrap();
    (dir, conn)
}

/// The streamed result's columns as (name, Arrow type), the result read to its end.
fn shape(conn: &Connection, sql: &str) -> Vec<(String, DataType)> {
    let mut st = conn.prepare(sql).unwrap();
    drop(st.stream_arrow([]).unwrap());
    let schema = st.schema();
    while st.step().unwrap().is_some() {}
    schema
        .fields()
        .iter()
        .map(|f| (f.name().clone(), f.data_type().clone()))
        .collect()
}

#[test]
fn the_bundled_library_is_v2_0_1() {
    let (_dir, conn) = fresh();
    let v: String = conn
        .query_row("SELECT version()", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, "v2.0.1");
}

#[test]
fn status_results_are_a_count_or_a_success_column() {
    let (_dir, conn) = fresh();
    let count = vec![("Count".to_owned(), DataType::Int64)];
    assert_eq!(shape(&conn, "CREATE TABLE t(a INTEGER)"), count);
    assert_eq!(shape(&conn, "INSERT INTO t VALUES (1), (2)"), count);
    assert_eq!(shape(&conn, "UPDATE t SET a = a + 1"), count);
    assert_eq!(shape(&conn, "DELETE FROM t WHERE a = 3"), count);
    assert_eq!(
        shape(&conn, "SET threads = 2"),
        vec![("Success".to_owned(), DataType::Boolean)]
    );
    assert_eq!(
        shape(&conn, "INSERT INTO t VALUES (9) RETURNING a"),
        vec![("a".to_owned(), DataType::Int32)]
    );
}

#[test]
fn a_lone_prepare_runs_nothing_and_step_streams_every_chunk() {
    let (_dir, conn) = fresh();
    conn.execute_batch("CREATE TABLE t(a INTEGER)").unwrap();
    drop(conn.prepare("INSERT INTO t VALUES (1)").unwrap());
    let n: i64 = conn
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    let mut st = conn.prepare("SELECT * FROM range(5000)").unwrap();
    drop(st.stream_arrow([]).unwrap());
    let mut rows = 0;
    while let Some(chunk) = st.step().unwrap() {
        rows += chunk.len();
    }
    assert_eq!(rows, 5000);
}

#[test]
fn the_open_settings_the_registry_uses_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.duckdb");
    drop(Connection::open_with_flags(&path, config()).unwrap());
    let home = dir.path().join("home");
    let home_text = home.to_str().unwrap();
    let cfg = config()
        .access_mode(AccessMode::ReadOnly)
        .unwrap()
        .with("home_directory", home_text)
        .unwrap()
        .with("extension_directory", home_text)
        .unwrap()
        .enable_external_access(false)
        .unwrap()
        .with("lock_configuration", "true")
        .unwrap();
    let conn = Connection::open_with_flags(&path, cfg).unwrap();
    let setting = |name: &str| -> String {
        conn.query_row("SELECT CAST(current_setting(?) AS VARCHAR)", [name], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(setting("home_directory"), home_text);
    assert_eq!(setting("extension_directory"), home_text);
    assert_eq!(setting("autoload_known_extensions"), "false");
    assert_eq!(setting("autoinstall_known_extensions"), "false");
    assert_eq!(setting("enable_external_access"), "false");
    assert_eq!(setting("lock_configuration"), "true");
}

/// Cannot finish within any test bound: 10^13 rows through a cross join.
const SPIN: &str = "SELECT count(*) FROM range(10000000) a, range(1000000) b";
/// `SPIN` as a write, which unlike a SELECT does its work inside execute.
const SPIN_WRITE: &str =
    "CREATE TABLE spun AS SELECT count(*) FROM range(10000000) a, range(1000000) b";

fn memory() -> Connection {
    Connection::open_in_memory_with_flags(config()).unwrap()
}

#[test]
fn an_interrupt_on_an_idle_connection_is_cleared_by_the_next_statement() {
    let c = memory();
    c.interrupt_handle().interrupt();
    let one: i64 = c.query_row("SELECT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(one, 1);
}

#[test]
fn an_interrupt_between_prepare_and_execute_is_lost() {
    // Execution start clears the flag, so a stop must be fired again until the statement ends.
    let c = memory();
    let mut st = c.prepare("SELECT 42").unwrap();
    c.interrupt_handle().interrupt();
    drop(st.stream_arrow([]).unwrap());
    assert_eq!(st.step().unwrap().map(|chunk| chunk.len()), Some(1));
}

#[test]
fn an_interrupt_fails_a_running_execute_and_the_connection_survives() {
    let c = memory();
    let h = c.interrupt_handle();
    let firing = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        h.interrupt();
    });
    let mut st = c.prepare(SPIN_WRITE).unwrap();
    let Err(e) = st.stream_arrow([]) else {
        panic!("the execute was not interrupted");
    };
    firing.join().unwrap();
    assert_eq!(e.to_string(), "INTERRUPT Error: Interrupted!");
    drop(st);
    let seven: i64 = c.query_row("SELECT 7", [], |r| r.get(0)).unwrap();
    assert_eq!(seven, 7);
}

#[test]
fn a_select_executes_at_once_and_an_interrupt_fails_its_first_step() {
    let c = memory();
    let mut st = c.prepare(SPIN).unwrap();
    drop(st.stream_arrow([]).unwrap());
    let h = c.interrupt_handle();
    let firing = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        h.interrupt();
    });
    let Err(e) = st.step() else {
        panic!("the first step was not interrupted");
    };
    firing.join().unwrap();
    assert_eq!(e.to_string(), "INTERRUPT Error: Interrupted!");
}

#[test]
fn an_interrupt_after_execute_holds_for_the_first_step() {
    // The guard fires once after `executed`, so nothing may clear the flag from there on.
    let c = memory();
    let mut st = c.prepare(SPIN).unwrap();
    drop(st.stream_arrow([]).unwrap());
    c.interrupt_handle().interrupt();
    let Err(e) = st.step() else {
        panic!("the interrupt was lost");
    };
    assert_eq!(e.to_string(), "INTERRUPT Error: Interrupted!");
}

#[test]
fn a_select_reports_a_runtime_error_at_its_first_step() {
    let c = memory();
    let mut st = c.prepare("SELECT error('boom')").unwrap();
    drop(st.stream_arrow([]).unwrap());
    let Err(e) = st.step() else {
        panic!("the error was not raised");
    };
    assert_eq!(e.to_string(), "Invalid Input Error: boom");
}

#[test]
fn a_write_is_whole_at_execute_before_any_step() {
    let (_dir, c) = fresh();
    c.execute_batch("CREATE TABLE t(a BIGINT)").unwrap();
    let other = c.try_clone().unwrap();
    let mut st = c
        .prepare("INSERT INTO t SELECT range FROM range(2000000) RETURNING a")
        .unwrap();
    drop(st.stream_arrow([]).unwrap());
    let seen: i64 = other
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(seen, 2_000_000);
}

/// A write's rows wait in memory, so a stop that comes while a slow reader takes them loses
/// neither the rows nor the open transaction.
#[test]
fn an_interrupt_after_a_write_ran_leaves_its_returned_rows_and_the_transaction() {
    const ROWS: usize = 200_000;
    for (verb, left) in [
        (
            "INSERT INTO t SELECT range + 200000 FROM range(200000) RETURNING a",
            400_000,
        ),
        ("UPDATE t SET a = a + 1 RETURNING a", 200_000),
        ("DELETE FROM t RETURNING a", 0),
        (
            "MERGE INTO t USING (SELECT range AS b FROM range(200000)) ON a = b \
             WHEN MATCHED THEN UPDATE SET a = b + 200000 RETURNING a",
            200_000,
        ),
    ] {
        for steps_before in [0, 1] {
            let (_dir, c) = fresh();
            c.execute_batch(
                "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(200000); BEGIN TRANSACTION",
            )
            .unwrap();
            let mut st = c.prepare(verb).unwrap();
            drop(st.stream_arrow([]).unwrap());
            let mut rows = 0;
            for _ in 0..steps_before {
                rows += st.step().unwrap().map_or(0, |chunk| chunk.len());
            }
            assert!(rows < ROWS, "{verb}: nothing is left to read");
            c.interrupt_handle().interrupt();
            while let Some(chunk) = st
                .step()
                .unwrap_or_else(|e| panic!("{verb} after {steps_before} steps: {e}"))
            {
                rows += chunk.len();
            }
            drop(st);
            assert_eq!(rows, ROWS, "{verb} after {steps_before} steps");
            c.execute_batch("COMMIT").unwrap();
            let other = c.try_clone().unwrap();
            let kept: i64 = other
                .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                .unwrap();
            assert_eq!(kept, left, "{verb} after {steps_before} steps");
            let changed: i64 = other
                .query_row("SELECT count(*) FROM t WHERE a > 199999", [], |r| r.get(0))
                .unwrap();
            let want = match left {
                0 => 0,
                _ if verb.starts_with("UPDATE") => 1,
                _ => 200_000,
            };
            assert_eq!(changed, want, "{verb} after {steps_before} steps");
        }
    }
}

#[test]
fn an_interrupt_between_steps_fails_the_next_step() {
    let c = memory();
    let mut st = c.prepare("SELECT * FROM range(100000000)").unwrap();
    drop(st.stream_arrow([]).unwrap());
    assert!(st.step().unwrap().is_some());
    c.interrupt_handle().interrupt();
    let Err(e) = st.step() else {
        panic!("the pending interrupt did not fail the fetch");
    };
    assert_eq!(e.to_string(), "INTERRUPT Error: Interrupted!");
}

#[test]
fn an_interrupt_reaches_only_its_own_clone() {
    let c = memory();
    let other = c.try_clone().unwrap();
    let h = c.interrupt_handle();
    let firing = std::thread::spawn(move || {
        for _ in 0..20 {
            h.interrupt();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });
    let n: i64 = other
        .query_row("SELECT count(*) FROM range(300000000)", [], |r| r.get(0))
        .unwrap();
    firing.join().unwrap();
    assert_eq!(n, 300_000_000);
}

const LOGGED: &str = "SELECT message FROM duckdb_logs WHERE type = 'QueryLog'";

/// A connection that logs the text of every statement DuckDB parses.
fn logging() -> (tempfile::TempDir, Connection) {
    let (dir, conn) = fresh();
    conn.execute_batch("CALL enable_logging('QueryLog')")
        .unwrap();
    (dir, conn)
}

/// The statements logged so far, without the reads of the log itself.
fn logged(conn: &Connection) -> Vec<String> {
    let mut st = conn.prepare(LOGGED).unwrap();
    let all: Result<Vec<String>, _> = st.query_map([], |r| r.get(0)).unwrap().collect();
    let mut all = all.unwrap();
    all.retain(|m| m != LOGGED);
    all
}

/// Prepares and runs `sql` as the driver does, reading its rows to the end.
fn run_text(conn: &Connection, sql: &str) {
    let mut st = conn.prepare(sql).unwrap_or_else(|e| panic!("{sql:?}: {e}"));
    let mut rows = st.query([]).unwrap_or_else(|e| panic!("{sql:?}: {e}"));
    while rows.next().unwrap().is_some() {}
}

/// The splitter against DuckDB's own: a whole text's logged statements are its ranges, and a
/// range prepared alone is one statement.
#[test]
fn duckdb_logs_the_statements_the_ranges_name() {
    use dbento_core::{Engine, statement_ranges};
    let texts = [
        "SELECT 1; SELECT 2",
        "SELECT 1a; SET threads=2; SELECT 1",
        "SELECT 1 AS \"a;\"; SELECT 2 AS `;`; SELECT 3 AS `a``;`",
        "SELECT 1 AS `'`; SELECT 2; SELECT 3 AS `'`",
        ";; SELECT 1 ;; -- end\n; /* ; */ ;",
        "SELECT 1 /* /* ; */ ; */; SELECT 2",
        "SELECT $$;$$; SELECT $a$ ; $a$; SELECT $$ $a$ ; $$",
        "SELECT E'\\';' ; SELECT 'it''s;'; SELECT x'00'; SELECT '\\'",
        "SELECT 1;\r\nSELECT 2;\r\n",
        "SELECT 1 -- a\r; SELECT 2",
        "-- c;\nSELECT 1; -- tail",
        "CREATE MACRO f(x) AS CASE WHEN x THEN 1 END; SELECT f(true)",
        "BEGIN; SELECT 1; END;",
        "SELECT 1e5; SELECT .5e1; SELECT 1_0; SELECT 2 AS a$$; SELECT 3 AS b$$",
    ];
    // Stripping reads these by what came before in the text, so only the pieces are held.
    let pieces_only = [
        "\u{feff}SELECT 1; SELECT 2",
        "SELECT 1;\u{feff}SELECT 2; \u{a0} ; SELECT '\u{a0};'",
        "SELECT 'æøå;'; SELECT $é$;$é$; SELECT 1 AS ø",
        "SELECT /* ' */ 1 AS a\u{a0}$$; SELECT 1 AS b$$",
        "SELECT 1 AS a\u{1680}; SELECT 2 AS a\u{85}b",
    ];
    for sql in texts.iter().chain(&pieces_only) {
        let ranges = statement_ranges(Engine::Duckdb, sql);
        if texts.contains(sql) {
            let (_dir, conn) = logging();
            run_text(&conn, sql);
            let log = logged(&conn);
            // Once when prepared, once when run.
            assert_eq!(log.len(), 2 * ranges.len(), "{sql:?}: {log:?}");
            for (pair, range) in log.chunks(2).zip(&ranges) {
                assert_eq!(pair[0], pair[1], "{sql:?}");
                // DuckDB counts the blank pieces around a statement as part of its text.
                let piece = sql[range.clone()].trim();
                let at = pair[0].find(piece);
                let at = at.unwrap_or_else(|| panic!("{piece:?} is not {:?}", pair[0]));
                for blank in [&pair[0][..at], &pair[0][at + piece.len()..]] {
                    let rest = statement_ranges(Engine::Duckdb, blank);
                    assert!(rest.is_empty(), "{sql:?}: {:?} holds more", pair[0]);
                }
            }
        }
        // In order on one connection, since a later piece may need an earlier one.
        let (_dir, conn) = logging();
        for range in ranges {
            let piece = sql[range].trim();
            let before = logged(&conn).len();
            conn.prepare(piece)
                .map(drop)
                .unwrap_or_else(|e| panic!("{piece:?}: {e}"));
            assert_eq!(logged(&conn).len(), before + 1, "{piece:?} alone");
            run_text(&conn, piece);
        }
    }
}

/// The crate looks for a VARIANT before it runs an INSERT, UPDATE or DELETE, but only after it
/// ran a MERGE, whose change then stays.
#[test]
fn a_returned_variant_stops_an_insert_before_it_runs_and_a_merge_after() {
    let merge = "MERGE INTO t USING (SELECT 1 AS a) s ON t.a = s.a \
                 WHEN NOT MATCHED THEN INSERT VALUES (s.a) RETURNING 1::VARIANT";
    let with = "WITH s AS (SELECT 1 AS a) INSERT INTO t SELECT a FROM s RETURNING 1::VARIANT";
    for (sql, left) in [
        ("INSERT INTO t VALUES (1) RETURNING 1::VARIANT", "[0]"),
        ("UPDATE t SET a = 1 RETURNING 1::VARIANT", "[0]"),
        ("DELETE FROM t RETURNING 1::VARIANT", "[0]"),
        (with, "[0]"),
        (merge, "[0, 1]"),
    ] {
        let c = memory();
        c.execute_batch("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (0)")
            .unwrap();
        let mut st = c.prepare(sql).unwrap();
        let refused = st.stream_arrow([]).map(drop);
        assert!(
            matches!(
                refused,
                Err(duckdb::Error::FromSqlConversionFailure(
                    0,
                    duckdb::types::Type::Variant,
                    _
                ))
            ),
            "{sql}: {refused:?}"
        );
        drop(st);
        let rows: String = c
            .query_row("SELECT list(a ORDER BY a)::VARCHAR FROM t", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rows, left, "{sql}");
    }
}
