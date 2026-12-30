use super::CmpOp::{Eq, Ge, Gt, Le, Lt, Ne};
use super::*;

fn parsed(text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    parse_column_filter(text)
}
fn contains(text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    Ok(Some(ColumnTest::Contains(text.to_owned())))
}
fn cmp(op: CmpOp, text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    Ok(Some(ColumnTest::Cmp(op, text.to_owned())))
}

#[test]
fn plain_text_is_contained() {
    assert_eq!(parsed("  "), Ok(None));
    assert_eq!(parsed("ann"), contains("ann"));
    assert_eq!(parsed("  ann lee "), contains("ann lee"), "outer spaces go");
    assert_eq!(parsed("5\" pipe"), contains("5\" pipe"));
    assert_eq!(parsed("!ann"), contains("!ann"));
    assert_eq!(parsed("nullable"), contains("nullable"));
}

#[test]
fn operators_take_the_rest_as_the_value() {
    assert_eq!(parsed("=5"), cmp(Eq, "5"));
    assert_eq!(parsed("!= 5"), cmp(Ne, "5"));
    assert_eq!(parsed("<>5"), cmp(Ne, "5"));
    assert_eq!(parsed(">5"), cmp(Gt, "5"));
    assert_eq!(parsed(">=5"), cmp(Ge, "5"));
    assert_eq!(parsed("<5"), cmp(Lt, "5"));
    assert_eq!(parsed("<= -5"), cmp(Le, "-5"));
}

#[test]
fn null_is_a_test_in_any_case() {
    assert_eq!(parsed("null"), Ok(Some(ColumnTest::IsNull)));
    assert_eq!(parsed(" NULL "), Ok(Some(ColumnTest::IsNull)));
    assert_eq!(parsed("!Null"), Ok(Some(ColumnTest::NotNull)));
}

#[test]
fn quotes_make_the_text_literal() {
    assert_eq!(parsed("\"null\""), contains("null"));
    assert_eq!(parsed("\"=5\""), contains("=5"));
    assert_eq!(parsed("\" a \""), contains(" a "));
    assert_eq!(parsed("=\"null\""), cmp(Eq, "null"));
    assert_eq!(parsed("=\"\""), cmp(Eq, ""));
    assert_eq!(parsed("\"a\"b\""), contains("a\"b"), "one outer pair only");
}

#[test]
fn an_unfinished_text_is_no_filter() {
    for text in ["=", "!=", ">= ", "\"", "\"ann", "=\"ann", "\"\""] {
        assert_eq!(parsed(text), Err(FilterTextError::Unfinished), "{text}");
    }
}

#[test]
fn a_filter_text_is_bounded() {
    assert_eq!(parsed("a\0b"), Err(FilterTextError::Nul));
    let longest = "\u{f8}".repeat(MAX_FILTER_TEXT);
    assert_eq!(parsed(&longest), contains(&longest));
    assert_eq!(
        parsed(&format!("{longest}a")),
        Err(FilterTextError::TooLong)
    );
}

fn column(type_name: &str, oid: Option<u32>) -> ColumnInfo {
    ColumnInfo::new("c", type_name, oid)
}
/// Whether `cell` passes field text `text` in a column of `type_name` on `engine`.
fn passes(engine: Engine, type_name: &str, text: &str, cell: &str, stored_number: bool) -> bool {
    let test = parse_column_filter(text).unwrap().unwrap();
    CellTest::new(&test, &column(type_name, None), Some(engine))
        .unwrap()
        .passes(CellRef::Text(cell), stored_number)
}
fn text_passes(text: &str, cell: &str) -> bool {
    passes(Engine::Mysql, "varchar", text, cell, false)
}
fn number_passes(text: &str, cell: &str) -> bool {
    passes(Engine::Duckdb, "DECIMAL(38,2)", text, cell, false)
}

#[test]
fn contains_ignores_case_past_ascii() {
    assert!(text_passes("ANN", "Joanna"));
    assert!(text_passes("a", "A"));
    assert!(!text_passes("ann", "an"));
    assert!(text_passes("SM\u{d8}R", "R\u{f8}d sm\u{f8}rrebr\u{f8}d"));
    assert!(!text_passes("sm\u{f8}r", "smor"));
    assert!(text_passes("aab", "aaab"), "a partial match starts over");
    assert!(text_passes("100%", "100% wool"), "no wildcards");
    assert!(!text_passes("a_c", "abc"));
    // A sigma is written otherwise at the end of a word.
    assert!(text_passes("\u{39f}\u{3a3}", "\u{39f}\u{3a3}\u{391}"));
    assert!(text_passes(
        "\u{3bf}\u{3c3}",
        "\u{3bb}\u{3cc}\u{3b3}\u{3bf}\u{3c2}"
    ));
}

#[test]
fn text_compares_byte_by_byte() {
    assert!(text_passes("=ann", "ann"));
    assert!(!text_passes("=ann", "Ann"));
    assert!(text_passes(">=2026-06-01", "2026-12-28 10:00:00"));
    assert!(!text_passes("=2026-12-28", "2026-12-28 00:00:00"));
    assert!(text_passes(">5", "abc"));
    assert!(!text_passes(">5", "10"), "text, so 1 comes before 5");
}

#[test]
fn numbers_compare_exactly() {
    for (text, cell) in [
        ("=1.5", "1.50"),
        ("=0", "-0.00"),
        ("=100", "1e2"),
        ("=0.001", "1E-3"),
        ("=.5", "0.5"),
        (">9007199254740992", "9007199254740993"),
        ("<9007199254740993", "9007199254740992"),
        (">5", "10"),
        ("<-3", "-10"),
        (">-3", "0.0001"),
        ("<1", "-1"),
        (">0.09", "0.1"),
        ("<1e999999999999999999999", "5"),
        (">1e-999999999999999999999", "5"),
        ("<-3", "-Infinity"),
        (">5", "inf"),
        (">infinity", "NaN"),
        ("=nan", "NaN"),
    ] {
        assert!(number_passes(text, cell), "{cell} {text}");
    }
    for (text, cell) in [
        ("=1.5", "1.51"),
        ("=9007199254740993", "9007199254740992"),
        (">5", "5.000"),
        ("!=5", "5.0"),
        (">-3", "-Infinity"),
    ] {
        assert!(!number_passes(text, cell), "{cell} {text}");
    }
}

#[test]
fn a_number_column_refuses_a_value_that_is_none() {
    let refused = |engine, type_name: &str, oid| {
        CellTest::new(
            &ColumnTest::Cmp(Gt, "1 day".into()),
            &column(type_name, oid),
            Some(engine),
        )
        .err()
    };
    let wrong = Some(FilterTextError::NotANumber);
    assert_eq!(refused(Engine::Postgres, "int4", Some(23)), wrong);
    assert_eq!(refused(Engine::Duckdb, "DECIMAL(10,2)", None), wrong);
    assert_eq!(refused(Engine::Mysql, "int unsigned", None), wrong);
    // Names that only contain a number type's name hold something else.
    for name in ["INTERVAL", "POINT", "INTEGER[]", "DECIMAL(10,2)[]"] {
        assert_eq!(
            refused(Engine::Duckdb, name, None),
            Some(FilterTextError::OnlyEquals),
            "{name}"
        );
    }
    assert_eq!(refused(Engine::Sqlite, "INTEGER", None), None);
}

#[test]
fn order_is_refused_where_text_does_not_sort_like_the_values() {
    let ask = |op, engine, name: &str, oid| {
        let test = ColumnTest::Cmp(op, "1".into());
        CellTest::new(&test, &column(name, oid), Some(engine)).err()
    };
    for (engine, name, oid) in [
        (Engine::Postgres, "interval", Some(1186)),
        (Engine::Postgres, "inet", Some(869)),
        (Engine::Postgres, "money", Some(790)),
        (Engine::Postgres, "jsonb", Some(3802)),
        (Engine::Postgres, "bool", Some(16)),
        (Engine::Postgres, "int4[]", Some(1007)),
        (Engine::Postgres, "mood", Some(99_999)),
        (Engine::Mysql, "time", None),
        (Engine::Mysql, "enum('9','10')", None),
        (Engine::Mysql, "json", None),
        (Engine::Mssql, "datetimeoffset", None),
        (Engine::Mssql, "uniqueidentifier", None),
        (Engine::Duckdb, "VARCHAR[]", None),
        (Engine::Mongodb, "objectId", None),
        (Engine::Mongodb, "timestamp", None),
        (Engine::Dynamodb, "BOOL", None),
    ] {
        for op in [Gt, Ge, Lt, Le] {
            assert_eq!(
                ask(op, engine, name, oid),
                Some(FilterTextError::OnlyEquals),
                "{engine:?} {name} {op:?}"
            );
        }
        for op in [Eq, Ne] {
            assert_eq!(ask(op, engine, name, oid), None, "{engine:?} {name} {op:?}");
        }
    }
    for (engine, name, oid) in [
        (Engine::Postgres, "text", Some(25)),
        (Engine::Postgres, "date", Some(1082)),
        (Engine::Postgres, "timestamptz", Some(1184)),
        (Engine::Postgres, "uuid", Some(2950)),
        (Engine::Postgres, "bpchar", Some(1042)),
        (Engine::Mysql, "varchar(20)", None),
        (Engine::Mysql, "datetime", None),
        (Engine::Mssql, "nvarchar", None),
        (Engine::Duckdb, "TIMESTAMP WITH TIME ZONE", None),
        (Engine::Mongodb, "date", None),
        (Engine::Surrealdb, "datetime", None),
        (Engine::Dynamodb, "S", None),
        (Engine::Redis, "string", None),
        (Engine::Sqlite, "TEXT", None),
        (Engine::Sqlite, "", None),
    ] {
        assert_eq!(ask(Gt, engine, name, oid), None, "{engine:?} {name}");
    }
}

#[test]
fn plain_text_equals_on_numbers_and_booleans() {
    assert!(number_passes("12", "12.00") && !number_passes("12", "512"));
    let plain = |engine, name: &str| {
        let test = ColumnTest::Contains("abc".into());
        CellTest::new(&test, &column(name, None), Some(engine)).err()
    };
    let wrong = Some(FilterTextError::NotANumber);
    assert_eq!(plain(Engine::Duckdb, "INTEGER"), wrong);
    assert_eq!(
        plain(Engine::Sqlite, "INTEGER"),
        wrong,
        "=abc still asks for it"
    );
    assert_eq!(plain(Engine::Sqlite, ""), None);
    assert_eq!(plain(Engine::Duckdb, "DATE"), None);
}

#[test]
fn sqlite_puts_numbers_before_text() {
    let p = |text, cell, stored| passes(Engine::Sqlite, "INTEGER", text, cell, stored);
    assert!(p("=abc", "abc", false));
    assert!(p(">5", "abc", false));
    assert!(!p("<5", "abc", false));
    assert!(p("<abc", "5", true));
    assert!(p("!=abc", "5", true));
    // A number stored in a text column still compares as one.
    assert!(passes(Engine::Sqlite, "", ">5", "10", true));
}

#[test]
fn libsql_columns_hold_any_value_too() {
    assert!(passes(Engine::Libsql, "INTEGER", "=abc", "abc", false));
    assert!(passes(Engine::Libsql, "BLOB", "ab", "cabd", false));
}

#[test]
fn sql_server_money_is_a_number() {
    assert!(passes(Engine::Mssql, "money", ">5", "100.0000", true));
    let test = parse_column_filter("=abc").unwrap().unwrap();
    assert_eq!(
        CellTest::new(&test, &column("smallmoney", None), Some(Engine::Mssql)),
        Err(FilterTextError::NotANumber)
    );
}

#[test]
fn columns_without_a_type_compare_numbers_when_both_are() {
    assert!(passes(Engine::Redis, "string", ">5", "10", false));
    assert!(passes(Engine::Redis, "string", ">5", "abc", false));
    assert!(passes(Engine::Sqlite, "", ">5", "10", false));
    assert!(passes(Engine::Sqlite, "", "=abc", "abc", false));
}

#[test]
fn postgres_types_shown_otherwise_than_written() {
    let test = |oid, text: &str| {
        CellTest::new(
            &parse_column_filter(text).unwrap().unwrap(),
            &column("", Some(oid)),
            Some(Engine::Postgres),
        )
    };
    let passes =
        |oid, text: &str, cell| test(oid, text).unwrap().passes(CellRef::Text(cell), false);
    assert!(passes(16, "true", "t") && passes(16, "=yes", "t") && passes(16, "false", "f"));
    assert!(passes(16, "t", "t") && !passes(16, "t", "f"));
    assert_eq!(test(16, "=maybe"), Err(FilterTextError::NotABoolean));
    assert_eq!(test(16, "fal"), Err(FilterTextError::NotABoolean));
    assert!(passes(26, ">5", "100"), "an oid is a number");
    assert!(passes(1042, "=ab", "ab    ") && passes(1042, "=\"ab  \"", "ab    "));
}

#[test]
fn booleans_read_alike_on_every_engine() {
    for (engine, name, yes, no) in [
        (Engine::Duckdb, "BOOLEAN", "true", "false"),
        (Engine::Mssql, "bit", "1", "0"),
    ] {
        for text in ["true", "=1", "yes", "!=f"] {
            assert!(passes(engine, name, text, yes, false), "{engine:?} {text}");
            assert!(!passes(engine, name, text, no, false), "{engine:?} {text}");
        }
    }
}

#[test]
fn types_read_off_the_first_rows_never_refuse_a_value() {
    for (engine, number) in [
        (Engine::Mongodb, "long"),
        (Engine::Surrealdb, "mixed"),
        (Engine::Dynamodb, "N"),
    ] {
        let p = |text, cell| passes(engine, number, text, cell, false);
        assert!(p("12", "12.0") && !p("12", "512"), "{engine:?}");
        assert!(p(">5", "10"), "{engine:?} compares numbers");
        assert!(p("abc", "xabcx"), "{engine:?} searches text");
        assert!(passes(engine, "bool", "true", "true", false));
        assert!(
            !passes(engine, "", "12", "512", false),
            "a column without a name for its type"
        );
    }
    // These two have no better type to give either, but their plain text is searched.
    assert!(passes(Engine::Redis, "string", "12", "512", false));
    assert!(passes(Engine::Sqlite, "", "12", "512", false));
    assert!(passes(Engine::Libsql, "BOOLEAN", "maybe", "maybe", false));
}

#[test]
fn null_and_bytes_answer_only_the_null_tests() {
    let test = |text: &str, type_name: &str| {
        CellTest::new(
            &parse_column_filter(text).unwrap().unwrap(),
            &column(type_name, None),
            Some(Engine::Mysql),
        )
    };
    for text in ["a", "=a", "!=a", "<a", "!null"] {
        assert!(
            !test(text, "text").unwrap().passes(CellRef::Null, false),
            "{text}"
        );
    }
    assert!(test("null", "text").unwrap().passes(CellRef::Null, false));
    let bytes = CellRef::Bytes(b"a");
    assert!(test("!null", "blob").unwrap().passes(bytes, false));
    assert!(!test("null", "blob").unwrap().passes(bytes, false));
    assert_eq!(test("a", "blob"), Err(FilterTextError::Bytes));
    assert_eq!(test("=a", "varbinary(16)"), Err(FilterTextError::Bytes));
    assert!(!test("a", "text").unwrap().passes(bytes, false));
}

#[test]
fn types_whose_cells_are_bytes_under_another_name_refuse_a_value() {
    let equals = ColumnTest::Cmp(Eq, "1".into());
    for (engine, name) in [
        (Engine::Mysql, "BIT"),
        (Engine::Mysql, "GEOMETRY"),
        (Engine::Mysql, "VECTOR"),
        (Engine::Mssql, "ROWVERSION"),
        (Engine::Mssql, "GEOMETRY"),
        (Engine::Mssql, "GEOGRAPHY"),
        (Engine::Mssql, "HIERARCHYID"),
        (Engine::Mssql, "app.Point"),
        (Engine::S3, "bytes"),
    ] {
        assert_eq!(
            CellTest::new(&equals, &column(name, None), Some(engine)),
            Err(FilterTextError::Bytes),
            "{engine:?} {name}"
        );
    }
    assert!(
        passes(Engine::Duckdb, "BIT", "=101", "101", false),
        "DuckDB writes its bits as text"
    );
}

#[test]
fn a_mysql_year_is_a_number() {
    assert!(passes(Engine::Mysql, "YEAR", ">2020", "2024", true));
    assert!(!passes(Engine::Mysql, "YEAR", "202", "2024", true));
}

#[test]
fn plain_text_says_when_it_always_equals() {
    let equals = |engine, name: &str| CellTest::plain_equals(&column(name, None), Some(engine));
    assert!(equals(Engine::Duckdb, "INTEGER") && equals(Engine::Sqlite, "INTEGER"));
    assert!(equals(Engine::Duckdb, "BOOLEAN"));
    assert!(!equals(Engine::Mysql, "varchar") && !equals(Engine::Mysql, "blob"));
    // Only a value that reads as a number is asked for here; other text is searched.
    assert!(!equals(Engine::Mongodb, "int") && !equals(Engine::Redis, "string"));
    let number =
        |engine, name: &str| CellTest::plain_number_equals(&column(name, None), Some(engine));
    assert!(number(Engine::Mongodb, "int") && number(Engine::Surrealdb, "mixed"));
    assert!(number(Engine::Duckdb, "INTEGER") && !number(Engine::Mongodb, "string"));
    assert!(!number(Engine::Redis, "string") && !number(Engine::Sqlite, ""));
}

/// Asserts that each cell passes `=` with its own text and sorts strictly after the one before.
fn sorted(engine: Engine, name: &str, oid: Option<u32>, cells: &[&str]) {
    let passes = |op, value: &str, cell| {
        CellTest::new(
            &ColumnTest::Cmp(op, value.into()),
            &column(name, oid),
            Some(engine),
        )
        .unwrap()
        .passes(CellRef::Text(cell), false)
    };
    for (i, low) in cells.iter().enumerate() {
        assert!(passes(Eq, low, low), "{engine:?} {name} = {low}");
        for high in &cells[i + 1..] {
            for (op, value, cell, want) in [
                (Gt, low, high, true),
                (Ge, low, high, true),
                (Ne, low, high, true),
                (Lt, low, high, false),
                (Le, low, high, false),
                (Eq, low, high, false),
                (Lt, high, low, true),
                (Le, high, low, true),
                (Gt, high, low, false),
                (Ge, high, low, false),
            ] {
                let got = passes(op, value, cell);
                assert_eq!(got, want, "{engine:?} {name}: {cell} {op:?} {value}");
            }
        }
    }
}

#[test]
fn every_ordered_type_sorts_the_cells_its_driver_writes() {
    let words = ["", "10", "9", "Z", "a", "ab"];
    for oid in [18, 19, 25, 1043] {
        sorted(Engine::Postgres, "text", Some(oid), &words);
    }
    for (engine, names) in [
        (
            Engine::Mysql,
            ["CHAR", "VARCHAR", "TEXT", "VARCHAR"].as_slice(),
        ),
        (
            Engine::Mssql,
            &["VARCHAR(20)", "NVARCHAR(MAX)", "TEXT", "NTEXT"],
        ),
        (Engine::Duckdb, &["VARCHAR"]),
        (Engine::Sqlite, &["TEXT", "VARCHAR(20)", "CLOB"]),
        (Engine::Mongodb, &["string"]),
        (Engine::Surrealdb, &["string"]),
        (Engine::Dynamodb, &["S"]),
        (Engine::S3, &["text"]),
    ] {
        for name in names {
            sorted(engine, name, None, &words);
        }
    }

    let dates = ["1969-12-31", "2024-02-29", "2024-10-01"];
    sorted(Engine::Postgres, "date", Some(1082), &dates);
    sorted(
        Engine::Postgres,
        "date",
        Some(1082),
        &["-infinity", "2024-02-29", "infinity"],
    );
    for engine in [Engine::Mysql, Engine::Mssql, Engine::Duckdb, Engine::Sqlite] {
        sorted(engine, "DATE", None, &dates);
    }

    // A fraction is left out or cut short when it is zero, before an offset too.
    let trimmed = [
        "2024-01-02 03:04:05",
        "2024-01-02 03:04:05.05",
        "2024-01-02 03:04:05.5",
        "2024-01-02 03:04:06",
    ];
    sorted(Engine::Postgres, "timestamp", Some(1114), &trimmed);
    for name in ["TIMESTAMP", "TIMESTAMP_S", "TIMESTAMP_MS", "TIMESTAMP_NS"] {
        sorted(Engine::Duckdb, name, None, &trimmed);
    }
    let offset = |text: &str| trimmed.map(|cell| format!("{cell}{text}"));
    for with in [offset("+00"), offset("-05"), offset("+05:30")] {
        let cells = with.each_ref().map(String::as_str);
        sorted(Engine::Postgres, "timestamptz", Some(1184), &cells);
        sorted(Engine::Duckdb, "TIMESTAMP WITH TIME ZONE", None, &cells);
    }
    let fixed = [
        "2024-01-02 03:04:05.000",
        "2024-01-02 03:04:05.500",
        "2024-01-02 13:04:05.000",
    ];
    for name in ["DATETIME", "SMALLDATETIME", "DATETIME2(3)"] {
        sorted(Engine::Mssql, name, None, &fixed);
    }
    sorted(Engine::Mysql, "DATETIME", None, &fixed);
    sorted(Engine::Mysql, "TIMESTAMP", None, &fixed);
    sorted(
        Engine::Surrealdb,
        "datetime",
        None,
        &[
            "1969-12-31T23:59:59.500000000Z",
            "1970-01-01T00:00:00.000000000Z",
            "1970-01-01T00:00:00.000000001Z",
        ],
    );
    // As plain text the first of these would come last, since a dot sorts before a Z.
    sorted(
        Engine::S3,
        "timestamp",
        None,
        &[
            "2026-11-23T21:47:52Z",
            "2026-11-23T21:47:52.5Z",
            "2026-11-23T21:47:53Z",
        ],
    );
    let isodates = [
        "ISODate('1969-12-31T23:59:59.999Z')",
        "ISODate('2024-01-02T03:04:05.000Z')",
        "ISODate('2024-01-02T03:04:05.120Z')",
    ];
    for name in ["date", "mixed", "null"] {
        sorted(Engine::Mongodb, name, None, &isodates);
    }

    let uuids = [
        "0a000000-0000-4000-8000-000000000000",
        "a0000000-0000-4000-8000-000000000000",
        "b0000000-0000-4000-8000-000000000000",
    ];
    sorted(Engine::Postgres, "uuid", Some(2950), &uuids);
    sorted(Engine::Duckdb, "UUID", None, &uuids);
    sorted(Engine::Surrealdb, "uuid", None, &uuids);
    // The char(n) cells carry the spaces that fill them.
    for (engine, name, oid) in [
        (Engine::Postgres, "bpchar", Some(1042)),
        (Engine::Mssql, "CHAR(5)", None),
        (Engine::Mssql, "NCHAR(5)", None),
    ] {
        sorted(engine, name, oid, &["10   ", "9    ", "a    ", "ab   "]);
    }
}

#[test]
fn a_mongodb_date_compares_by_the_text_inside_its_wrapper() {
    let cell = "ISODate('2026-06-01T10:00:00.000Z')";
    for name in ["date", "mixed", "null", ""] {
        let p = |text| passes(Engine::Mongodb, name, text, cell, false);
        assert!(
            p(">2026-05-31") && p(">=2026") && p("<2026-06-02"),
            "{name}"
        );
        assert!(!p(">2026-06-02") && !p("<2026-05-31"), "{name}");
        assert!(p("=2026-06-01T10:00:00.000Z") && !p("!=2026-06-01T10:00:00.000Z"));
        assert!(
            p("=ISODate('2026-06-01T10:00:00.000Z')"),
            "{name}: as shown"
        );
        assert!(
            p("isodate") && p("06-01T10"),
            "{name}: the whole cell is searched"
        );
    }
    // Text beside the dates keeps its last letter, and text that looks like a date its wrapper.
    assert!(!passes(Engine::Mongodb, "mixed", "=XYZ", "XY", false));
    assert!(passes(Engine::Mongodb, "mixed", "=XYZ", "XYZ", false));
    assert!(passes(Engine::Mongodb, "string", "<J", cell, false));
    assert!(!passes(
        Engine::Mongodb,
        "string",
        "=2026-06-01T10:00:00.000Z",
        cell,
        false
    ));
}

#[test]
fn padding_of_a_sql_server_char_does_not_count() {
    for name in ["CHAR(5)", "NCHAR(5)"] {
        let p = |text| passes(Engine::Mssql, name, text, "ab   ", false);
        assert!(p("=ab") && !p("!=ab") && !p(">ab") && p("<=ab"), "{name}");
    }
    assert!(!passes(Engine::Mssql, "NVARCHAR(5)", "=ab", "ab ", false));
}

#[test]
fn identifiers_ignore_letter_case() {
    let (upper, lower) = (
        "A0000000-0000-4000-8000-00000000000F",
        "a0000000-0000-4000-8000-00000000000f",
    );
    let p = |engine, name, op, value: &str, cell| {
        passes(engine, name, &format!("{op}{value}"), cell, false)
    };
    assert!(p(Engine::Mssql, "UNIQUEIDENTIFIER", "=", lower, upper));
    assert!(!p(Engine::Mssql, "UNIQUEIDENTIFIER", "!=", lower, upper));
    for (engine, name) in [(Engine::Duckdb, "UUID"), (Engine::Surrealdb, "uuid")] {
        assert!(p(engine, name, "=", upper, lower), "{engine:?}");
        assert!(p(engine, name, ">", "9F", lower), "{engine:?}");
        assert!(p(engine, name, "<", "B", lower), "{engine:?}");
    }
    let test = ColumnTest::Cmp(Eq, upper.into());
    assert!(
        CellTest::new(&test, &column("uuid", Some(2950)), Some(Engine::Postgres))
            .unwrap()
            .passes(CellRef::Text(lower), false)
    );
    // SQLite keeps whatever text was stored and compares it as it is.
    assert!(!p(Engine::Sqlite, "UUID", "=", upper, lower));
}

#[test]
fn the_z_of_a_timestamp_does_not_count() {
    let p = |text| passes(Engine::S3, "timestamp", text, "2026-11-23T21:47:52Z", false);
    assert!(p("=2026-11-23T21:47:52") && p("=2026-11-23T21:47:52Z"));
    assert!(p("<2026-11-23T21:47:52.5Z") && !p(">2026-11-23T21:47:52"));
    assert!(p("52z"), "the whole cell is searched");
}
