//! Generated statements and trees must reach the same names under both walks, and the
//! streaming walk must stay linear in how deep indirection nests.

use std::{
    hint::black_box,
    time::{Duration, Instant},
};

use proptest::prelude::*;
use serde_json::{Map, Value, json};

use super::{
    assert_same_reach,
    oracle::json_reach_of,
    pg_tree_reach,
    walker::{probe, reach_of},
};
use crate::parse_stack::{nesting::nest, with_pg_tree};

/// One fragment per rule, plus names the check cannot look up.
const EXPRS: &[&str] = &[
    "ARRAY[g(a), 2]",
    "a BETWEEN 1 AND 2",
    "a NOT BETWEEN SYMMETRIC b AND c",
    "a IN (SELECT b FROM u)",
    "a = ANY (SELECT b FROM u)",
    "a < ALL (SELECT b FROM u)",
    "EXISTS (SELECT 1 FROM s.u)",
    "CASE a WHEN 1 THEN 2 END",
    "CASE WHEN a = 1 THEN 2 END",
    "a::my_t",
    "CAST(a AS s.my_t)",
    "a::int[]",
    "(t).h",
    "t.a.b",
    "(a[1]).f",
    "a[b[c[1]]]",
    "a[1:2]",
    "1 OPERATOR(s.+) 2",
    "1 OPERATOR(c.s.=) 2",
    "c.s.f(1)",
    "count(*)",
    "s.f(a) OVER (ORDER BY b USING <)",
    "row(a, b)",
    "a IS DISTINCT FROM b",
    "NULLIF(a, b)",
    "a ->> 'k'",
    "-a",
    "NOT a",
    "a = b",
];
/// Names past three parts, which the check cannot look up.
const FAILS: &[&str] = &["1 OPERATOR(a.b.c.=) 2", "x.y.z.w.f(1)", "1::a.b.c.d"];
const WRAPS: &[&str] = &["{}", "({})", "(SELECT {} FROM u)", "f({})", "ARRAY[{}]"];
const FROMS: &[&str] = &[
    "t",
    "s.t",
    "c.s.t",
    "w",
    "t NATURAL JOIN u",
    "t JOIN u USING (a)",
    "t JOIN u ON t.a = u.a",
    "(SELECT * FROM t) x",
    "LATERAL f(1)",
    "t CROSS JOIN u",
];
const WITHS: &[&str] = &[
    "",
    "WITH w AS (SELECT 1) ",
    "WITH RECURSIVE w(a) AS (SELECT 1 UNION ALL SELECT a + 1 FROM w) ",
];
const ORDERS: &[&str] = &[
    "",
    " ORDER BY a",
    " ORDER BY a USING <",
    " ORDER BY a DESC, b USING >",
];

fn expr() -> impl Strategy<Value = String> {
    let any_expr = prop_oneof![9 => prop::sample::select(EXPRS), 1 => prop::sample::select(FAILS)];
    (
        any_expr,
        prop::collection::vec(prop::sample::select(WRAPS), 0..3),
    )
        .prop_map(|(e, wraps)| {
            wraps
                .iter()
                .fold(e.to_owned(), |inner, w| w.replace("{}", &inner))
        })
}

fn statement() -> impl Strategy<Value = String> {
    (
        prop::sample::select(WITHS),
        prop::collection::vec(expr(), 1..4),
        prop::collection::vec(prop::sample::select(FROMS), 1..3),
        prop::collection::vec(expr(), 0..3),
        prop::sample::select(ORDERS),
    )
        .prop_map(|(with, cols, froms, preds, order)| {
            let filter = if preds.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", preds.join(" AND "))
            };
            format!(
                "{with}SELECT {} FROM {}{filter}{order}",
                cols.join(", "),
                froms.join(", ")
            )
        })
}

const KEYS: &[&str] = &[
    "FuncCall",
    "AExpr",
    "SubLink",
    "SortBy",
    "JoinExpr",
    "CaseExpr",
    "RangeVar",
    "TypeName",
    "type_name",
    "ColumnRef",
    "AIndirection",
    "CommonTableExpr",
    "funcname",
    "name",
    "oper_name",
    "sub_link_type",
    "use_op",
    "is_natural",
    "using_clause",
    "arg",
    "schemaname",
    "relname",
    "names",
    "fields",
    "indirection",
    "ctename",
    "node",
    "String",
    "sval",
    "x",
];
const WORDS: &[&str] = &["a", "s", "=", "<", "BETWEEN", "w", ""];

fn json_tree() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (0i64..5).prop_map(Value::from),
        Just(json!(3.0)),
        prop::sample::select(WORDS).prop_map(Value::from),
        prop::sample::select(WORDS).prop_map(|w| json!({"node": {"String": {"sval": w}}})),
    ];
    leaf.prop_recursive(6, 96, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
            prop::collection::vec((prop::sample::select(KEYS), inner), 0..6).prop_map(|entries| {
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k.to_owned(), v))
                        .collect::<Map<_, _>>(),
                )
            }),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn generated_statements_reach_the_same_under_both_walks(sql in statement()) {
        assert_same_reach(&sql);
    }

    #[test]
    fn generated_trees_reach_the_same_under_both_walks(tree in json_tree()) {
        prop_assert_eq!(reach_of(&tree), json_reach_of(&tree));
    }
}

#[test]
fn every_fragment_is_read_and_every_unreachable_name_refused() {
    for e in EXPRS {
        assert!(
            assert_same_reach(&format!("SELECT {e} FROM t")).is_some(),
            "{e}"
        );
    }
    for e in FAILS {
        assert_eq!(
            assert_same_reach(&format!("SELECT {e} FROM t")),
            None,
            "{e}"
        );
    }
}

const INDIRECTION: (&str, &str, &str, &str) = ("SELECT ", "a[", "1", "]");

/// Picker descents of one walk, and the fastest of fifteen walks.
fn picks_and_time(parsed: &pg_query::ParseResult) -> (u64, Duration, bool) {
    probe::reset();
    let read = pg_tree_reach(parsed).is_some();
    let picks = probe::picks();
    let fastest = (0..15)
        .map(|_| {
            let start = Instant::now();
            black_box(pg_tree_reach(parsed));
            start.elapsed()
        })
        .min()
        .expect("fifteen runs");
    (picks, fastest, read)
}

#[test]
fn nested_indirection_reach_grows_linearly() {
    // The deepest doubling the parser accepts in this build; an unoptimised one stops sooner.
    let (deep, (deep_picks, deep_time, read)) = [1600, 800, 400, 200, 100]
        .into_iter()
        .find_map(|d| {
            with_pg_tree(&nest(INDIRECTION, d), picks_and_time)
                .ok()
                .map(|r| (d, r))
        })
        .expect("a[...] nests at least 100 deep");
    assert!(read, "a[...] x{deep} was not read");
    let (picks, time, _) =
        with_pg_tree(&nest(INDIRECTION, deep / 2), picks_and_time).expect("half as deep parses");
    assert!(
        deep_picks <= 2 * picks + 16,
        "picks {picks} at {} but {deep_picks} at {deep}",
        deep / 2
    );
    let ratio = deep_time.as_secs_f64() / time.as_secs_f64().max(1e-9);
    println!(
        "a[...] x{deep}: {deep_picks} picks, {deep_time:?}; half: {picks} picks, {time:?}; \
         ratio {ratio:.2}"
    );
    // A backstop only: the pick count above is the real guard.
    assert!(ratio < 6.0, "doubling the depth took {ratio:.2}x as long");
}
