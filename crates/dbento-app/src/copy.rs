//! Copying the grid's selection as text: a cell raw, rows and columns as TSV, or rows in
//! one of the other `CopyFormat`s.

use std::ops::Range;

use dbento_core::export::{self, ExportFormat, ExportOptions, ExportWriter, InsertTarget, RowView};
use dbento_core::{CellRef, ColumnInfo, Engine, RelationRef, quote_ident};
use gpui_kit::actions;
use gpui_kit::component::table::TableSelection;

use crate::grid::{ColumnView, GridSelection, data_col};
use crate::results::ResultStore;

actions!(
    dbento,
    [
        /// Copies the grid's selection as TSV.
        CopyCells
    ]
);

/// The whole value: NULL is empty, text unclipped, bytes as `\x` and every byte in hex.
pub fn cell_copy(cell: CellRef<'_>) -> String {
    export::cell_text(cell)
}

/// A TSV field: quoted, with `"` doubled, when it holds a tab, CR, LF or `"`.
fn field(cell: CellRef<'_>) -> String {
    let text = cell_copy(cell);
    if text.contains(['\t', '\r', '\n', '"']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn row_text(store: &ResultStore, row: u64) -> Option<String> {
    let fields: Option<Vec<String>> = (0..store.columns().len())
        .map(|col| store.cell(row, col).map(field))
        .collect();
    fields.map(|f| f.join("\t"))
}

/// The text for `sel`, with table columns mapped through `grid::data_col`. A cell is raw. A row
/// (or a gutter cell) is its data cells joined by tabs. A data column is its loaded rows joined
/// by newlines. Row and column fields holding a tab, CR, LF or `"` are quoted, with `"` doubled.
/// None for nothing selected, the gutter column, or out-of-range indexes.
pub fn copy_text(store: &ResultStore, sel: TableSelection) -> Option<String> {
    match sel {
        TableSelection::None => None,
        TableSelection::Row(row) | TableSelection::Cell(row, 0) => row_text(store, row as u64),
        TableSelection::Cell(row, col) => store.cell(row as u64, data_col(col)?).map(cell_copy),
        TableSelection::Column(col) => {
            let col = data_col(col).filter(|c| *c < store.columns().len())?;
            let fields: Vec<String> = (0..store.rows())
                .filter_map(|row| store.cell(row, col).map(field))
                .collect();
            Some(fields.join("\n"))
        }
    }
}

/// The loaded rows and data columns a selection covers, resolved once so an INSERT's checks
/// and its text read the same cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyBlock {
    rows: Vec<u64>,
    cols: Vec<usize>,
}

/// The block range `sel` covers: its loaded rows (table rows below `inserted` are inserted rows
/// and left out) over its visible data columns, mapped through `view`; whole rows take every
/// visible column. None when no loaded row or column is covered.
pub fn range_block(
    store: &ResultStore,
    sel: &GridSelection,
    view: Option<&ColumnView>,
    inserted: usize,
) -> Option<CopyBlock> {
    let width = store.columns().len();
    // Table rows past the inserted ones are loaded rows; the rest have no loaded value.
    let rows: Vec<u64> = sel
        .rows()
        .into_iter()
        .filter_map(|r| r.checked_sub(inserted))
        .map(|r| r as u64)
        .filter(|&r| r < store.rows())
        .collect();
    let data = |ix: usize| match view {
        Some(view) => view.data_col(ix),
        None => data_col(ix),
    };
    let visible = match view {
        Some(view) => view.visible().to_vec(),
        None => (0..width).collect(),
    };
    let cols: Vec<usize> = match sel.cols() {
        Some(span) => span.filter_map(data).collect(),
        None => visible,
    };
    let cols: Vec<usize> = cols.into_iter().filter(|&c| c < width).collect();
    (!rows.is_empty() && !cols.is_empty()).then_some(CopyBlock { rows, cols })
}

/// The block single selection `sel` (table indexes, gutter at 0) covers, as `copy_as` reads it.
pub fn selection_block(store: &ResultStore, sel: TableSelection) -> Option<CopyBlock> {
    let (rows, cols) = selected(store, sel)?;
    Some(CopyBlock {
        rows: rows.collect(),
        cols,
    })
}

/// `block` as `format`. One cell as TSV without headers copies raw, as `copy_text` does.
pub fn copy_block(
    store: &ResultStore,
    block: &CopyBlock,
    format: &CopyFormat,
    headers: bool,
) -> String {
    if let ([row], [col], CopyFormat::Tsv, false) = (
        block.rows.as_slice(),
        block.cols.as_slice(),
        format,
        headers,
    ) && let Some(cell) = store.cell(*row, *col)
    {
        return cell_copy(cell);
    }
    render_rows(
        store,
        block.rows.iter().copied(),
        &block.cols,
        format,
        headers,
    )
}

/// The text for range `sel` as `format`, over the cells `range_block` resolves.
pub fn copy_range(
    store: &ResultStore,
    sel: &GridSelection,
    view: Option<&ColumnView>,
    inserted: usize,
    format: &CopyFormat,
    headers: bool,
) -> Option<String> {
    let block = range_block(store, sel, view, inserted)?;
    Some(copy_block(store, &block, format, headers))
}

/// Why `format`, an INSERT, refuses to copy `block`: none of its columns belongs to the table,
/// or a value has no SQL literal. None when the copy may go ahead, or for any other format.
pub fn insert_refusal(
    store: &ResultStore,
    block: &CopyBlock,
    format: &CopyFormat,
) -> Option<String> {
    let CopyFormat::Insert { engine, table, .. } = format else {
        return None;
    };
    if maps_nothing(&block.cols, format) {
        return Some(format!(
            "no selected column comes from {}",
            insert_target(*engine, table)
        ));
    }
    unwritable(store, block.rows.iter().copied(), &block.cols, format)
        .map(|col| format!("{col} holds a value with no SQL literal"))
}

/// How copied or exported rows are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyFormat {
    /// Tab-separated, fields quoted as `copy_text` quotes them.
    Tsv,
    /// Comma-separated, a field holding `,`, `"`, CR or LF quoted with `"` doubled; empty text
    /// is `""` and NULL an empty field.
    Csv,
    /// An array of objects, one per row, keyed by column name in column order.
    Json,
    /// A Markdown table.
    Markdown,
    /// One INSERT statement per row into `table`.
    Insert {
        /// The dialect the literals and identifiers follow.
        engine: Engine,
        /// The table the statements insert into.
        table: RelationRef,
        /// Per result column, the column of `table` it writes; None leaves it out.
        columns: Vec<Option<String>>,
    },
}

/// Rows `rows` and data columns `cols` of `store` as `format`, as `copy_as` renders them. Rows
/// past the loaded ones, unknown columns, a row missing a cell (as in `copy_text`) are left out,
/// and an INSERT row holding a value it cannot write becomes a comment naming the column;
/// `headers` adds a header line to TSV and CSV, while the other formats always name columns.
pub fn copy_rows(
    store: &ResultStore,
    rows: Range<u64>,
    cols: &[usize],
    format: &CopyFormat,
    headers: bool,
) -> String {
    let loaded = rows.start.min(store.rows())..rows.end.min(store.rows());
    render_rows(store, loaded, cols, format, headers)
}

/// `copy_rows` over any ascending run of loaded rows, so a range with gaps renders as a block.
fn render_rows(
    store: &ResultStore,
    loaded: impl Iterator<Item = u64> + Clone,
    cols: &[usize],
    format: &CopyFormat,
    headers: bool,
) -> String {
    let columns = store.columns();
    let cols: Vec<usize> = cols
        .iter()
        .copied()
        .filter(|c| *c < columns.len())
        .collect();
    let export = match format {
        CopyFormat::Tsv => ExportFormat::Tsv,
        CopyFormat::Csv => ExportFormat::Csv,
        CopyFormat::Json => ExportFormat::Json,
        CopyFormat::Markdown => ExportFormat::Markdown,
        CopyFormat::Insert {
            engine,
            table,
            columns: targets,
        } => {
            // Core's targets are per selected column; an engine without SQL INSERT, or a
            // selection the table takes none of, has no core target and keeps copy's own text.
            let mapped = cols.iter().map(|&c| targets.get(c).cloned().flatten());
            match InsertTarget::new(*engine, table.clone(), mapped.collect()) {
                Some(target) => ExportFormat::Insert(target),
                None => {
                    return insert_without_target(store, loaded, &cols, *engine, table, targets);
                }
            }
        }
    };
    // Rows that all carry a stored document copy it whole, since the cells are only a flat
    // view of it; one row without a document puts every row back on its cells.
    let documents = *format == CopyFormat::Json
        && loaded.clone().next().is_some()
        && loaded.clone().all(|row| store.document(row).is_some());
    let infos: Vec<ColumnInfo> = cols.iter().map(|&c| columns[c].clone()).collect();
    let options = ExportOptions::default()
        .with_headers(headers)
        .with_trailing_newline(false)
        .with_documents(documents);
    let mut out = Vec::new();
    let Ok(mut writer) = ExportWriter::new(&export, &infos, options, &mut out) else {
        return String::new();
    };
    for row in loaded {
        // A row the store cannot supply whole is skipped rather than given a made-up cell.
        let Some(cells) = cols
            .iter()
            .map(|&c| store.cell(row, c))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let numbers: Vec<bool> = cols.iter().map(|&c| store.is_number(row, c)).collect();
        let mut view = RowView::new(&cells, &numbers);
        if let Some(doc) = store.document(row).filter(|_| documents) {
            view = view.with_document(doc);
        }
        if writer.write_row(view).is_err() {
            return String::new();
        }
    }
    if writer.finish().is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An INSERT core has no target for: the left-out labels on one comment line, then a
/// statement per row, or a comment naming the column whose value has no SQL literal.
fn insert_without_target(
    store: &ResultStore,
    loaded: impl Iterator<Item = u64>,
    cols: &[usize],
    engine: Engine,
    table: &RelationRef,
    targets: &[Option<String>],
) -> String {
    let columns = store.columns();
    let target = insert_target(engine, table);
    let writes = insert_writes(cols, targets);
    let label = |i: usize| skipped_label(columns[cols[i]].name());
    let mut lines = Vec::new();
    let skipped: Vec<String> = (0..cols.len())
        .filter(|&i| writes[i].is_none())
        .map(label)
        .collect();
    if !skipped.is_empty() {
        lines.push(format!(
            "-- Skipped columns not in {}: {}",
            skipped_label(&target),
            skipped.join(", ")
        ));
    }
    let kept: Vec<usize> = (0..cols.len()).filter(|&i| writes[i].is_some()).collect();
    let idents: Vec<String> = writes
        .iter()
        .flatten()
        .map(|n| quote_ident(engine, n))
        .collect();
    // A row the store cannot supply whole is skipped, and a value with no literal is never
    // guessed: its row becomes a comment naming it.
    for row in loaded {
        let Some(cells) = cols
            .iter()
            .map(|&c| store.cell(row, c))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let values: Result<Vec<String>, usize> = kept
            .iter()
            .map(|&i| {
                let info = &columns[cols[i]];
                let number = store.is_number(row, cols[i]);
                sql_literal(
                    engine,
                    cells[i],
                    info.type_name(),
                    info.pg_type_oid(),
                    number,
                )
                .ok_or(i)
            })
            .collect();
        lines.push(match values {
            Ok(values) => format!(
                "INSERT INTO {target} ({}) VALUES ({});",
                idents.join(", "),
                values.join(", ")
            ),
            Err(i) => format!(
                "-- Skipped row {}: {} holds a value with no SQL literal",
                row + 1,
                label(i)
            ),
        });
    }
    lines.join("\n")
}

/// The selection (table indexes, gutter at 0) as `format`; Tsv without headers equals
/// `copy_text`. A cell is one value, a row (or gutter cell) every column, a data column every
/// loaded row. None for nothing selected, the gutter column, or out-of-range indexes.
pub fn copy_as(
    store: &ResultStore,
    sel: TableSelection,
    format: &CopyFormat,
    headers: bool,
) -> Option<String> {
    if *format == CopyFormat::Tsv && !headers {
        return copy_text(store, sel);
    }
    let (rows, cols) = selected(store, sel)?;
    Some(copy_rows(store, rows, &cols, format, headers))
}

/// Whether `format` is an INSERT none of whose selected columns belongs to its table, so the
/// copy would hold no column at all.
pub fn insert_maps_nothing(store: &ResultStore, sel: TableSelection, format: &CopyFormat) -> bool {
    selected(store, sel).is_some_and(|(_, cols)| maps_nothing(&cols, format))
}

/// Whether `format` is an INSERT that writes none of `cols`.
fn maps_nothing(cols: &[usize], format: &CopyFormat) -> bool {
    let CopyFormat::Insert { columns, .. } = format else {
        return false;
    };
    cols.iter()
        .all(|&c| columns.get(c).is_none_or(Option::is_none))
}

/// The first selected column `format`, an INSERT, writes that holds a loaded value with no SQL
/// literal for its engine, so the copy can be refused naming it; None when every value has one.
pub fn insert_unwritable(
    store: &ResultStore,
    sel: TableSelection,
    format: &CopyFormat,
) -> Option<String> {
    let (rows, cols) = selected(store, sel)?;
    unwritable(store, rows, &cols, format)
}

/// `insert_unwritable` over rows `rows` and data columns `cols`.
fn unwritable(
    store: &ResultStore,
    rows: impl Iterator<Item = u64> + Clone,
    cols: &[usize],
    format: &CopyFormat,
) -> Option<String> {
    let CopyFormat::Insert {
        engine, columns, ..
    } = format
    else {
        return None;
    };
    let info = store.columns();
    let writes = insert_writes(cols, columns);
    cols.iter()
        .zip(&writes)
        .filter(|(_, w)| w.is_some())
        .find(|&(&c, _)| {
            rows.clone().any(|row| {
                store.cell(row, c).is_some_and(|cell| {
                    let (t, oid) = (info[c].type_name(), info[c].pg_type_oid());
                    sql_literal(*engine, cell, t, oid, store.is_number(row, c)).is_none()
                })
            })
        })
        .map(|(&c, _)| info[c].name().to_owned())
}

/// Per entry of `cols`, the table column `targets` maps it to, or None when it is unmapped or
/// repeats a column already written: a result label is not a table column, and a column named
/// twice fails the INSERT.
fn insert_writes(cols: &[usize], targets: &[Option<String>]) -> Vec<Option<String>> {
    let mut written: Vec<String> = Vec::new();
    cols.iter()
        .map(|&c| {
            let name = targets.get(c).cloned().flatten()?;
            (!written.contains(&name)).then(|| {
                written.push(name.clone());
                name
            })
        })
        .collect()
}

/// A result label on one line, so it cannot end the SQL comment that names it.
fn skipped_label(name: &str) -> String {
    name.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// The `schema.name` an INSERT into `table` names, quoted as `engine` needs.
pub fn insert_target(engine: Engine, table: &RelationRef) -> String {
    format!(
        "{}.{}",
        quote_ident(engine, table.schema()),
        quote_ident(engine, table.name())
    )
}

/// The loaded rows and data columns `sel` (table indexes, gutter at 0) covers; None for nothing
/// selected, the gutter column, or out-of-range indexes.
fn selected(store: &ResultStore, sel: TableSelection) -> Option<(Range<u64>, Vec<usize>)> {
    let width = store.columns().len();
    let data = |col| data_col(col).filter(|c| *c < width);
    let one = |row: usize| {
        Some(row as u64)
            .filter(|r| *r < store.rows())
            .map(|r| r..r + 1)
    };
    let (rows, cols) = match sel {
        TableSelection::None => return None,
        TableSelection::Row(row) | TableSelection::Cell(row, 0) => {
            (one(row)?, (0..width).collect())
        }
        TableSelection::Cell(row, col) => (one(row)?, vec![data(col)?]),
        TableSelection::Column(col) => (0..store.rows(), vec![data(col)?]),
    };
    Some((rows, cols))
}

/// `cell` as a JSON value, as `dbento_core::export::json_literal` writes it.
pub fn json_literal(
    cell: CellRef<'_>,
    type_name: &str,
    pg_oid: Option<u32>,
    stored_number: bool,
) -> String {
    export::json_literal(cell, type_name, pg_oid, stored_number)
}

/// A document's relaxed Extended JSON as JSON, as `dbento_core::export::document_json` writes it.
pub fn document_json(ext_json: &str) -> String {
    export::document_json(ext_json)
}

/// `cell` as an SQL literal for `engine`, as `dbento_core::export::sql_literal` writes it; None
/// when it has none, so an INSERT never carries a value it did not read.
pub(crate) fn sql_literal(
    engine: Engine,
    cell: CellRef<'_>,
    type_name: &str,
    pg_oid: Option<u32>,
    stored_number: bool,
) -> Option<String> {
    export::sql_literal(engine, cell, type_name, pg_oid, stored_number)
}
