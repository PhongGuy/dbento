use std::path::Path;

use super::{batch, copy_fixture, copy_text, render, untyped};
use crate::CellRef;
use crate::export::{ExportFormat, ExportFormatKind, ExportOptions};

#[test]
fn markdown_escapes_pipes_and_breaks_lines_inside_a_cell() {
    let (cols, b) = copy_fixture();
    assert_eq!(
        copy_text(&ExportFormat::Markdown, &cols, false, &b),
        "| a | b | c | d |\n| --- | --- | --- | --- |\n| 1 | x\ty | NULL | \\x00ff |\n| 2 | say \"hi\" | l1<br>l2 | \\x |"
    );
    let cols = untyped(&["a|b"]);
    let b = batch(1, &[&[(CellRef::Text("x|y\r\nz"), false)]]);
    assert_eq!(
        copy_text(&ExportFormat::Markdown, &cols, true, &b),
        "| a\\|b |\n| --- |\n| x\\|y<br>z |"
    );
}

#[test]
fn json_lines_write_one_parsable_object_per_row() {
    let (cols, b) = copy_fixture();
    let (out, summary) = render(
        &ExportFormat::JsonLines,
        &cols,
        ExportOptions::default(),
        &b,
    );
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text,
        "{\"a\": 1, \"b\": \"x\\ty\", \"c\": null, \"d\": \"\\\\x00ff\"}\n\
         {\"a\": 2, \"b\": \"say \\\"hi\\\"\", \"c\": \"l1\\nl2\", \"d\": \"\\\\x\"}\n"
    );
    let parsed: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(parsed[1]["c"], "l1\nl2");
    assert_eq!(summary.rows, 2);
    assert!(
        render(
            &ExportFormat::JsonLines,
            &cols,
            ExportOptions::default(),
            &batch(4, &[])
        )
        .0
        .is_empty(),
        "no rows, no lines"
    );
}

#[cfg(feature = "dynamodb")]
#[test]
fn json_lines_keep_each_document_on_its_own_line() {
    use crate::value::{BatchBuilder, DocFormat};
    let mut b = BatchBuilder::new(1).with_document_format(DocFormat::DynamoJson);
    for doc in [
        &br#"{"pk":{"S":"a"},"m":{"M":{"n":{"N":"1"}}}}"#[..],
        br#"{"pk":{"S":"b"}}"#,
    ] {
        assert!(
            b.push_document_row(&[CellRef::Null], |_| false, doc)
                .is_none()
        );
    }
    let o = ExportOptions::default().with_documents(true);
    let (out, _) = render(&ExportFormat::JsonLines, &untyped(&["pk"]), o, &b.finish());
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    for line in text.lines() {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
}

#[test]
fn every_format_has_its_extension() {
    use ExportFormatKind as K;
    for (file, kind) in [
        ("r.jsonl", K::JsonLines),
        ("r.NDJSON", K::JsonLines),
        ("r.md", K::Markdown),
        ("r.markdown", K::Markdown),
        ("r.sql", K::Insert),
        ("r.xlsx", K::Xlsx),
    ] {
        assert_eq!(K::from_extension(Path::new(file)), Some(kind), "{file}");
    }
    let all = [
        K::Csv,
        K::Tsv,
        K::Json,
        K::JsonLines,
        K::Markdown,
        K::Insert,
        K::Xlsx,
    ];
    assert_eq!(
        all.map(K::extension),
        ["csv", "tsv", "json", "jsonl", "md", "sql", "xlsx"]
    );
    assert_eq!(ExportFormat::from_kind(K::Insert), None);
    assert_eq!(
        ExportFormat::from_kind(K::Markdown),
        Some(ExportFormat::Markdown)
    );
}
