//! The SQL a sorted continuation adds: one predicate per NULL placement, a tiebreak that
//! follows the sort, and cursors that do not fit the browse refused.
use super::sorted::{
    MYSQL_CONVERT_KEYABLE, MYSQL_DOUBLE_KEYABLE, MYSQL_TUPLES, PG_USER_TYPES_KEYABLE, TupleForm,
    number_ok, tuple_cmp,
};
use super::{
    Browse, BrowseError, Keyset, Sort, SortValue, browse_count_sql, browse_sql, check_filter,
    key_filter, keyset_fits, keyset_refusal,
};
use crate::CellRef;
use crate::classify::mysql_steady;
use crate::format::closes_unopened;
use crate::rowedit::{EditColumn, EditTarget};
use crate::{ColumnMeta, Engine, RelationRef};

fn col(name: &str, ty: &str, nullable: bool) -> EditColumn {
    EditColumn::new(
        ColumnMeta::new(name, ty, nullable, None, None),
        ty.to_owned(),
        true,
    )
}
fn target(
    engine: Engine,
    schema: &str,
    columns: Vec<EditColumn>,
    identity: &[&str],
    locators: &[&str],
) -> EditTarget {
    let names = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    EditTarget::new(
        RelationRef::new(schema, "t"),
        engine,
        columns,
        names(identity),
        names(locators),
        false,
    )
}
fn pg() -> EditTarget {
    target(
        Engine::Postgres,
        "public",
        vec![
            col("id", "pg_catalog.int4", false),
            col("title", "pg_catalog.text", true),
            col("code", "pg_catalog.int4", false),
            col("score", "pg_catalog.float8", true),
            col("mood", "public.mood", true),
        ],
        &["id"],
        &[],
    )
}
fn pg_pair() -> EditTarget {
    target(
        Engine::Postgres,
        "public",
        vec![
            col("a", "pg_catalog.text", false),
            col("b", "pg_catalog.int4", false),
            col("n", "pg_catalog.text", true),
        ],
        &["a", "b"],
        &[],
    )
}
fn lite() -> EditTarget {
    target(
        Engine::Sqlite,
        "main",
        vec![
            col("id", "INTEGER", false),
            col("title", "TEXT", true),
            col("pic", "BLOB", true),
            col("loose", "", true),
        ],
        &["id"],
        &[],
    )
}
fn lite_plain() -> EditTarget {
    target(
        Engine::Sqlite,
        "main",
        vec![col("a", "", true), col("b", "", true)],
        &["rowid"],
        &["rowid"],
    )
}
fn my() -> EditTarget {
    target(
        Engine::Mysql,
        "shop",
        vec![
            col("id", "int", false),
            col("title", "varchar(20)", true),
            col("f", "float", true),
            col("d", "double", true),
            col("e", "enum('a','b')", true),
            col("j", "json", true),
            col("s", "set('x')", true),
            col("bits", "bit(8)", true),
            col("g", "geometry", true),
            col("vb", "varbinary(8)", true),
            col("dec", "decimal(10,2)", true),
            col("c", "char(3)", false),
        ],
        &["id"],
        &[],
    )
}
fn txt(s: &str) -> SortValue {
    SortValue::Text(s.to_owned())
}
fn num(s: &str) -> SortValue {
    SortValue::Number(s.to_owned())
}
/// A browse sorted on `column`, continued after `value` and `key`.
fn after(column: &str, descending: bool, value: SortValue, key: &[(&str, SortValue)]) -> Browse {
    let key = key
        .iter()
        .map(|(c, v)| ((*c).to_owned(), v.clone()))
        .collect();
    Browse::new(None, Some(Sort::new(column, descending))).with_after(Keyset::sorted(value, key))
}
fn sql(t: &EditTarget, b: &Browse) -> String {
    browse_sql(t, b).unwrap()
}

#[test]
fn postgres_puts_nulls_after_ascending_and_before_descending() {
    let t = pg();
    let id = [("id", txt("7"))];
    assert_eq!(
        sql(&t, &after("title", false, txt("bob"), &id)),
        "SELECT *\nFROM public.t\nWHERE ((title, id) > ('bob', '7') OR title IS NULL)\nORDER BY title ASC, id ASC"
    );
    assert_eq!(
        sql(&t, &after("title", true, txt("bob"), &id)),
        "SELECT *\nFROM public.t\nWHERE ((title, id) < ('bob', '7'))\nORDER BY title DESC, id DESC"
    );
    assert_eq!(
        sql(&t, &after("title", false, SortValue::Null, &id)),
        "SELECT *\nFROM public.t\nWHERE (title IS NULL AND (id) > ('7'))\nORDER BY title ASC, id ASC"
    );
    assert_eq!(
        sql(&t, &after("title", true, SortValue::Null, &id)),
        "SELECT *\nFROM public.t\nWHERE ((title IS NULL AND (id) < ('7')) OR title IS NOT NULL)\nORDER BY title DESC, id DESC"
    );
}

#[test]
fn sqlite_puts_nulls_before_ascending_and_after_descending() {
    let t = lite();
    let id = [("id", num("7"))];
    assert_eq!(
        sql(&t, &after("title", false, txt("bob"), &id)),
        "SELECT *\nFROM main.t\nWHERE ((title, id) > ('bob', 7))\nORDER BY title ASC, id ASC"
    );
    assert_eq!(
        sql(&t, &after("title", true, txt("bob"), &id)),
        "SELECT *\nFROM main.t\nWHERE ((title, id) < ('bob', 7) OR title IS NULL)\nORDER BY title DESC, id DESC"
    );
    assert_eq!(
        sql(&t, &after("title", false, SortValue::Null, &id)),
        "SELECT *\nFROM main.t\nWHERE ((title IS NULL AND (id) > (7)) OR title IS NOT NULL)\nORDER BY title ASC, id ASC"
    );
    assert_eq!(
        sql(&t, &after("title", true, SortValue::Null, &id)),
        "SELECT *\nFROM main.t\nWHERE (title IS NULL AND (id) < (7))\nORDER BY title DESC, id DESC"
    );
    assert_eq!(
        sql(&t, &after("loose", false, num("-2.5e3"), &id)),
        "SELECT *\nFROM main.t\nWHERE ((loose, id) > (-2.5e3, 7))\nORDER BY loose ASC, id ASC"
    );
}

#[test]
fn mysql_follows_the_measured_tuple_form() {
    let t = my();
    let id = [("id", num("7"))];
    let (asc, desc, null_asc, null_desc) = match MYSQL_TUPLES {
        TupleForm::Row => (
            "((`title`, `id`) > ('bob', 7))",
            "((`title`, `id`) < ('bob', 7) OR `title` IS NULL)",
            "((`title` IS NULL AND (`id`) > (7)) OR `title` IS NOT NULL)",
            "(`title` IS NULL AND (`id`) < (7))",
        ),
        TupleForm::Expanded => (
            "((`title` > 'bob' OR (`title` = 'bob' AND `id` > 7)))",
            "((`title` < 'bob' OR (`title` = 'bob' AND `id` < 7)) OR `title` IS NULL)",
            "((`title` IS NULL AND (`id` > 7)) OR `title` IS NOT NULL)",
            "(`title` IS NULL AND (`id` < 7))",
        ),
    };
    let want = |cond: &str, dir: &str| {
        format!("SELECT *\nFROM `shop`.`t`\nWHERE {cond}\nORDER BY `title` {dir}, `id` {dir}")
    };
    assert_eq!(
        sql(&t, &after("title", false, txt("bob"), &id)),
        want(asc, "ASC")
    );
    assert_eq!(
        sql(&t, &after("title", true, txt("bob"), &id)),
        want(desc, "DESC")
    );
    assert_eq!(
        sql(&t, &after("title", false, SortValue::Null, &id)),
        want(null_asc, "ASC")
    );
    assert_eq!(
        sql(&t, &after("title", true, SortValue::Null, &id)),
        want(null_desc, "DESC")
    );
}

#[test]
fn a_sort_on_the_only_key_column_compares_that_column_alone() {
    let k = |v: &str| [("id", num(v))];
    assert_eq!(
        sql(&lite(), &after("id", false, num("7"), &k("7"))),
        "SELECT *\nFROM main.t\nWHERE (id > 7)\nORDER BY id ASC"
    );
    assert_eq!(
        sql(&lite(), &after("id", true, num("7"), &k("7"))),
        "SELECT *\nFROM main.t\nWHERE (id < 7)\nORDER BY id DESC"
    );
    assert_eq!(
        sql(
            &lite_plain(),
            &after("rowid", true, num("9"), &[("rowid", num("9"))])
        ),
        "SELECT rowid, *\nFROM main.t\nWHERE (rowid < 9)\nORDER BY rowid DESC"
    );
    assert_eq!(
        sql(&my(), &after("id", false, num("7"), &k("7"))),
        "SELECT *\nFROM `shop`.`t`\nWHERE (`id` > 7)\nORDER BY `id` ASC"
    );
}

#[test]
fn not_null_columns_and_locators_page_on_the_bare_row_value() {
    let t = pg();
    assert_eq!(
        sql(&t, &after("code", false, txt("3"), &[("id", txt("7"))])),
        "SELECT *\nFROM public.t\nWHERE ((code, id) > ('3', '7'))\nORDER BY code ASC, id ASC"
    );
    assert_eq!(
        browse_sql(
            &t,
            &after("code", false, SortValue::Null, &[("id", txt("7"))])
        ),
        Err(BrowseError::Keyset)
    );
    assert_eq!(
        sql(
            &lite_plain(),
            &after("a", false, num("3"), &[("rowid", num("9"))])
        ),
        "SELECT rowid, *\nFROM main.t\nWHERE ((a, rowid) > (3, 9))\nORDER BY a ASC, rowid ASC"
    );
}

#[test]
fn a_composite_key_breaks_ties_in_key_order_and_the_sort_direction() {
    let t = pg_pair();
    let key = [("a", txt("x")), ("b", txt("1"))];
    assert_eq!(
        sql(&t, &after("n", false, txt("p"), &key)),
        "SELECT *\nFROM public.t\nWHERE ((n, a, b) > ('p', 'x', '1') OR n IS NULL)\nORDER BY n ASC, a ASC, b ASC"
    );
    assert_eq!(
        sql(&t, &after("b", true, txt("1"), &key)),
        "SELECT *\nFROM public.t\nWHERE ((b, a) < ('1', 'x'))\nORDER BY b DESC, a DESC"
    );
    assert_eq!(
        sql(&t, &Browse::new(None, Some(Sort::new("n", true)))),
        "SELECT *\nFROM public.t\nORDER BY n DESC, a DESC, b DESC"
    );
}

#[test]
fn tuples_render_as_a_row_value_or_an_expanded_or() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    let (cols, vals) = (s(&["a", "b", "c"]), s(&["1", "2", "3"]));
    assert_eq!(
        tuple_cmp(TupleForm::Row, &cols, &vals, ">"),
        "(a, b, c) > (1, 2, 3)"
    );
    assert_eq!(
        tuple_cmp(TupleForm::Expanded, &cols, &vals, ">"),
        "(a > 1 OR (a = 1 AND (b > 2 OR (b = 2 AND c > 3))))"
    );
    assert_eq!(
        tuple_cmp(TupleForm::Row, &s(&["a"]), &s(&["1"]), "<"),
        "(a) < (1)"
    );
    assert_eq!(
        tuple_cmp(TupleForm::Expanded, &s(&["a"]), &s(&["1"]), "<"),
        "(a < 1)"
    );
}

fn pg_ctid() -> EditTarget {
    target(
        Engine::Postgres,
        "public",
        vec![col("a", "pg_catalog.int4", true)],
        &["ctid", "xmin"],
        &["ctid", "xmin"],
    )
}

#[test]
fn the_cursor_follows_the_filter_and_unsorted_browses_keep_their_keyset() {
    let t = pg();
    let filtered =
        Browse::new(Some("qty > 1".to_owned()), Some(Sort::new("title", false))).with_after(
            Keyset::sorted(txt("bob"), vec![("id".to_owned(), txt("7"))]),
        );
    assert_eq!(
        sql(&t, &filtered),
        "SELECT *\nFROM public.t\nWHERE (\nqty > 1\n)\nAND ((title, id) > ('bob', '7') OR title IS NULL)\nORDER BY title ASC, id ASC"
    );
    let key = vec![("id".to_owned(), txt("7"))];
    assert_eq!(
        sql(&t, &Browse::default().with_after(Keyset::new(key))),
        "SELECT *\nFROM public.t\nWHERE (id) > ('7')\nORDER BY id ASC"
    );
    assert_eq!(
        sql(&t, &Browse::default()),
        "SELECT *\nFROM public.t\nORDER BY id ASC"
    );
}

#[test]
fn a_cursor_that_does_not_fit_the_browse_is_malformed() {
    let t = pg();
    let unsorted = Keyset::new(vec![("id".to_owned(), txt("7"))]);
    let cases = [
        Browse::new(None, Some(Sort::new("title", false))).with_after(unsorted),
        Browse::default().with_after(Keyset::sorted(
            txt("bob"),
            vec![("id".to_owned(), txt("7"))],
        )),
        after("title", false, txt("bob"), &[("title", txt("7"))]),
        after("title", false, txt("bob"), &[]),
        after("title", false, txt("bob"), &[("id", SortValue::Null)]),
    ];
    for b in cases {
        assert_eq!(browse_sql(&t, &b), Err(BrowseError::Keyset), "{b:?}");
    }
    let ctid = [("ctid", txt("(0,1)")), ("xmin", txt("5"))];
    assert_eq!(
        browse_sql(&pg_ctid(), &after("a", false, txt("1"), &ctid)),
        Err(BrowseError::Keyset)
    );
}

#[test]
fn sort_values_are_quoted_and_numbers_must_be_numbers() {
    let t = pg();
    let id = [("id", txt("7"))];
    assert_eq!(
        sql(&t, &after("title", true, txt("x'); DROP TABLE t; --"), &id)),
        "SELECT *\nFROM public.t\nWHERE ((title, id) < ('x''); DROP TABLE t; --', '7'))\nORDER BY title DESC, id DESC"
    );
    assert_eq!(
        sql(&t, &after("title", true, txt("a\\b"), &id)),
        "SELECT *\nFROM public.t\nWHERE ((title, id) < (E'a\\\\b', '7'))\nORDER BY title DESC, id DESC"
    );
    let l = lite();
    for bad in [
        "inf",
        "NaN",
        "-inf",
        "1 OR 1=1",
        "0x10",
        "",
        "+1",
        "1.",
        ".5",
        "1e",
        "1e+",
        "--1",
        "1)",
        "-",
        "  1",
        "1;DROP",
        "\u{0661}\u{0662}",
    ] {
        assert_eq!(
            browse_sql(&l, &after("loose", false, num(bad), &[("id", num("7"))])),
            Err(BrowseError::Unkeyable {
                column: "loose".into()
            }),
            "{bad:?}"
        );
        assert_eq!(
            browse_sql(&l, &after("title", false, txt("t"), &[("id", num(bad))])),
            Err(BrowseError::Unkeyable {
                column: "id".into()
            }),
            "{bad:?}"
        );
    }
    for good in [
        "0",
        "-12",
        "3.5",
        "1e300",
        "1E-7",
        "-0.0",
        "2.5e+3",
        "1e+5",
        "18446744073709551615",
    ] {
        assert!(number_ok(good), "{good}");
    }
    assert_eq!(
        browse_sql(&t, &after("title", false, txt(&"a".repeat(8_193)), &id)),
        Err(BrowseError::Unkeyable {
            column: "title".into()
        })
    );
    assert!(browse_sql(&t, &after("title", false, txt(&"a".repeat(8_000)), &id)).is_ok());
}

#[test]
fn a_cell_becomes_a_sort_value_typed_as_stored() {
    assert_eq!(SortValue::from_cell(CellRef::Text("5"), true), num("5"));
    assert_eq!(SortValue::from_cell(CellRef::Text("5"), false), txt("5"));
    assert_eq!(SortValue::from_cell(CellRef::Null, true), SortValue::Null);
    assert_eq!(
        SortValue::from_cell(CellRef::Bytes(&[1, 2]), false),
        SortValue::Bytes(vec![1, 2])
    );
}

#[test]
fn a_key_out_of_identity_order_is_malformed() {
    let key = [("b", txt("1")), ("a", txt("x"))];
    assert_eq!(
        browse_sql(&pg_pair(), &after("n", false, txt("p"), &key)),
        Err(BrowseError::Keyset)
    );
}

#[test]
fn an_engine_whose_null_placement_is_unknown_refuses_the_sorted_cursor() {
    let t = target(
        Engine::Duckdb,
        "main",
        vec![col("id", "INTEGER", false), col("title", "VARCHAR", true)],
        &["id"],
        &[],
    );
    assert!(browse_sql(&t, &Browse::new(None, Some(Sort::new("title", false)))).is_ok());
    assert_eq!(
        browse_sql(&t, &after("title", false, txt("bob"), &[("id", num("7"))])),
        Err(BrowseError::Keyset)
    );
}

fn lite_blob_key() -> EditTarget {
    target(
        Engine::Sqlite,
        "main",
        vec![col("k", "BLOB", false), col("v", "TEXT", true)],
        &["k"],
        &[],
    )
}

fn unkeyable(column: &str) -> BrowseError {
    BrowseError::Unkeyable {
        column: column.to_owned(),
    }
}

#[test]
fn keyset_refusal_names_the_column_that_cannot_page_by_key() {
    let t = pg();
    assert_eq!(keyset_refusal(&t, "title"), None);
    assert_eq!(
        keyset_refusal(&t, "score"),
        Some(unkeyable("score")),
        "no pinned float digits"
    );
    assert_eq!(
        keyset_refusal(
            &t.clone().with_pins(&[("extra_float_digits", "1")]),
            "score"
        ),
        None
    );
    assert_eq!(
        keyset_refusal(
            &t.clone().with_pins(&[("extra_float_digits", "0")]),
            "score"
        ),
        Some(unkeyable("score"))
    );
    let mood = if PG_USER_TYPES_KEYABLE {
        None
    } else {
        Some(unkeyable("mood"))
    };
    assert_eq!(keyset_refusal(&t, "mood"), mood);
    assert_eq!(
        keyset_refusal(&t, "nope"),
        Some(BrowseError::UnknownSort {
            column: "nope".into()
        })
    );
    assert_eq!(keyset_refusal(&pg_ctid(), "a"), Some(BrowseError::Keyset));
    assert_eq!(keyset_refusal(&lite(), "pic"), Some(unkeyable("pic")));
    assert_eq!(keyset_refusal(&lite(), "loose"), None);
    assert_eq!(keyset_refusal(&lite_plain(), "rowid"), None);
    assert_eq!(
        keyset_refusal(&lite_blob_key(), "v"),
        Some(unkeyable("k")),
        "a key part is compared like the sort value"
    );
    let m = my();
    for c in ["f", "e", "j", "s", "bits", "g"] {
        assert_eq!(keyset_refusal(&m, c), Some(unkeyable(c)), "{c}");
    }
    for c in ["id", "title", "vb", "dec", "c"] {
        assert_eq!(keyset_refusal(&m, c), None, "{c}");
    }
    let d = if MYSQL_DOUBLE_KEYABLE {
        None
    } else {
        Some(unkeyable("d"))
    };
    assert_eq!(keyset_refusal(&m, "d"), d);
}

#[test]
fn keyset_fits_agrees_with_browse_sql() {
    let (t, l) = (pg(), lite());
    let cases = [
        (
            t.clone(),
            after("title", false, txt("bob"), &[("id", txt("7"))]),
        ),
        (
            t.clone(),
            after("title", false, txt("bob"), &[("id", SortValue::Null)]),
        ),
        (
            t.clone(),
            after("score", false, txt("0.1"), &[("id", txt("7"))]),
        ),
        (
            l.clone(),
            after("loose", false, num("inf"), &[("id", num("7"))]),
        ),
        (
            l.clone(),
            after(
                "loose",
                false,
                SortValue::Bytes(vec![0]),
                &[("id", num("7"))],
            ),
        ),
        (l.clone(), after("id", true, num("7"), &[("id", num("7"))])),
        (t.clone(), Browse::default()),
    ];
    for (target, b) in cases {
        assert_eq!(
            keyset_fits(&target, &b),
            browse_sql(&target, &b).map(drop),
            "{b:?}"
        );
    }
}

#[test]
fn values_the_engine_would_compare_differently_are_refused() {
    let l = lite();
    let lid = [("id", num("7"))];
    assert_eq!(
        browse_sql(
            &l,
            &after("loose", false, SortValue::Bytes(vec![0xff]), &lid)
        ),
        Err(unkeyable("loose"))
    );
    assert_eq!(
        browse_sql(&l, &after("pic", false, SortValue::Bytes(vec![1]), &lid)),
        Err(unkeyable("pic"))
    );
    let m = my();
    let id = [("id", num("7"))];
    assert_eq!(
        browse_sql(
            &m,
            &after("title", false, SortValue::Bytes(vec![0xff]), &id)
        ),
        Err(unkeyable("title"))
    );
    let vb = match MYSQL_TUPLES {
        TupleForm::Row => "((`vb`, `id`) > (X'00ff', 7))",
        TupleForm::Expanded => "((`vb` > X'00ff' OR (`vb` = X'00ff' AND `id` > 7)))",
    };
    assert_eq!(
        sql(
            &m,
            &after("vb", false, SortValue::Bytes(vec![0x00, 0xff]), &id)
        ),
        format!("SELECT *\nFROM `shop`.`t`\nWHERE {vb}\nORDER BY `vb` ASC, `id` ASC")
    );
    let slash = browse_sql(&m, &after("title", false, txt("a\\b"), &id));
    if MYSQL_CONVERT_KEYABLE {
        assert!(slash.unwrap().contains("_utf8mb4 X'615c62'"));
    } else {
        assert_eq!(slash, Err(unkeyable("title")));
    }
    assert_eq!(
        browse_sql(&m, &after("f", false, num("1.5"), &id)),
        Err(unkeyable("f"))
    );
    assert_eq!(
        browse_sql(
            &pg(),
            &after("score", false, txt("0.1"), &[("id", txt("7"))])
        ),
        Err(unkeyable("score"))
    );
}

/// A target on `engine` keyed by every one of `keys`, each a column of the paired type.
fn keyed(engine: Engine, schema: &str, keys: &[(&str, &str)]) -> EditTarget {
    let columns = keys.iter().map(|(n, ty)| col(n, ty, false)).collect();
    let names: Vec<&str> = keys.iter().map(|(n, _)| *n).collect();
    target(engine, schema, columns, &names, &[])
}
/// The unsorted browse of `t` past the key `values`, paired with its identity.
fn unsorted(t: &EditTarget, values: &[SortValue]) -> Browse {
    let key = t
        .identity()
        .iter()
        .cloned()
        .zip(values.iter().cloned())
        .collect();
    Browse::default().with_after(Keyset::new(key))
}
/// Its SQL, every value delivered as text.
fn unsorted_after(t: &EditTarget, values: &[&str]) -> Result<String, BrowseError> {
    let values: Vec<SortValue> = values.iter().map(|v| txt(v)).collect();
    browse_sql(t, &unsorted(t, &values))
}

#[test]
fn mysql_exact_number_keys_continue_unquoted() {
    let bp = keyed(Engine::Mysql, "shop", &[("a", "bigint"), ("b", "bigint")]);
    assert_eq!(
        unsorted_after(&bp, &["9007199254740993", "-9223372036854775808"]).unwrap(),
        "SELECT *\nFROM `shop`.`t`\nWHERE (`a`, `b`) > (9007199254740993, -9223372036854775808)\nORDER BY `a` ASC, `b` ASC"
    );
    let vb = keyed(
        Engine::Mysql,
        "shop",
        &[("a", "varchar(5)"), ("b", "bigint")],
    );
    assert!(
        unsorted_after(&vb, &["y", "9007199254740994"])
            .unwrap()
            .contains("WHERE (`a`, `b`) > ('y', 9007199254740994)\n")
    );
    let cases = [
        ("decimal(30,0)", "99999999999999999999999999998"),
        ("DECIMAL(10,2)", "-12.50"),
        ("numeric(8,3)", "0.125"),
        ("bigint unsigned", "18446744073709551614"),
        ("int(10) unsigned zerofill", "0000000042"),
        ("tinyint(1)", "1"),
        ("smallint", "-3"),
        ("mediumint unsigned", "7"),
        ("integer", "8"),
    ];
    for (ty, v) in cases {
        let t = keyed(Engine::Mysql, "shop", &[("id", ty)]);
        assert!(
            unsorted_after(&t, &[v])
                .unwrap()
                .contains(&format!("WHERE (`id`) > ({v})\n")),
            "{ty}"
        );
    }
}

#[test]
fn other_keys_and_engines_keep_quoted_literals() {
    let mixed = keyed(
        Engine::Mysql,
        "shop",
        &[("d", "double"), ("y", "year"), ("v", "varchar(9)")],
    );
    assert!(
        unsorted_after(&mixed, &["2", "2024", "1 OR 1=1"])
            .unwrap()
            .contains("> ('2', '2024', '1 OR 1=1')\n")
    );
    let pg = keyed(
        Engine::Postgres,
        "public",
        &[("a", "pg_catalog.int8"), ("b", "pg_catalog.numeric")],
    );
    assert!(
        unsorted_after(&pg, &["9007199254740993", "1.5"])
            .unwrap()
            .contains("WHERE (a, b) > ('9007199254740993', '1.5')\n")
    );
    let lite = keyed(Engine::Sqlite, "main", &[("id", "INTEGER")]);
    assert!(
        unsorted_after(&lite, &["9007199254740993"])
            .unwrap()
            .contains("WHERE (id) > ('9007199254740993')\n")
    );
    let duck = keyed(Engine::Duckdb, "main", &[("id", "BIGINT")]);
    assert!(
        unsorted_after(&duck, &["9007199254740993"])
            .unwrap()
            .contains("> ('9007199254740993')\n")
    );
}

#[test]
fn a_mysql_number_key_that_is_not_a_plain_number_cannot_continue() {
    let t = keyed(
        Engine::Mysql,
        "shop",
        &[("s", "varchar(9)"), ("id", "bigint")],
    );
    let long = "9".repeat(8193);
    let hostile = [
        "1 OR 1=1", "1;", "0x1", "1e3", "", "-", "1.", ".5", "\u{0663}", "\u{ff11}", "+1", " 1",
        "1 ", "1\n", "--1", "1.2.3", &long,
    ];
    for v in hostile {
        assert_eq!(
            unsorted_after(&t, &["a", v]),
            Err(BrowseError::Keyset),
            "{v:?}"
        );
        assert_eq!(
            keyset_fits(&t, &unsorted(&t, &[txt("a"), txt(v)])),
            Err(BrowseError::Keyset),
            "{v:?}"
        );
    }
}

#[test]
fn a_sorted_sqlite_cursor_writes_only_bytes_that_must_be_a_blob() {
    let l = lite();
    let id = [("id", num("7"))];
    let loose = |v| browse_sql(&l, &after("loose", false, v, &id));
    for (bytes, hex) in [(&b"a'b"[..], "612762"), (&[0], "00"), (&[], "")] {
        assert!(
            loose(SortValue::Bytes(bytes.to_vec()))
                .unwrap()
                .contains(&format!("((loose, id) > (X'{hex}', 7))")),
            "{bytes:?}"
        );
    }
    // Text that is not UTF-8 also arrives as bytes, so these could be either class.
    for bytes in [&[0xff][..], &[b'a', 0xc3], &[0xed, 0xa0, 0x80]] {
        assert_eq!(
            loose(SortValue::Bytes(bytes.to_vec())),
            Err(unkeyable("loose")),
            "{bytes:?}"
        );
    }
    assert_eq!(
        loose(SortValue::Bytes(vec![b'a'; 4_100])),
        Err(unkeyable("loose")),
        "longer than a literal may be"
    );
}

#[test]
fn sqlite_text_holding_a_nul_is_spelled_out_up_to_a_bound() {
    let l = lite();
    let past = |t: &str| browse_sql(&l, &after("title", false, txt(t), &[("id", num("7"))]));
    let sql = past("a\0b").unwrap();
    assert!(sql.contains("('a' || char(0) || 'b')"), "{sql}");
    assert_eq!(past(&"\0".repeat(201)), Err(unkeyable("title")));
}

#[test]
fn an_unsorted_sqlite_cursor_writes_each_part_as_stored() {
    let t = keyed(Engine::Sqlite, "main", &[("a", ""), ("b", "BLOB")]);
    assert_eq!(
        browse_sql(&t, &unsorted(&t, &[num("5"), txt("5")])).unwrap(),
        "SELECT *\nFROM main.t\nWHERE (a, b) > (5, '5')\nORDER BY a ASC, b ASC"
    );
    for (value, literal) in [
        (num("-9223372036854775808"), "-9223372036854775808"),
        (num("0.30000000000000004"), "0.30000000000000004"),
        (num("1e300"), "1e300"),
        (txt("it's"), "'it''s'"),
        (txt(""), "''"),
        (SortValue::Bytes(b"a1".to_vec()), "X'6131'"),
    ] {
        assert!(
            browse_sql(&t, &unsorted(&t, &[value.clone(), num("1")]))
                .unwrap()
                .contains(&format!("(a, b) > ({literal}, 1)\n")),
            "{value:?}"
        );
    }
}

#[test]
fn keyset_fits_agrees_with_browse_sql_on_unsorted_sqlite_cursors() {
    let t = keyed(Engine::Sqlite, "main", &[("a", ""), ("b", "BLOB")]);
    let cases = [
        (num("5"), Ok(())),
        (SortValue::Bytes(vec![1]), Ok(())),
        (SortValue::Bytes(vec![0xff, 1]), Err(unkeyable("b"))),
        (num("inf"), Err(unkeyable("b"))),
        (num("-inf"), Err(unkeyable("b"))),
        (num("1 OR 1=1"), Err(unkeyable("b"))),
        (txt("a\0b"), Ok(())),
        (txt(&"\0".repeat(201)), Err(unkeyable("b"))),
        (txt(&"a".repeat(8_193)), Err(unkeyable("b"))),
        (SortValue::Null, Err(BrowseError::Keyset)),
    ];
    for (value, want) in cases {
        let b = unsorted(&t, &[num("1"), value.clone()]);
        assert_eq!(keyset_fits(&t, &b), want, "{value:?}");
        assert_eq!(browse_sql(&t, &b).map(drop), want, "{value:?}");
    }
}

#[test]
fn a_number_and_its_text_give_the_same_unsorted_sql_off_sqlite() {
    let pg = keyed(
        Engine::Postgres,
        "public",
        &[("a", "pg_catalog.int8"), ("b", "pg_catalog.text")],
    );
    let my = keyed(Engine::Mysql, "shop", &[("a", "bigint"), ("b", "double")]);
    for (t, want) in [
        (pg, "(a, b) > ('7', '1.5')"),
        (my, "(`a`, `b`) > (7, '1.5')"),
    ] {
        let text = browse_sql(&t, &unsorted(&t, &[txt("7"), txt("1.5")])).unwrap();
        assert!(text.contains(&format!("WHERE {want}\n")), "{text}");
        assert_eq!(
            browse_sql(&t, &unsorted(&t, &[num("7"), num("1.5")])).unwrap(),
            text
        );
        assert_eq!(
            browse_sql(&t, &unsorted(&t, &[num("7"), SortValue::Null])),
            Err(BrowseError::Keyset)
        );
    }
}

#[test]
fn sql_server_refuses_every_unsorted_continuation() {
    for keys in [&[("a", "bigint")][..], &[("a", "bigint"), ("b", "bigint")]] {
        let t = keyed(Engine::Mssql, "dbo", keys);
        let values = vec![num("1"); keys.len()];
        assert_eq!(
            browse_sql(&t, &unsorted(&t, &values)),
            Err(BrowseError::Unterminated),
            "{keys:?}"
        );
    }
}

/// A table keyed by `k`, whose collation is looser than the key's.
fn lite_flagged() -> EditTarget {
    target(
        Engine::Sqlite,
        "main",
        vec![
            col("k", "TEXT", true).with_key_binary(true),
            col("v", "INTEGER", true),
        ],
        &["k"],
        &[],
    )
}

#[test]
fn an_unsorted_browse_orders_and_continues_a_flagged_key_by_its_bytes() {
    let t = lite_flagged();
    assert_eq!(
        sql(&t, &Browse::default()),
        "SELECT *\nFROM main.t\nORDER BY k COLLATE BINARY ASC"
    );
    assert_eq!(
        sql(&t, &unsorted(&t, &[txt("A")])),
        "SELECT *\nFROM main.t\nWHERE (k) > ('A' COLLATE BINARY)\nORDER BY k COLLATE BINARY ASC"
    );
}

#[test]
fn an_unsorted_continuation_collates_only_the_flagged_key_literals() {
    let t = target(
        Engine::Sqlite,
        "main",
        vec![
            col("a", "", false).with_key_binary(true),
            col("b", "INTEGER", false),
        ],
        &["a", "b"],
        &[],
    );
    assert_eq!(
        sql(&t, &unsorted(&t, &[num("-5"), num("-5")])),
        "SELECT *\nFROM main.t\nWHERE (a, b) > (-5 COLLATE BINARY, -5)\nORDER BY a COLLATE BINARY ASC, b ASC"
    );
}

#[test]
fn a_flagged_key_breaks_the_ties_of_another_column_by_its_bytes() {
    let t = lite_flagged();
    let key = [("k", txt("a"))];
    assert_eq!(
        sql(&t, &after("v", false, num("1"), &key)),
        "SELECT *\nFROM main.t\nWHERE ((v, k COLLATE BINARY) > (1, 'a'))\nORDER BY v ASC, k COLLATE BINARY ASC"
    );
    assert_eq!(
        sql(&t, &after("v", true, num("1"), &key)),
        "SELECT *\nFROM main.t\nWHERE ((v, k COLLATE BINARY) < (1, 'a') OR v IS NULL)\nORDER BY v DESC, k COLLATE BINARY DESC NULLS FIRST"
    );
}

#[test]
fn a_sort_on_a_flagged_key_repeats_it_as_the_tiebreak() {
    let t = lite_flagged();
    let key = [("k", txt("a"))];
    assert_eq!(
        sql(&t, &after("k", false, txt("a"), &key)),
        "SELECT *\nFROM main.t\nWHERE ((k, k COLLATE BINARY) > ('a', 'a'))\nORDER BY k ASC, k COLLATE BINARY ASC"
    );
    assert_eq!(
        sql(&t, &after("k", true, txt("a"), &key)),
        "SELECT *\nFROM main.t\nWHERE ((k, k COLLATE BINARY) < ('a', 'a') OR k IS NULL)\nORDER BY k DESC, k COLLATE BINARY DESC NULLS FIRST"
    );
}

#[test]
fn a_sort_on_a_flagged_key_needs_that_key_in_its_cursor() {
    let t = lite_flagged();
    for key in [&[][..], &[("v", num("1"))][..]] {
        let b = after("k", false, txt("a"), key);
        assert_eq!(browse_sql(&t, &b), Err(BrowseError::Keyset), "{key:?}");
        assert_eq!(keyset_fits(&t, &b), Err(BrowseError::Keyset), "{key:?}");
    }
}

/// A SQLite table keyed by `keys`, each `(name, nullable)`, with an unkeyed column `v`.
fn lite_keyed(keys: &[(&str, bool)]) -> EditTarget {
    let mut columns: Vec<EditColumn> = keys.iter().map(|(n, null)| col(n, "TEXT", *null)).collect();
    columns.push(col("v", "INTEGER", true));
    let names: Vec<&str> = keys.iter().map(|(n, _)| *n).collect();
    target(Engine::Sqlite, "main", columns, &names, &[])
}
fn order_of(t: &EditTarget, b: &Browse) -> String {
    let sql = sql(t, b);
    sql.rsplit_once("ORDER BY ").expect("an order").1.to_owned()
}
fn sorted_on(column: &str, descending: bool) -> Browse {
    Browse::new(None, Some(Sort::new(column, descending)))
}

#[test]
fn a_descending_sqlite_tiebreak_puts_null_keys_first() {
    let t = lite_keyed(&[("k", true)]);
    assert_eq!(
        order_of(&t, &sorted_on("v", true)),
        "v DESC, k DESC NULLS FIRST, rowid DESC"
    );
    assert_eq!(
        sql(&t, &after("v", true, num("1"), &[("k", txt("a"))])),
        "SELECT *\nFROM main.t\nWHERE ((v, k) < (1, 'a') OR v IS NULL)\nORDER BY v DESC, k DESC NULLS FIRST, rowid DESC"
    );
    assert_eq!(
        order_of(&t, &sorted_on("v", false)),
        "v ASC, k ASC, rowid ASC"
    );
    assert_eq!(order_of(&t, &Browse::default()), "k ASC, rowid ASC");
    assert_eq!(order_of(&t, &sorted_on("k", true)), "k DESC, rowid DESC");
}

#[test]
fn only_the_nullable_part_of_a_composite_key_puts_nulls_first() {
    let t = lite_keyed(&[("a", false), ("b", true)]);
    assert_eq!(
        order_of(&t, &sorted_on("v", true)),
        "v DESC, a DESC, b DESC NULLS FIRST, rowid DESC"
    );
    assert_eq!(
        order_of(&t, &sorted_on("a", true)),
        "a DESC, b DESC, rowid DESC"
    );
    assert_eq!(
        order_of(&t, &sorted_on("v", false)),
        "v ASC, a ASC, b ASC, rowid ASC"
    );
}

#[test]
fn keys_that_cannot_be_null_keep_their_plain_descending_term() {
    let t = lite_keyed(&[("k", false)]);
    assert_eq!(order_of(&t, &sorted_on("v", true)), "v DESC, k DESC");
    assert_eq!(
        order_of(&lite_plain(), &sorted_on("a", true)),
        "a DESC, rowid DESC"
    );
}

#[test]
fn a_nullable_flagged_key_orders_by_its_bytes_with_nulls_first() {
    let t = lite_flagged();
    assert_eq!(
        order_of(&t, &sorted_on("v", true)),
        "v DESC, k COLLATE BINARY DESC NULLS FIRST"
    );
    assert_eq!(
        order_of(&t, &sorted_on("k", true)),
        "k DESC, k COLLATE BINARY DESC NULLS FIRST"
    );
}

#[test]
fn other_engines_never_write_nulls_first() {
    for engine in [Engine::Postgres, Engine::Mysql] {
        let t = target(
            engine,
            "s",
            vec![col("k", "text", true), col("v", "int", true)],
            &["k"],
            &[],
        );
        assert!(
            !order_of(&t, &sorted_on("v", true)).contains("NULLS"),
            "{engine:?}"
        );
    }
}

/// The wrapped continuation over `main.t` selecting `cols`, one branch per entry.
fn wrapped(cols: &str, branches: &[&str], order: &str) -> String {
    let parts: Vec<String> = branches
        .iter()
        .map(|b| format!("SELECT rowid AS __dbento_loc, *\nFROM main.t\nWHERE {b}"))
        .collect();
    format!(
        "SELECT {cols}\nFROM (\n{}\nORDER BY {order}\n)",
        parts.join("\nUNION ALL\n")
    )
}

#[test]
fn a_descending_sort_on_a_nullable_only_key_continues_into_its_nulls() {
    let t = lite_keyed(&[("k", true)]);
    let key = [("k", txt("a"))];
    assert_eq!(
        sql(&t, &after("k", true, txt("a"), &key)),
        wrapped(
            "k, v",
            &["k < 'a'", "k IS NULL"],
            "k DESC, __dbento_loc DESC"
        )
    );
    assert_eq!(
        sql(&t, &after("k", false, txt("a"), &key)),
        "SELECT *\nFROM main.t\nWHERE (k > 'a')\nORDER BY k ASC, rowid ASC"
    );
}

#[test]
fn an_unsorted_mysql_key_unlike_its_literal_cannot_continue() {
    for ty in ["enum('b','a')", "set('b','a')", "float", "json", "bit(8)"] {
        let t = keyed(Engine::Mysql, "shop", &[("id", "bigint"), ("k", ty)]);
        let b = unsorted(&t, &[num("1"), txt("b")]);
        assert_eq!(browse_sql(&t, &b), Err(unkeyable("k")), "{ty}");
        assert_eq!(keyset_fits(&t, &b), Err(unkeyable("k")), "{ty}");
    }
    let first = keyed(Engine::Mysql, "shop", &[("a", "float"), ("b", "enum('x')")]);
    assert_eq!(
        browse_sql(&first, &unsorted(&first, &[num("0.1"), txt("x")])),
        Err(unkeyable("a"))
    );
}

#[test]
fn an_unsorted_postgres_float_key_continues_only_under_the_digits_pin() {
    let t = keyed(Engine::Postgres, "public", &[("f", "pg_catalog.float8")]);
    let b = unsorted(&t, &[num("0.1")]);
    assert_eq!(browse_sql(&t, &b), Err(unkeyable("f")));
    assert_eq!(keyset_fits(&t, &b), Err(unkeyable("f")));
    let pinned = t.with_pins(&[("extra_float_digits", "3")]);
    assert!(
        browse_sql(&pinned, &b)
            .unwrap()
            .contains("WHERE (f) > ('0.1')\n")
    );
    assert_eq!(keyset_fits(&pinned, &b), Ok(()));
}

#[test]
fn unsorted_duckdb_and_sqlite_blob_keys_still_continue() {
    let duck = keyed(Engine::Duckdb, "main", &[("f", "DOUBLE")]);
    let b = unsorted(&duck, &[num("0.1")]);
    assert!(browse_sql(&duck, &b).unwrap().contains("> ('0.1')\n"));
    assert_eq!(keyset_fits(&duck, &b), Ok(()));
    let lite = lite_blob_key();
    let b = unsorted(&lite, &[SortValue::Bytes(vec![1, 2])]);
    assert!(
        browse_sql(&lite, &b)
            .unwrap()
            .contains("WHERE (k) > (X'0102')\n")
    );
    assert_eq!(keyset_fits(&lite, &b), Ok(()));
}

/// A SQLite table keyed by a nullable `k` whose columns shadow every rowid alias.
fn lite_shadowed() -> EditTarget {
    target(
        Engine::Sqlite,
        "main",
        vec![
            col("k", "TEXT", true),
            col("rowid", "TEXT", true),
            col("_rowid_", "TEXT", true),
            col("oid", "TEXT", true),
            col("v", "INTEGER", true),
        ],
        &["k"],
        &[],
    )
}

#[test]
fn postgres_and_mysql_keep_their_browse_text() {
    let key = [("k", txt("a"))];
    let pg = target(
        Engine::Postgres,
        "s",
        vec![col("k", "text", true), col("v", "int", true)],
        &["k"],
        &[],
    );
    assert_eq!(
        sql(&pg, &Browse::default()),
        "SELECT *\nFROM s.t\nORDER BY k ASC"
    );
    assert_eq!(
        sql(&pg, &sorted_on("k", true)),
        "SELECT *\nFROM s.t\nORDER BY k DESC"
    );
    assert_eq!(
        sql(&pg, &after("k", true, txt("a"), &key)),
        "SELECT *\nFROM s.t\nWHERE (k < 'a')\nORDER BY k DESC"
    );
    assert_eq!(
        sql(&pg, &after("v", true, num("1"), &key)),
        "SELECT *\nFROM s.t\nWHERE ((v, k) < (1, 'a'))\nORDER BY v DESC, k DESC"
    );
    let my = target(
        Engine::Mysql,
        "s",
        vec![col("k", "varchar(20)", true), col("v", "int", true)],
        &["k"],
        &[],
    );
    assert_eq!(
        sql(&my, &Browse::default()),
        "SELECT *\nFROM `s`.`t`\nORDER BY `k` ASC"
    );
    assert_eq!(
        sql(&my, &after("k", true, txt("a"), &key)),
        "SELECT *\nFROM `s`.`t`\nWHERE (`k` < 'a' OR `k` IS NULL)\nORDER BY `k` DESC"
    );
    assert_eq!(
        sql(&my, &after("v", true, num("1"), &key)),
        "SELECT *\nFROM `s`.`t`\nWHERE ((`v`, `k`) < (1, 'a') OR `v` IS NULL)\nORDER BY `v` DESC, `k` DESC"
    );
}

#[test]
fn sqlite_targets_outside_the_null_key_gate_keep_their_browse_text() {
    let key = [("k", txt("a"))];
    let shadowed = lite_shadowed();
    assert_eq!(
        sql(&shadowed, &Browse::default()),
        "SELECT *\nFROM main.t\nORDER BY k ASC"
    );
    assert_eq!(
        sql(&shadowed, &sorted_on("v", true)),
        "SELECT *\nFROM main.t\nORDER BY v DESC, k DESC NULLS FIRST"
    );
    assert_eq!(
        sql(&shadowed, &after("k", true, txt("a"), &key)),
        "SELECT *\nFROM main.t\nWHERE (k < 'a' OR k IS NULL)\nORDER BY k DESC"
    );
    let not_null = lite_keyed(&[("k", false)]);
    assert_eq!(
        sql(&not_null, &Browse::default()),
        "SELECT *\nFROM main.t\nORDER BY k ASC"
    );
    assert_eq!(
        sql(&not_null, &after("k", true, txt("a"), &key)),
        "SELECT *\nFROM main.t\nWHERE (k < 'a')\nORDER BY k DESC"
    );
    assert_eq!(
        sql(&not_null, &after("v", true, num("1"), &key)),
        "SELECT *\nFROM main.t\nWHERE ((v, k) < (1, 'a') OR v IS NULL)\nORDER BY v DESC, k DESC"
    );
    assert_eq!(
        sql(&lite_flagged(), &sorted_on("k", true)),
        "SELECT *\nFROM main.t\nORDER BY k DESC, k COLLATE BINARY DESC NULLS FIRST"
    );
    assert_eq!(
        sql(&lite_plain(), &sorted_on("a", true)),
        "SELECT rowid, *\nFROM main.t\nORDER BY a DESC, rowid DESC"
    );
}

/// A SQLite table keyed by a nullable `k` declared DESC, with `v`.
fn lite_desc_key() -> EditTarget {
    target(
        Engine::Sqlite,
        "main",
        vec![
            col("k", "INTEGER", true).with_key_desc(true),
            col("v", "INTEGER", true),
        ],
        &["k"],
        &[],
    )
}

#[test]
fn a_nullable_sqlite_key_breaks_ties_by_the_first_unshadowed_rowid_alias() {
    assert_eq!(lite_keyed(&[("k", true)]).row_tiebreak(), Some("rowid"));
    assert_eq!(
        lite_keyed(&[("a", false), ("b", true)]).row_tiebreak(),
        Some("rowid")
    );
    let shadow = |names: &[&str]| {
        let mut columns = vec![col("k", "TEXT", true)];
        columns.extend(names.iter().map(|n| col(n, "TEXT", true)));
        target(Engine::Sqlite, "main", columns, &["k"], &[])
    };
    assert_eq!(shadow(&["RowId"]).row_tiebreak(), Some("_rowid_"));
    assert_eq!(shadow(&["rowid", "_ROWID_"]).row_tiebreak(), Some("oid"));
    assert_eq!(shadow(&["rowid", "_rowid_", "Oid"]).row_tiebreak(), None);
    assert_eq!(lite_shadowed().row_tiebreak(), None);
}

#[test]
fn targets_outside_the_null_key_gate_have_no_rowid_tiebreak() {
    assert_eq!(lite_keyed(&[("k", false)]).row_tiebreak(), None);
    assert_eq!(
        lite_keyed(&[("a", false), ("b", false)]).row_tiebreak(),
        None
    );
    assert_eq!(lite_flagged().row_tiebreak(), None);
    let half_flagged = target(
        Engine::Sqlite,
        "main",
        vec![
            col("a", "TEXT", true),
            col("b", "TEXT", false).with_key_binary(true),
        ],
        &["a", "b"],
        &[],
    );
    assert_eq!(half_flagged.row_tiebreak(), None);
    assert_eq!(lite_plain().row_tiebreak(), None);
    assert_eq!(lite().row_tiebreak(), None);
    for engine in [Engine::Postgres, Engine::Mysql] {
        let t = target(
            engine,
            "s",
            vec![col("k", "text", true), col("v", "int", true)],
            &["k"],
            &[],
        );
        assert_eq!(t.row_tiebreak(), None, "{engine:?}");
    }
}

#[test]
fn the_rowid_term_runs_the_way_the_key_index_walks() {
    let ascending = lite_keyed(&[("k", true)]);
    assert_eq!(ascending.row_dir(true), "DESC");
    assert_eq!(ascending.row_dir(false), "ASC");
    let descending = lite_desc_key();
    assert_eq!(descending.row_dir(true), "ASC");
    assert_eq!(descending.row_dir(false), "DESC");
}

#[test]
fn every_browse_of_a_nullable_sqlite_key_ends_with_the_rowid() {
    let t = lite_keyed(&[("a", true), ("b", true)]);
    assert_eq!(order_of(&t, &Browse::default()), "a ASC, b ASC, rowid ASC");
    assert_eq!(
        order_of(&t, &sorted_on("v", true)),
        "v DESC, a DESC NULLS FIRST, b DESC NULLS FIRST, rowid DESC"
    );
    assert_eq!(
        order_of(&t, &sorted_on("b", false)),
        "b ASC, a ASC, rowid ASC"
    );
    assert_eq!(
        sql(&t, &unsorted(&t, &[txt("x"), txt("y")])),
        "SELECT *\nFROM main.t\nWHERE (a, b) > ('x', 'y')\nORDER BY a ASC, b ASC, rowid ASC"
    );
    assert_eq!(
        sql(
            &t,
            &after("a", false, txt("x"), &[("a", txt("x")), ("b", txt("y"))])
        ),
        "SELECT *\nFROM main.t\nWHERE ((a, b) > ('x', 'y'))\nORDER BY a ASC, b ASC, rowid ASC"
    );
    let d = lite_desc_key();
    assert_eq!(order_of(&d, &Browse::default()), "k ASC, rowid DESC");
    assert_eq!(
        order_of(&d, &sorted_on("v", true)),
        "v DESC, k DESC NULLS FIRST, rowid ASC"
    );
}

#[test]
fn a_descending_sort_on_a_nullable_only_key_continues_through_a_wrapped_union() {
    let t = lite_keyed(&[("k", true)]);
    assert_eq!(order_of(&t, &sorted_on("k", true)), "k DESC, rowid DESC");
    assert_eq!(
        sql(&t, &after("k", true, txt("a"), &[("k", txt("a"))])),
        wrapped(
            "k, v",
            &["k < 'a'", "k IS NULL"],
            "k DESC, __dbento_loc DESC"
        )
    );
    let d = lite_desc_key();
    assert_eq!(
        sql(&d, &after("k", true, num("5"), &[("k", num("5"))])),
        wrapped("k, v", &["k < 5", "k IS NULL"], "k DESC, __dbento_loc ASC")
    );
}

#[test]
fn a_descending_sort_on_the_leading_key_descends_level_by_level() {
    let t = lite_keyed(&[("a", true), ("b", true)]);
    let key = [("a", txt("x")), ("b", txt("y"))];
    assert_eq!(
        order_of(&t, &sorted_on("a", true)),
        "a DESC, b DESC, rowid DESC"
    );
    assert_eq!(
        sql(&t, &after("a", true, txt("x"), &key)),
        wrapped(
            "a, b, v",
            &[
                "a = 'x' AND b < 'y'",
                "a = 'x' AND b IS NULL",
                "a < 'x'",
                "a IS NULL"
            ],
            "a DESC, b DESC, __dbento_loc DESC"
        )
    );
    let t = lite_keyed(&[("a", false), ("b", true)]);
    assert_eq!(
        order_of(&t, &sorted_on("a", true)),
        "a DESC, b DESC, rowid DESC"
    );
    assert_eq!(
        sql(&t, &after("a", true, txt("x"), &key)),
        wrapped(
            "a, b, v",
            &["a = 'x' AND b < 'y'", "a = 'x' AND b IS NULL", "a < 'x'"],
            "a DESC, b DESC, __dbento_loc DESC"
        )
    );
    let t = lite_keyed(&[("a", true), ("b", true), ("c", true)]);
    let key = [("a", txt("x")), ("b", txt("y")), ("c", txt("z"))];
    assert_eq!(
        sql(&t, &after("a", true, txt("x"), &key)),
        wrapped(
            "a, b, c, v",
            &[
                "a = 'x' AND b = 'y' AND c < 'z'",
                "a = 'x' AND b = 'y' AND c IS NULL",
                "a = 'x' AND b < 'y'",
                "a = 'x' AND b IS NULL",
                "a < 'x'",
                "a IS NULL",
            ],
            "a DESC, b DESC, c DESC, __dbento_loc DESC"
        )
    );
}

#[test]
fn every_wrapped_branch_repeats_the_filter() {
    let t = lite_keyed(&[("k", true)]);
    let b = Browse::new(Some("v > 0".into()), Some(Sort::new("k", true)))
        .with_after(Keyset::sorted(txt("a"), vec![("k".into(), txt("a"))]));
    assert_eq!(
        sql(&t, &b),
        "SELECT k, v\nFROM (\nSELECT rowid AS __dbento_loc, *\nFROM main.t\nWHERE (\nv > 0\n)\nAND k < 'a'\nUNION ALL\nSELECT rowid AS __dbento_loc, *\nFROM main.t\nWHERE (\nv > 0\n)\nAND k IS NULL\nORDER BY k DESC, __dbento_loc DESC\n)"
    );
    assert_eq!(keyset_fits(&t, &b), Ok(()));
}

#[test]
fn the_wrapped_union_picks_names_no_column_uses() {
    let t = target(
        Engine::Sqlite,
        "main",
        vec![
            col("k", "TEXT", true),
            col("rowid", "TEXT", true),
            col("__DBENTO_LOC", "TEXT", true),
        ],
        &["k"],
        &[],
    );
    assert_eq!(
        sql(&t, &after("k", true, txt("a"), &[("k", txt("a"))])),
        "SELECT k, rowid, __DBENTO_LOC\nFROM (\nSELECT _rowid_ AS __dbento_loc_1, *\nFROM main.t\nWHERE k < 'a'\nUNION ALL\nSELECT _rowid_ AS __dbento_loc_1, *\nFROM main.t\nWHERE k IS NULL\nORDER BY k DESC, __dbento_loc_1 DESC\n)"
    );
}

#[test]
fn a_null_key_part_still_refuses_the_wrapped_continuation() {
    let t = lite_keyed(&[("a", true), ("b", true)]);
    let cursors = [
        (SortValue::Null, [("a", SortValue::Null), ("b", txt("y"))]),
        (txt("x"), [("a", txt("x")), ("b", SortValue::Null)]),
    ];
    for (value, key) in cursors {
        let b = after("a", true, value, &key);
        assert_eq!(browse_sql(&t, &b), Err(BrowseError::Keyset), "{key:?}");
        assert_eq!(keyset_fits(&t, &b), Err(BrowseError::Keyset), "{key:?}");
    }
}

#[test]
fn a_duckdb_filter_is_refused_only_when_duckdb_reads_it_as_open_or_as_several() {
    for open in ["a = 'x", "a = \"x", "a = `x", "a = $$x", "a = 1 /* x"] {
        let r = check_filter(Engine::Duckdb, open);
        assert_eq!(r, Err(BrowseError::Unterminated), "{open}");
    }
    let several = "true); DROP TABLE t; SELECT (1a";
    assert_eq!(
        check_filter(Engine::Duckdb, several),
        Err(BrowseError::MultipleStatements)
    );
    for one in ["`a;b` = 1", "a = 'x;' -- c", "a = 1 /* /* ; */ */"] {
        assert_eq!(check_filter(Engine::Duckdb, one), Ok(()), "{one}");
    }
}

#[test]
fn a_where_text_cannot_close_the_parentheses_around_it() {
    for engine in [
        Engine::Postgres,
        Engine::Mysql,
        Engine::Sqlite,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Libsql,
    ] {
        for (filter, closes) in [
            ("a) OR (b", true),
            (") OR (b", true),
            ("a = 1)", true),
            ("a = ')'", false),
            ("\"a)b\" = 1", false),
            ("a = 1 /* ) */", false),
            ("(a) AND (b OR (c))", false),
            ("a = 1 -- )", false),
            ("a = 1 -- )\n) OR (b", true),
        ] {
            assert_eq!(
                closes_unopened(engine, filter),
                closes,
                "{engine:?} {filter}"
            );
        }
    }
    for engine in [Engine::Sqlite, Engine::Libsql, Engine::Mssql] {
        assert!(!closes_unopened(engine, "[a)b] = 1"), "{engine:?}");
        assert!(closes_unopened(engine, "[(] = 1) OR (b"), "{engine:?}");
    }
    for engine in [
        Engine::Sqlite,
        Engine::Libsql,
        Engine::Mysql,
        Engine::Duckdb,
    ] {
        assert!(!closes_unopened(engine, "`a)b` = 1"), "{engine:?}");
        assert!(closes_unopened(engine, "`(` = 1) OR (b"), "{engine:?}");
    }
    let browse = Browse::new(Some("true) OR (true".into()), None);
    assert_eq!(browse_sql(&pg(), &browse), Err(BrowseError::Unbalanced));
    assert_eq!(
        browse_count_sql(&pg(), &browse),
        Err(BrowseError::Unbalanced)
    );
    let checked = check_filter(Engine::Postgres, "true) OR (true");
    assert_eq!(checked, Err(BrowseError::Unbalanced));
}

fn assert_closes(engine: Engine, cases: &[(&str, bool)]) {
    for (filter, closes) in cases {
        assert_eq!(
            closes_unopened(engine, filter),
            *closes,
            "{engine:?} {filter}"
        );
    }
}

#[test]
fn a_backslash_is_read_every_way_a_mysql_session_may_read_it() {
    assert_closes(
        Engine::Mysql,
        &[
            (r"a = 'it\'s (x)'", false),
            (r"a = 'x\\') OR (b = 'y'", true),
            (r"a = 'x\') OR (b = 'y'", true),
            // A backslash never escapes in a name, whatever it does in the string beside it.
            (r"`a\` = 'it\'s'", false),
            (r"`a\` = 'it\'s') OR (b", true),
            // With ANSI_QUOTES a double quote opens a name, and it ends at the next one.
            (r#""a\" = 'it\'s') OR (b"#, true),
            (r#"a = "x\" ) OR (b = "y""#, true),
            // `delimiter` is a word like any other to the server.
            ("a = 1 OR\ndelimiter = 2", false),
            ("a = 1) OR (\ndelimiter = 2", true),
            // A bracket quotes a name in MariaDB's MSSQL mode, and hides what it holds.
            ("[(] = 1) OR (b", true),
            ("[a]](] = 1) OR (b", true),
        ],
    );
}

#[test]
fn a_mysql_reading_left_open_closes_only_where_the_statement_can_end() {
    assert_closes(
        Engine::Mysql,
        &[
            (r"c <> '\'); '", true),
            (r"c <> '\')) OR (a; '", true),
            // The open string makes the server refuse these whole.
            (r"name = 'it\'s :)'", false),
            (r"c <> '\'(a); '", false),
            (r"c <> '\'; ) '", false),
            (r"c <> '\'/* ); '", false),
            // So does a comment, even one that a server runs what it holds of.
            (r"c <> '\'/*! ); '", false),
            (r"c <> '\')/*M!100100 ; '", false),
        ],
    );
    let browse = Browse::new(Some(r"c <> '\'); '".into()), None);
    let my = target(
        Engine::Mysql,
        "s",
        vec![col("c", "varchar(20)", true)],
        &[],
        &[],
    );
    assert_eq!(browse_sql(&my, &browse), Err(BrowseError::Unbalanced));
}

#[test]
fn a_mysql_comment_that_may_run_must_be_balanced_by_itself() {
    assert_closes(
        Engine::Mysql,
        &[
            ("a /*!50000 ) OR (b */", true),
            ("a /*! AND (b) */", false),
            ("a /*!50000 AND b = ')' */", false),
            ("a /* plain */ /*M! ) OR (b */", true),
            ("a /*M!100100 AND (b) */", false),
            ("a /*!*/", false),
            // Skipped by a server older than the version, run by a newer one.
            ("a /*!99999 ( */ ) OR (b", true),
            ("(a /*!99999 ) */", true),
            // A line comment hides the end of the comment that runs.
            ("a /*! -- */ ( \n */ ) OR (b", true),
            ("a /*! # */ ( \n */ ) OR (b", true),
            ("a /*! # note\n AND (b) */", false),
            // So does a quote.
            ("a /*! = '*/ ( /*' */ ) OR (b", true),
            // One comment nested in it is counted by a server that skips it.
            ("a /*! /* b */ c */", true),
            ("a /*!99999 '/*' */ ( /* */ ) OR (b", true),
            ("a /*! + 1 /*/ ( /* */ ) OR (b */", true),
            // An optimizer hint is read by a scanner of its own.
            ("a IN (SELECT /*+ BKA(t) */ b FROM t)", false),
            ("a IN (SELECT /*+ \"*/ ( \" */ 1) ) OR (b /* \" */", true),
            // Without backslash escapes the comment ends later than it seems to, and only the text
            // past its seeming end leaves a quote open.
            ("a /*! + 'x\\'' */ + ' */ ) OR (b = \"\\'\" /* ' */", true),
            // A plain comment is never code.
            ("a /* it's ( */", false),
            ("a /* ( */ ) OR (b", true),
        ],
    );
}

#[test]
fn a_postgres_text_is_read_with_backslash_escapes_on_and_off() {
    assert_closes(
        Engine::Postgres,
        &[
            (r"a = E'it\'s )'", false),
            (r"a = E'it\'s') OR (b", true),
            ("a = $$)$$ AND b = $q$ ) $$ $q$", false),
            ("a = $$($$) OR (b", true),
            (r"a = 'x\' ) OR (b = 'y'", true),
            (r"a = 'x\\' AND (b)", false),
            (r"a = 'x\') OR (b = 'y'", true),
            // A string goes on after a line break, and keeps the escapes it opened with.
            ("a = E'a'\n'\\'' ) OR (b = E'\\''", true),
            ("a = E'a'\n'\\')' ", false),
        ],
    );
}

#[test]
fn duckdb_and_sqlite_texts_are_read_by_their_own_rules() {
    assert_closes(
        Engine::Duckdb,
        &[
            ("a = $$)$$", false),
            (r"a = E'it\'s )'", false),
            ("a = 'x\\' ) OR (b = 'y'", true),
            // Unlike on Postgres, a string on the next line does not keep the escapes.
            ("a = E'a'\n'\\'' ) OR (b = E'\\''", false),
            ("a = E'a'\n'\\') OR (b", true),
        ],
    );
    for engine in [Engine::Sqlite, Engine::Libsql] {
        assert_closes(
            engine,
            &[
                (r"a = 'x\' AND (b)", false),
                (r"a = 'x\') OR (b", true),
                // The parentheses after a named parameter belong to its name, up to the first
                // closing one.
                ("a = $p(x)", false),
                ("a = $p(() ) OR (b", true),
                ("a = :p::q(() ) OR (b", true),
                ("a = @p(() ) OR (b", true),
                ("a = 1+#p(() ) OR (b", true),
                ("a = ?1 AND (b)", false),
            ],
        );
    }
}

#[test]
fn a_filter_is_refused_when_only_its_next_copy_closes_what_it_opens() {
    // The wrapped union writes the filter twice, so a quote one copy opens ends in the other.
    let t = lite_desc_key();
    let next = after("k", true, num("5"), &[("k", num("5"))]);
    assert_eq!(sql(&t, &next).matches("UNION ALL").count(), 1);
    for filter in [
        "k > 5) OR (v = '",
        "k > 5) OR (v = \"",
        "k > 5) OR (v = `",
        "k > 5) OR ('*/' /*'",
        "k > 5) OR (\"*/\" /*\"",
        "k > 5) OR (v = ']' + ['",
    ] {
        let browse = Browse {
            filter: Some(filter.to_owned()),
            ..next.clone()
        };
        assert_eq!(
            browse_sql(&t, &browse),
            Err(BrowseError::Unterminated),
            "{filter}"
        );
    }
}

#[test]
fn a_filter_the_engine_would_stop_reading_is_refused() {
    let refused = |t: &EditTarget, filter: &str| {
        let engine = t.engine();
        let browse = Browse::new(Some(filter.to_owned()), None);
        let want = Err(BrowseError::Unterminated);
        assert_eq!(check_filter(engine, filter), want, "{engine:?} {filter:?}");
        assert_eq!(
            browse_sql(t, &browse).map(drop),
            want,
            "{engine:?} {filter:?}"
        );
        assert_eq!(
            browse_count_sql(t, &browse).map(drop),
            want,
            "{engine:?} {filter:?}"
        );
    };
    let on = |engine| target(engine, "main", vec![col("id", "int", false)], &["id"], &[]);
    for engine in [
        Engine::Postgres,
        Engine::Mysql,
        Engine::Sqlite,
        Engine::Libsql,
        Engine::Duckdb,
    ] {
        for filter in ["id > 5) \0 (", "id > 5 -- \0", "id = 'a\0b'"] {
            refused(&on(engine), filter);
        }
    }
    // SQLite cannot read a parameter whose suffix never ends, and neither can the check.
    for engine in [Engine::Sqlite, Engine::Libsql] {
        for filter in ["id > 5) \0 $a(", "id > $a(", "id > $a(b c)"] {
            refused(&on(engine), filter);
        }
    }
}

#[test]
fn a_mysql_filter_by_a_text_with_a_nul_is_accepted() {
    for (text, hex) in [("a\0b", "610062"), ("a\0\\b", "61005c62")] {
        let filter = key_filter(Engine::Mysql, &[("title".to_owned(), txt(text))]).unwrap();
        assert_eq!(filter, format!("`title` = _utf8mb4 X'{hex}'"));
        assert_eq!(check_filter(Engine::Mysql, &filter), Ok(()), "{filter}");
    }
    // A sorted cursor pages past a NUL, and still refuses a backslash.
    let next = |value| {
        browse_sql(
            &my(),
            &after("title", false, txt(value), &[("id", num("1"))]),
        )
    };
    assert!(next("a\0b").unwrap().contains("_utf8mb4 X'610062'"));
    assert_eq!(next("a\0\\b"), Err(unkeyable("title")));
}

/// The steady check counts SELECTs and calls, which is enough only while no filter reaches past
/// its parentheses to add a table of its own.
#[test]
fn a_mysql_browse_is_steady_only_while_its_filter_names_no_other_table() {
    let filtered = |filter: &str| browse_sql(&my(), &Browse::new(Some(filter.to_owned()), None));
    for filter in ["n = 1", "n IN (1, 2) OR (title = 'a) UNION SELECT (')"] {
        let sql = filtered(filter).unwrap();
        assert!(mysql_steady(&sql), "{sql}");
    }
    for filter in [
        "id IN (SELECT 1 UNION SELECT id FROM v)",
        "id IN (TABLE v)",
        "id IN (TABLE v UNION TABLE w)",
        "EXISTS (WITH w AS (TABLE v) TABLE w)",
        "EXISTS (WITH w(id) AS (VALUES ROW(1)) TABLE w)",
        "id IN (SELECT a.id FROM v a JOIN w b)",
        "id IN (SELECT a.id FROM v a STRAIGHT_JOIN w b)",
        "id IN (SELECT v.id FROM v, w)",
        "id IN (VALUES ROW(f(1)))",
        "id IN (VALUES (f(1)))",
    ] {
        let sql = filtered(filter).unwrap();
        assert!(!mysql_steady(&sql), "{sql}");
    }
    for filter in [
        "1) UNION (TABLE v",
        "1) UNION TABLE v UNION (TABLE v",
        "1) ORDER BY (1",
        "1); TABLE v; (1",
        "n = '\\') UNION (TABLE v) -- '",
        "n = \"\\\") UNION (TABLE v) -- \"",
        "1) -- ",
        "1) # ",
        "1) /*",
    ] {
        assert!(filtered(filter).is_err(), "{filter}");
    }
}
