//! Exporting result rows to a file format. One `ExportWriter` per result is fed rows a batch or
//! a row at a time and streams them to any `Write`, so a whole result never sits in memory.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::{CellRef, ColumnInfo, DocumentRef, ExecuteError, ResultBatch};

mod excel_date;
mod insert;
mod text;
mod whole;
mod xlsx;
use insert::InsertRows;
pub use insert::{InsertTarget, sql_literal};
use text::TextFormat;
pub use text::{cell_text, document_json, json_literal};
pub use whole::{
    Availability, CountError, CountJob, CountRefusal, CountSummary, ExportCancel, ExportJob,
    ExportProgress, count_statement, export_statement, result_count, whole_result_export,
};
use xlsx::XlsxSheet;

#[cfg(test)]
mod tests;

/// The file format an export writes, with whatever the format needs to know.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportFormat {
    /// Comma-separated; NULL is an empty field and empty text `""`.
    Csv,
    /// Tab-separated, a field holding a tab, CR, LF or `"` quoted with `"` doubled.
    Tsv,
    /// One JSON array of objects keyed by column name.
    Json,
    /// One JSON object per line, keyed by column name.
    JsonLines,
    /// A Markdown table, `|` escaped and line breaks as `<br>` inside a cell.
    Markdown,
    /// One SQL INSERT statement per row into a table.
    Insert(InsertTarget),
    /// One Excel sheet; numbers and booleans keep their kind and nothing becomes a formula.
    Xlsx,
}

/// A format without its settings, as a file extension or a picker names it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFormatKind {
    /// `.csv`
    Csv,
    /// `.tsv`
    Tsv,
    /// `.json`
    Json,
    /// `.jsonl`, also read from `.ndjson`
    JsonLines,
    /// `.md`, also read from `.markdown`
    Markdown,
    /// `.sql`
    Insert,
    /// `.xlsx`
    Xlsx,
}

impl ExportFormatKind {
    /// The format `path`'s extension names, in any case; None for none or an unknown one.
    pub fn from_extension(path: &Path) -> Option<ExportFormatKind> {
        let ext = path.extension()?.to_str()?;
        let alias = |kind, other: &str| ext.eq_ignore_ascii_case(other).then_some(kind);
        alias(Self::JsonLines, "ndjson")
            .or_else(|| alias(Self::Markdown, "markdown"))
            .or_else(|| {
                [
                    Self::Csv,
                    Self::Tsv,
                    Self::Json,
                    Self::JsonLines,
                    Self::Markdown,
                    Self::Insert,
                    Self::Xlsx,
                ]
                .into_iter()
                .find(|kind| ext.eq_ignore_ascii_case(kind.extension()))
            })
    }

    /// The file extension, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
            Self::JsonLines => "jsonl",
            Self::Markdown => "md",
            Self::Insert => "sql",
            Self::Xlsx => "xlsx",
        }
    }
}

impl ExportFormat {
    /// The kind of this format.
    pub fn kind(&self) -> ExportFormatKind {
        match self {
            Self::Csv => ExportFormatKind::Csv,
            Self::Tsv => ExportFormatKind::Tsv,
            Self::Json => ExportFormatKind::Json,
            Self::JsonLines => ExportFormatKind::JsonLines,
            Self::Markdown => ExportFormatKind::Markdown,
            Self::Insert(_) => ExportFormatKind::Insert,
            Self::Xlsx => ExportFormatKind::Xlsx,
        }
    }

    /// The format of `kind` when it needs no settings; None for one that does (INSERT).
    pub fn from_kind(kind: ExportFormatKind) -> Option<ExportFormat> {
        Some(match kind {
            ExportFormatKind::Csv => Self::Csv,
            ExportFormatKind::Tsv => Self::Tsv,
            ExportFormatKind::Json => Self::Json,
            ExportFormatKind::JsonLines => Self::JsonLines,
            ExportFormatKind::Markdown => Self::Markdown,
            ExportFormatKind::Insert => return None,
            ExportFormatKind::Xlsx => Self::Xlsx,
        })
    }
}

/// How an export is written. `headers` names the columns on a first line in CSV, TSV and XLSX
/// only; the other formats always name them.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// Whether CSV, TSV and XLSX start with a line of column names.
    pub headers: bool,
    /// Whether a non-empty output ends in a newline.
    pub trailing_newline: bool,
    /// Whether a JSON row that carries a stored document writes it whole instead of its cells.
    pub documents: bool,
    /// Whether a CSV or TSV field that a spreadsheet would run as a formula gets a leading `'`.
    pub escape_formulas: bool,
    /// Where XLSX keeps its sheet's temp files; None for the system's temp folder.
    temp_dir: Option<PathBuf>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            headers: true,
            trailing_newline: true,
            documents: false,
            escape_formulas: false,
            temp_dir: None,
        }
    }
}

impl ExportOptions {
    /// These options with `headers` set to `on`.
    pub fn with_headers(mut self, on: bool) -> Self {
        self.headers = on;
        self
    }

    /// These options with `trailing_newline` set to `on`.
    pub fn with_trailing_newline(mut self, on: bool) -> Self {
        self.trailing_newline = on;
        self
    }

    /// These options with `documents` set to `on`.
    pub fn with_documents(mut self, on: bool) -> Self {
        self.documents = on;
        self
    }

    /// These options with `escape_formulas` set to `on`.
    pub fn with_escape_formulas(mut self, on: bool) -> Self {
        self.escape_formulas = on;
        self
    }

    /// These options with XLSX's temp files kept in `dir`.
    pub fn with_temp_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.temp_dir = Some(dir.into());
        self
    }

    /// The folder XLSX keeps its temp files in, when one was asked for.
    pub fn temp_dir(&self) -> Option<&Path> {
        self.temp_dir.as_deref()
    }
}

/// One row to write: its cells in column order, whether each was stored as a number, and the
/// stored document behind it, if any.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub struct RowView<'a> {
    cells: &'a [CellRef<'a>],
    numbers: &'a [bool],
    document: Option<DocumentRef<'a>>,
}

impl<'a> RowView<'a> {
    /// A row of `cells`; `numbers[i]` says cell `i` was stored as a number, a missing flag false.
    pub fn new(cells: &'a [CellRef<'a>], numbers: &'a [bool]) -> Self {
        Self {
            cells,
            numbers,
            document: None,
        }
    }

    /// This row with the stored document behind it.
    pub fn with_document(self, document: DocumentRef<'a>) -> Self {
        Self {
            document: Some(document),
            ..self
        }
    }
}

/// Whether a row went into the output.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowWritten {
    /// The row was written, or skipped and counted in `ExportSummary::skipped_rows`.
    Written,
    /// The output is full and refused the row; nothing more will fit.
    Full,
}

/// What an export wrote.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSummary {
    /// Rows written.
    pub rows: u64,
    /// Cells cut short to fit the format.
    pub cells_cut: u64,
    /// Why the export stopped before the last row, if it did.
    pub truncated: Option<ExportCut>,
    /// Rows left out because they were short of cells, or (INSERT) held a value with no SQL
    /// literal.
    pub skipped_rows: u64,
    /// Result sets after the exported one, reported rather than written; 0 from a writer.
    pub extra_results: u32,
    /// XLSX sheets the rows went across, the first sheet counted even when empty; 0 for a
    /// text format.
    pub sheets: u32,
}

/// Why an export stopped before the result's last row.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCut {
    /// The XLSX workbook filled its last sheet; rows spill into a new sheet until then.
    XlsxRowLimit,
}

/// Why an export failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// The output could not be written.
    #[error("cannot write the export: {source}")]
    Io {
        /// The write's own error.
        #[from]
        source: std::io::Error,
    },
    /// The statement may not be exported.
    #[error("{0}")]
    Refused(ExportRefusal),
    /// The statement failed.
    #[error("{0}")]
    Execute(ExecuteError),
    /// The export was cancelled after `rows` rows.
    #[error("cancelled after {rows} rows")]
    Cancelled {
        /// Rows written before the cancel.
        rows: u64,
    },
    /// The connection went away mid-export.
    #[error("the session was lost: {0}")]
    SessionLost(ExecuteError),
    /// The result is wider than an XLSX sheet.
    #[error("{columns} columns is more than an XLSX sheet holds (16,384)")]
    TooManyColumns {
        /// The result's column count.
        columns: usize,
    },
    /// The XLSX writer failed.
    #[error("XLSX: {message}")]
    Xlsx {
        /// The writer's own message.
        message: String,
    },
}

/// Why a statement may not be exported, decided before it runs.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ExportRefusal {
    /// The statement writes.
    #[error("the statement writes")]
    Writes,
    /// The session cannot enforce read-only for it.
    #[error("this session cannot run it read-only")]
    NotEnforced,
    /// A transaction is open on the session.
    #[error("commit or roll back first")]
    OpenTransaction,
    /// The session holds table locks, which the re-run's transaction would release.
    #[error("unlock the tables first")]
    TablesLocked,
    /// The text holds more or fewer than one statement.
    #[error("export runs one statement")]
    NotOneStatement,
    /// The statement returns no result columns.
    #[error("the statement returns no rows")]
    NoColumns,
    /// The statement's columns differ from those shown.
    #[error("the statement now returns other columns")]
    ColumnsChanged,
    /// The run bound parameter values, which this engine cannot bind.
    #[error("this engine cannot bind the run's parameters")]
    ParamsUnsupported,
}

/// Streams rows of one result to `W` as one format. Rows go out as they arrive, through a
/// buffer that `finish` flushes; a failing write is reported as `ExportError::Io`, so a short
/// file never passes for a whole one.
pub struct ExportWriter<W: Write + Send> {
    out: BufWriter<W>,
    encoder: Encoder,
    columns: Vec<ColumnInfo>,
    options: ExportOptions,
    /// Whether any line went out, so the next one needs a newline before it.
    wrote: bool,
    rows: u64,
    skipped_rows: u64,
    truncated: Option<ExportCut>,
}

/// A text format writes lines as rows come, INSERT a statement per row; XLSX builds its sheet
/// and writes it in `finish`.
enum Encoder {
    Text(TextFormat),
    Insert(InsertRows),
    Xlsx(Box<XlsxSheet>),
}

impl<W: Write + Send> ExportWriter<W> {
    /// A writer of `columns` as `format` into `out`; the header, if any, is written now.
    pub fn new(
        format: &ExportFormat,
        columns: &[ColumnInfo],
        options: ExportOptions,
        out: W,
    ) -> Result<Self, ExportError> {
        // INSERT's comment naming the columns its table does not take depends only on them.
        let mut first_line = None;
        let encoder = match format {
            ExportFormat::Csv => Encoder::Text(TextFormat::Csv),
            ExportFormat::Tsv => Encoder::Text(TextFormat::Tsv),
            ExportFormat::Json => Encoder::Text(TextFormat::Json),
            ExportFormat::JsonLines => Encoder::Text(TextFormat::JsonLines),
            ExportFormat::Markdown => Encoder::Text(TextFormat::Markdown),
            ExportFormat::Insert(target) => {
                let (rows, comment) = InsertRows::new(target, columns);
                first_line = comment;
                Encoder::Insert(rows)
            }
            ExportFormat::Xlsx => Encoder::Xlsx(Box::new(XlsxSheet::new(
                columns,
                options.headers,
                options.temp_dir(),
            )?)),
        };
        let mut writer = Self {
            out: BufWriter::new(out),
            encoder,
            columns: columns.to_vec(),
            options,
            wrote: false,
            rows: 0,
            skipped_rows: 0,
            truncated: None,
        };
        if let Encoder::Text(text) = writer.encoder {
            first_line = text.header(
                columns,
                writer.options.headers,
                writer.options.escape_formulas,
            );
        }
        if let Some(line) = first_line {
            writer.line(&line)?;
        }
        Ok(writer)
    }

    /// Writes `row`'s first cell per column. A row short of cells is left out and counted.
    pub fn write_row(&mut self, row: RowView<'_>) -> Result<RowWritten, ExportError> {
        let Some(cells) = row.cells.get(..self.columns.len()) else {
            self.skipped_rows += 1;
            return Ok(RowWritten::Written);
        };
        let format = match &mut self.encoder {
            Encoder::Text(format) => *format,
            Encoder::Insert(insert) => {
                let n = self.rows + self.skipped_rows + 1;
                match insert.row(&self.columns, cells, row.numbers, n) {
                    Ok(statement) => {
                        self.line(&statement)?;
                        self.rows += 1;
                    }
                    Err(comment) => {
                        self.line(&comment)?;
                        self.skipped_rows += 1;
                    }
                }
                return Ok(RowWritten::Written);
            }
            Encoder::Xlsx(sheet) => {
                if !sheet.make_room(&self.columns)? {
                    self.truncated = Some(ExportCut::XlsxRowLimit);
                    return Ok(RowWritten::Full);
                }
                sheet.row(&self.columns, cells, row.numbers)?;
                self.rows += 1;
                return Ok(RowWritten::Written);
            }
        };
        // A stored document is the row whole, since the cells are only a flat view of it.
        let line = match row.document.filter(|_| self.options.documents) {
            Some(doc) if format == TextFormat::Json => {
                format!("  {}", document_json(&doc.to_extended_json(false)))
            }
            Some(doc) if format == TextFormat::JsonLines => {
                document_json(&doc.to_extended_json(false))
            }
            Some(_) | None => format.row(
                &self.columns,
                cells,
                row.numbers,
                self.options.escape_formulas,
            ),
        };
        // JSON opens its array at the first row, so an empty result can close it as `[]`.
        if format == TextFormat::Json {
            if self.rows == 0 {
                self.line("[")?;
            } else {
                self.out.write_all(b",")?;
            }
        }
        self.line(&line)?;
        self.rows += 1;
        Ok(RowWritten::Written)
    }

    /// Writes every row of `batch`, stopping at the first the output refuses as full.
    pub fn write_batch(&mut self, batch: &ResultBatch) -> Result<RowWritten, ExportError> {
        let width = batch.column_count();
        let mut cells = Vec::with_capacity(width);
        let mut numbers = Vec::with_capacity(width);
        for r in 0..batch.len() {
            cells.clear();
            numbers.clear();
            cells.extend((0..width).map(|c| batch.cell(r, c)));
            numbers.extend((0..width).map(|c| batch.is_number(r, c)));
            let mut row = RowView::new(&cells, &numbers);
            if let Some(doc) = batch.document(r) {
                row = row.with_document(doc);
            }
            if self.write_row(row)? == RowWritten::Full {
                return Ok(RowWritten::Full);
            }
        }
        Ok(RowWritten::Written)
    }

    /// Closes the format, flushes the output and says what was written.
    pub fn finish(mut self) -> Result<ExportSummary, ExportError> {
        let (mut cells_cut, mut sheets) = (0, 0);
        match self.encoder {
            Encoder::Text(TextFormat::Json) => {
                self.line(if self.rows == 0 { "[]" } else { "]" })?;
            }
            Encoder::Text(
                TextFormat::Csv | TextFormat::Tsv | TextFormat::JsonLines | TextFormat::Markdown,
            )
            | Encoder::Insert(_) => {}
            Encoder::Xlsx(sheet) => (cells_cut, sheets) = sheet.finish(&mut self.out)?,
        }
        if self.wrote && self.options.trailing_newline {
            self.out.write_all(b"\n")?;
        }
        self.out.flush()?;
        Ok(ExportSummary {
            rows: self.rows,
            cells_cut,
            truncated: self.truncated,
            skipped_rows: self.skipped_rows,
            extra_results: 0,
            sheets,
        })
    }

    /// Lowers the sheet's row count, so a test can fill it.
    #[cfg(test)]
    pub(crate) fn set_xlsx_sheet_rows(&mut self, rows: u32) {
        if let Encoder::Xlsx(sheet) = &mut self.encoder {
            sheet.sheet_rows = rows;
        }
    }

    /// Lowers the workbook's sheet count, so a test can fill it.
    #[cfg(test)]
    pub(crate) fn set_xlsx_sheets(&mut self, sheets: u32) {
        if let Encoder::Xlsx(sheet) = &mut self.encoder {
            sheet.max_sheets = sheets;
        }
    }

    /// The sheets an XLSX workbook holds; None for another format.
    #[cfg(test)]
    pub(crate) fn xlsx_sheets(&self) -> Option<u32> {
        match &self.encoder {
            Encoder::Xlsx(sheet) => Some(sheet.max_sheets),
            Encoder::Text(_) | Encoder::Insert(_) => None,
        }
    }

    /// The rows an XLSX sheet holds, header included; None for another format.
    #[cfg(test)]
    pub(crate) fn xlsx_sheet_rows(&self) -> Option<u32> {
        match &self.encoder {
            Encoder::Xlsx(sheet) => Some(sheet.sheet_rows),
            Encoder::Text(_) | Encoder::Insert(_) => None,
        }
    }

    /// Writes `text` as the next line: newlines go between lines, never after the last.
    fn line(&mut self, text: &str) -> std::io::Result<()> {
        if self.wrote {
            self.out.write_all(b"\n")?;
        }
        self.out.write_all(text.as_bytes())?;
        self.wrote = true;
        Ok(())
    }
}
