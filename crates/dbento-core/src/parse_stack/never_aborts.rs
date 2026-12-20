//! Deeply nested SQL must come back from the Postgres and SQLite parse paths as a value or an
//! error, never as a stack overflow. An overflow aborts the whole process, so each engine's
//! cases run in a child copy of this test binary and the parent judges the child's exit.

use std::{hint::black_box, process::Command};

use sqlite3_parser::{Bump, FallibleIterator as _, lexer::sql::Parser};

use super::nesting::{Shape, nest};
use crate::{
    Engine,
    classify::{pg_classification, pg_reach, sqlite_classification},
    session::Writes,
    single_source,
};

/// Set in a child's environment; a child test run without it returns at once.
const CHILD_VAR: &str = "DBENTO_STACK_CHILD";
/// Printed by a child that finished every case, so a silent early exit cannot pass; libtest
/// may print it mid-line.
const MARKER: &str = "DBENTO_STACK_CHILD_DONE";

/// The stack the child parses on: debug builds pass every case here with room to spare.
const CHILD_STACK: usize = 1 << 20;

/// Levels for the parsers with a depth limit, and for sqlite3-parser, which has none.
const DEPTH: usize = 2000;
const UNLIMITED_DEPTH: usize = 100_000;

/// The nesting shapes over a table `t(a, b, c)`. Parens fold in the Postgres grammar and stay
/// under SQLite's limits at this depth, so it is the one shape that parses.
const PARENS: Shape = ("SELECT ", "(", "1", ")");
const SHAPES: [Shape; 7] = [
    ("SELECT ", "CASE WHEN 1 THEN ", "1", " END"),
    ("SELECT ", "(SELECT ", "1", ")"),
    ("SELECT * FROM ", "(SELECT * FROM ", "t", ") AS x"),
    ("SELECT ", "abs(", "1", ")"),
    ("SELECT * FROM t WHERE ", "a AND (b OR ", "c", ")"),
    ("SELECT ", "a+", "a FROM t", ""),
    PARENS,
];

/// Re-runs this test binary on the one ignored child test and returns why it failed, if it
/// did: a non-zero exit (an abort on any platform) or a missing marker.
fn child_outcome(child: &str) -> Result<(), String> {
    let module = module_path!().split_once("::").map_or("", |(_, m)| m);
    let name = format!("{module}::{child}");
    let exe = std::env::current_exe().map_err(|e| format!("{child}: no test binary: {e}"))?;
    let out = Command::new(exe)
        .args([
            "--exact",
            &name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_VAR, "1")
        .output()
        .map_err(|e| format!("{child}: could not start: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && stdout.contains(MARKER) {
        return Ok(());
    }
    Err(format!(
        "{child} failed with {}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    ))
}

fn assert_child_survives(child: &str) {
    if let Err(report) = child_outcome(child) {
        panic!("{report}");
    }
}

/// The child half: runs `cases` on a `CHILD_STACK` thread, then prints the marker. A panic
/// fails the child normally; an overflow kills it before the marker.
fn run_in_child(cases: impl FnOnce() + Send + 'static) {
    if std::env::var_os(CHILD_VAR).is_none() {
        return;
    }
    std::thread::Builder::new()
        .stack_size(CHILD_STACK)
        .spawn(cases)
        .expect("spawn the child's parse thread")
        .join()
        .expect("child cases passed");
    println!("{MARKER}");
}

#[test]
fn postgres_parse_paths_survive_deep_nesting() {
    assert_child_survives("postgres_child");
}

#[test]
fn sqlite_parse_paths_survive_deep_nesting() {
    assert_child_survives("sqlite_child");
}

/// Without these the suite could stay green against a harness that misses a dead child.
/// A real overflow fails the same way as the failing exit, without leaving a core dump.
#[test]
fn harness_reports_a_child_that_exits_with_failure() {
    let report = child_outcome("failing_child").expect_err("a failing child must fail");
    assert!(report.contains("failing_child"), "{report}");
}

#[test]
fn harness_reports_a_child_that_exits_without_the_marker() {
    let report = child_outcome("silent_child").expect_err("a silent child must fail");
    assert!(report.contains("silent_child"), "{report}");
}

#[test]
#[ignore = "run by postgres_parse_paths_survive_deep_nesting in a child process"]
fn postgres_child() {
    run_in_child(|| {
        for shape in SHAPES {
            let sql = nest(shape, DEPTH);
            let writes = pg_classification(&sql).classification.writes;
            let expected = if shape == PARENS {
                Writes::No
            } else {
                Writes::Unknown
            };
            assert_eq!(writes, expected, "{}", shape.1);
            black_box(pg_reach(&sql));
            black_box(single_source(Engine::Postgres, &sql, None));
            assert!(crate::params::pg::piece(&sql).is_ok(), "{}", shape.1);
        }
    });
}

#[test]
#[ignore = "run by sqlite_parse_paths_survive_deep_nesting in a child process"]
fn sqlite_child() {
    run_in_child(|| {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory SQLite");
        conn.execute_batch("CREATE TABLE t(a, b, c)")
            .expect("create t");
        for shape in SHAPES {
            let sql = nest(shape, DEPTH);
            black_box(sqlite_classification(&sql, true).unguarded);
            black_box(single_source(Engine::Sqlite, &sql, None));
            // SQLite's own depth limits turn every shape but parens into an error.
            match conn.prepare(&sql) {
                Ok(stmt) => assert!(shape == PARENS && stmt.readonly(), "{}", shape.1),
                Err(_) => assert!(shape != PARENS, "{}", shape.1),
            }

            let deep = nest(shape, UNLIMITED_DEPTH);
            let bump = Bump::new();
            let parsed = Parser::new(&bump, deep.as_bytes()).next();
            assert!(matches!(parsed, Ok(Some(_))), "{}", shape.1);
        }
    });
}

#[test]
#[ignore = "run by harness_reports_a_child_that_exits_with_failure in a child process"]
fn failing_child() {
    run_in_child(|| std::process::exit(3));
}

#[test]
#[ignore = "run by harness_reports_a_child_that_exits_without_the_marker in a child process"]
fn silent_child() {
    if std::env::var_os(CHILD_VAR).is_some() {
        std::process::exit(0);
    }
}
