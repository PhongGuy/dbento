//! The writer's opt-ins: row and byte caps that cut at a row boundary, the hidden-character
//! escape for JSON text, and the count of CSV cells holding a hidden character.
use super::{batch, render, untyped};
use crate::export::{ExportCut, ExportError, ExportFormat, ExportOptions, ExportWriter};
use crate::{CellRef, ResultBatch};

/// One text column holding `values`, none stored as a number.
fn column(values: &[&'static str]) -> ResultBatch {
    let rows: Vec<[(CellRef<'static>, bool); 1]> =
        values.iter().map(|v| [(CellRef::Text(v), false)]).collect();
    let refs: Vec<&[(CellRef<'_>, bool)]> = rows.iter().map(|r| r.as_slice()).collect();
    batch(1, &refs)
}

fn capped(rows: Option<u64>, bytes: Option<u64>) -> ExportOptions {
    ExportOptions::default().with_caps(rows, bytes)
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8(out).unwrap()
}

#[test]
fn a_row_cap_stops_at_a_row_boundary_and_says_rows() {
    let cols = untyped(&["n"]);
    let (out, s) = render(
        &ExportFormat::JsonLines,
        &cols,
        capped(Some(3), None),
        &column(&["a", "b", "c", "d", "e"]),
    );
    assert_eq!(
        text(out),
        "{\"n\": \"a\"}\n{\"n\": \"b\"}\n{\"n\": \"c\"}\n"
    );
    assert_eq!((s.rows, s.truncated), (3, Some(ExportCut::Rows)));
    assert_eq!(s.columns, cols);
    let (_, s) = render(
        &ExportFormat::JsonLines,
        &cols,
        capped(Some(3), None),
        &column(&["a", "b", "c"]),
    );
    assert_eq!(
        (s.rows, s.truncated),
        (3, None),
        "exactly at the cap is whole"
    );
}

#[test]
fn a_byte_cap_counts_the_header_the_newlines_and_the_final_newline() {
    let (out, s) = render(
        &ExportFormat::Csv,
        &untyped(&["a"]),
        capped(None, Some(8)),
        &column(&["x1", "x2", "x3"]),
    );
    assert_eq!(text(out), "a\nx1\nx2\n");
    assert_eq!((s.rows, s.truncated), (2, Some(ExportCut::Bytes)));
}

#[test]
fn a_first_row_over_the_byte_cap_leaves_only_the_header() {
    let (out, s) = render(
        &ExportFormat::Csv,
        &untyped(&["a"]),
        capped(None, Some(3)),
        &column(&["xyzxyzxyzx"]),
    );
    assert_eq!(text(out), "a\n");
    assert_eq!((s.rows, s.truncated), (0, Some(ExportCut::Bytes)));
    let (out, s) = render(
        &ExportFormat::JsonLines,
        &untyped(&["a"]),
        capped(None, Some(3)),
        &column(&["x"]),
    );
    assert_eq!(text(out), "");
    assert_eq!((s.rows, s.truncated), (0, Some(ExportCut::Bytes)));
}

#[test]
fn a_header_over_the_byte_cap_writes_nothing() {
    let (out, s) = render(
        &ExportFormat::Csv,
        &untyped(&["long_name"]),
        capped(None, Some(4)),
        &column(&["v"]),
    );
    assert_eq!(text(out), "");
    assert_eq!((s.rows, s.truncated), (0, Some(ExportCut::Bytes)));
    let (out, s) = render(
        &ExportFormat::Csv,
        &untyped(&["long_name"]),
        capped(None, Some(4)),
        &column(&[]),
    );
    assert_eq!(
        (text(out), s.rows, s.truncated),
        (String::new(), 0, None),
        "no row was lost"
    );
}

#[test]
fn caps_are_refused_on_formats_without_one_line_per_row() {
    for format in [ExportFormat::Json, ExportFormat::Xlsx] {
        let r = ExportWriter::new(&format, &untyped(&["a"]), capped(Some(1), None), Vec::new());
        assert!(
            matches!(&r, Err(ExportError::Io { source }) if source.kind() == std::io::ErrorKind::InvalidInput),
            "{format:?}"
        );
    }
}

#[test]
fn the_hidden_escape_writes_json_that_parses_back_and_shows_no_hidden_character() {
    let cols = untyped(&["k\u{202e}"]);
    let b = column(&["v\u{e0041}\u{85}"]);
    let on = ExportOptions::default().with_escape_hidden(true);
    for format in [ExportFormat::JsonLines, ExportFormat::Json] {
        let out = text(render(&format, &cols, on.clone(), &b).0);
        assert!(
            !out.chars().any(|c| c != '\n' && crate::is_hidden_char(c)),
            "{format:?}: {out:?}"
        );
        for escape in ["\\u202e", "\\udb40\\udc41", "\\u0085"] {
            assert!(out.contains(escape), "{format:?} lacks {escape}: {out}");
        }
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let row = if format == ExportFormat::JsonLines {
            value
        } else {
            value[0].clone()
        };
        assert_eq!(row["k\u{202e}"], "v\u{e0041}\u{85}", "{format:?}");
    }
    let off = text(
        render(
            &ExportFormat::JsonLines,
            &cols,
            ExportOptions::default(),
            &b,
        )
        .0,
    );
    assert!(
        off.contains('\u{202e}'),
        "the escape is off by default: {off:?}"
    );
}

#[test]
fn csv_counts_cells_holding_a_hidden_character_but_not_tab_or_line_breaks() {
    let cols = untyped(&["a", "b", "c", "d"]);
    let b = batch(
        4,
        &[
            &[
                (CellRef::Text("a\u{202e}b"), false),
                (CellRef::Text("tab\there"), false),
                (CellRef::Text("plain"), false),
                (CellRef::Text("x\u{200b}"), false),
            ],
            &[
                (CellRef::Text("line\nbreak"), false),
                (CellRef::Text("\u{202e}"), false),
                (CellRef::Null, false),
                (CellRef::Bytes(&[0x7f]), false),
            ],
        ],
    );
    let (out, s) = render(&ExportFormat::Csv, &cols, ExportOptions::default(), &b);
    assert_eq!(s.hidden_char_cells, 3);
    assert!(text(out).contains('\u{202e}'), "CSV writes the data as is");
    let (_, s) = render(
        &ExportFormat::JsonLines,
        &cols,
        ExportOptions::default(),
        &b,
    );
    assert_eq!(s.hidden_char_cells, 0, "counted for CSV only");
    let (_, s) = render(&ExportFormat::Csv, &cols, capped(Some(1), None), &b);
    assert_eq!(
        s.hidden_char_cells, 2,
        "a row the cap left out is not counted"
    );
}
