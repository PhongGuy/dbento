//! Encoder tests over in-memory columns and batches.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod insert;
mod lines;
mod opt_ins;
mod text;
mod xlsx;

use super::{ExportFormat, ExportOptions, ExportSummary, ExportWriter};
use crate::value::BatchBuilder;
use crate::{CellRef, ColumnInfo, ResultBatch};

/// A column named `name` of `type_name`, with Postgres oid `oid`.
pub(super) fn col(name: &str, type_name: &str, oid: Option<u32>) -> ColumnInfo {
    ColumnInfo::new(name, type_name, oid)
}

/// Columns without a declared type, as SQLite reports an expression's.
pub(super) fn untyped(names: &[&str]) -> Vec<ColumnInfo> {
    names.iter().map(|n| col(n, "", None)).collect()
}

/// One batch `width` cells wide; each cell comes with whether the engine stored it as a number.
pub(super) fn batch(width: usize, rows: &[&[(CellRef<'_>, bool)]]) -> ResultBatch {
    let mut b = BatchBuilder::new(width);
    for row in rows {
        let cells: Vec<CellRef<'_>> = row.iter().map(|(c, _)| *c).collect();
        let closed = b.push_typed_row(&cells, |i| row[i].1);
        assert!(closed.is_none(), "a test batch fits one batch");
    }
    b.finish()
}

/// `batch` written as `format`, with the bytes and the summary.
pub(super) fn render(
    format: &ExportFormat,
    columns: &[ColumnInfo],
    options: ExportOptions,
    batch: &ResultBatch,
) -> (Vec<u8>, ExportSummary) {
    let mut out = Vec::new();
    let mut w = ExportWriter::new(format, columns, options, &mut out).unwrap();
    w.write_batch(batch).unwrap();
    let summary = w.finish().unwrap();
    (out, summary)
}

/// `render` with copy's options (no trailing newline) as text.
pub(super) fn copy_text(
    format: &ExportFormat,
    columns: &[ColumnInfo],
    headers: bool,
    batch: &ResultBatch,
) -> String {
    let o = ExportOptions::default()
        .with_headers(headers)
        .with_trailing_newline(false);
    String::from_utf8(render(format, columns, o, batch).0).unwrap()
}

/// Copy's fixture: `SELECT 1 AS a, 'x'||tab||'y' AS b, NULL AS c, x'00ff' AS d
/// UNION ALL SELECT 2, 'say "hi"', 'l1'||LF||'l2', x''` as SQLite returns it.
pub(super) fn copy_fixture() -> (Vec<ColumnInfo>, ResultBatch) {
    let rows: &[&[(CellRef<'_>, bool)]] = &[
        &[
            (CellRef::Text("1"), true),
            (CellRef::Text("x\ty"), false),
            (CellRef::Null, false),
            (CellRef::Bytes(&[0x00, 0xff]), false),
        ],
        &[
            (CellRef::Text("2"), true),
            (CellRef::Text("say \"hi\""), false),
            (CellRef::Text("l1\nl2"), false),
            (CellRef::Bytes(&[]), false),
        ],
    ];
    (untyped(&["a", "b", "c", "d"]), batch(4, rows))
}
