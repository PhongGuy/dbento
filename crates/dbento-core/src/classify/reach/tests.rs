use super::*;

fn pair(s: &str, n: &str) -> (String, String) {
    (s.to_owned(), n.to_owned())
}

#[test]
fn a_read_reaches_its_functions_operators_relations_and_cast_types() {
    let r = pg_reach(
        "WITH w AS (SELECT 1) SELECT s.f(a)::my_t, count(*) FROM w, public.t \
         WHERE a BETWEEN 1 AND 2 AND b = ANY (SELECT c FROM u)",
    )
    .unwrap();
    assert_eq!(r.funcs, [pair("", "count"), pair("s", "f")]);
    assert_eq!(r.ops, [pair("", "<="), pair("", "="), pair("", ">=")]);
    assert_eq!(r.rels, [pair("", "u"), pair("public", "t")]);
    assert_eq!(r.types, [pair("", "my_t")]);
    assert_eq!(pg_reach("SELEC x"), None);
}

#[test]
fn a_read_reaches_names_in_arrays_attributes_and_implied_equality() {
    let r = pg_reach(
        "SELECT ARRAY[g(1)], t.a, (t).h, CASE t.a WHEN 1 THEN 2 END FROM t JOIN u USING (a) \
         WHERE a IN (SELECT b FROM u) ORDER BY a USING <",
    )
    .unwrap();
    assert_eq!(r.funcs, [pair("", "g")]);
    assert_eq!(r.ops, [pair("", "<"), pair("", "=")]);
    assert_eq!(r.attrs, ["a", "h"]);
}

#[test]
fn a_wide_read_reaches_each_name_once() {
    let sql = format!(
        "SELECT 1 FROM t WHERE a = 1{}",
        " AND t.b = f(1)::my_t".repeat(49_999)
    );
    let r = pg_reach(&sql).unwrap();
    assert_eq!(r.funcs, [pair("", "f")]);
    assert_eq!(r.ops, [pair("", "=")]);
    assert_eq!(r.rels, [pair("", "t")]);
    assert_eq!(r.types, [pair("", "my_t")]);
    assert_eq!(r.attrs, ["b"]);
}

use std::collections::BTreeMap;

use pg_query::protobuf::{self as pb, node::Node as N};
use serde::Serialize;
use serde_json::json;

use super::{oracle::json_reach_of, walker::reach_of};

/// The streaming walk of `value` against the JSON walk of its `to_value` copy.
fn same<T: Serialize + ?Sized>(value: &T) -> Option<(PgReach, Vec<String>)> {
    let streamed = reach_of(value);
    let tree = serde_json::to_value(value).expect("the test value converts");
    assert_eq!(streamed, json_reach_of(&tree), "{tree}");
    streamed
}

fn ops(found: Option<(PgReach, Vec<String>)>) -> Vec<(String, String)> {
    found.expect("readable").0.ops
}

#[test]
fn rules_without_names_read_like_the_json_walk() {
    let star = || json!({"node": {"AStar": {}}});
    assert_eq!(
        ops(same(
            &json!({"SubLink": {"oper_name": [], "sub_link_type": 3}})
        )),
        [pair("", "=")]
    );
    assert!(
        ops(same(
            &json!({"SubLink": {"oper_name": [], "sub_link_type": 3.0}})
        ))
        .is_empty()
    );
    assert!(ops(same(&json!({"SubLink": {"sub_link_type": 2}}))).is_empty());
    assert!(ops(same(&json!({"SortBy": {"use_op": [star()]}}))).is_empty());
    assert!(
        ops(same(
            &json!({"JoinExpr": {"is_natural": 1, "using_clause": []}})
        ))
        .is_empty()
    );
    assert_eq!(
        ops(same(&json!({"JoinExpr": {"is_natural": true}}))),
        [pair("", "=")]
    );
    assert_eq!(
        ops(same(&json!({"JoinExpr": {"using_clause": [star()]}}))),
        [pair("", "=")]
    );
    assert!(ops(same(&json!({"CaseExpr": {"arg": null}}))).is_empty());
    assert_eq!(
        ops(same(&json!({"CaseExpr": {"arg": {"node": null}}}))),
        [pair("", "=")]
    );
    assert_eq!(same(&json!({"RangeVar": {"relname": "t"}})), None);
    assert_eq!(
        same(&json!({"RangeVar": {"schemaname": "", "relname": 1}})),
        None
    );
    assert_eq!(same(&json!({"FuncCall": {"args": []}})), None);
    assert_eq!(same(&json!({"TypeName": {"names": []}})), None);
    let untyped = same(&json!({"a": {"type_name": [star()]}, "b": {"type_name": null}}));
    assert!(untyped.expect("readable").0.types.is_empty());
    assert_eq!(
        same(&json!({"CommonTableExpr": {"ctename": "w"}}))
            .expect("readable")
            .1,
        ["w"]
    );
    assert_eq!(same(&json!({"CommonTableExpr": {"ctename": 1}})), None);
}

#[test]
fn rules_apply_before_the_walk_descends_in_serialization_order() {
    let tree = json!([
        {"RangeVar": {"schemaname": "", "relname": "b"}},
        {"CommonTableExpr": {"ctename": "w", "ctequery": {"RangeVar": {"schemaname": "s", "relname": "a"}}},
         "RangeVar": {"schemaname": "", "relname": "c"}},
    ]);
    let (reach, ctes) = same(&tree).expect("readable");
    assert_eq!(reach.rels, [pair("", "b"), pair("s", "a"), pair("", "c")]);
    assert_eq!(ctes, ["w"]);
}

#[test]
fn protobuf_shapes_without_names_read_like_their_json_copies() {
    let node = |n: N| pb::Node { node: Some(n) };
    let empty_arg = node(N::CaseExpr(Box::new(pb::CaseExpr {
        arg: Some(Box::new(pb::Node { node: None })),
        ..Default::default()
    })));
    assert_eq!(ops(same(&empty_arg)), [pair("", "=")]);
    let untyped = node(N::TypeCast(Box::default()));
    assert!(same(&untyped).expect("readable").0.types.is_empty());
}

#[test]
fn odd_serde_shapes_read_like_their_json_copies() {
    #[derive(Serialize)]
    struct Case {
        arg: f64,
    }
    #[derive(Serialize)]
    enum Word {
        W,
    }
    #[derive(Serialize)]
    struct Cte {
        ctename: Word,
    }
    assert!(
        ops(same(&BTreeMap::from([(
            "CaseExpr",
            Case { arg: f64::NAN }
        )])))
        .is_empty()
    );
    assert_eq!(
        ops(same(&BTreeMap::from([("CaseExpr", Case { arg: 1.0 })]))),
        [pair("", "=")]
    );
    let cte = same(&BTreeMap::from([(
        "CommonTableExpr",
        Cte { ctename: Word::W },
    )]));
    assert_eq!(cte.expect("readable").1, ["W"]);
    // serde_json turns an integer key into a string; the walk fails closed instead.
    assert_eq!(reach_of(&BTreeMap::from([(1, json!({}))])), None);
}

#[test]
fn a_pick_opens_only_the_fields_its_rule_reads() {
    use super::walker::probe;
    probe::reset();
    // JoinExpr picks itself and its using_clause, whose one item is read only as far as its
    // first key off the name path; the walk then meets the CaseExpr inside and picks it,
    // whose arg is missing.
    let tree = json!({"JoinExpr": {"using_clause": [{"CaseExpr": {}}], "quals": {"x": 1}}});
    assert_eq!(ops(same(&tree)), [pair("", "=")]);
    assert_eq!(probe::picks(), 4);
    assert!(probe::lowest() < usize::MAX);
}

use serde_json::Value;

fn name(s: &str) -> Value {
    json!({"node": {"String": {"sval": s}}})
}

#[test]
fn rules_with_names_read_like_the_json_walk() {
    let star = || json!({"node": {"AStar": {}}});
    assert!(same(&json!({"FuncCall": {"funcname": [name("s"), name("f")]}})).is_some());
    assert_eq!(
        same(&json!({"FuncCall": {"funcname": [name("f"), star()]}})),
        None
    );
    assert_eq!(
        same(&json!({"FuncCall": {"funcname": [name("a"), name("b"), name("c"), name("d")]}})),
        None
    );
    assert_eq!(
        ops(same(&json!({"AExpr": {"name": [name("BETWEEN")]}}))),
        [pair("", ">="), pair("", "<=")]
    );
    assert_eq!(
        ops(same(
            &json!({"SubLink": {"oper_name": [name("s"), name("<")]}})
        )),
        [pair("s", "<")]
    );
    assert_eq!(
        ops(same(&json!({"SortBy": {"use_op": [name("<")]}}))),
        [pair("", "<")]
    );
    let typed = same(
        &json!({"a": {"type_name": [name("x")]}, "TypeName": {"names": [name("s"), name("t")]}}),
    );
    assert_eq!(typed.expect("readable").0.types, [pair("s", "t")]);
    let attrs = same(
        &json!({"ColumnRef": {"fields": [name("t"), name("a"), star()]}, "AIndirection": {"indirection": [star(), name("h")]}}),
    );
    assert_eq!(attrs.expect("readable").0.attrs, ["a", "h"]);
    let odd_items = json!({"FuncCall": {"funcname": [{"node": {"String": {"sval": 1}}}, {"node": {"String": null}}, {"x": 1}]}});
    assert_eq!(same(&odd_items), None);
}

#[test]
fn rule_order_and_nesting_match_the_json_walk() {
    let tree = json!([
        {"RangeVar": {"schemaname": "", "relname": "b"}},
        {"FuncCall": {"funcname": [name("f")], "args": [{"node": {"FuncCall": {"funcname": [name("g")]}}}]},
         "RangeVar": {"schemaname": "s", "relname": "a"}},
        {"x": {"y": [{"AExpr": {"name": [name("<")], "lexpr": {"AExpr": {"name": [name(">")]}}}}]}}
    ]);
    let (reach, _) = same(&tree).expect("readable");
    assert_eq!(reach.funcs, [pair("", "f"), pair("", "g")]);
    assert_eq!(reach.rels, [pair("", "b"), pair("s", "a")]);
    assert_eq!(reach.ops, [pair("", "<"), pair("", ">")]);
}

#[test]
fn protobuf_names_read_like_their_json_copies() {
    let node = |n: N| pb::Node { node: Some(n) };
    let names = |parts: &[&str]| {
        parts
            .iter()
            .map(|p| {
                node(N::String(pb::String {
                    sval: (*p).to_owned(),
                }))
            })
            .collect::<Vec<_>>()
    };
    let cast = node(N::TypeCast(Box::new(pb::TypeCast {
        type_name: Some(pb::TypeName {
            names: names(&["c", "s", "t"]),
            ..Default::default()
        }),
        ..Default::default()
    })));
    assert_eq!(same(&cast).expect("readable").0.types, [pair("s", "t")]);
}

/// Prints the streaming walk's stack bytes per nesting level; run by hand in debug and release.
#[test]
#[ignore = "measurement: stack per nesting level of the streaming walk"]
fn streaming_walk_stack_per_level() {
    use crate::parse_stack::{PG_SHAPES, nesting::nest, refused_by_c, with_pg_tree};
    fn used(parsed: &pg_query::ParseResult) -> usize {
        let base = 0u8;
        let top = std::ptr::addr_of!(base) as usize;
        super::walker::probe::reset();
        std::hint::black_box(reach_of(&parsed.protobuf));
        top - super::walker::probe::lowest()
    }
    for shape in PG_SHAPES {
        let (low, high) = (nest(shape, 40), nest(shape, 120));
        if refused_by_c(&high) {
            println!("{:>24} refused at 120", shape.1);
            continue;
        }
        let a = with_pg_tree(&low, used).expect("read");
        let b = with_pg_tree(&high, used).expect("read");
        println!("{:>24} {} B/level", shape.1, b.saturating_sub(a) / 80);
    }
}
