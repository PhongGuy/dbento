use std::io::Read as _;

use super::{batch, col, render};
use crate::export::{
    ExportCut, ExportError, ExportFormat, ExportOptions, ExportSummary, ExportWriter, RowView,
    RowWritten,
};
use crate::{CellRef, ColumnInfo};

#[derive(Debug, Clone, PartialEq)]
enum XCell {
    Empty,
    Str(String),
    Num(f64),
    Bool(bool),
}

fn part(zip: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>, name: &str) -> Option<String> {
    let mut file = zip.by_name(name).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    Some(text)
}

/// Decodes OOXML's `_xHHHH_` escapes, as Excel reads cell text.
fn unescape(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("_x") {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let code = tail
            .get(2..6)
            .filter(|_| tail.as_bytes().get(6) == Some(&b'_'))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        match code {
            Some(c) => {
                out.push(c);
                rest = &tail[7..];
            }
            None => {
                out.push_str("_x");
                rest = &tail[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn text_of(node: roxmltree::Node<'_, '_>) -> String {
    node.descendants()
        .filter(|n| n.tag_name().name() == "t")
        .filter_map(|n| n.text())
        .collect()
}

fn column_of(cell_ref: &str) -> usize {
    cell_ref
        .bytes()
        .take_while(u8::is_ascii_uppercase)
        .fold(0, |n, b| n * 26 + usize::from(b - b'A' + 1))
        - 1
}

/// The first worksheet's rows, shared and inline strings resolved, gaps as `Empty`.
fn read_sheet(bytes: &[u8]) -> Vec<Vec<XCell>> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let shared: Vec<String> = part(&mut zip, "xl/sharedStrings.xml")
        .map(|xml| {
            let doc = roxmltree::Document::parse(&xml).unwrap();
            doc.descendants()
                .filter(|n| n.tag_name().name() == "si")
                .map(|si| unescape(&text_of(si)))
                .collect()
        })
        .unwrap_or_default();
    let xml = part(&mut zip, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        !xml.contains("<f>") && !xml.contains("<f "),
        "no cell holds a formula"
    );
    let doc = roxmltree::Document::parse(&xml).unwrap();
    doc.descendants()
        .filter(|n| n.tag_name().name() == "row")
        .map(|row| {
            let mut cells = Vec::new();
            for c in row.children().filter(|n| n.tag_name().name() == "c") {
                cells.resize(column_of(c.attribute("r").unwrap()), XCell::Empty);
                let value = c
                    .children()
                    .find(|n| n.tag_name().name() == "v")
                    .and_then(|v| v.text())
                    .unwrap_or("");
                cells.push(match c.attribute("t") {
                    Some("s") => XCell::Str(shared[value.parse::<usize>().unwrap()].clone()),
                    Some("inlineStr") => XCell::Str(unescape(&text_of(c))),
                    Some("str") => XCell::Str(unescape(value)),
                    Some("b") => XCell::Bool(value == "1"),
                    _ if value.is_empty() => XCell::Empty,
                    _ => XCell::Num(value.parse().unwrap()),
                });
            }
            cells
        })
        .collect()
}

fn xlsx(
    cols: &[ColumnInfo],
    rows: &[&[(CellRef<'_>, bool)]],
    options: ExportOptions,
) -> (Vec<Vec<XCell>>, ExportSummary) {
    let (out, summary) = render(&ExportFormat::Xlsx, cols, options, &batch(cols.len(), rows));
    (read_sheet(&out), summary)
}

fn one_column(type_name: &str, oid: u32, values: &[&str]) -> Vec<XCell> {
    let rows: Vec<[(CellRef<'_>, bool); 1]> =
        values.iter().map(|v| [(CellRef::Text(v), false)]).collect();
    let rows: Vec<&[(CellRef<'_>, bool)]> = rows.iter().map(|r| &r[..]).collect();
    let o = ExportOptions::default().with_headers(false);
    let (sheet, _) = xlsx(&[col("v", type_name, Some(oid))], &rows, o);
    sheet.into_iter().map(|mut r| r.remove(0)).collect()
}

fn s(text: &str) -> XCell {
    XCell::Str(text.to_owned())
}

#[test]
fn cells_keep_their_kind_and_nothing_becomes_a_formula() {
    let cols = [
        col("id", "int4", Some(23)),
        col("name", "text", Some(25)),
        col("flag", "bool", Some(16)),
        col("big", "int8", Some(20)),
        col("price", "numeric", Some(1700)),
        col("raw", "bytea", Some(17)),
        col("note", "text", Some(25)),
        col("at", "timestamptz", Some(1184)),
    ];
    let (sheet, summary) = xlsx(
        &cols,
        &[&[
            (CellRef::Text("1"), false),
            (CellRef::Text("=HYPERLINK(\"http://x\")"), false),
            (CellRef::Text("t"), false),
            (CellRef::Text("9007199254740993"), false),
            (CellRef::Text("12.50"), false),
            (CellRef::Bytes(&[0xde, 0xad]), false),
            (CellRef::Null, false),
            (CellRef::Text("2026-12-11 10:00:00+00"), false),
        ]],
        ExportOptions::default(),
    );
    assert_eq!(
        sheet[0],
        ["id", "name", "flag", "big", "price", "raw", "note", "at"]
            .map(s)
            .to_vec()
    );
    assert_eq!(
        sheet[1],
        vec![
            XCell::Num(1.0),
            s("=HYPERLINK(\"http://x\")"),
            XCell::Bool(true),
            s("9007199254740993"),
            XCell::Num(12.5),
            s("\\xdead"),
            XCell::Empty,
            s("2026-12-11 10:00:00+00")
        ]
    );
    assert_eq!(summary.rows, 1);
}

#[test]
fn a_number_stays_a_number_only_when_a_double_holds_it_exactly() {
    let got = one_column(
        "float8",
        701,
        &[
            "123456789012345",
            "1234567890123456",
            "0.000123",
            "-1.5",
            "NaN",
            "Infinity",
            " 1",
        ],
    );
    assert_eq!(
        got,
        vec![
            XCell::Num(123_456_789_012_345.0),
            s("1234567890123456"),
            XCell::Num(0.000123),
            XCell::Num(-1.5),
            s("NaN"),
            s("Infinity"),
            s(" 1")
        ]
    );
}

#[test]
fn control_characters_and_escape_lookalikes_read_back_as_written() {
    let values = [
        "a\u{0}b",
        "\u{1b}[31mred",
        "_x0041_",
        "tab\there",
        "line\nbreak",
        "<&>\"'",
    ];
    assert_eq!(one_column("text", 25, &values), values.map(s).to_vec());
}

#[test]
fn a_string_past_the_cell_limit_is_cut_and_counted() {
    let cols = [col("a", "text", Some(25)), col("b", "text", Some(25))];
    let (long, emoji) = ("a".repeat(40_000), "\u{1F600}".repeat(20_000));
    let (sheet, summary) = xlsx(
        &cols,
        &[&[
            (CellRef::Text(&long), false),
            (CellRef::Text(&emoji), false),
        ]],
        ExportOptions::default(),
    );
    assert_eq!(
        sheet[1],
        vec![
            XCell::Str("a".repeat(32_767)),
            XCell::Str("\u{1F600}".repeat(16_383))
        ]
    );
    assert_eq!(summary.cells_cut, 2);
}

#[test]
fn a_full_sheet_refuses_the_next_row_and_says_so() {
    let cols = [col("n", "int4", Some(23))];
    for (headers, fits) in [(true, 2usize), (false, 3)] {
        let mut out = Vec::new();
        let o = ExportOptions::default().with_headers(headers);
        let mut w = ExportWriter::new(&ExportFormat::Xlsx, &cols, o, &mut out).unwrap();
        w.set_xlsx_sheet_rows(3);
        let answers: Vec<RowWritten> = ["1", "2", "3", "4"]
            .iter()
            .map(|n| {
                w.write_row(RowView::new(&[CellRef::Text(n)], &[false]))
                    .unwrap()
            })
            .collect();
        let summary = w.finish().unwrap();
        assert!(
            answers[..fits].iter().all(|a| *a == RowWritten::Written),
            "{answers:?}"
        );
        assert!(
            answers[fits..].iter().all(|a| *a == RowWritten::Full),
            "{answers:?}"
        );
        assert_eq!(
            (summary.rows, summary.truncated),
            (fits as u64, Some(ExportCut::XlsxRowLimit))
        );
        assert_eq!(read_sheet(&out).len(), 3, "headers {headers}");
    }
    let mut out = Vec::new();
    let mut w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &cols,
        ExportOptions::default(),
        &mut out,
    )
    .unwrap();
    w.set_xlsx_sheet_rows(3);
    let b = batch(
        1,
        &[
            &[(CellRef::Text("1"), false)],
            &[(CellRef::Text("2"), false)],
            &[(CellRef::Text("3"), false)],
        ],
    );
    assert_eq!(w.write_batch(&b).unwrap(), RowWritten::Full);
    let summary = w.finish().unwrap();
    assert_eq!(
        (summary.rows, summary.truncated),
        (2, Some(ExportCut::XlsxRowLimit))
    );
    let mut out = Vec::new();
    let mut w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &cols,
        ExportOptions::default(),
        &mut out,
    )
    .unwrap();
    w.set_xlsx_sheet_rows(3);
    assert_eq!(
        w.write_batch(&batch(
            1,
            &[
                &[(CellRef::Text("1"), false)],
                &[(CellRef::Text("2"), false)]
            ]
        ))
        .unwrap(),
        RowWritten::Written
    );
    assert_eq!(
        w.finish().unwrap().truncated,
        None,
        "exactly full is not cut"
    );
}

#[test]
fn a_sheet_holds_excel_s_row_count_by_default() {
    let cols = [col("n", "int4", Some(23))];
    let w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &cols,
        ExportOptions::default(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(w.xlsx_sheet_rows(), Some(1_048_576));
    let csv = ExportWriter::new(
        &ExportFormat::Csv,
        &cols,
        ExportOptions::default(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(csv.xlsx_sheet_rows(), None);
}

#[test]
fn more_columns_than_a_sheet_holds_is_refused_before_writing() {
    let many: Vec<ColumnInfo> = (0..16_385)
        .map(|i| col(&format!("c{i}"), "text", None))
        .collect();
    let refused = ExportWriter::new(
        &ExportFormat::Xlsx,
        &many,
        ExportOptions::default(),
        Vec::new(),
    );
    assert!(
        matches!(
            refused,
            Err(ExportError::TooManyColumns { columns: 16_385 })
        ),
        "{:?}",
        refused.err()
    );
    assert!(
        ExportWriter::new(
            &ExportFormat::Xlsx,
            &many[..16_384],
            ExportOptions::default(),
            Vec::new()
        )
        .is_ok()
    );
}

#[test]
fn the_sheet_s_temp_files_go_to_the_asked_folder_and_leave_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<String> = (0..5_000).map(|i| format!("row {i}")).collect();
    let mut out = Vec::new();
    let options = ExportOptions::default().with_temp_dir(dir.path());
    let mut w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &[col("v", "text", Some(25))],
        options,
        &mut out,
    )
    .unwrap();
    for r in &rows {
        w.write_row(RowView::new(&[CellRef::Text(r)], &[false]))
            .unwrap();
    }
    w.finish().unwrap();
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no temp file left"
    );
    assert_eq!(read_sheet(&out).len(), 5_001);
}

/// A full sheet and an emoji cell at the limit opened by LibreOffice. Run by hand.
#[test]
#[ignore = "needs soffice on PATH and writes a million rows"]
fn libreoffice_reads_a_full_sheet_and_a_cell_at_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("full.xlsx");
    let cols = [col("n", "int4", Some(23)), col("s", "text", Some(25))];
    let emoji = "\u{1F600}".repeat(20_000);
    let file = std::fs::File::create(&path).unwrap();
    let mut w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &cols,
        ExportOptions::default().with_temp_dir(dir.path()),
        file,
    )
    .unwrap();
    for n in 1u64.. {
        let text = n.to_string();
        let s = if n == 1 { emoji.as_str() } else { "x" };
        if w.write_row(RowView::new(
            &[CellRef::Text(&text), CellRef::Text(s)],
            &[false, false],
        ))
        .unwrap()
            == RowWritten::Full
        {
            break;
        }
    }
    assert_eq!(w.finish().unwrap().rows, 1_048_575);
    let status = std::process::Command::new("soffice")
        .args(["--headless", "--convert-to", "csv", "--outdir"])
        .arg(dir.path())
        .arg(&path)
        .status()
        .expect("soffice on PATH");
    assert!(status.success(), "soffice failed");
    let csv = std::fs::read_to_string(dir.path().join("full.csv")).unwrap();
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some("n,s"));
    assert_eq!(
        lines
            .next()
            .map(|l| l.chars().filter(|c| *c == '\u{1F600}').count()),
        Some(16_383)
    );
    assert_eq!(csv.lines().count(), 1_048_576);
}
