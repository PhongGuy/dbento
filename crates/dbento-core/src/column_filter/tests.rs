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
    let ask_for = |value: &str, op, engine, name: &str, oid| {
        let test = ColumnTest::Cmp(op, value.into());
        CellTest::new(&test, &column(name, oid), Some(engine)).err()
    };
    let ask = |op, engine, name: &str, oid| ask_for("1", op, engine, name, oid);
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
        (Engine::Mssql, "DATETIMEOFFSET(7)", None),
        (Engine::Duckdb, "TIMESTAMP WITH TIME ZONE", None),
        (Engine::Mongodb, "date", None),
        (Engine::Surrealdb, "datetime", None),
        (Engine::Dynamodb, "S", None),
        (Engine::Redis, "string", None),
        (Engine::Sqlite, "TEXT", None),
        (Engine::Sqlite, "", None),
    ] {
        // A date reads on each of these.
        let got = ask_for("2026-12-28", Gt, engine, name, oid);
        assert_eq!(got, None, "{engine:?} {name}");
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

/// How `text` answers a cell of a timestamp or date column.
struct Clock(Engine, &'static str, Option<u32>);

impl Clock {
    const PG: Clock = Clock(Engine::Postgres, "timestamp", Some(1114));
    const PG_ZONED: Clock = Clock(Engine::Postgres, "timestamptz", Some(1184));
    const DUCK_ZONED: Clock = Clock(Engine::Duckdb, "TIMESTAMP WITH TIME ZONE", None);
    const OFFSET: Clock = Clock(Engine::Mssql, "DATETIMEOFFSET(7)", None);
    const MYSQL: Clock = Clock(Engine::Mysql, "DATETIME", None);

    fn test(&self, text: &str) -> Result<CellTest, FilterTextError> {
        let test = parse_column_filter(text).unwrap().unwrap();
        CellTest::new(&test, &column(self.1, self.2), Some(self.0))
    }
    #[track_caller]
    fn check(&self, text: &str, cell: &str, want: bool) {
        let got = self.test(text).unwrap().passes(CellRef::Text(cell), false);
        assert_eq!(got, want, "{:?} {}: {cell} {text}", self.0, self.1);
    }
}

#[test]
fn a_timestamp_reads_a_space_and_a_t_alike_and_missing_parts_as_zero() {
    let spaced = [
        Clock::PG,
        Clock::MYSQL,
        Clock(Engine::Mssql, "DATETIME2(3)", None),
        Clock(Engine::Mssql, "SMALLDATETIME", None),
        Clock(Engine::Duckdb, "TIMESTAMP", None),
        Clock(Engine::Duckdb, "TIMESTAMP_NS", None),
    ];
    let cells = |engine: &Clock, day: &str, time: &str| match engine.0 {
        Engine::Mongodb => format!("ISODate('{day}T{time}.000Z')"),
        Engine::Surrealdb => format!("{day}T{time}.000000000Z"),
        Engine::S3 => format!("{day}T{time}Z"),
        Engine::Postgres
        | Engine::Sqlite
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::Libsql => format!("{day} {time}"),
    };
    let lettered = [
        Clock(Engine::Mongodb, "date", None),
        Clock(Engine::Mongodb, "mixed", None),
        Clock(Engine::Surrealdb, "datetime", None),
        Clock(Engine::Surrealdb, "mixed", None),
        Clock(Engine::S3, "timestamp", None),
    ];
    for on in spaced.iter().chain(&lettered) {
        let at = |time: &str| cells(on, "2026-12-28", time);
        for sep in ["T", " "] {
            let half_past = |op: &str| format!("{op}2026-12-28{sep}14:30");
            on.check(&half_past(">="), &at("15:00:00"), true);
            on.check(&half_past(">"), &at("09:00:00"), false);
            on.check(&half_past("<"), &at("09:00:00"), true);
            on.check(&half_past("="), &at("14:30:00"), true);
            on.check(&half_past(">"), &at("14:30:00"), false);
            on.check(&half_past(">"), &at("14:30:01"), true);
            on.check(
                &format!("=2026-12-28{sep}14:30:00.000"),
                &at("14:30:00"),
                true,
            );
        }
        let midnight = at("00:00:00");
        on.check("=2026-12-28", &midnight, true);
        on.check("!=2026-12-28", &midnight, false);
        on.check(">2026-12-28", &midnight, false);
        on.check("<=2026-12-28", &midnight, true);
        on.check(">2026-12-28", &at("00:00:01"), true);
        on.check("<=2026-12-28", &at("00:00:01"), false);
        // Parts need not be written in full width.
        on.check(
            ">=2026-9-5 7:05",
            &cells(on, "2026-09-05", "07:05:00"),
            true,
        );
        on.check("<2026-9-5", &midnight, false);
    }
    Clock::PG.check("=2026-12-28 14:30:05.5", "2026-12-28 14:30:05.500", true);
    Clock::PG.check(">2026-12-28 14:30:05.05", "2026-12-28 14:30:05.5", true);
}

#[test]
fn a_value_without_an_offset_compares_with_the_clock_shown() {
    for on in [Clock::PG_ZONED, Clock::DUCK_ZONED] {
        for offset in ["+00", "-05", "+05:30"] {
            let cell = format!("2024-01-02 03:04:05{offset}");
            on.check("=2024-01-02 03:04:05", &cell, true);
            on.check(">2024-01-02 03:04:05", &cell, false);
            on.check(">=2024-01-02", &cell, true);
            on.check("<2024-01-02", &cell, false);
        }
    }
}

#[test]
fn a_value_with_an_offset_compares_the_instant() {
    for on in [Clock::PG_ZONED, Clock::DUCK_ZONED, Clock::OFFSET] {
        // The offset carries the time into the next day, month and year.
        let cell = "2024-01-01 01:30:00+02:00";
        on.check("=2023-12-31T23:30Z", cell, true);
        on.check("=2023-12-31 23:30:00+00", cell, true);
        on.check("=2023-12-31 18:30-05", cell, true);
        on.check("=2024-01-01 05:00+05:30", cell, true);
        on.check("=2024-01-01 01:30Z", cell, false);
        on.check("<2024-01-01 00:00Z", cell, true);
        on.check(">2023-12-31 23:29:59.999Z", cell, true);
    }
    Clock::PG_ZONED.check("=2024-03-01 00:30+01", "2024-02-29 23:30:00+00", true);
    Clock::PG_ZONED.check("=1890-01-01 00:00Z", "1890-01-01 00:49:56+00:49:56", true);
    let z = Clock(Engine::Mongodb, "date", None);
    z.check(
        "=2024-01-01 01:30+02:00",
        "ISODate('2023-12-31T23:30:00.000Z')",
        true,
    );
}

#[test]
fn a_datetimeoffset_orders_by_the_instant_and_reads_a_bare_value_as_utc() {
    let on = Clock::OFFSET;
    let cell = "2024-01-01 01:30:00.0000000 +02:00";
    on.check("=2023-12-31 23:30", cell, true);
    on.check("=2024-01-01 01:30", cell, false);
    on.check("=2024-01-01 01:30 +02:00", cell, true);
    on.check(&format!("={cell}"), cell, true);
    on.check("<2024-01-01", cell, true);
    on.check(">2023-12-31", cell, true);
    // The clock shown is later, the instant earlier.
    let (early, late) = ("2024-01-01 09:00:00 +09:00", "2024-01-01 01:00:00 +00:00");
    on.check(&format!("<{late}"), early, true);
    on.check(&format!(">{early}"), late, true);
}

#[test]
fn an_offset_is_refused_where_the_type_has_none() {
    for on in [
        Clock::PG,
        Clock::MYSQL,
        Clock(Engine::Mysql, "TIMESTAMP", None),
        Clock(Engine::Mssql, "DATETIME2(7)", None),
        Clock(Engine::Duckdb, "TIMESTAMP", None),
    ] {
        for text in ["=2026-12-28 14:30Z", ">2026-12-28T14:30+02:00"] {
            assert_eq!(on.test(text), Err(FilterTextError::DateTime), "{text}");
        }
    }
}

#[test]
fn a_value_that_is_no_timestamp_is_refused_on_declared_types_only() {
    let wrong = [
        "2026",
        "2026-12",
        "2026-13-01",
        "2026-02-30",
        "2026-12-28 14",
        "2026-12-28 24:00",
        "2026-12-28 14:60",
        "2026-12-28Z",
        "2026-12-28 14:30 noon",
        "28/12/2026",
        "abc",
    ];
    for on in [
        Clock::PG,
        Clock::PG_ZONED,
        Clock::DUCK_ZONED,
        Clock::OFFSET,
        Clock::MYSQL,
        Clock(Engine::S3, "timestamp", None),
    ] {
        for text in wrong {
            for op in [">", "="] {
                let got = on.test(&format!("{op}{text}"));
                assert_eq!(got, Err(FilterTextError::DateTime), "{:?} {text}", on.0);
            }
        }
        assert!(on.test("2026-12").is_ok(), "plain text is searched");
    }
    let mongo = Clock(Engine::Mongodb, "date", None);
    mongo.check(">2026", "ISODate('2026-01-01T00:00:00.000Z')", true);
    let surreal = Clock(Engine::Surrealdb, "datetime", None);
    surreal.check(">2026", "2026-01-01T00:00:00.000000000Z", true);
    surreal.check("<2026", "2025-12-31T00:00:00.000000000Z", true);
}

#[test]
fn a_date_column_takes_a_date_only() {
    for (engine, oid) in [
        (Engine::Postgres, Some(1082)),
        (Engine::Mysql, None),
        (Engine::Mssql, None),
        (Engine::Duckdb, None),
    ] {
        let on = Clock(engine, "DATE", oid);
        for text in ["=2026-12-28 00:00", ">2026-12", "<2026-02-30", "=abc"] {
            assert_eq!(
                on.test(text),
                Err(FilterTextError::Date),
                "{engine:?} {text}"
            );
        }
        on.check("=2026-1-5", "2026-01-05", true);
        on.check(">2026-1-5", "2026-01-06", true);
        on.check(">2026-1-5", "2026-01-05", false);
    }
    // A MongoDB date is a point in time, and SQLite compares whatever text it holds.
    assert!(
        Clock(Engine::Mongodb, "date", None)
            .test("=2026-12-28 10:00")
            .is_ok()
    );
    assert!(Clock(Engine::Sqlite, "DATE", None).test("=abc").is_ok());
}

#[test]
fn early_late_and_endless_timestamps_sort_like_the_values() {
    let stamps = [
        "-infinity",
        "0045-01-01 00:00:00 BC",
        "0044-03-15 00:00:00 BC",
        "0044-03-15 12:00:00 BC",
        "0001-01-01 00:00:00",
        "2026-12-28 00:00:00",
        "9999-12-31 00:00:00",
        "10000-01-01 00:00:00",
        "294276-12-31 00:00:00",
        "infinity",
    ];
    sorted(Engine::Postgres, "timestamp", Some(1114), &stamps);
    let zoned = [
        "0044-03-15 00:00:00+00 BC",
        "0001-01-01 00:00:00+00",
        "10000-01-01 00:00:00+00",
    ];
    sorted(Engine::Postgres, "timestamptz", Some(1184), &zoned);
    let duck = [
        "-infinity",
        "0045-01-01 (BC) 00:00:00",
        "0044-03-15 (BC) 00:00:00",
        "0001-01-01 00:00:00",
        "10000-01-01 00:00:00",
        "infinity",
    ];
    sorted(Engine::Duckdb, "TIMESTAMP", None, &duck);
    let dates = ["0044-03-15 (BC)", "0001-01-01", "2026-12-28", "10000-01-01"];
    sorted(Engine::Duckdb, "DATE", None, &dates);
    let dates = ["0044-03-15 BC", "0001-01-01", "2026-12-28", "10000-01-01"];
    sorted(Engine::Postgres, "date", Some(1082), &dates);
    for text in ["=infinity", "=0044-03-15 BC"] {
        assert_eq!(Clock::MYSQL.test(text), Err(FilterTextError::DateTime));
    }
}

#[test]
fn mysql_zero_dates_sort_before_the_real_ones() {
    let stamps = [
        "0000-00-00 00:00:00",
        "2026-00-00 00:00:00",
        "2026-01-00 00:00:00",
        "2026-01-01 00:00:00",
    ];
    sorted(Engine::Mysql, "DATETIME", None, &stamps);
    let dates = ["0000-00-00", "2026-00-00", "2026-01-00", "2026-01-01"];
    sorted(Engine::Mysql, "DATE", None, &dates);
    assert_eq!(
        Clock::PG.test("=2026-00-00"),
        Err(FilterTextError::DateTime)
    );
}

#[test]
fn a_cell_that_reads_as_no_timestamp_compares_as_text() {
    // Another DateStyle than ISO writes the month first.
    Clock::PG.check("=2026-12-28", "12/28/2026 00:00:00", false);
    Clock::PG.check("<2026-12-28", "12/28/2026 00:00:00", true);
    // SurrealDB writes what its formatter cannot reach in parts.
    let surreal = Clock(Engine::Surrealdb, "datetime", None);
    surreal.check("=5s 1ns", "5s 1ns", true);
    surreal.check(">2026-12-28", "5s 1ns", true);
    // Text beside a mixed column's times keeps comparing as text.
    let mixed = Clock(Engine::Surrealdb, "mixed", None);
    mixed.check("=2026-12-28", "2026-12-28 00:00", false);
    mixed.check("=2026-12-28", "2026-12-28", true);
}

#[test]
fn sqlite_compares_the_text_it_holds() {
    for engine in [Engine::Sqlite, Engine::Libsql] {
        for name in ["DATETIME", "TIMESTAMP", "DATE", ""] {
            let on = Clock(engine, name, None);
            on.check(">2026-12-28", "2026-12-28 00:00:00", true);
            on.check("=2026-12-28", "2026-12-28 00:00:00", false);
            on.check(">=2026-12-28T14:30", "2026-12-28 15:00:00", false);
            on.check("=2026-12-28T14:30", "2026-12-28T14:30Z", false);
        }
    }
}

#[test]
fn a_column_says_what_it_takes() {
    let said = |engine, name: &str, oid| {
        let a = CellTest::accepts(&column(name, oid), Some(engine));
        (a.values, a.orders, a.minds_case, a.times)
    };
    let pg = Engine::Postgres;
    for (engine, name, oid, want) in [
        (pg, "int4", Some(23), (true, true, false, FilterTimes::None)),
        (
            pg,
            "bool",
            Some(16),
            (true, false, false, FilterTimes::None),
        ),
        (
            pg,
            "bytea",
            Some(17),
            (false, false, false, FilterTimes::None),
        ),
        (pg, "text", Some(25), (true, true, true, FilterTimes::None)),
        (
            pg,
            "uuid",
            Some(2950),
            (true, true, false, FilterTimes::None),
        ),
        (
            pg,
            "jsonb",
            Some(3802),
            (true, false, true, FilterTimes::None),
        ),
        (
            pg,
            "date",
            Some(1082),
            (true, true, false, FilterTimes::Date),
        ),
        (
            pg,
            "timestamp",
            Some(1114),
            (true, true, false, FilterTimes::Stamp),
        ),
        (
            Engine::Mongodb,
            "date",
            None,
            (true, true, false, FilterTimes::Stamp),
        ),
        (
            Engine::Mongodb,
            "mixed",
            None,
            (true, true, true, FilterTimes::None),
        ),
        (
            Engine::Mssql,
            "DATETIMEOFFSET(7)",
            None,
            (true, true, false, FilterTimes::Utc),
        ),
        (
            Engine::Mssql,
            "UNIQUEIDENTIFIER",
            None,
            (true, false, false, FilterTimes::None),
        ),
        (
            Engine::Mysql,
            "enum('a')",
            None,
            (true, false, true, FilterTimes::None),
        ),
        (
            Engine::Sqlite,
            "TEXT",
            None,
            (true, true, true, FilterTimes::None),
        ),
        (
            Engine::Sqlite,
            "DATETIME",
            None,
            (true, true, false, FilterTimes::Text),
        ),
        (
            Engine::Libsql,
            "DATE",
            None,
            (true, true, false, FilterTimes::Text),
        ),
    ] {
        assert_eq!(said(engine, name, oid), want, "{engine:?} {name}");
        // What it says of an order is what a field then does.
        let ask = ColumnTest::Cmp(Gt, "2026-12-28".into());
        let taken = CellTest::new(&ask, &column(name, oid), Some(engine));
        let refused = matches!(
            taken,
            Err(FilterTextError::OnlyEquals
                | FilterTextError::Bytes
                | FilterTextError::NotABoolean)
        );
        assert_eq!(refused, !want.1, "{engine:?} {name}");
    }
}
