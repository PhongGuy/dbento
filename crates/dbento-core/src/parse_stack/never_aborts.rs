//! Deeply nested SQL must come back from the Postgres and SQLite parse paths as a value or an
//! error, never as a stack overflow. An overflow aborts the whole process, so each engine's
//! cases run in a child copy of this test binary and the parent judges the child's exit.

use std::{
    hint::black_box,
    process::{Command, Output},
};

use sqlite3_parser::{Bump, FallibleIterator as _, lexer::sql::Parser};

use super::{
    nesting::{Shape, nest},
    pg::tests::{PLUS, SHAPES as PG_SHAPES, refused_by_c},
};
use crate::{
    Engine,
    classify::{pg_classification, pg_reach, sqlite_classification},
    params,
    session::Writes,
    single_source,
};

/// Set in a child's environment; a child test run without it returns at once.
const CHILD_VAR: &str = "DBENTO_STACK_CHILD";
/// Printed by a child that finished every case, so a silent early exit cannot pass; libtest
/// may print it mid-line.
const MARKER: &str = "DBENTO_STACK_CHILD_DONE";
/// Printed by the silent child instead of `MARKER`, to show that it ran at all.
const SILENT: &str = "DBENTO_STACK_SILENT_RAN";

/// The SQLite child parses on its own stack: debug builds pass every case with room to spare.
const SQLITE_STACK: usize = 1 << 20;

/// The Postgres child's callers only lex, so a stack far below any real thread's is enough.
const PG_CALLER_STACK: usize = 256 << 10;

/// Terms of `a+a+...` that must be read, so the deepest-tree search cannot pass by stopping
/// early. An unoptimised libpg_query gives up sooner, by how much depends on its compiler.
const LEAST_TERMS: usize = if cfg!(debug_assertions) { 200 } else { 4900 };

/// Levels for the parsers with a depth limit, and for sqlite3-parser, which has none.
pub(crate) const DEPTH: usize = 2000;
const UNLIMITED_DEPTH: usize = 100_000;

/// The nesting shapes over a table `t(a, b, c)`. sqlite3-parser accepts them all; parens is the
/// one shape that both Postgres and SQLite itself accept at `DEPTH`.
const PARENS: Shape = ("SELECT ", "(", "1", ")");
pub(crate) const SHAPES: [Shape; 7] = [
    ("SELECT ", "CASE WHEN 1 THEN ", "1", " END"),
    ("SELECT ", "(SELECT ", "1", ")"),
    ("SELECT * FROM ", "(SELECT * FROM ", "t", ") AS x"),
    ("SELECT ", "abs(", "1", ")"),
    ("SELECT * FROM t WHERE ", "a AND (b OR ", "c", ")"),
    ("SELECT ", "a+", "a FROM t", ""),
    PARENS,
];

/// Re-runs this test binary on the one ignored child test.
fn run_child(child: &str) -> Output {
    let module = module_path!().split_once("::").map_or("", |(_, m)| m);
    let name = format!("{module}::{child}");
    Command::new(std::env::current_exe().expect("find the test binary"))
        .args([
            "--exact",
            &name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_VAR, "1")
        .output()
        .expect("start the child")
}

/// Why the child failed, if it did: a non-zero exit (an abort on any platform) or a missing
/// marker.
fn failure(child: &str, out: &Output) -> Option<String> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && stdout.contains(MARKER) {
        return None;
    }
    Some(format!(
        "{child} failed with {}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    ))
}

fn assert_child_survives(child: &str) {
    if let Some(report) = failure(child, &run_child(child)) {
        panic!("{report}");
    }
}

/// The child half: runs `cases` on a thread with a `stack`-byte stack, then prints the marker.
/// A panic fails the child normally; an overflow kills it before the marker.
fn run_in_child(stack: usize, cases: impl FnOnce() + Send + 'static) {
    if std::env::var_os(CHILD_VAR).is_none() {
        return;
    }
    std::thread::Builder::new()
        .stack_size(stack)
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

/// Without these the suite could stay green against a harness that misses a dead child. This
/// child prints the marker, so only its exit status gives it away.
#[test]
fn harness_reports_a_child_that_exits_with_failure() {
    let out = run_child("failing_child");
    let report = failure("failing_child", &out).expect("a failing child must be reported");
    assert!(report.contains(MARKER), "{report}");
    assert_eq!(out.status.code(), Some(3), "{report}");
}

/// This child exits cleanly, so only the missing marker gives it away.
#[test]
fn harness_reports_a_child_that_exits_without_the_marker() {
    let out = run_child("silent_child");
    let report = failure("silent_child", &out).expect("a silent child must be reported");
    assert!(report.contains(SILENT), "{report}");
    assert!(out.status.success(), "{report}");
}

#[test]
#[ignore = "run by postgres_parse_paths_survive_deep_nesting in a child process"]
fn postgres_child() {
    run_in_child(PG_CALLER_STACK, || {
        for shape in SHAPES {
            let sql = nest(shape, DEPTH);
            let writes = pg_classification(&sql).classification.writes;
            if shape == PARENS {
                assert_eq!(writes, Writes::No);
            } else {
                assert_ne!(writes, Writes::Yes, "{}", shape.1);
            }
            run_every_pg_path(&sql, !refused_by_c(&sql));

            // Parens add no tree level, so they must parse and keep the placeholder.
            if shape == PARENS {
                let piece = params::pg::piece(&nest(("SELECT $1, ", "(", "1", ")"), DEPTH));
                assert!(matches!(piece, Ok(Some(_))));
            }
        }
        for shape in PG_SHAPES {
            let deepest = deepest_accepted(shape);
            println!("{} {deepest}", nest(shape, 1));
            if shape == PLUS {
                assert!(deepest >= LEAST_TERMS, "only {deepest} terms");
            }
            run_every_pg_path(&nest(shape, deepest), true);
            run_every_pg_path(&nest(shape, deepest + 1), false);
        }
    });
}

/// The most levels of `shape` that libpg_query hands over, by bisection.
pub(crate) fn deepest_accepted(shape: Shape) -> usize {
    let (mut accepted, mut refused) = (1, 20_000);
    assert!(!refused_by_c(&nest(shape, accepted)), "{}", shape.1);
    assert!(refused_by_c(&nest(shape, refused)), "{}", shape.1);
    while refused - accepted > 1 {
        let middle = usize::midpoint(accepted, refused);
        if refused_by_c(&nest(shape, middle)) {
            refused = middle;
        } else {
            accepted = middle;
        }
    }
    accepted
}

/// Runs all four Postgres tree readers on the read `sql`; `parses` says whether they must get a
/// tree or report the parse failure.
fn run_every_pg_path(sql: &str, parses: bool) {
    let start = &sql[..sql.len().min(40)];
    let want = if parses { Writes::No } else { Writes::Unknown };
    let writes = pg_classification(sql).classification.writes;
    assert_eq!(writes, want, "{start}");
    assert_eq!(pg_reach(sql).is_some(), parses, "{start}");
    black_box(single_source(Engine::Postgres, sql, None));
    let with_param = sql.replacen("SELECT ", "SELECT $1, ", 1);
    assert!(params::pg::piece(&with_param).is_ok(), "{start}");
}

#[test]
#[ignore = "run by sqlite_parse_paths_survive_deep_nesting in a child process"]
fn sqlite_child() {
    run_in_child(SQLITE_STACK, || {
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
    if std::env::var_os(CHILD_VAR).is_some() {
        println!("{MARKER}");
        std::process::exit(3);
    }
}

#[test]
#[ignore = "run by harness_reports_a_child_that_exits_without_the_marker in a child process"]
fn silent_child() {
    if std::env::var_os(CHILD_VAR).is_some() {
        println!("{SILENT}");
        std::process::exit(0);
    }
}
