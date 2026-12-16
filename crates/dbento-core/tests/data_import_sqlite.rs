//! CSV and JSON import into SQLite: mapping, one transaction across the commit prompt, batches,
//! cancel, read-only and refusals.
use crate::support::{
    Fixture, csv_file, csv_request, json_options, json_request, numbered_csv, sqlite_fixture, wide,
};
use dbento_core::RelationRef;
use dbento_core::data_import::{
    ColumnMapping, CsvOptions, FileFormat, ImportError, ImportProgress, ImportRequest, JsonLayout,
    MapError, ReadError, TextEncoding,
};

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER DEFAULT 7,
  g INT GENERATED ALWAYS AS (n * 2) VIRTUAL, pic BLOB);";

#[tokio::test]
async fn generated_columns_are_not_insertable() {
    let target = sqlite_fixture(SETUP, "").target("t").await;
    let got: Vec<(&str, bool)> = target
        .columns()
        .iter()
        .map(|c| (c.name(), c.insertable()))
        .collect();
    assert_eq!(
        got,
        [
            ("id", true),
            ("name", true),
            ("n", true),
            ("g", false),
            ("pic", true)
        ]
    );
}

fn rel(name: &str) -> RelationRef {
    RelationRef::new("main", name)
}
/// Imports `text` into `table` with `pairs` on a fresh `progress`.
async fn import(
    fx: &Fixture,
    text: &str,
    table: &str,
    pairs: &[(usize, &str)],
) -> Result<dbento_core::Applied, ImportError> {
    fx.import(
        csv_request(csv_file(fx.dir.path(), "in.csv", text), rel(table), pairs),
        &ImportProgress::new(),
    )
    .await
}
const ID_N: [(usize, &str); 2] = [(0, "id"), (1, "n")];

#[tokio::test]
async fn commit_after_an_invisible_import_and_defaults_fill_the_rest() {
    let fx = sqlite_fixture(SETUP, "");
    let applied = import(
        &fx,
        "id,name\n1,a\n2,\n3,\"\"\n",
        "t",
        &[(0, "id"), (1, "name")],
    )
    .await
    .unwrap();
    assert_eq!(applied.affected(), 3);
    assert_eq!(
        fx.count("SELECT count(*) FROM t"),
        0,
        "invisible before commit"
    );
    applied.commit().await.unwrap();
    assert_eq!(fx.text("SELECT group_concat(id || ':' || coalesce(name, '-') || ':' || n, ' ' ORDER BY id) FROM t"),
        "1:a:7 2:-:7 3::7");
}

#[tokio::test]
async fn rollback_leaves_the_table_unchanged() {
    let fx = sqlite_fixture(SETUP, "");
    import(&fx, &numbered_csv(3), "t", &ID_N)
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn batch_boundaries_lose_and_repeat_no_row() {
    for rows in [999, 1000, 1001] {
        let fx = sqlite_fixture(SETUP, "");
        let progress = ImportProgress::new();
        let path = csv_file(fx.dir.path(), "in.csv", &numbered_csv(rows));
        let applied = fx
            .import(csv_request(path, rel("t"), &ID_N), &progress)
            .await
            .unwrap();
        assert_eq!(progress.sent(), rows as u64, "{rows}");
        applied.commit().await.unwrap();
        assert_eq!(
            fx.text("SELECT count(*) || ':' || sum(n) FROM t"),
            format!("{rows}:{}", rows * (rows + 1) / 2)
        );
    }
}

#[tokio::test]
async fn a_wide_table_splits_by_the_parameter_limit() {
    let (ddl, text, cols) = wide("wide", "INTEGER", 200, 400);
    let fx = sqlite_fixture(&format!("{ddl};"), "");
    let pairs: Vec<(usize, &str)> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| (i, c.as_str()))
        .collect();
    import(&fx, &text, "wide", &pairs)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        fx.count("SELECT count(*) * 1000000 + sum(c200) FROM wide"),
        400_080_200
    );
}

#[tokio::test]
async fn cancel_before_the_first_batch_and_after_the_end() {
    let fx = sqlite_fixture(SETUP, "");
    let path = csv_file(fx.dir.path(), "in.csv", &numbered_csv(10));
    let early = ImportProgress::new();
    early.cancel();
    let err = fx
        .import(csv_request(path.clone(), rel("t"), &ID_N), &early)
        .await
        .unwrap_err();
    assert!(matches!(err, ImportError::Cancelled { sent: 0 }), "{err:?}");
    let late = ImportProgress::new();
    let applied = fx
        .import(csv_request(path, rel("t"), &ID_N), &late)
        .await
        .unwrap();
    late.cancel();
    applied.commit().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 10);
}

#[tokio::test]
async fn read_only_is_refused_by_the_database() {
    let fx = sqlite_fixture(SETUP, "read_only = true");
    let err = import(&fx, &numbered_csv(2), "t", &ID_N).await.unwrap_err();
    assert!(matches!(err, ImportError::ReadOnly), "{err:?}");
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn refusals_before_any_write() {
    let fx = sqlite_fixture(SETUP, "read_only = true");
    for (pairs, want) in [
        (vec![(1, "g")], MapError::NotWritable { column: "g".into() }),
        (vec![(5, "id")], MapError::NoSuchFileColumn { index: 5 }),
    ] {
        let err = import(&fx, "id,g,pic\n1,2,3\n", "t", &pairs)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ImportError::Mapping(e) if *e == want),
            "{err:?}"
        );
    }
    let err = import(&fx, "id,n\n", "t", &ID_N).await.unwrap_err();
    assert!(
        matches!(err, ImportError::NoRows),
        "no transaction, so not ReadOnly: {err:?}"
    );
    let missing = fx.dir.path().join("missing.csv");
    let err = fx
        .import(
            csv_request(missing, rel("t"), &ID_N),
            &ImportProgress::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ImportError::File(ReadError::Io(_))),
        "{err:?}"
    );
    assert!(
        err.to_string().starts_with("the file could not be read: "),
        "{err}"
    );
}

#[tokio::test]
async fn a_ragged_file_names_record_and_line_and_rolls_back() {
    let fx = sqlite_fixture(SETUP, "");
    let err = import(&fx, "id,name\n1,a\n2\n", "t", &[(0, "id"), (1, "name")])
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "record 2 (line 3): record has 1 fields, expected 2"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn an_unreadable_header_is_named_as_the_header_not_record_1() {
    let fx = sqlite_fixture(SETUP, "");
    let bad = "\u{feff}\"id,name\n1,a\n";
    let err = import(&fx, bad, "t", &ID_N).await.unwrap_err();
    assert!(
        matches!(
            &err,
            ImportError::Header {
                line: 1,
                error: ReadError::UnclosedQuote
            }
        ),
        "{err:?}"
    );
    assert!(
        err.to_string().starts_with("the header (line 1): "),
        "{err}"
    );
    // Without a header the same first line is data record 1.
    let mut options = CsvOptions::default();
    options.header = false;
    let req = ImportRequest::new(
        csv_file(fx.dir.path(), "in.csv", bad),
        FileFormat::Csv(options),
        rel("t"),
        ColumnMapping::new(vec![(0, "id".to_owned())]),
    );
    let err = fx.import(req, &ImportProgress::new()).await.unwrap_err();
    assert!(
        matches!(
            &err,
            ImportError::Read {
                record: 1,
                line: 1,
                ..
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_keyless_table_takes_an_import_and_a_plain_view_is_refused() {
    let fx = sqlite_fixture(
        &format!("{SETUP} CREATE TABLE plain(a, b); CREATE VIEW v AS SELECT id, name FROM t;"),
        "",
    );
    import(&fx, "a,b\n1,x\n2,y\n", "plain", &[(0, "a"), (1, "b")])
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM plain"), 2);
    let err = import(&fx, "id,name\n1,a\n", "v", &[(0, "id"), (1, "name")])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Database(m) if m.contains("cannot modify v because it is a view")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_strict_bad_value_names_record_and_column() {
    let fx = sqlite_fixture(
        "CREATE TABLE st(id INTEGER PRIMARY KEY, n INTEGER) STRICT;",
        "",
    );
    let err = import(&fx, "id,n\n1,1\n2,abc\n", "st", &ID_N)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ImportError::Value { record: 2, column: Some(c), message }
        if c == "n" && message.contains("cannot store TEXT value in INTEGER column st.n")),
        "{err:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM st"), 0, "nothing stays");
}

#[tokio::test]
async fn a_conflict_with_an_earlier_batch_names_its_record() {
    let fx = sqlite_fixture(SETUP, "");
    let err = import(&fx, &(numbered_csv(599) + "1,1\n"), "t", &ID_N)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "record 600, column \"id\": UNIQUE constraint failed: t.id"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0, "nothing stays");
}

#[tokio::test]
async fn a_blob_takes_hex_as_export_writes_it() {
    let fx = sqlite_fixture(SETUP, "");
    let pairs = [(0, "id"), (1, "pic")];
    import(&fx, "id,pic\n1,\\x00ff10\n2,\\x\n3,\n", "t", &pairs)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        fx.text("SELECT group_concat(id || ':' || typeof(pic) || ':' || hex(pic), ' ' ORDER BY id) FROM t"),
        "1:blob:00FF10 2:blob: 3:null:"
    );
}

#[tokio::test]
async fn a_blob_that_is_not_hex_names_record_line_and_column() {
    let fx = sqlite_fixture(SETUP, "");
    let err = import(
        &fx,
        "id,pic\n1,\\x00\n2,\\x0g\n",
        "t",
        &[(0, "id"), (1, "pic")],
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "record 2 (line 3): column \"pic\" is binary and takes \\x followed by hex digits"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0, "nothing stays");
}

/// `text` as UTF-16LE with its byte order mark.
fn utf16le(text: &str) -> Vec<u8> {
    [0xff, 0xfe]
        .into_iter()
        .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
        .collect()
}

#[tokio::test]
async fn a_json_array_imports_by_key_and_commits() {
    let fx = sqlite_fixture(SETUP, "");
    let path = csv_file(
        fx.dir.path(),
        "in.json",
        r#"[{"name": "a", "id": 1, "n": 3}, {"id": 2, "n": null, "name": "b"}]"#,
    );
    let req = json_request(
        path,
        rel("t"),
        &[(1, "id"), (0, "name"), (2, "n")],
        &["name", "id", "n"],
        json_options(JsonLayout::Array, false, false),
    );
    let applied = fx.import(req, &ImportProgress::new()).await.unwrap();
    assert_eq!(applied.affected(), 2);
    applied.commit().await.unwrap();
    assert_eq!(
        fx.text("SELECT group_concat(id || ':' || name || ':' || coalesce(n, '-'), ' ' ORDER BY id) FROM t"),
        "1:a:3 2:b:-"
    );
}

#[tokio::test]
async fn a_json_request_without_columns_reads_the_files_keys() {
    let fx = sqlite_fixture(SETUP, "");
    let path = csv_file(
        fx.dir.path(),
        "in.jsonl",
        "{\"name\": \"a\", \"id\": 1}\n{\"id\": 2, \"name\": \"b\", \"n\": 4}\n",
    );
    // No `with_columns`: the import discovers the keys in the same order a preview shows them.
    let mapping = ColumnMapping::new(vec![(1, "id".into()), (0, "name".into()), (2, "n".into())]);
    let req = ImportRequest::new(
        path,
        FileFormat::Json(json_options(JsonLayout::Lines, true, false)),
        rel("t"),
        mapping,
    );
    let applied = fx.import(req, &ImportProgress::new()).await.unwrap();
    assert_eq!(applied.affected(), 2);
    applied.commit().await.unwrap();
    assert_eq!(
        fx.text("SELECT group_concat(id || ':' || name || ':' || coalesce(n, '-'), ' ' ORDER BY id) FROM t"),
        "1:a:- 2:b:4"
    );
}

#[tokio::test]
async fn a_json_lines_error_names_record_and_line_and_rolls_back() {
    let fx = sqlite_fixture(SETUP, "");
    let path = fx.dir.path().join("in.jsonl");
    std::fs::write(
        &path,
        utf16le("{\"id\": 1, \"n\": 1}\r\n\r\n{\"id\": 2, \"n\": }\r\n"),
    )
    .unwrap();
    let req = json_request(
        path,
        rel("t"),
        &ID_N,
        &["id", "n"],
        json_options(JsonLayout::Lines, false, false),
    );
    let err = fx.import(req, &ImportProgress::new()).await.unwrap_err();
    assert!(
        matches!(
            &err,
            ImportError::Read {
                record: 2,
                line: 3,
                error: ReadError::InvalidJson { .. }
            }
        ),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .starts_with("record 2 (line 3): invalid JSON: "),
        "{err}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn a_bom_that_disagrees_with_the_chosen_encoding_stops_the_import() {
    let fx = sqlite_fixture(SETUP, "");
    let path = fx.dir.path().join("in.jsonl");
    std::fs::write(&path, utf16le("{\"id\": 1, \"n\": 1}\n")).unwrap();
    let mut options = json_options(JsonLayout::Lines, false, false);
    options.encoding = TextEncoding::from_label("windows-1252").unwrap();
    let err = fx
        .import(
            json_request(path, rel("t"), &ID_N, &["id", "n"], options),
            &ImportProgress::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ImportError::File(ReadError::BomMismatch {
                bom: "UTF-16LE",
                ..
            })
        ),
        "{err:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn a_json_file_that_is_not_an_array_fails_the_run_as_the_preview_does() {
    let fx = sqlite_fixture(SETUP, "");
    let path = csv_file(fx.dir.path(), "in.json", "{\"id\": 1, \"n\": 1}\n");
    let options = json_options(JsonLayout::Array, false, false);
    let shown =
        dbento_core::data_import::preview_file(&path, &FileFormat::Json(options.clone()), 10)
            .unwrap_err();
    let req = json_request(path, rel("t"), &ID_N, &["id", "n"], options);
    let err = fx.import(req, &ImportProgress::new()).await.unwrap_err();
    assert!(
        matches!(err, ImportError::File(ReadError::NotAnArray)),
        "{err:?}"
    );
    assert_eq!(err.to_string(), shown.to_string());
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn a_json_array_element_that_is_not_an_object_names_its_record_and_line() {
    let fx = sqlite_fixture(SETUP, "");
    let path = csv_file(fx.dir.path(), "in.json", "[{\"id\": 1, \"n\": 1},\n 5]");
    let req = json_request(
        path,
        rel("t"),
        &ID_N,
        &["id", "n"],
        json_options(JsonLayout::Array, false, false),
    );
    let err = fx.import(req, &ImportProgress::new()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "record 2 (line 2): the record is a JSON number, not an object"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

const JT: &str = "CREATE TABLE jt(id INTEGER PRIMARY KEY, amount TEXT, doc TEXT, raw TEXT, ok BOOLEAN, flag INTEGER, label TEXT);";
/// Imports JSON `text` into `jt`, mapping each previewed column to its namesake.
async fn import_json(
    fx: &Fixture,
    text: &str,
    columns: &[&str],
    layout: JsonLayout,
    missing_null: bool,
    ignore_extra: bool,
) -> Result<dbento_core::Applied, ImportError> {
    let path = csv_file(fx.dir.path(), "in.json", text);
    let pairs: Vec<(usize, &str)> = columns.iter().copied().enumerate().collect();
    let req = json_request(
        path,
        rel("jt"),
        &pairs,
        columns,
        json_options(layout, missing_null, ignore_extra),
    );
    fx.import(req, &ImportProgress::new()).await
}
const VALUES: &str = r#"[{"id": 1, "amount": 12345678901234567890.123456789, "doc": {"a": [1, {"b": 2}]}, "raw": [true, null], "ok": true, "flag": null, "label": false}]"#;
const ALL: [&str; 7] = ["id", "amount", "doc", "raw", "ok", "flag", "label"];
const MISSING: &str = "{\"id\": 1, \"label\": \"a\"}\n{\"id\": 2}\n";
const EXTRA: &str =
    "{\"id\": 3, \"label\": \"c\"}\r\n\r\n{\"id\": 4, \"label\": \"d\", \"zzz\": 1}\r\n";
const MISSING_TEXT: &str = "record 2 (line 2): the record has no key \"label\"";
const EXTRA_TEXT: &str =
    "record 2 (line 3): the key \"zzz\" is not among the columns found in the file's first records";

#[tokio::test]
async fn json_numbers_stay_exact_nest_into_json_and_bools_follow_the_column() {
    let fx = sqlite_fixture(JT, "");
    import_json(&fx, VALUES, &ALL, JsonLayout::Array, false, false)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        fx.text("SELECT amount || '|' || json_extract(doc, '$.a[1].b') || '|' || json_extract(raw, '$[0]') || '|' || ok || '|' || typeof(ok) || '|' || coalesce(flag, '-') || '|' || label FROM jt"),
        "12345678901234567890.123456789|2|1|1|integer|-|false"
    );
    import_json(
        &fx,
        r#"[{"id": 2, "flag": false}]"#,
        &["id", "flag"],
        JsonLayout::Array,
        false,
        false,
    )
    .await
    .unwrap()
    .commit()
    .await
    .unwrap();
    assert_eq!(
        fx.text("SELECT flag || typeof(flag) FROM jt WHERE id = 2"),
        "0integer"
    );
}

#[tokio::test]
async fn json_missing_and_unexpected_keys_follow_their_settings() {
    let fx = sqlite_fixture(JT, "");
    let cols = ["id", "label"];
    let err = import_json(&fx, MISSING, &cols, JsonLayout::Lines, false, false)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), MISSING_TEXT);
    import_json(&fx, MISSING, &cols, JsonLayout::Lines, true, false)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        fx.text("SELECT count(*) || '|' || count(label) FROM jt"),
        "2|1"
    );
    let err = import_json(&fx, EXTRA, &cols, JsonLayout::Lines, false, false)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), EXTRA_TEXT);
    import_json(&fx, EXTRA, &cols, JsonLayout::Lines, false, true)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    assert_eq!(
        fx.text("SELECT group_concat(label, ',' ORDER BY id) FROM jt WHERE id > 2"),
        "c,d"
    );
}
