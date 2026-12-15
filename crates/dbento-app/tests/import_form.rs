//! The import form: CSV options, the default mapping, the request and the texts.
use crate::support::{Fx, fixture};
use dbento_app::import_data::{
    Delimiter, FormatChoice, ImportForm, NullChoice, PREVIEW_ROWS, PreviewCell, Quote, commit_ask,
    done_notice, error_text, preview_cells, production_ask, progress_text,
};
use dbento_core::data_import::{
    CsvOptions, ExtraKey, FileFormat, ImportError, JsonLayout, MissingKey, NullMarker, ReadError,
    TextEncoding, describe, guess_format, preview_file,
};
use dbento_core::{EditValue, RelationRef, SessionOptions};

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, Name TEXT, n INT, g INT GENERATED ALWAYS AS (n * 2) VIRTUAL);";

/// A form on `text`, previewed with or without a header, over a fresh fixture.
async fn opened_form(text: &str, header: bool) -> (Fx, ImportForm) {
    let fx = fixture(SETUP, "");
    let conn = fx.ws.declared("lite").unwrap();
    let target = describe(
        &fx.ws,
        conn,
        None,
        SessionOptions::default(),
        &RelationRef::new("main", "t"),
    )
    .await
    .unwrap();
    let path = fx.dir.path().join("in.csv");
    std::fs::write(&path, text).unwrap();
    let mut form = ImportForm::new(path, target);
    form.header = header;
    let preview = preview_file(form.path(), &form.format(), PREVIEW_ROWS);
    form.set_preview(preview);
    (fx, form)
}
fn some(s: &str) -> Option<String> {
    Some(s.to_owned())
}
fn text(s: &str) -> PreviewCell {
    PreviewCell::Text(s.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn options_default_to_dbento_csv_and_reach_the_reader() {
    let (_fx, mut form) = opened_form("id\n1\n", true).await;
    assert_eq!(form.csv_options(), CsvOptions::default());
    assert_eq!(
        (form.delimiter, form.quote, &form.null),
        (Delimiter::Comma, Quote::Double, &NullChoice::EmptyUnquoted)
    );
    form.delimiter = Delimiter::Semicolon;
    form.quote = Quote::Single;
    form.null = NullChoice::Text("\\N".to_owned());
    let o = form.csv_options();
    assert_eq!(
        (o.delimiter, o.quote, o.null),
        (b';', b'\'', NullMarker::Text("\\N".to_owned()))
    );
    form.delimiter = Delimiter::Tab;
    assert_eq!(form.csv_options().delimiter, b'\t');
    form.delimiter = Delimiter::Pipe;
    form.null = NullChoice::Never;
    assert_eq!(
        (form.csv_options().delimiter, form.csv_options().null),
        (b'|', NullMarker::Never)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_header_maps_by_name_and_none_maps_by_position() {
    let (_fx, form) = opened_form("ID,name,extra\n1,a,x\n", true).await;
    assert_eq!(form.file_columns(), ["ID", "name", "extra"]);
    assert_eq!(form.mapping(), [some("id"), some("Name"), None]);
    assert_eq!(form.table_columns(), ["id", "Name", "n", "g"]);
    let (_fx, form) = opened_form("1,a,2,9\n", false).await;
    assert_eq!(
        form.file_columns(),
        ["column1", "column2", "column3", "column4"]
    );
    assert_eq!(
        form.mapping(),
        [some("id"), some("Name"), some("n"), None],
        "g is generated, so skipped"
    );
    assert!(form.request().is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_request_carries_the_edited_mapping_or_says_why_not() {
    let (_fx, mut form) = opened_form("ID,name\n1,a\n", true).await;
    form.set_mapping(1, None);
    let req = form.request().unwrap();
    assert_eq!(
        (req.mapping.pairs(), &req.table),
        (&[(0, "id".to_owned())][..], &RelationRef::new("main", "t"))
    );
    form.set_mapping(0, None);
    assert_eq!(
        form.request().unwrap_err(),
        "no file column is mapped to a table column"
    );
    let (_fx, form) = opened_form("g\n1\n", true).await;
    assert_eq!(
        form.request().unwrap_err(),
        "column \"g\" cannot be written: it is generated or always an identity"
    );
    let (_fx, form) = opened_form("a,b\n1\n", true).await;
    assert_eq!(
        form.preview_error().as_deref(),
        Some("record 1 (line 2): record has 1 fields, expected 2")
    );
    assert_eq!(
        form.request().unwrap_err(),
        "record 1 (line 2): record has 1 fields, expected 2"
    );
}

#[test]
fn key_errors_name_the_checkbox_that_relaxes_them() {
    let read = |error| ImportError::Read {
        record: 2,
        line: 3,
        error,
    };
    assert_eq!(
        error_text(&read(ReadError::MissingKey { key: "k".into() })),
        "record 2 (line 3): the record has no key \"k\"; tick \"Missing keys are NULL\" to read it as NULL"
    );
    assert_eq!(
        error_text(&read(ReadError::UnexpectedKey { key: "z".into() })),
        "record 2 (line 3): the key \"z\" is not among the columns found in the file's first records; tick \"Ignore keys not in the preview\" to skip it"
    );
    assert_eq!(
        error_text(&ImportError::NoRows),
        "the file has no data rows"
    );
}

#[test]
fn texts() {
    let rel = RelationRef::new("main", "t");
    let cells = [
        EditValue::Text("1".into()),
        EditValue::Null,
        EditValue::Text(String::new()),
    ];
    assert_eq!(
        preview_cells(&cells),
        [text("1"), PreviewCell::Null, text("")],
        "one cell per value, a real NULL kept apart from text"
    );
    assert_eq!(
        (progress_text(1), progress_text(1500)),
        ("1 row sent".to_owned(), "1500 rows sent".to_owned())
    );
    assert_eq!(
        (
            done_notice(&rel, 2, true),
            done_notice(&rel, 1, true),
            done_notice(&rel, 2, false)
        ),
        (
            "2 rows added to t".to_owned(),
            "1 row added to t".to_owned(),
            "Import into t rolled back".to_owned()
        )
    );
    let plain = commit_ask(&rel, 2, None);
    assert_eq!(plain.title.to_string(), "Import into main.t");
    assert_eq!(
        plain.detail.as_ref().map(|d| d.to_string()).as_deref(),
        Some("2 rows added. Locks are held until you choose.")
    );
    assert_eq!(
        plain
            .choices
            .iter()
            .map(|c| (c.id, c.danger))
            .collect::<Vec<_>>(),
        [("apply-rollback", false), ("apply-commit", false)]
    );
    assert_eq!(
        (plain.default, plain.cancel, plain.sql.is_none()),
        (0, 0, true)
    );
    let prod = commit_ask(&rel, 1, Some("lite"));
    assert_eq!(
        prod.title.to_string(),
        "Import into main.t on production 'lite'"
    );
    assert_eq!(
        prod.detail.as_ref().map(|d| d.to_string()).as_deref(),
        Some("1 row added. Locks are held until you choose.")
    );
    assert!(prod.choices[1].danger);
    let ask = production_ask("lite", &rel);
    assert_eq!(ask.title.to_string(), "Import into production 'lite'?");
    assert_eq!(
        ask.choices
            .iter()
            .map(|c| (c.id, c.danger))
            .collect::<Vec<_>>(),
        [("import-ask-cancel", false), ("import-ask-run", true)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hidden_characters_in_the_file_show_escaped_once() {
    let (_fx, form) = opened_form("id,na\u{202e}me\n1,a\u{7}b\n2,\\N\n", true).await;
    assert_eq!(form.file_column_labels(), ["id", "na\\u{202e}me"]);
    let rows = &form.preview().unwrap().rows;
    assert_eq!(
        (preview_cells(&rows[0]), preview_cells(&rows[1])),
        (
            vec![text("1"), text("a\\u{7}b")],
            vec![text("2"), text("\\N")]
        ),
        "a control character is escaped; a plain backslash is not doubled"
    );
    let (_fx, form) = opened_form("id,name\n1,\"a\nb\tc\"\n2,\"x\\\r\n\"\n", true).await;
    let rows = &form.preview().unwrap().rows;
    assert_eq!(
        (preview_cells(&rows[0]), preview_cells(&rows[1])),
        (
            vec![text("1"), text("a\\u{a}b\\u{9}c")],
            vec![text("2"), text("x\\\\\\u{d}\\u{a}")]
        ),
        "line breaks and tabs keep a cell on one line; a backslash before one is doubled"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comma_stays_in_its_cell_and_the_word_null_is_text() {
    let (_fx, form) = opened_form("id,name\n1,\"Hopper, Jr.\"\n2,NULL\n3,\n", true).await;
    let rows = &form.preview().unwrap().rows;
    assert_eq!(
        rows.iter().map(|r| preview_cells(r)).collect::<Vec<_>>(),
        [
            vec![text("1"), text("Hopper, Jr.")],
            vec![text("2"), text("NULL")],
            vec![text("3"), PreviewCell::Null],
        ],
        "a quoted comma is one cell; only an empty field reads as NULL by default"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn json_choices_reach_the_reader_and_the_request_names_the_columns() {
    let fx = fixture(SETUP, "");
    let conn = fx.ws.declared("lite").unwrap();
    let target = describe(
        &fx.ws,
        conn,
        None,
        SessionOptions::default(),
        &RelationRef::new("main", "t"),
    )
    .await
    .unwrap();
    let path = fx.dir.path().join("in.jsonl");
    std::fs::write(&path, "{\"ID\": 1, \"name\": \"a\", \"extra\": 2}\n").unwrap();
    let guess = guess_format(&path);
    let mut form = ImportForm::guessed(path, target, &guess);
    assert_eq!(form.kind, FormatChoice::JsonLines);
    let preview = preview_file(form.path(), &form.format(), PREVIEW_ROWS);
    form.set_preview(preview);
    assert_eq!(form.file_columns(), ["ID", "name", "extra"]);
    assert_eq!(form.mapping(), [some("id"), some("Name"), None]);
    let req = form.request().unwrap();
    assert_eq!(req.columns, ["ID", "name", "extra"]);
    assert!(matches!(&req.format, FileFormat::Json(o)
        if o.layout == JsonLayout::Lines && o.missing == MissingKey::Error && o.extra == ExtraKey::Error));
    (form.missing_null, form.ignore_extra) = (true, true);
    let o = form.json_options();
    assert_eq!(
        (o.layout, o.missing, o.extra),
        (JsonLayout::Lines, MissingKey::Null, ExtraKey::Ignore)
    );
    form.kind = FormatChoice::JsonArray;
    assert_eq!(form.json_options().layout, JsonLayout::Array);
    form.kind = FormatChoice::Csv;
    assert!(matches!(form.format(), FileFormat::Csv(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_encoding_reaches_both_readers() {
    let (_fx, mut form) = opened_form("id\n1\n", true).await;
    assert_eq!(
        (form.kind, form.encoding),
        (FormatChoice::Csv, TextEncoding::auto())
    );
    let latin = TextEncoding::from_label("latin1").unwrap();
    form.encoding = latin;
    assert_eq!(
        (form.csv_options().encoding, form.json_options().encoding),
        (latin, latin)
    );
    assert_eq!(form.request().unwrap().columns, ["id"]);
}
