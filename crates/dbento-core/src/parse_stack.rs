//! Runs SQL parsing on threads whose stack fits the deepest tree each parser builds.

use sqlparser::{
    ast::Statement,
    dialect::Dialect,
    parser::{Parser, ParserError},
};

mod pg;

#[cfg(test)]
pub(crate) use pg::tests::fail_next_reads;
#[cfg(test)]
pub(crate) use pg::tests::{SHAPES as PG_SHAPES, refused_by_c};
pub(crate) use pg::{NoTree, UNCHECKED, with_pg_tree};

/// How deep sqlparser may nest before it gives up with an error instead of recursing further.
const RECURSION_LIMIT: usize = 50;

/// Room for `RECURSION_LIMIT` levels in a debug build, where 1-2 MiB threads overflow first.
const PARSE_STACK: usize = 16 << 20;

/// Parses `sql` in `dialect` with the pinned recursion limit. Call it inside `on_parse_stack`.
pub(crate) fn parse_sql(dialect: &dyn Dialect, sql: &str) -> Result<Vec<Statement>, ParserError> {
    Parser::new(dialect)
        .with_recursion_limit(RECURSION_LIMIT)
        .try_with_sql(sql)?
        .parse_statements()
}

/// Runs `f` on a scoped thread with a `PARSE_STACK` stack and returns its result; None when
/// the thread cannot start or `f` panics. `f` never runs on the caller's own stack, so
/// parsing, walking and dropping an AST all happen on the big one.
pub(crate) fn on_parse_stack<T: Send>(f: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| {
        let parse = std::thread::Builder::new()
            .name("dbento-parse".into())
            .stack_size(PARSE_STACK)
            .spawn_scoped(scope, f)
            .ok()?;
        parse.join().ok()
    })
}

/// Deeply nested SQL for the stack tests: each shape is (prefix, opening, core, closing).
#[cfg(test)]
pub(crate) mod nesting {
    pub(crate) type Shape = (&'static str, &'static str, &'static str, &'static str);

    /// Query and expression shapes for MySQL and T-SQL. The last, a lone table in parens, is
    /// a syntax error at any depth that still recurses before the parser rejects it.
    pub(crate) const SHARED: [Shape; 5] = [
        ("SELECT ", "CASE WHEN 1 THEN ", "1", " END"),
        ("SELECT ", "(SELECT ", "1", ")"),
        ("SELECT * FROM ", "(SELECT * FROM ", "t", ") AS x"),
        ("SELECT ", "f(", "1", ")"),
        ("SELECT * FROM ", "(", "t", ")"),
    ];

    /// The shapes that parse when nested within the recursion limit.
    pub(crate) const PARSES: [Shape; 4] = [SHARED[0], SHARED[1], SHARED[2], SHARED[3]];

    pub(crate) fn nest((prefix, open, core, close): Shape, depth: usize) -> String {
        format!(
            "{prefix}{}{core}{}",
            open.repeat(depth),
            close.repeat(depth)
        )
    }

    /// Runs `f` on a thread with a stack far smaller than a test thread's.
    pub(crate) fn on_small_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }
}

#[cfg(test)]
mod never_aborts;
#[cfg(test)]
pub(crate) use never_aborts::{DEPTH as NEST_DEPTH, SHAPES as NEST_SHAPES, deepest_accepted};

#[cfg(test)]
mod tests {
    use super::on_parse_stack;

    #[test]
    fn returns_the_result_or_none_when_it_panics() {
        assert_eq!(on_parse_stack(|| 7), Some(7));
        assert_eq!(on_parse_stack(|| -> i32 { panic!("parse failed") }), None);
    }
}
