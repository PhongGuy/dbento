//! Exporting result rows to a file format. One `ExportWriter` per result is fed rows a batch or
//! a row at a time and streams them to any `Write`, so a whole result never sits in memory.

use std::io::{BufWriter, Write};
use std::path::Path;

use crate::{CellRef, ColumnInfo, DocumentRef, ExecuteError, ResultBatch};

mod text;
use text::TextFormat;
pub use text::{cell_text, document_json, json_literal};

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
}

impl ExportFormatKind {
    /// The format `path`'s extension names, in any case; None for none or an unknown one.
    pub fn from_extension(path: &Path) -> Option<ExportFormatKind> {
        let ext = path.extension()?.to_str()?;
        [Self::Csv, Self::Tsv, Self::Json]
            .into_iter()
            .find(|kind| ext.eq_ignore_ascii_case(kind.extension()))
    }

    /// The file extension, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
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
        }
    }

    /// The format of `kind` when it needs no settings; None for one that does.
    pub fn from_kind(kind: ExportFormatKind) -> Option<ExportFormat> {
        Some(match kind {
            ExportFormatKind::Csv => Self::Csv,
            ExportFormatKind::Tsv => Self::Tsv,
            ExportFormatKind::Json => Self::Json,
        })
    }

    fn text(&self) -> TextFormat {
        match self {
            Self::Csv => TextFormat::Csv,
            Self::Tsv => TextFormat::Tsv,
            Self::Json => TextFormat::Json,
        }
    }
}

/// How an export is written. `headers` names the columns on a first line in CSV and TSV only;
/// the other formats always name them.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// Whether CSV and TSV start with a line of column names.
    pub headers: bool,
    /// Whether a non-empty output ends in a newline.
    pub trailing_newline: bool,
    /// Whether a JSON row that carries a stored document writes it whole instead of its cells.
    pub documents: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            headers: true,
            trailing_newline: true,
            documents: false,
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
    /// Rows left out because they were short of cells.
    pub skipped_rows: u64,
}

/// Why an export stopped before the result's last row.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCut {
    /// The XLSX sheet ran out of rows.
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
    /// The text holds more or fewer than one statement.
    #[error("export runs one statement")]
    NotOneStatement,
    /// The statement returns no result columns.
    #[error("the statement returns no rows")]
    NoColumns,
    /// The statement's columns differ from those shown.
    #[error("the statement now returns other columns")]
    ColumnsChanged,
}

/// Streams rows of one result to `W` as one format. Rows go out as they arrive, through a
/// buffer that `finish` flushes; a failing write is `ExportError::Io`, never a short file.
pub struct ExportWriter<W: Write + Send> {
    out: BufWriter<W>,
    format: TextFormat,
    columns: Vec<ColumnInfo>,
    options: ExportOptions,
    /// Whether any line went out, so the next one needs a newline before it.
    wrote: bool,
    rows: u64,
    skipped_rows: u64,
}

impl<W: Write + Send> ExportWriter<W> {
    /// A writer of `columns` as `format` into `out`; the header, if any, is written now.
    pub fn new(
        format: &ExportFormat,
        columns: &[ColumnInfo],
        options: ExportOptions,
        out: W,
    ) -> Result<Self, ExportError> {
        let mut writer = Self {
            out: BufWriter::new(out),
            format: format.text(),
            columns: columns.to_vec(),
            options,
            wrote: false,
            rows: 0,
            skipped_rows: 0,
        };
        if let Some(header) = writer.format.header(columns, writer.options.headers) {
            writer.line(&header)?;
        }
        Ok(writer)
    }

    /// Writes `row`'s first cell per column. A row short of cells is left out and counted.
    pub fn write_row(&mut self, row: RowView<'_>) -> Result<RowWritten, ExportError> {
        let Some(cells) = row.cells.get(..self.columns.len()) else {
            self.skipped_rows += 1;
            return Ok(RowWritten::Written);
        };
        // A stored document is the row whole, since the cells are only a flat view of it.
        let line = match row.document.filter(|_| self.options.documents) {
            Some(doc) if self.format == TextFormat::Json => {
                format!("  {}", document_json(&doc.to_extended_json(false)))
            }
            Some(_) | None => self.format.row(&self.columns, cells, row.numbers),
        };
        // JSON opens its array at the first row, so an empty result can close it as `[]`.
        if self.format == TextFormat::Json {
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
        if self.format == TextFormat::Json {
            self.line(if self.rows == 0 { "[]" } else { "]" })?;
        }
        if self.wrote && self.options.trailing_newline {
            self.out.write_all(b"\n")?;
        }
        self.out.flush()?;
        Ok(ExportSummary {
            rows: self.rows,
            cells_cut: 0,
            truncated: None,
            skipped_rows: self.skipped_rows,
        })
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
