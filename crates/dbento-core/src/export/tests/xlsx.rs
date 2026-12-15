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
    /// A number shown through a custom format: the format code and the value in whole
    /// milliseconds (serial days times 86,400,000), so a test compares it exactly.
    Fmt(String, i64),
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
    read_book(bytes).remove(0)
}

/// The custom number format code behind each cell style index, `None` for a built-in one.
fn style_formats(zip: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>) -> Vec<Option<String>> {
    let Some(xml) = part(zip, "xl/styles.xml") else {
        return Vec::new();
    };
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let codes: Vec<(String, String)> = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "numFmt")
        .map(|n| {
            let id = n.attribute("numFmtId").unwrap().to_owned();
            (id, n.attribute("formatCode").unwrap().to_owned())
        })
        .collect();
    doc.descendants()
        .filter(|n| n.tag_name().name() == "cellXfs")
        .flat_map(|xfs| xfs.children().filter(|n| n.tag_name().name() == "xf"))
        .map(|xf| {
            let id = xf.attribute("numFmtId").unwrap_or("0");
            codes.iter().find(|(i, _)| i == id).map(|(_, c)| c.clone())
        })
        .collect()
}

/// Every worksheet in order, each as `read_sheet` reads the first.
fn read_book(bytes: &[u8]) -> Vec<Vec<Vec<XCell>>> {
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
    let formats = style_formats(&mut zip);
    let mut book = Vec::new();
    for n in 1.. {
        let Some(xml) = part(&mut zip, &format!("xl/worksheets/sheet{n}.xml")) else {
            break;
        };
        assert!(
            !xml.contains("<f>") && !xml.contains("<f "),
            "no cell holds a formula"
        );
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let sheet = doc
            .descendants()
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
                    let format = c
                        .attribute("s")
                        .and_then(|i| formats.get(i.parse::<usize>().unwrap()).cloned())
                        .flatten();
                    cells.push(match c.attribute("t") {
                        Some("s") => XCell::Str(shared[value.parse::<usize>().unwrap()].clone()),
                        Some("inlineStr") => XCell::Str(unescape(&text_of(c))),
                        Some("str") => XCell::Str(unescape(value)),
                        Some("b") => XCell::Bool(value == "1"),
                        _ if value.is_empty() => XCell::Empty,
                        _ => match format {
                            Some(code) => {
                                let days: f64 = value.parse().unwrap();
                                #[allow(clippy::cast_possible_truncation)]
                                let ms = (days * 86_400_000.0).round() as i64;
                                XCell::Fmt(code, ms)
                            }
                            None => XCell::Num(value.parse().unwrap()),
                        },
                    });
                }
                cells
            })
            .collect();
        book.push(sheet);
    }
    book
}

fn xlsx(
    cols: &[ColumnInfo],
    rows: &[&[(CellRef<'_>, bool)]],
    options: ExportOptions,
) -> (Vec<Vec<XCell>>, ExportSummary) {
    let (out, summary) = render(&ExportFormat::Xlsx, cols, options, &batch(cols.len(), rows));
    (read_sheet(&out), summary)
}

/// One column's cells; an `oid` of 0 is a column from an engine without Postgres oids.
fn one_column(type_name: &str, oid: u32, values: &[&str]) -> Vec<XCell> {
    let rows: Vec<[(CellRef<'_>, bool); 1]> =
        values.iter().map(|v| [(CellRef::Text(v), false)]).collect();
    let rows: Vec<&[(CellRef<'_>, bool)]> = rows.iter().map(|r| &r[..]).collect();
    let o = ExportOptions::default().with_headers(false);
    let oid = Some(oid).filter(|o| *o != 0);
    let (sheet, _) = xlsx(&[col("v", type_name, oid)], &rows, o);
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
            fmt("yyyy-mm-dd hh:mm:ss", ms(DEC_11, 10, 0, 0, 0))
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

/// Writes each of `values` as an int4 row into a book of `sheet_rows`-row sheets, at most
/// `sheets` of them; returns what each write answered, the summary and the book.
fn spill(
    headers: bool,
    sheet_rows: u32,
    sheets: u32,
    values: &[&str],
) -> (Vec<RowWritten>, ExportSummary, Vec<Vec<Vec<XCell>>>) {
    let cols = [col("n", "int4", Some(23))];
    let mut out = Vec::new();
    let o = ExportOptions::default().with_headers(headers);
    let mut w = ExportWriter::new(&ExportFormat::Xlsx, &cols, o, &mut out).unwrap();
    w.set_xlsx_sheet_rows(sheet_rows);
    w.set_xlsx_sheets(sheets);
    let answers = values
        .iter()
        .map(|n| {
            w.write_row(RowView::new(&[CellRef::Text(n)], &[false]))
                .unwrap()
        })
        .collect();
    let summary = w.finish().unwrap();
    (answers, summary, read_book(&out))
}

fn nums(values: &[f64]) -> Vec<Vec<XCell>> {
    values.iter().map(|n| vec![XCell::Num(*n)]).collect()
}

#[test]
fn a_full_sheet_spills_into_the_next_with_the_header_repeated() {
    let (answers, summary, book) = spill(true, 3, 256, &["1", "2", "3", "4", "5"]);
    assert!(
        answers.iter().all(|a| *a == RowWritten::Written),
        "{answers:?}"
    );
    assert_eq!(
        (summary.rows, summary.truncated, summary.sheets),
        (5, None, 3)
    );
    let header = vec![s("n")];
    let sheet = |values: &[f64]| {
        let mut rows = vec![header.clone()];
        rows.extend(nums(values));
        rows
    };
    assert_eq!(
        book,
        [sheet(&[1.0, 2.0]), sheet(&[3.0, 4.0]), sheet(&[5.0])]
    );
}

#[test]
fn without_headers_a_spilled_sheet_holds_only_rows() {
    let (_, summary, book) = spill(false, 3, 256, &["1", "2", "3", "4", "5"]);
    assert_eq!((summary.rows, summary.sheets), (5, 2));
    assert_eq!(book, [nums(&[1.0, 2.0, 3.0]), nums(&[4.0, 5.0])]);
}

#[test]
fn an_exactly_full_sheet_opens_no_empty_one() {
    let (_, summary, book) = spill(false, 3, 256, &["1", "2", "3"]);
    assert_eq!((summary.truncated, summary.sheets), (None, 1));
    assert_eq!(book.len(), 1);
}

#[test]
fn a_book_out_of_sheets_refuses_the_next_row_and_says_so() {
    let (answers, summary, book) = spill(false, 3, 2, &["1", "2", "3", "4", "5", "6", "7", "8"]);
    assert!(
        answers[..6].iter().all(|a| *a == RowWritten::Written),
        "{answers:?}"
    );
    assert!(
        answers[6..].iter().all(|a| *a == RowWritten::Full),
        "{answers:?}"
    );
    assert_eq!(
        (summary.rows, summary.truncated, summary.sheets),
        (6, Some(ExportCut::XlsxRowLimit), 2)
    );
    assert_eq!(book, [nums(&[1.0, 2.0, 3.0]), nums(&[4.0, 5.0, 6.0])]);

    let cols = [col("n", "int4", Some(23))];
    let mut out = Vec::new();
    let mut w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &cols,
        ExportOptions::default(),
        &mut out,
    )
    .unwrap();
    w.set_xlsx_sheet_rows(3);
    w.set_xlsx_sheets(1);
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
}

#[test]
fn a_book_holds_256_sheets_by_default() {
    let cols = [col("n", "int4", Some(23))];
    let w = ExportWriter::new(
        &ExportFormat::Xlsx,
        &cols,
        ExportOptions::default(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(w.xlsx_sheets(), Some(256));
}

#[test]
fn a_text_format_reports_no_sheets() {
    let (_, summary) = render(
        &ExportFormat::Csv,
        &[col("n", "int4", Some(23))],
        ExportOptions::default(),
        &batch(1, &[&[(CellRef::Text("1"), false)]]),
    );
    assert_eq!(summary.sheets, 0);
}

/// Milliseconds since Excel's day 0 for a day serial plus a time of day.
fn ms(serial: i64, h: i64, m: i64, sec: i64, milli: i64) -> i64 {
    serial * 86_400_000 + ((h * 60 + m) * 60 + sec) * 1_000 + milli
}

fn fmt(code: &str, ms: i64) -> XCell {
    XCell::Fmt(code.to_owned(), ms)
}

/// 2026-12-11 as an Excel day serial.
const DEC_11: i64 = 46_367;

#[test]
fn dates_times_and_timestamps_are_typed_cells_with_a_matching_format() {
    let day = "yyyy-mm-dd";
    let clock = "hh:mm:ss";
    let stamp = "yyyy-mm-dd hh:mm:ss";
    let stamp_ms = "yyyy-mm-dd hh:mm:ss.000";
    assert_eq!(
        one_column("date", 1082, &["2026-12-11"]),
        [fmt(day, ms(DEC_11, 0, 0, 0, 0))]
    );
    assert_eq!(
        one_column("time", 1083, &["10:30:00", "23:59:59.5"]),
        [
            fmt(clock, ms(0, 10, 30, 0, 0)),
            fmt("hh:mm:ss.000", ms(0, 23, 59, 59, 500))
        ]
    );
    assert_eq!(
        one_column(
            "timestamp",
            1114,
            &[
                "2026-12-11 10:30:00",
                "2026-12-11T10:30:00.250",
                "2026-12-11 10:30:00.123000"
            ]
        ),
        [
            fmt(stamp, ms(DEC_11, 10, 30, 0, 0)),
            fmt(stamp_ms, ms(DEC_11, 10, 30, 0, 250)),
            fmt(stamp_ms, ms(DEC_11, 10, 30, 0, 123)),
        ]
    );
    assert_eq!(
        one_column(
            "timestamptz",
            1184,
            &["2026-12-11 10:30:00+00", "2026-12-11 10:30:00Z"]
        ),
        [
            fmt(stamp, ms(DEC_11, 10, 30, 0, 0)),
            fmt(stamp, ms(DEC_11, 10, 30, 0, 0))
        ]
    );
    assert_eq!(
        one_column("DATE", 0, &["1900-03-01"]),
        [fmt(day, ms(61, 0, 0, 0, 0))]
    );
    assert_eq!(
        one_column("datetime2(7)", 0, &["2026-12-11 10:30:00.1000000"]),
        [fmt(stamp_ms, ms(DEC_11, 10, 30, 0, 100))]
    );
    assert_eq!(
        one_column(
            "timestamp with time zone",
            0,
            &["2026-12-11 10:30:00+00:00"]
        ),
        [fmt(stamp, ms(DEC_11, 10, 30, 0, 0))]
    );
    assert_eq!(
        one_column("datetimeoffset", 0, &["2026-12-11 10:30:00.0000000 +00:00"]),
        [fmt(stamp, ms(DEC_11, 10, 30, 0, 0))]
    );
    assert_eq!(
        one_column("TIME_NS", 0, &["12:00:00.123000000"]),
        [fmt("hh:mm:ss.000", ms(0, 12, 0, 0, 123))]
    );
}

#[test]
fn a_date_excel_cannot_hold_exactly_stays_text() {
    let keep = |type_name: &str, oid: u32, values: &[&str]| {
        assert_eq!(
            one_column(type_name, oid, values),
            values.iter().map(|v| s(v)).collect::<Vec<_>>(),
            "{type_name}"
        );
    };
    keep(
        "timestamptz",
        1184,
        &[
            "2026-12-11 10:30:00+02",
            "2026-12-11 10:30:00-05:30",
            "2026-12-11 10:30:00.123456+00",
        ],
    );
    keep(
        "timestamp",
        1114,
        &[
            "2026-12-11 10:30:00.123456",
            "infinity",
            "-infinity",
            "0044-03-15 12:00:00 BC",
            "1899-12-31 00:00:00",
            "10000-01-01 00:00:00",
            "2026-12-11 10:30:60",
            "2026-12-11 24:00:00",
            "2026-12-11  10:30:00",
            " 2026-12-11 10:30:00",
        ],
    );
    keep(
        "date",
        1082,
        &[
            "1900-02-29",
            "2026-02-30",
            "2026-13-01",
            "0000-00-00",
            "2026-1-5",
            "12/11/2026",
        ],
    );
    keep(
        "time",
        1083,
        &[
            "24:00:00",
            "838:59:59",
            "-01:00:00",
            "10:30",
            "10:30:00.0001",
        ],
    );
    keep("datetimeoffset", 0, &["2026-12-11 10:30:00.0000000 +02:00"]);
    keep("TIME_NS", 0, &["12:00:00.123456789"]);
    keep("timetz", 1266, &["10:30:00+00"]);
    keep("interval", 1186, &["1 day"]);
    keep("text", 25, &["2026-12-11", "10:30:00"]);
    keep("date", 0, &["ISODate('2026-12-11T10:30:00Z')"]);
}

#[test]
fn a_stored_number_in_a_date_column_stays_a_number() {
    let o = ExportOptions::default().with_headers(false);
    let (sheet, _) = xlsx(
        &[col("d", "DATE", None)],
        &[&[(CellRef::Text("1765448400"), true)]],
        o,
    );
    assert_eq!(sheet, [[XCell::Num(1_765_448_400.0)]]);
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

/// A full first sheet, its spill and an emoji cell at the limit opened by LibreOffice; the
/// CSV conversion reads the first sheet only. Run by hand.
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
    // One row past a full first sheet, so the book spills into a second.
    for n in 1u64..=1_048_576 {
        let text = n.to_string();
        let s = if n == 1 { emoji.as_str() } else { "x" };
        let written = w
            .write_row(RowView::new(
                &[CellRef::Text(&text), CellRef::Text(s)],
                &[false, false],
            ))
            .unwrap();
        assert_eq!(written, RowWritten::Written);
    }
    let summary = w.finish().unwrap();
    assert_eq!((summary.rows, summary.sheets), (1_048_576, 2));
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

/// Date cells opened by LibreOffice show through their number formats. Run by hand.
#[test]
#[ignore = "needs soffice on PATH"]
fn libreoffice_shows_date_cells_through_their_formats() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dates.xlsx");
    let cols = [
        col("d", "date", Some(1082)),
        col("t", "time", Some(1083)),
        col("ts", "timestamp", Some(1114)),
    ];
    let file = std::fs::File::create(&path).unwrap();
    let mut w =
        ExportWriter::new(&ExportFormat::Xlsx, &cols, ExportOptions::default(), file).unwrap();
    w.write_row(RowView::new(
        &[
            CellRef::Text("2026-12-11"),
            CellRef::Text("10:30:00.250"),
            CellRef::Text("1900-03-01 23:59:59"),
        ],
        &[false; 3],
    ))
    .unwrap();
    w.finish().unwrap();
    let status = std::process::Command::new("soffice")
        .args(["--headless", "--convert-to", "csv", "--outdir"])
        .arg(dir.path())
        .arg(&path)
        .status()
        .expect("soffice on PATH");
    assert!(status.success(), "soffice failed");
    let csv = std::fs::read_to_string(dir.path().join("dates.csv")).unwrap();
    // LibreOffice prints a fraction without its trailing zeros; Excel shows all three digits.
    assert_eq!(
        csv.lines().collect::<Vec<_>>(),
        ["d,t,ts", "2026-12-11,10:30:00.25,1900-03-01 23:59:59"]
    );
}
