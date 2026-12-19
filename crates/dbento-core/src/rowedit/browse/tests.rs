//! The SQL a sorted continuation adds: one predicate per NULL placement, a tiebreak that
//! follows the sort, and cursors that do not fit the browse refused.
use super::sorted::{MYSQL_TUPLES, TupleForm, tuple_cmp};
use super::{Browse, BrowseError, Keyset, Sort, SortValue, browse_sql};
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
            col("id", "INTEGER", true),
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
