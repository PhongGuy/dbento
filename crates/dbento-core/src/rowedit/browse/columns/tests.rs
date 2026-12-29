//! The condition each column type's filter text becomes, and the texts it refuses.
use super::super::{Browse, BrowseError, Keyset, Sort, SortValue, browse_count_sql, browse_sql};
use crate::rowedit::{EditColumn, EditTarget};
use crate::{ColumnFilter, ColumnMeta, Engine, FilterTextError as Bad, RelationRef};

// A one-column table whose column `c` has type `ty` (a cast type on Postgres).
fn table(engine: Engine, ty: &str) -> EditTarget {
    let labels = match ty {
        "public.mood" => vec!["sad".to_owned(), "it's".to_owned()],
        _ => Vec::new(),
    };
    let meta = ColumnMeta::new("c", ty, true, None, None);
    let column = EditColumn::new(meta, ty.to_owned(), true).with_labels(labels);
    let rel = RelationRef::new("s", "t");
    EditTarget::new(rel, engine, vec![column], Vec::new(), Vec::new(), false)
}

fn built(target: &EditTarget, text: &str) -> Result<String, BrowseError> {
    let browse = Browse::new(None, None).with_columns(vec![ColumnFilter::new("c", text)]);
    browse_sql(target, &browse)
}

// The condition `text` becomes, or why it is refused.
fn cond(engine: Engine, ty: &str, text: &str) -> Result<String, Bad> {
    match built(&table(engine, ty), text) {
        // MySQL quotes every name; the tables below leave that out.
        Ok(sql) => {
            Ok((sql.split_once("\nWHERE ")).map_or(String::new(), |p| p.1.replace("`c`", "c")))
        }
        Err(BrowseError::ColumnFilter { reason, .. }) => Err(reason),
        Err(other) => panic!("{engine:?} {ty} {text}: {other}"),
    }
}

fn check(engine: Engine, cases: &[(&str, &str, Result<&str, Bad>)]) {
    for (ty, text, want) in cases {
        let want = want.map(str::to_owned);
        assert_eq!(cond(engine, ty, text), want, "{engine:?} {ty}: {text}");
    }
}

#[test]
fn postgres_conditions_follow_the_columns_type() {
    let (int, num, f4) = ("pg_catalog.int2", "pg_catalog.numeric", "pg_catalog.float4");
    let (ts, tz) = ("pg_catalog.timestamp", "pg_catalog.timestamptz");
    check(
        Engine::Postgres,
        &[
            (int, "", Ok("")),
            (int, "null", Ok("c IS NULL")),
            (int, "!null", Ok("c IS NOT NULL")),
            (int, "12", Ok("c = '12'")),
            (int, ">= -5", Ok("c >= '-5'")),
            (int, "<>+5", Ok("c <> '5'")),
            (int, "abc", Err(Bad::NotANumber)),
            (int, "1 OR 1=1", Err(Bad::NotANumber)),
            (int, "5.5", Err(Bad::WholeNumber)),
            (int, "1e2", Err(Bad::WholeNumber)),
            (int, "32768", Err(Bad::OutOfRange)),
            (int, "-32768", Ok("c = '-32768'")),
            (int, &"9".repeat(60), Err(Bad::OutOfRange)),
            (num, ".5", Ok("c = '0.5'")),
            (num, "5.", Ok("c = '5'")),
            (num, "1e2", Err(Bad::Exponent)),
            (num, "nan", Ok("c = 'nan'")),
            (f4, "1e2", Ok("c = '1e2'")),
            (f4, "-Infinity", Ok("c = '-Infinity'")),
            (f4, "1e39", Err(Bad::OutOfRange)),
            (f4, "1e-50", Err(Bad::OutOfRange)),
            (f4, "0e9", Ok("c = '0e9'")),
            ("pg_catalog.bool", "Yes", Ok("c = 'true'")),
            ("pg_catalog.bool", "!= f", Ok("c <> 'false'")),
            ("pg_catalog.bool", "maybe", Err(Bad::NotABoolean)),
            (
                "pg_catalog.date",
                "2026-12",
                Ok("c::text ILIKE '%2026-12%' ESCAPE '!'"),
            ),
            ("pg_catalog.date", "dec", Err(Bad::DateSearch)),
            (
                "pg_catalog.date",
                "inf",
                Ok("c::text ILIKE '%inf%' ESCAPE '!'"),
            ),
            ("pg_catalog.date", "=2028-02-29", Ok("c = '2028-02-29'")),
            ("pg_catalog.date", "=2026-02-29", Err(Bad::Date)),
            ("pg_catalog.date", "=0000-01-01", Err(Bad::Date)),
            ("pg_catalog.date", ">today", Err(Bad::Date)),
            ("pg_catalog.date", "=-Infinity", Ok("c = '-Infinity'")),
            ("pg_catalog.date", "<12026-01-01", Ok("c < '12026-01-01'")),
            ("pg_catalog.date", "=5874898-01-01", Err(Bad::Date)),
            ("pg_catalog.time", ">=14:30", Ok("c >= '14:30'")),
            ("pg_catalog.time", "=24:00", Ok("c = '24:00'")),
            ("pg_catalog.time", "=24:01", Err(Bad::Time)),
            (ts, "<2026-12-28", Ok("c < '2026-12-28'")),
            (
                ts,
                "=2026-12-28T14:30:05.25",
                Ok("c = '2026-12-28T14:30:05.25'"),
            ),
            (ts, "=2026-12-28 14:30+01", Err(Bad::DateTime)),
            (
                tz,
                "=2026-12-28 14:30+05:30",
                Ok("c = '2026-12-28 14:30+05:30'"),
            ),
            (tz, "=2026-12-28 14:30Z", Ok("c = '2026-12-28 14:30Z'")),
            (tz, "=2026-12-28 25:30", Err(Bad::DateTime)),
            (tz, "!=infinity", Ok("c <> 'infinity'")),
            (tz, "=294277-01-01", Err(Bad::DateTime)),
            (
                "pg_catalog.uuid",
                "a0ee",
                Ok("c::text ILIKE '%a0ee%' ESCAPE '!'"),
            ),
            ("pg_catalog.uuid", "xyz", Err(Bad::Uuid)),
            ("pg_catalog.uuid", "=a0ee", Err(Bad::Uuid)),
            (
                "pg_catalog.uuid",
                "=A0EEBC999C0B4EF8BB6D6BB9BD380A11",
                Ok("c = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'"),
            ),
            ("public.mood", "sa", Ok("c::text ILIKE '%sa%' ESCAPE '!'")),
            ("public.mood", ">sad", Ok("c::public.mood > 'sad'")),
            ("public.mood", "=it's", Ok("c::public.mood = 'it''s'")),
            ("public.mood", "=SAD", Err(Bad::Label)),
            (
                "pg_catalog.inet",
                "10.",
                Ok("abbrev(c) ILIKE '%10.%' ESCAPE '!'"),
            ),
            ("pg_catalog.inet", ">10.0.0.0/8", Ok("c > '10.0.0.0/8'")),
            ("pg_catalog.inet", "=10.0.0.1/24", Ok("c = '10.0.0.1/24'")),
            ("pg_catalog.cidr", "=10.0.0.0/33", Err(Bad::Address)),
            ("pg_catalog.cidr", "=192.168.0.1/24", Err(Bad::Address)),
            (
                "pg_catalog.cidr",
                "=192.168.0.0/24",
                Ok("c = '192.168.0.0/24'"),
            ),
            ("pg_catalog.cidr", "=192.168.0.1", Ok("c = '192.168.0.1'")),
            ("pg_catalog.cidr", "=0.0.0.0/0", Ok("c = '0.0.0.0/0'")),
            (
                "pg_catalog.text",
                "a%_!b",
                Ok("c ILIKE '%a!%!_!!b%' ESCAPE '!'"),
            ),
            ("pg_catalog.text", "=\"\"", Ok("c = ''")),
            ("pg_catalog.text", "=a\\b", Ok("c = E'a\\\\b'")),
            ("pg_catalog.bytea", "ab", Err(Bad::Bytes)),
            ("pg_catalog.bytea", "=ab", Err(Bad::Bytes)),
            ("pg_catalog.bytea", "null", Ok("c IS NULL")),
            ("pg_catalog.jsonb", "=1", Err(Bad::NoCompare)),
            (
                "pg_catalog._int4",
                "1",
                Ok("c::text ILIKE '%1%' ESCAPE '!'"),
            ),
            ("public.whatever", "<1", Err(Bad::NoCompare)),
            ("public.int4", "=1", Err(Bad::NoCompare)),
        ],
    );
}

#[test]
fn every_named_type_compares_and_any_other_is_only_searched() {
    let compares = |engine, ty: &str, value: &str| cond(engine, ty, &format!(">{value}")).is_ok();
    for (types, value) in [
        ("int2 int4 int8 oid numeric float4 float8", "1"),
        ("text varchar bpchar name", "x"),
        ("date timestamp timestamptz", "2026-12-28"),
        ("time", "14:30"),
        ("inet cidr", "10.0.0.1"),
        ("uuid", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
    ] {
        for ty in types.split(' ') {
            let ty = format!("pg_catalog.{ty}");
            assert!(compares(Engine::Postgres, &ty, value), "{ty}");
        }
    }
    for yes in ["t", "TRUE", "y", "yes", "on", "1"] {
        let got = cond(Engine::Postgres, "pg_catalog.bool", yes);
        assert_eq!(got.as_deref(), Ok("c = 'true'"), "{yes}");
    }
    for no in ["f", "false", "n", "no", "OFF", "0"] {
        let got = cond(Engine::Postgres, "pg_catalog.bool", no);
        assert_eq!(got.as_deref(), Ok("c = 'false'"), "{no}");
    }
    for ty in [
        "pg_catalog.jsonb",
        "pg_catalog.interval",
        "pg_catalog.money",
        "pg_catalog.int4[]",
    ] {
        let got = cond(Engine::Postgres, ty, "=1");
        assert_eq!(got, Err(Bad::NoCompare), "{ty}");
    }
}

#[test]
fn sqlite_conditions_keep_the_columns_affinity() {
    check(
        Engine::Sqlite,
        &[
            ("INTEGER", "5", Ok("c = '5'")),
            ("INTEGER", "abc", Err(Bad::NotANumber)),
            ("INTEGER", "=abc", Ok("c = 'abc'")),
            ("INTEGER", "!=abc", Ok("c <> 'abc'")),
            ("INTEGER", "<abc", Err(Bad::NotANumber)),
            ("DECIMAL(9,2)", ">1.5", Ok("c > '1.5'")),
            ("TEXT", "5", Ok("c LIKE '%5%' ESCAPE '!'")),
            ("TEXT", "=5", Ok("c = '5'")),
            ("", "=5", Ok("c IN (5, '5')")),
            ("", "!=5", Ok("c NOT IN (5, '5')")),
            ("", ">5", Ok("c > 5")),
            ("", "=1 OR 1=1", Ok("c = '1 OR 1=1'")),
            ("BLOB", "5", Ok("c LIKE '%5%' ESCAPE '!'")),
            ("DATE", ">=2026-12", Ok("c >= '2026-12'")),
            ("DATE", ">=2026", Err(Bad::DateTime)),
            ("DATE", "<=2026-12-28", Ok("c <= '2026-12-28'")),
            (
                "DATETIME",
                ">2026-12-28T09:30",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END > '2026-12-28 09:30'",
                ),
            ),
            ("DATETIME", ">2026-12-28 9:30", Err(Bad::DateTime)),
            ("DATE", "<today", Err(Bad::DateTime)),
            ("DATE", "<28/12/2026", Err(Bad::DateTime)),
            ("DATE", ">20261228", Err(Bad::DateTime)),
            ("DATE", ">2026-1-5", Err(Bad::DateTime)),
            ("DATE", ">2026-13", Err(Bad::DateTime)),
            ("DATE", "=20261228", Ok("c = '20261228'")),
            ("TIME", ">=09:30", Ok("c >= '09:30'")),
            ("TIME", ">=9:30", Err(Bad::Time)),
            ("TIME", "=9:30", Ok("c = '9:30'")),
            ("DATE", "!=today", Ok("c <> 'today'")),
            ("DATE", "2026", Ok("c LIKE '%2026%' ESCAPE '!'")),
            ("BOOLEAN", "=1", Ok("c = '1'")),
            ("BOOLEAN", "=yes", Ok("c = 'yes'")),
        ],
    );
}

#[test]
fn plain_text_asks_for_equality_on_numbers_and_booleans() {
    let equals = |engine, ty| table(engine, ty).filter_equals("c");
    assert!(equals(Engine::Postgres, "pg_catalog.int4"));
    assert!(equals(Engine::Postgres, "pg_catalog.bool"));
    assert!(equals(Engine::Sqlite, "REAL"));
    assert!(!equals(Engine::Sqlite, ""));
    assert!(!equals(Engine::Sqlite, "BOOLEAN"));
    assert!(!equals(Engine::Postgres, "pg_catalog.date"));
    assert!(!table(Engine::Postgres, "pg_catalog.int4").filter_equals("gone"));
}

#[test]
fn column_filters_join_the_where_text_and_the_count() {
    let target = table(Engine::Postgres, "pg_catalog.text");
    let two = vec![
        ColumnFilter::new("c", "a"),
        ColumnFilter::new("c", " "),
        ColumnFilter::new("c", "!null"),
    ];
    let browse = Browse::new(Some("c <> 'z' -- not z".into()), None).with_columns(two);
    let tail =
        "FROM s.t\nWHERE (\nc <> 'z' -- not z\n)\nAND c ILIKE '%a%' ESCAPE '!'\nAND c IS NOT NULL";
    assert_eq!(
        browse_sql(&target, &browse).unwrap(),
        format!("SELECT *\n{tail}")
    );
    assert_eq!(
        browse_count_sql(&target, &browse).unwrap(),
        format!("SELECT count(*)\n{tail}")
    );
}

#[test]
fn a_filter_on_a_column_the_table_lacks_is_refused() {
    let target = table(Engine::Postgres, "pg_catalog.text");
    let gone = ColumnFilter::new("gone", "a");
    let want = BrowseError::UnknownFilter {
        column: "gone".into(),
    };
    assert_eq!(target.check_column_filter(&gone), Err(want.clone()));
    let browse = Browse::new(None, None).with_columns(vec![gone]);
    assert_eq!(browse_sql(&target, &browse), Err(want));
    assert_eq!(
        target.check_column_filter(&ColumnFilter::new("c", "a")),
        Ok(())
    );
}

// A SQLite table with the nullable key `k`, browsed past `k = 5` descending: the page that
// `browse_sql` writes as a wrapped union, with its filters in every branch.
fn union_page(filter: Option<&str>, columns: Vec<ColumnFilter>) -> (EditTarget, Browse) {
    let meta = ColumnMeta::new("k", "INTEGER", true, None, None);
    let column = EditColumn::new(meta, "INTEGER".to_owned(), true);
    let rel = RelationRef::new("main", "t");
    let key = vec!["k".to_owned()];
    let target = EditTarget::new(rel, Engine::Sqlite, vec![column], key, Vec::new(), false);
    let five = SortValue::Number("5".into());
    let browse = Browse::new(filter.map(str::to_owned), Some(Sort::new("k", true)))
        .with_columns(columns)
        .with_after(Keyset::sorted(five.clone(), vec![("k".into(), five)]));
    (target, browse)
}

#[test]
fn a_where_text_cannot_reach_around_the_column_filters() {
    let escape = "c = 'a') OR (c = 'b'";
    for engine in [Engine::Postgres, Engine::Sqlite] {
        let browse = Browse::new(Some(escape.into()), None)
            .with_columns(vec![ColumnFilter::new("c", "!null")]);
        let target = table(engine, "TEXT");
        assert_eq!(browse_sql(&target, &browse), Err(BrowseError::Unbalanced));
        assert_eq!(
            browse_count_sql(&target, &browse),
            Err(BrowseError::Unbalanced)
        );
    }
    let (target, browse) = union_page(
        Some("k > 1) OR (k = 9"),
        vec![ColumnFilter::new("k", "!null")],
    );
    assert_eq!(browse_sql(&target, &browse), Err(BrowseError::Unbalanced));
}

#[test]
fn every_branch_of_a_wrapped_union_keeps_the_column_filters() {
    for (filter, before) in [(None, "WHERE"), (Some("k <> 7"), "AND")] {
        let (target, browse) = union_page(filter, vec![ColumnFilter::new("k", "<4")]);
        let sql = browse_sql(&target, &browse).unwrap();
        for branch in ["k < 5", "k IS NULL"] {
            let want = format!("\n{before} k < '4'\nAND {branch}\n");
            assert_eq!(sql.matches(&want).count(), 1, "{sql}");
        }
    }
}

#[test]
fn a_value_almost_in_form_is_refused() {
    let (int, tz) = ("pg_catalog.int4", "pg_catalog.timestamptz");
    check(
        Engine::Postgres,
        &[
            (int, "+-5", Err(Bad::NotANumber)),
            (int, "--5", Err(Bad::NotANumber)),
            (int, ".", Err(Bad::NotANumber)),
            (int, "\u{665}", Err(Bad::NotANumber)),
            ("pg_catalog.numeric", "+nan", Err(Bad::NotANumber)),
            ("pg_catalog.time", "=014:30", Err(Bad::Time)),
            ("pg_catalog.time", "=14:30:05.1234567", Err(Bad::Time)),
            (tz, "=2026-12-28 14:30+", Err(Bad::DateTime)),
            (tz, "=2026-12-28 14:30+16", Err(Bad::DateTime)),
            (tz, "=2026-12-28 14:30Z'", Err(Bad::DateTime)),
            (tz, "=2026-12-28 14:30+\u{e9}1", Err(Bad::DateTime)),
            ("pg_catalog.inet", "=10.0.0.1/+8", Err(Bad::Address)),
            ("pg_catalog.inet", "=10.0.0.1/", Err(Bad::Address)),
            (
                "pg_catalog.uuid",
                "=a0eebc99-9c0b4ef8-bb6d-6bb9bd380a11",
                Err(Bad::Uuid),
            ),
            ("\"pg_catalog.int4\".x", "=1", Err(Bad::NoCompare)),
            ("pg_catalog.\"time\"", "=1:30", Ok("c = '1:30'")),
        ],
    );
    check(
        Engine::Sqlite,
        &[
            ("DATE", ">02026-1-01", Err(Bad::DateTime)),
            ("DATE", ">2026-12 09:30", Err(Bad::DateTime)),
            ("INTEGER", ">+5", Ok("c > '5'")),
        ],
    );
}

#[test]
fn null_tests_ask_about_the_value_and_not_its_fields() {
    let (null, not_null) = ("c IS NOT DISTINCT FROM NULL", "c IS DISTINCT FROM NULL");
    for ty in ["public.pair", "pg_catalog.json", "pg_catalog._int4"] {
        check(
            Engine::Postgres,
            &[(ty, "null", Ok(null)), (ty, "!null", Ok(not_null))],
        );
    }
    // MySQL has no such form and no composites.
    check(
        Engine::Mysql,
        &[
            ("json", "null", Ok("c IS NULL")),
            ("json", "!null", Ok("c IS NOT NULL")),
        ],
    );
}

#[test]
fn sqlite_values_are_written_as_the_column_shows_them() {
    check(
        Engine::Sqlite,
        &[
            ("", "=+5", Ok("c IN (5, '5', '+5')")),
            ("", "!=.5", Ok("c NOT IN (0.5, '0.5', '.5')")),
            (
                "DATE",
                "<=2026-12-28 09:30:05",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END <= '2026-12-28 09:30:05'",
                ),
            ),
            ("DATE", "=2026-12-28T09:30", Ok("c = '2026-12-28T09:30'")),
            // As text a zone orders nothing.
            ("DATE", ">2026-12-28T09:30Z", Err(Bad::DateTime)),
            ("DATE", ">2026-12-28 09:30+01", Err(Bad::DateTime)),
            ("DATE", ">2026-12-28 09:30-01:00", Err(Bad::DateTime)),
        ],
    );
}

#[test]
fn a_text_with_a_nul_is_refused_on_every_kind_of_column() {
    let postgres = [
        "text", "int4", "bool", "date", "uuid", "inet", "bytea", "json",
    ];
    let postgres = postgres.map(|ty| (Engine::Postgres, format!("pg_catalog.{ty}")));
    let sqlite = ["TEXT", "INTEGER", "", "DATE", "TIME", "BOOLEAN"];
    let sqlite = sqlite.map(|ty| (Engine::Sqlite, ty.to_owned()));
    for (engine, ty) in postgres.into_iter().chain(sqlite) {
        for text in ["a\0b", "=a\0b", ">=\"1\0\"", "\0", "null\0"] {
            assert_eq!(
                cond(engine, &ty, text),
                Err(Bad::Nul),
                "{engine:?} {ty} {text:?}"
            );
        }
    }
}
