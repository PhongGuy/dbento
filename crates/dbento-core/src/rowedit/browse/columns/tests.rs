//! The condition each column type's filter text becomes, and the texts it refuses.
use super::super::{
    Browse, BrowseError, Keyset, Sort, SortValue, browse_count_sql, browse_sql, keyset_fits,
};
use super::{Kind, mysql_labels};
use crate::format::{LexKind, lex};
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
            ("DATE", "<2026-12-28", Ok("c < '2026-12-28'")),
            ("DATE", "<=2026-12", Ok("c <= '2026-12'")),
            (
                "DATE",
                "<=2026-12-28",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END <= '2026-12-28 00:00:00.000000000'",
                ),
            ),
            (
                "DATETIME",
                ">2026-12-28T09:30",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END > '2026-12-28 09:30:00.000000000'",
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
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END <= '2026-12-28 09:30:05.000000000'",
                ),
            ),
            ("DATE", "=2026-12-28T09:30", Ok("c = '2026-12-28T09:30'")),
            // Stored spellings of one time all start with the shortest and go on with zeros, so the
            // shortest is their lower end and the longest their upper one.
            (
                "DATE",
                ">=2026-12-28T09:30:00.0",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END >= '2026-12-28 09:30'",
                ),
            ),
            (
                "DATE",
                "<2026-12-28 09:30:10.250",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END < '2026-12-28 09:30:10.25'",
                ),
            ),
            (
                "DATE",
                ">2026-12-28 09:30:10.250",
                Ok(
                    "CASE typeof(c) WHEN 'text' THEN replace(c, 'T', ' ') ELSE c END > '2026-12-28 09:30:10.250000000'",
                ),
            ),
            // Midnight starts as the day alone does, before which the bare column orders rightly.
            ("DATE", ">=2026-12-28 00:00:00", Ok("c >= '2026-12-28'")),
            ("TIME", "<00:00:00", Ok("c < '00:00'")),
            ("TIME", "<=09:30", Ok("c <= '09:30:00.000000000'")),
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

#[test]
fn mysql_conditions_refuse_what_the_server_would_answer_wrongly() {
    let set = "set('x','y','z')";
    let en = "enum('Sad','it''s','a,b')";
    check(
        Engine::Mysql,
        &[
            ("tinyint(1)", "1", Ok("c = 1")),
            ("tinyint(1)", "true", Err(Bad::NotANumber)),
            ("tinyint", ">127", Ok("c > 127")),
            ("tinyint", ">128", Err(Bad::OutOfRange)),
            ("tinyint unsigned", ">255", Ok("c > 255")),
            ("tinyint unsigned", "-1", Err(Bad::OutOfRange)),
            (
                "bigint(20) unsigned",
                "18446744073709551615",
                Ok("c = 18446744073709551615"),
            ),
            (
                "bigint(20) unsigned",
                "18446744073709551616",
                Err(Bad::OutOfRange),
            ),
            ("decimal(30,10)", "0.1", Ok("c = 0.1")),
            ("decimal(30,10)", "nan", Err(Bad::NotANumber)),
            ("float", "0.1", Ok("c LIKE '%0.1%' ESCAPE '!'")),
            ("float", "=0.1", Ok("c = CAST(0.1 AS FLOAT)")),
            ("float(7,2)", "<1e39", Err(Bad::OutOfRange)),
            ("float", ">1e-50", Err(Bad::OutOfRange)),
            ("double", "infinity", Err(Bad::NotANumber)),
            ("double", ">=1e300", Ok("c >= 1e300")),
            // Without an exponent it is a decimal, which the server cuts to 65 digits.
            ("double", "-.5", Ok("c = -0.5e0")),
            (
                "decimal(65)",
                &"9".repeat(65),
                Ok(&format!("c = {}", "9".repeat(65))),
            ),
            ("decimal(65)", &"9".repeat(66), Err(Bad::OutOfRange)),
            (
                "decimal(65,30)",
                &format!("0.{}1", "0".repeat(65)),
                Err(Bad::OutOfRange),
            ),
            ("bit(4)", "1", Err(Bad::Bytes)),
            ("varbinary(8)", "a", Err(Bad::Bytes)),
            ("date", "=0000-00-00", Ok("c = '0000-00-00'")),
            ("date", ">=abc", Err(Bad::Date)),
            ("datetime(6)", "=2026-13-01", Err(Bad::DateTime)),
            (
                "timestamp",
                ">2026-12-28 14:30",
                Ok("c > '2026-12-28 14:30'"),
            ),
            ("time", "=-838:59:59", Ok("c = '-838:59:59'")),
            ("time", "=839:00", Err(Bad::Time)),
            ("year(4)", "=2026", Ok("c = '2026'")),
            ("year", "=26", Err(Bad::Year)),
            (en, "=sad", Ok("c = 'Sad'")),
            (en, "=a,b", Ok("c = 'a,b'")),
            (en, "=nope", Err(Bad::Label)),
            (en, "!=\"\"", Ok("c <> ''")),
            (en, ">Sad", Err(Bad::OnlyEquals)),
            (en, "it's", Ok("c LIKE '%it''s%' ESCAPE '!'")),
            (set, "=z, x", Ok("c = 'x,z'")),
            (set, "=\"\"", Ok("c = ''")),
            (set, "=x,q", Err(Bad::Label)),
            (set, "<x", Err(Bad::OnlyEquals)),
            ("json", "=1", Err(Bad::NoCompare)),
            ("json", "a", Ok("c LIKE '%a%' ESCAPE '!'")),
            ("inet4", "=10.0.0.1", Ok("c = '10.0.0.1'")),
            ("inet4", "=::1", Err(Bad::Address)),
            ("inet6", "=10.0.0.1", Ok("c = '::ffff:10.0.0.1'")),
            ("inet6", "=::1/64", Err(Bad::Address)),
            ("uuid", "=abc", Err(Bad::Uuid)),
            ("varchar(20)", ">b", Ok("c > 'b'")),
            ("point", "1", Err(Bad::Bytes)),
        ],
    );
}

#[test]
fn every_named_mysql_type_compares() {
    for (types, value) in [
        (
            "tinyint smallint mediumint int integer bigint decimal(9,2) numeric float double",
            "1",
        ),
        ("char(3) varchar(9) tinytext text mediumtext longtext", "x"),
        ("date datetime timestamp(6)", "2026-12-28"),
        ("time", "14:30"),
        ("year", "2026"),
    ] {
        for ty in types.split(' ') {
            assert!(
                cond(Engine::Mysql, ty, &format!(">{value}")).is_ok(),
                "{ty}"
            );
        }
    }
    assert_eq!(cond(Engine::Mysql, "json", "=1"), Err(Bad::NoCompare));
    assert_eq!(
        cond(Engine::Mysql, "mediumint", ">8388608"),
        Err(Bad::OutOfRange)
    );
}

#[test]
fn mysql_plain_text_asks_for_equality_where_the_shown_value_is_exact() {
    let equals = |ty| table(Engine::Mysql, ty).filter_equals("c");
    assert!(equals("tinyint(1)") && equals("double") && equals("decimal(5,2)"));
    assert!(!equals("float"), "shown rounded");
    assert!(!equals("varchar(9)"));
}

/// Texts that try to leave the literal they are written in.
const HOSTILE: [&str; 24] = [
    "'",
    "''",
    "\"'",
    "' OR 1=1 --",
    "') OR (1=1",
    "\\",
    "\\'",
    "\\' OR 1=1 -- ",
    "x\\",
    "!",
    "!'",
    "x!",
    "--",
    "/*",
    "*/",
    "#",
    ";",
    "; DROP TABLE t",
    "$$",
    "$1",
    "?",
    "`",
    "\u{2019} OR 1=1",
    "a\nb\r\tc",
];

// The tokens of `sql`, with each quoted text left out. MySQL's hex literal is read as the quoted
// text it stands for.
fn shape(engine: Engine, sql: &str) -> Vec<String> {
    let sql = &sql.replace("_utf8mb4 X'", "'");
    let toks = lex(engine, sql).unwrap_or_else(|| panic!("{engine:?} does not lex: {sql}"));
    (toks.into_iter())
        .map(|t| {
            if t.kind == LexKind::String {
                "literal".to_owned()
            } else {
                sql[t.range].to_owned()
            }
        })
        .collect()
}

#[test]
fn hostile_text_never_leaves_its_literal() {
    let kinds = [
        (Engine::Postgres, "pg_catalog.text"),
        (Engine::Postgres, "public.whatever"),
        (Engine::Mysql, "varchar(20)"),
        (Engine::Mysql, "json"),
        (Engine::Sqlite, "TEXT"),
        (Engine::Sqlite, ""),
        (Engine::Sqlite, "INTEGER"),
    ];
    for (engine, ty) in kinds {
        for text in HOSTILE {
            for (typed, plain) in [
                (format!("\"{text}\""), "\"x\""),
                (format!("=\"{text}\""), "=\"x\""),
            ] {
                let target = table(engine, ty);
                // A refused text writes no SQL at all.
                let (Ok(sql), Ok(harmless)) = (built(&target, &typed), built(&target, plain))
                else {
                    assert!(built(&target, &typed).is_err(), "{engine:?} {ty} {typed}");
                    continue;
                };
                assert_eq!(
                    shape(engine, &sql),
                    shape(engine, &harmless),
                    "{engine:?} {ty} {typed}"
                );
            }
        }
    }
    for engine in [Engine::Postgres, Engine::Mysql, Engine::Sqlite] {
        assert_eq!(cond(engine, "text", "a\0b"), Err(Bad::Nul));
    }
}

#[test]
fn mysql_labels_read_quotes_and_commas() {
    assert_eq!(
        mysql_labels("enum('a','it''s','b,c')").unwrap(),
        ["a", "it's", "b,c"]
    );
    assert_eq!(mysql_labels("set('')").unwrap(), [""]);
    // The server doubles a backslash in the type's text.
    assert_eq!(
        mysql_labels(r"enum('b\\s','x\\','n\n')").unwrap(),
        [r"b\s", r"x\", "n\n"]
    );
    assert_eq!(mysql_labels("enum"), None);
    assert_eq!(mysql_labels("enum('a"), None);
    let odd = ColumnMeta::new("c", "enum(a)", true, None, None);
    let odd = EditColumn::new(odd, String::new(), true);
    assert_eq!(Kind::of(Engine::Mysql, &odd), Kind::Other);
}

/// WHERE texts that are whole by default and leave a string open in some MySQL session.
const OPEN: [&str; 3] = [r"a = 'it\'s'", r#"a = "x\"""#, r"v = '\''"];

// The table `s.t` whose text columns are `names`, keyed by the first when `keyed`.
fn text_table(engine: Engine, names: &[&str], keyed: bool) -> EditTarget {
    let ty = if engine == Engine::Postgres {
        "pg_catalog.text"
    } else {
        "varchar(90)"
    };
    let column = |name: &&str| {
        let meta = ColumnMeta::new(*name, ty, false, None, None);
        EditColumn::new(meta, ty.to_owned(), true)
    };
    let key = names.iter().take(usize::from(keyed));
    EditTarget::new(
        RelationRef::new("s", "t"),
        engine,
        names.iter().map(column).collect(),
        key.map(|k| (*k).to_owned()).collect(),
        Vec::new(),
        false,
    )
}

fn hex(text: &str) -> String {
    let digits: String = text.bytes().map(|b| format!("{b:02x}")).collect();
    format!("_utf8mb4 X'{digits}'")
}

// What follows `filter` in both the browse and its count, which must agree on their conditions.
fn after_where(target: &EditTarget, filter: &str, columns: Vec<ColumnFilter>) -> String {
    let browse = Browse::new(Some(filter.to_owned()), None).with_columns(columns);
    let tail = |sql: String| {
        let (_, tail) = sql.split_once(&format!("(\n{filter}\n)")).unwrap();
        tail.to_owned()
    };
    let rows = tail(browse_sql(target, &browse).unwrap());
    assert_eq!(rows, tail(browse_count_sql(target, &browse).unwrap()));
    rows
}

#[test]
fn after_an_open_where_text_every_mysql_text_is_hex() {
    let target = text_table(Engine::Mysql, &["c"], false);
    for filter in OPEN {
        for text in HOSTILE.into_iter().chain(["plain", "\u{e9}"]) {
            let equals = vec![ColumnFilter::new("c", format!("=\"{text}\""))];
            let want = format!("\nAND `c` = {}", hex(text));
            assert_eq!(after_where(&target, filter, equals), want, "{text:?}");
            // The search escapes `!`, `%` and `_` before the text is spelled.
            let pattern = format!("%{}%", text.replace('!', "!!").replace('_', "!_"));
            let search = vec![ColumnFilter::new("c", format!("\"{text}\""))];
            let want = format!("\nAND `c` LIKE {} ESCAPE '!'", hex(&pattern));
            assert_eq!(after_where(&target, filter, search), want, "{text:?}");
        }
    }
}

#[test]
fn after_an_open_where_text_every_kind_of_mysql_value_is_hex_or_a_number() {
    for (ty, text, want) in [
        ("date", "=2026-12-28", hex("2026-12-28")),
        ("time", "=14:30", hex("14:30")),
        ("year", "=2026", hex("2026")),
        ("datetime", "=2026-12-28 14:30", hex("2026-12-28 14:30")),
        ("enum('Sad','ok')", "=sad", hex("Sad")),
        ("set('x','y')", "=y,x", hex("x,y")),
        ("set('x','y')", "=\"\"", hex("")),
        ("inet6", "=::1", hex("::1")),
        ("int", "=5", "5".to_owned()),
        ("float", "=0.1", "CAST(0.1 AS FLOAT)".to_owned()),
    ] {
        let target = table(Engine::Mysql, ty);
        let filter = vec![ColumnFilter::new("c", text)];
        let got = after_where(&target, OPEN[0], filter);
        assert_eq!(got, format!("\nAND `c` = {want}"), "{ty}");
    }
}

#[test]
fn a_where_text_read_alike_everywhere_changes_no_literal() {
    let my = text_table(Engine::Mysql, &["c"], false);
    let lite = table(Engine::Sqlite, "TEXT");
    for filter in ["a = 'its'", r"a = 'x\\y'", "a = 'it''s' -- it's"] {
        let plain = || vec![ColumnFilter::new("c", "=it's")];
        assert_eq!(after_where(&my, filter, plain()), "\nAND `c` = 'it''s'");
        assert_eq!(after_where(&lite, filter, plain()), "\nAND c = 'it''s'");
    }
}

#[test]
fn a_name_holding_a_mark_is_refused_only_after_an_open_where_text() {
    let marks = [
        "it's", "a\"b", "a`b", r"a\b", "a[b", "a]b", "a#b", "a$b", "a--b", "x/*y", "x*/y", "a;b",
    ];
    for name in marks {
        let target = text_table(Engine::Mysql, &["k", name], true);
        let filters = || vec![ColumnFilter::new(name, "a")];
        let sort = || Some(Sort::new(name, true));
        let after = || Keyset::sorted(SortValue::Text("v".into()), vec![("k".into(), text("1"))]);
        let keyed = text_table(Engine::Mysql, &[name], true);
        let past = || Keyset::new(vec![(name.to_owned(), text("1"))]);
        for (filter, open) in [(OPEN[0], true), (OPEN[1], true), ("a = 'its'", false)] {
            let filter = Some(filter.to_owned());
            let filtered = Browse::new(filter.clone(), None).with_columns(filters());
            let sorted = Browse::new(filter, sort());
            let paged = sorted.clone().with_after(after());
            let want = if open {
                Err(BrowseError::Unterminated)
            } else {
                Ok(())
            };
            for browse in [&filtered, &sorted, &paged] {
                assert_eq!(
                    browse_sql(&target, browse).map(drop),
                    want,
                    "{name}: {browse:?}"
                );
            }
            for after in [None, Some(past())] {
                let mut browse = Browse::new(sorted.filter.clone(), None);
                browse.after = after;
                assert_eq!(browse_sql(&keyed, &browse).map(drop), want, "key {name}");
            }
            assert_eq!(
                browse_count_sql(&target, &filtered).map(drop),
                want,
                "{name}"
            );
            // A count writes no sort, so the name is not in it.
            assert_eq!(
                browse_count_sql(&target, &sorted).map(drop),
                Ok(()),
                "{name}"
            );
        }
        // Without a WHERE text nothing is open.
        let alone = Browse::new(None, sort()).with_columns(filters());
        assert_eq!(browse_sql(&target, &alone).map(drop), Ok(()), "{name}");
    }
}

fn text(t: &str) -> SortValue {
    SortValue::Text(t.to_owned())
}

#[test]
fn a_cursor_after_an_open_where_text_is_hex_too() {
    let target = text_table(Engine::Mysql, &["k", "c"], true);
    let filter = || Some(OPEN[0].to_owned());
    let key = || vec![("k".to_owned(), text("k' 1"))];
    let sorted = Browse::new(filter(), Some(Sort::new("c", false)))
        .with_after(Keyset::sorted(text("' OR 1=1"), key()));
    let sql = browse_sql(&target, &sorted).unwrap();
    let want = format!(
        "\nAND ((`c`, `k`) > ({}, {}))\nORDER BY `c` ASC, `k` ASC",
        hex("' OR 1=1"),
        hex("k' 1")
    );
    assert!(sql.ends_with(&want), "{sql}");
    let unsorted = Browse::new(filter(), None).with_after(Keyset::new(key()));
    let sql = browse_sql(&target, &unsorted).unwrap();
    let want = format!("\nAND (`k`) > ({})\nORDER BY `k` ASC", hex("k' 1"));
    assert!(sql.ends_with(&want), "{sql}");
}

#[test]
fn after_a_postgres_text_open_in_some_session_no_value_may_hold_a_mark() {
    let target = text_table(Engine::Postgres, &["k", "c"], true);
    let run = |filter: &str, text: &str| {
        let filters = vec![ColumnFilter::new("c", text)];
        let browse = Browse::new(Some(filter.to_owned()), None).with_columns(filters);
        let count = browse_count_sql(&target, &browse).map(drop);
        let sql = browse_sql(&target, &browse);
        assert_eq!(sql.clone().map(drop), count);
        sql
    };
    let (open, whole) = (r"v = 'x\'", r"v = E'x\\'");
    assert!(run(open, "=plain").unwrap().contains("\nAND c = 'plain'\n"));
    for value in [
        "=it's", "=a\"b", r"=a\b", "a$b", "=a--b", "=a/*b", "=a*/b", "=a[b", "=a#b", "=a;b",
    ] {
        assert_eq!(run(open, value), Err(BrowseError::Unterminated), "{value}");
        assert!(run(whole, value).is_ok(), "{value}");
    }
    let page = |filter: &str, key: &str| {
        let after = Keyset::new(vec![("k".to_owned(), text(key))]);
        let browse = Browse::new(Some(filter.to_owned()), None).with_after(after);
        let sql = browse_sql(&target, &browse);
        assert_eq!(keyset_fits(&target, &browse), sql.clone().map(drop));
        sql
    };
    assert!(page(open, "plain").is_ok());
    assert_eq!(page(open, "' OR 1=1"), Err(BrowseError::Unterminated));
    assert!(page(whole, "' OR 1=1").is_ok());
    // The type an enum column is read as is a name too.
    let meta = ColumnMeta::new("c", "e", true, None, None);
    let odd =
        EditColumn::new(meta, "public.\"o'dd\"".to_owned(), true).with_labels(vec!["a".into()]);
    let rel = RelationRef::new("s", "t");
    let odd = EditTarget::new(
        rel,
        Engine::Postgres,
        vec![odd],
        Vec::new(),
        Vec::new(),
        false,
    );
    let browse = |filter: &str| {
        Browse::new(Some(filter.to_owned()), None).with_columns(vec![ColumnFilter::new("c", "=a")])
    };
    assert_eq!(
        browse_sql(&odd, &browse(open)),
        Err(BrowseError::Unterminated)
    );
    assert!(browse_sql(&odd, &browse(whole)).is_ok());
}

#[test]
fn mysql_dates_are_searched_as_shown() {
    check(
        Engine::Mysql,
        &[
            ("date", "2026-12", Ok("c LIKE '%2026-12%' ESCAPE '!'")),
            ("datetime", "28 14:3", Ok("c LIKE '%28 14:3%' ESCAPE '!'")),
            ("date", "infinity", Err(Bad::DateSearch)),
            ("time", "abc", Err(Bad::DateSearch)),
            ("year", "20", Ok("c LIKE '%20%' ESCAPE '!'")),
            ("year", "abc", Err(Bad::Year)),
            ("uuid", "xyz", Err(Bad::Uuid)),
            ("date", "=2026-02-29", Err(Bad::Date)),
            ("date", "=2026-02-00", Ok("c = '2026-02-00'")),
            ("date", "=12026-01-01", Err(Bad::Date)),
            ("datetime", "=2026-12-28 14:30+01", Err(Bad::DateTime)),
            ("year", "=0000", Ok("c = '0000'")),
            ("year", "=1900", Err(Bad::Year)),
            ("year", "=2156", Err(Bad::Year)),
        ],
    );
}
