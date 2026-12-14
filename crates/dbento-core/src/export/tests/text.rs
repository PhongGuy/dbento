use std::path::Path;

use super::{batch, col, copy_fixture, copy_text, render, untyped};
use crate::export::{
    ExportError, ExportFormat, ExportFormatKind, ExportOptions, ExportWriter, RowView, RowWritten,
    cell_text, document_json, json_literal,
};
use crate::{CellRef, is_numeric_type};

#[test]
fn tsv_csv_and_json_write_what_copy_writes() {
    let (cols, b) = copy_fixture();
    let rows = "1\t\"x\ty\"\t\t\\x00ff\n2\t\"say \"\"hi\"\"\"\t\"l1\nl2\"\t\\x";
    assert_eq!(copy_text(&ExportFormat::Tsv, &cols, false, &b), rows);
    assert_eq!(
        copy_text(&ExportFormat::Tsv, &cols, true, &b),
        format!("a\tb\tc\td\n{rows}")
    );
    assert_eq!(
        copy_text(&ExportFormat::Csv, &cols, true, &b),
        "a,b,c,d\n1,x\ty,,\\x00ff\n2,\"say \"\"hi\"\"\",\"l1\nl2\",\\x"
    );
    assert_eq!(
        copy_text(&ExportFormat::Json, &cols, true, &b),
        "[\n  {\"a\": 1, \"b\": \"x\\ty\", \"c\": null, \"d\": \"\\\\x00ff\"},\n  \
         {\"a\": 2, \"b\": \"say \\\"hi\\\"\", \"c\": \"l1\\nl2\", \"d\": \"\\\\x\"}\n]"
    );
}

#[test]
fn csv_tells_null_from_empty_text_while_tsv_leaves_both_empty() {
    let cols = untyped(&["a", "b", "c"]);
    let b = batch(
        3,
        &[&[
            (CellRef::Text("1"), true),
            (CellRef::Text(""), false),
            (CellRef::Null, false),
        ]],
    );
    assert_eq!(
        copy_text(&ExportFormat::Csv, &cols, true, &b),
        "a,b,c\n1,\"\","
    );
    assert_eq!(
        copy_text(&ExportFormat::Tsv, &cols, true, &b),
        "a\tb\tc\n1\t\t"
    );
}

#[test]
fn json_literals_follow_the_column_type() {
    assert_eq!(
        json_literal(CellRef::Text("t"), "bool", Some(16), false),
        "true"
    );
    assert_eq!(
        json_literal(CellRef::Text("false"), "boolean", None, false),
        "false"
    );
    assert_eq!(
        json_literal(CellRef::Text("1.5e3"), "numeric", Some(1700), false),
        "1.5e3"
    );
    assert_eq!(
        json_literal(CellRef::Text("12"), "text", Some(25), false),
        "\"12\""
    );
    assert_eq!(
        json_literal(CellRef::Text("007"), "", None, false),
        "\"007\""
    );
    assert_eq!(json_literal(CellRef::Text("12"), "", None, false), "\"12\"");
    assert_eq!(json_literal(CellRef::Text("12"), "TEXT", None, true), "12");
    assert_eq!(json_literal(CellRef::Null, "text", Some(25), false), "null");
    assert_eq!(
        json_literal(CellRef::Text("NaN"), "float8", Some(701), false),
        "\"NaN\""
    );
    assert_eq!(
        json_literal(CellRef::Text("Infinity"), "numeric", Some(1700), false),
        "\"Infinity\""
    );
}

#[test]
fn an_untyped_value_is_a_json_number_only_when_stored_as_one() {
    let cols = untyped(&["v"]);
    let b = batch(
        1,
        &[
            &[(CellRef::Text("12"), false)],
            &[(CellRef::Text("12"), true)],
            &[(CellRef::Text("1.5"), true)],
        ],
    );
    assert_eq!(
        copy_text(&ExportFormat::Json, &cols, false, &b),
        "[\n  {\"v\": \"12\"},\n  {\"v\": 12},\n  {\"v\": 1.5}\n]"
    );
}

#[test]
fn cell_text_is_the_whole_value() {
    assert_eq!(cell_text(CellRef::Null), "");
    assert_eq!(cell_text(CellRef::Bytes(&[])), "\\x");
    assert_eq!(cell_text(CellRef::Bytes(&[0x00, 0xff])), "\\x00ff");
    assert_eq!(cell_text(CellRef::Text("héllo")), "héllo");
}

#[test]
fn a_document_that_will_not_decode_is_a_json_string() {
    assert_eq!(document_json("{\"a\":1}"), "{\"a\":1}");
    assert_eq!(
        document_json("/* undecodable document: x */"),
        "\"/* undecodable document: x */\""
    );
}

#[cfg(feature = "dynamodb")]
#[test]
fn json_writes_a_row_s_document_when_asked() {
    use crate::value::{BatchBuilder, DocFormat};
    let mut b = BatchBuilder::new(1).with_document_format(DocFormat::DynamoJson);
    assert!(
        b.push_document_row(&[CellRef::Text("x")], |_| false, br#"{"pk":{"S":"x"}}"#)
            .is_none()
    );
    let batch = b.finish();
    let doc = batch.document(0).unwrap().to_extended_json(false);
    assert!(doc.starts_with('{'), "{doc}");
    let cols = untyped(&["pk"]);
    let o = ExportOptions::default().with_documents(true);
    let (out, _) = render(&ExportFormat::Json, &cols, o, &batch);
    assert_eq!(String::from_utf8(out).unwrap(), format!("[\n  {doc}\n]\n"));
    let (out, _) = render(&ExportFormat::Json, &cols, ExportOptions::default(), &batch);
    assert_eq!(String::from_utf8(out).unwrap(), "[\n  {\"pk\": \"x\"}\n]\n");
}

#[test]
fn a_file_ends_in_one_newline_and_an_empty_json_result_is_an_empty_array() {
    let (cols, b) = copy_fixture();
    let (out, summary) = render(&ExportFormat::Csv, &cols, ExportOptions::default(), &b);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.ends_with("\\x\n") && !text.ends_with("\n\n"),
        "{text:?}"
    );
    assert_eq!(
        (
            summary.rows,
            summary.cells_cut,
            summary.skipped_rows,
            summary.truncated
        ),
        (2, 0, 0, None)
    );
    let empty = batch(4, &[]);
    assert_eq!(
        render(&ExportFormat::Json, &cols, ExportOptions::default(), &empty).0,
        b"[]\n"
    );
    assert_eq!(
        render(&ExportFormat::Csv, &cols, ExportOptions::default(), &empty).0,
        b"a,b,c,d\n"
    );
    let bare = ExportOptions::default().with_headers(false);
    assert!(
        render(&ExportFormat::Tsv, &cols, bare, &empty).0.is_empty(),
        "nothing written, not even a newline"
    );
}

#[test]
fn a_row_short_of_cells_is_left_out_and_counted() {
    let cols = untyped(&["a", "b"]);
    let mut out = Vec::new();
    let mut w = ExportWriter::new(
        &ExportFormat::Csv,
        &cols,
        ExportOptions::default(),
        &mut out,
    )
    .unwrap();
    assert_eq!(
        w.write_row(RowView::new(&[CellRef::Text("1")], &[true]))
            .unwrap(),
        RowWritten::Written
    );
    w.write_row(RowView::new(
        &[CellRef::Text("2"), CellRef::Text("x")],
        &[true, false],
    ))
    .unwrap();
    let summary = w.finish().unwrap();
    assert_eq!((summary.rows, summary.skipped_rows), (1, 1));
    assert_eq!(out, b"a,b\n2,x\n");
}

struct Broken;
impl std::io::Write for Broken {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("disk full"))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("disk full"))
    }
}

#[test]
fn a_failing_output_is_an_io_error() {
    let (cols, b) = copy_fixture();
    let result = ExportWriter::new(&ExportFormat::Csv, &cols, ExportOptions::default(), Broken)
        .and_then(|mut w| {
            w.write_batch(&b)?;
            w.finish()
        });
    assert!(matches!(result, Err(ExportError::Io { .. })), "{result:?}");
}

#[test]
fn the_extension_names_the_format_in_any_case() {
    use ExportFormatKind as K;
    for (file, kind) in [
        ("r.csv", Some(K::Csv)),
        ("r.TSV", Some(K::Tsv)),
        ("r.Json", Some(K::Json)),
        ("r.txt", None),
        ("r", None),
        (".csv", None),
    ] {
        assert_eq!(K::from_extension(Path::new(file)), kind, "{file}");
    }
    assert_eq!(
        [K::Csv, K::Tsv, K::Json].map(K::extension),
        ["csv", "tsv", "json"]
    );
    assert_eq!(ExportFormat::from_kind(K::Json), Some(ExportFormat::Json));
    assert_eq!(ExportFormat::Tsv.kind(), K::Tsv);
}

#[test]
fn numeric_columns_follow_the_pg_oid_else_the_declared_type() {
    for oid in [20, 21, 23, 700, 701, 1700] {
        assert!(col("n", "", Some(oid)).is_numeric(), "{oid}");
    }
    assert!(!is_numeric_type("INTEGER", Some(25)), "the oid wins");
    for t in [
        "integer",
        "BIGINT",
        "real",
        "FLOAT",
        "double precision",
        "NUMERIC(10,2)",
        "decimal",
    ] {
        assert!(is_numeric_type(t, None), "{t}");
    }
    for t in ["", "TEXT", "BLOB", "DATE", "VARCHAR(5)"] {
        assert!(!is_numeric_type(t, None), "{t}");
    }
}

#[test]
fn a_writer_moves_to_a_blocking_thread() {
    fn send<T: Send>() {}
    send::<ExportWriter<Vec<u8>>>();
}

/// CSV or TSV of `b` under `cols` with formula escaping on or off, headers included.
fn escaped(
    format: &ExportFormat,
    cols: &[crate::ColumnInfo],
    b: &crate::ResultBatch,
    on: bool,
) -> String {
    let o = ExportOptions::default()
        .with_trailing_newline(false)
        .with_escape_formulas(on);
    String::from_utf8(render(format, cols, o, b).0).unwrap()
}

#[test]
fn formula_escaping_prefixes_each_trigger_in_csv_and_tsv() {
    let cols = untyped(&["a"]);
    // Each lead with its CSV and TSV field: a tab or CR still makes the field quoted after.
    let cases = [
        ("=1", "'=1", "'=1"),
        ("+1", "'+1", "'+1"),
        ("-1", "'-1", "'-1"),
        ("@1", "'@1", "'@1"),
        ("\t1", "'\t1", "\"'\t1\""),
        ("\r1", "\"'\r1\"", "\"'\r1\""),
    ];
    for (text, csv, tsv) in cases {
        let b = batch(1, &[&[(CellRef::Text(text), false)]]);
        let got = escaped(&ExportFormat::Csv, &cols, &b, true);
        assert_eq!(got, format!("a\n{csv}"), "{text:?}");
        let got = escaped(&ExportFormat::Tsv, &cols, &b, true);
        assert_eq!(got, format!("a\n{tsv}"), "{text:?}");
    }
}

#[test]
fn formula_escaping_spares_numbers_in_a_numeric_column_without_the_stored_flag() {
    let cols = vec![
        col("i", "int4", Some(23)),
        col("d", "numeric", Some(1700)),
        col("t", "text", Some(25)),
    ];
    let b = batch(
        3,
        &[
            &[
                (CellRef::Text("-5"), false),
                (CellRef::Text("-1.5e3"), false),
                (CellRef::Text("-5"), false),
            ],
            &[
                (CellRef::Text("-Infinity"), false),
                (CellRef::Text("NaN"), false),
                (CellRef::Text("=1"), false),
            ],
        ],
    );
    assert_eq!(
        escaped(&ExportFormat::Csv, &cols, &b, true),
        "i,d,t\n-5,-1.5e3,'-5\n'-Infinity,NaN,'=1"
    );
}

#[test]
fn formula_escaping_quotes_after_the_prefix() {
    let cols = untyped(&["a"]);
    let b = batch(1, &[&[(CellRef::Text("=a,b"), false)]]);
    assert_eq!(escaped(&ExportFormat::Csv, &cols, &b, true), "a\n\"'=a,b\"");
}

#[test]
fn formula_escaping_spares_stored_numbers_but_not_numeric_text() {
    let cols = untyped(&["n", "t"]);
    let b = batch(
        2,
        &[&[(CellRef::Text("-5"), true), (CellRef::Text("-5"), false)]],
    );
    assert_eq!(escaped(&ExportFormat::Csv, &cols, &b, true), "n,t\n-5,'-5");
    assert_eq!(
        escaped(&ExportFormat::Tsv, &cols, &b, true),
        "n\tt\n-5\t'-5"
    );
}

#[test]
fn formula_escaping_covers_headers_and_leaves_null_and_empty_alone() {
    let cols = untyped(&["=SUM(A1)", "b", "c"]);
    let b = batch(
        3,
        &[&[
            (CellRef::Null, false),
            (CellRef::Text(""), false),
            (CellRef::Text("ok"), false),
        ]],
    );
    assert_eq!(
        escaped(&ExportFormat::Csv, &cols, &b, true),
        "'=SUM(A1),b,c\n,\"\",ok"
    );
    assert_eq!(
        escaped(&ExportFormat::Tsv, &cols, &b, true),
        "'=SUM(A1)\tb\tc\n\t\tok"
    );
}

#[test]
fn formula_escaping_is_off_by_default_and_ignored_by_other_formats() {
    assert!(!ExportOptions::default().escape_formulas);
    let cols = untyped(&["=h"]);
    let b = batch(1, &[&[(CellRef::Text("=1+1"), false)]]);
    assert_eq!(escaped(&ExportFormat::Csv, &cols, &b, false), "=h\n=1+1");
    assert_eq!(escaped(&ExportFormat::Tsv, &cols, &b, false), "=h\n=1+1");
    assert_eq!(
        escaped(&ExportFormat::JsonLines, &cols, &b, true),
        "{\"=h\": \"=1+1\"}"
    );
    assert_eq!(
        escaped(&ExportFormat::Markdown, &cols, &b, true),
        "| =h |\n| --- |\n| =1+1 |"
    );
}
