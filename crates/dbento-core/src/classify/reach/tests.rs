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
    // The walk's order is the parser's, so each list is compared sorted.
    let sorted = |mut v: Vec<(String, String)>| {
        v.sort();
        v
    };
    assert_eq!(sorted(r.funcs), [pair("", "count"), pair("s", "f")]);
    assert_eq!(
        sorted(r.ops),
        [pair("", "<="), pair("", "="), pair("", ">=")]
    );
    assert_eq!(sorted(r.rels), [pair("", "u"), pair("public", "t")]);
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
    let mut ops = r.ops;
    ops.sort();
    assert_eq!(
        ops,
        [pair("", "<"), pair("", "="), pair("", "="), pair("", "=")]
    );
    let mut attrs = r.attrs;
    attrs.sort();
    assert_eq!(attrs, ["a", "a", "h"]);
}
