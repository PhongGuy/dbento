use std::{
    cell::Cell,
    collections::HashSet,
    sync::Arc,
    thread::{self, ThreadId},
};

use super::{NoTree, Pool, UNCHECKED};
use crate::{
    Engine, ExplainError, ExplainMode, ParamError, ParamValues, RelationRef, check_params,
    classify::{pg_classification, pg_reach},
    explain_request, params,
    parse_stack::nesting::{Shape, nest},
    placeholders,
    session::{Unguarded, Writes},
    single_source,
};

/// Reads over a table `t(a, b, c)`; each nests the parse tree as well as the text.
pub(crate) const SHAPES: [Shape; 12] = [
    ("SELECT ", "CASE WHEN 1 THEN ", "1", " END"),
    ("SELECT ", "(SELECT ", "1", ")"),
    ("SELECT * FROM ", "(SELECT * FROM ", "t", ") AS x"),
    ("SELECT ", "abs(", "1", ")"),
    ("SELECT * FROM t WHERE ", "a AND (b OR ", "c", ")"),
    PLUS,
    ("SELECT * FROM ", "f((SELECT 1 FROM ", "t", "))"),
    ("SELECT ", "NOT ", "a", ""),
    ("SELECT ", "ARRAY[", "1", "]"),
    ("", "", "SELECT 1", " UNION ALL SELECT 1"),
    ("SELECT * FROM ", "", "t", " JOIN t ON true"),
    ("", "WITH c AS (", "SELECT 1", ") SELECT 1"),
];

/// The chain an ordinary long sum makes: one term, and one tree level, per repeat.
pub(crate) const PLUS: Shape = ("SELECT ", "a+", "a FROM t", "");

thread_local! {
    static READS_TO_FAIL: Cell<u32> = const { Cell::new(0) };
}

/// Makes this thread's next `n` tree reads end `Unread`, as when no worker can start.
pub(crate) fn fail_next_reads(n: u32) {
    READS_TO_FAIL.set(n);
}

pub(super) fn read_must_fail() -> bool {
    let left = READS_TO_FAIL.get();
    READS_TO_FAIL.set(left.saturating_sub(1));
    left > 0
}

/// Whether libpg_query itself rejects `sql`, as opposed to our side failing to read its tree.
pub(crate) fn refused_by_c(sql: &str) -> bool {
    let sql = sql.to_owned();
    super::POOL
        .run(move || {
            #[expect(clippy::disallowed_methods, reason = "runs on a pool worker")]
            let parsed = pg_query::parse(&sql, pg_query::ParserOptions::DEFAULT);
            matches!(parsed, Err(pg_query::Error::Parse(_)))
        })
        .expect("a worker ran the parse")
}

#[test]
fn nested_reads_classify_like_flat_ones() {
    for shape in SHAPES {
        for depth in [16, 24, 47, 200] {
            let sql = nest(shape, depth);
            // How deep C goes varies by build and platform; only the deepest step may pass it.
            if depth == 200 && refused_by_c(&sql) {
                continue;
            }
            let case = format!("{} x{depth}", shape.1);
            let class = pg_classification(&sql);
            assert_eq!(class.classification.writes, Writes::No, "{case}");
            assert!(class.refusal.is_none(), "{case}");
            assert!(pg_reach(&sql).is_some(), "{case}");
            let with_param = sql.replacen("SELECT ", "SELECT $1, ", 1);
            let piece = params::pg::piece(&with_param);
            assert!(matches!(piece, Ok(Some(_))), "{case}");
        }
    }
}

#[test]
fn a_write_or_refusal_beside_or_under_deep_nesting_is_still_found() {
    let delete = "(WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d)";
    let class = pg_classification(&nest(("SELECT ", "(SELECT ", delete, ")"), 47)).classification;
    assert_eq!(class.writes, Writes::Yes);
    assert_eq!(class.unguarded, [Unguarded::DeleteWithoutWhere]);

    let deep = nest(SHAPES[0], 200);
    for refused in ["COPY t FROM STDIN", "SET client_encoding = 'LATIN1'"] {
        let class = pg_classification(&format!("{deep}; {refused}"));
        assert!(class.refusal.is_some(), "{refused}");
    }
}

#[test]
fn a_deep_expression_over_one_table_keeps_its_source() {
    let t = Some(RelationRef::new("public", "t"));
    let sum = ("SELECT * FROM t WHERE a = ", "a+", "a", "");
    for shape in [SHAPES[4], PLUS, sum] {
        let sql = nest(shape, 200);
        assert_eq!(
            single_source(Engine::Postgres, &sql, None),
            t,
            "{}",
            shape.1
        );
    }
}

fn worker(_: &pg_query::ParseResult) -> ThreadId {
    thread::current().id()
}

fn table(parsed: &pg_query::ParseResult) -> String {
    parsed.tables[0].0.clone()
}

#[test]
fn sequential_parses_share_one_worker() {
    let pool = Pool::new();
    let workers: HashSet<_> = (0..3000)
        .map(|_| pool.with_tree("SELECT 1", worker).unwrap())
        .collect();
    assert_eq!(workers.len(), 1);
    assert!(!workers.contains(&thread::current().id()));
}

#[test]
fn concurrent_callers_each_get_their_own_answer() {
    let pool = Arc::new(Pool::new());
    let callers: Vec<_> = (0..8)
        .map(|c| {
            let pool = Arc::clone(&pool);
            thread::spawn(move || {
                let mut workers = HashSet::new();
                for i in 0..100 {
                    let sql = format!("SELECT * FROM t{c}_{i}");
                    assert_eq!(pool.with_tree(&sql, table), Ok(format!("t{c}_{i}")));
                    workers.insert(pool.with_tree(&sql, worker).unwrap());
                }
                workers
            })
        })
        .collect();
    let workers: HashSet<_> = callers
        .into_iter()
        .flat_map(|c| c.join().unwrap())
        .collect();
    assert!(workers.len() <= 8, "{} workers", workers.len());
}

#[test]
fn a_failed_read_says_why_and_the_next_call_works() {
    /// A panic payload that panics again when dropped, which kills the worker itself.
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("payload dropped");
        }
    }
    let pool = Pool::new();
    let t = || pool.with_tree("SELECT * FROM t", table);
    let unread = Err(NoTree::Unread);
    assert_eq!(pool.with_tree("SELEC 1", worker), Err(NoTree::Unparsable));
    let read = pool.with_tree("SELECT 1", |_| -> i32 { panic!("read failed") });
    assert_eq!(read, unread);
    assert_eq!(t(), Ok("t".into()));
    let lost = pool.with_tree("SELECT 1", |_| -> i32 { std::panic::panic_any(Bomb) });
    assert_eq!(lost, unread);
    assert_eq!(t(), Ok("t".into()));
}

#[test]
fn a_worker_that_cannot_start_leaves_the_text_unread() {
    let pool = Pool {
        spawn: || None,
        ..Pool::new()
    };
    assert_eq!(pool.with_tree("SELECT 1", worker), Err(NoTree::Unread));
    assert_eq!(pool.with_tree("SELEC 1", worker), Err(NoTree::Unread));
}

#[test]
fn an_unread_statement_is_refused_everywhere_its_tree_decides() {
    fail_next_reads(u32::MAX);
    for sql in [
        "DELETE FROM t",
        "COMMIT",
        "COPY t FROM STDIN",
        "SET client_encoding = 'LATIN1'",
    ] {
        let class = pg_classification(sql);
        assert_eq!(class.classification.writes, Writes::Unknown, "{sql}");
        assert_eq!(class.refusal, Some(UNCHECKED), "{sql}");
    }
    let explain = |mode| explain_request(Engine::Postgres, "DELETE FROM t", mode);
    let analyze = explain(ExplainMode::Analyze);
    assert_eq!(analyze.err(), Some(ExplainError::Unchecked));
    // A plain plan never runs the statement, so nothing about it has to be known.
    assert!(explain(ExplainMode::Plan).is_ok());

    let unchecked = Some(ParamError::Unchecked);
    let sql = "SELECT $1";
    assert_eq!(params::pg::piece(sql).err(), unchecked);
    assert_eq!(placeholders(Engine::Postgres, sql).err(), unchecked);
    let none = ParamValues::default();
    let checked = check_params(Engine::Postgres, sql, &none);
    assert_eq!(checked.err(), unchecked);

    assert_eq!(pg_reach("SELECT 1"), None);
    let source = single_source(Engine::Postgres, "SELECT * FROM t", None);
    assert_eq!(source, None);
    fail_next_reads(0);
}

#[test]
fn text_the_parser_rejects_is_unknown_but_not_refused() {
    let class = pg_classification("SELEC x");
    assert_eq!(class.classification.writes, Writes::Unknown);
    assert_eq!(class.refusal, None);
}

// The decoded tree dominates the parse peak on wide statements, so a pg_query bump that
// widens its node type is caught here rather than in the field.
#[cfg(target_pointer_width = "64")]
#[test]
fn the_parse_tree_node_stays_within_its_size() {
    const BOUND: usize = 608;
    let size = std::mem::size_of::<pg_query::protobuf::Node>();
    assert!(
        size <= BOUND,
        "a parse-tree node is {size} bytes on 64-bit, over {BOUND}: a pg_query bump made every \
         parse-tree node larger, so the parse peak on wide statements grows with it"
    );
}
