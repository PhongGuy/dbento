//! Writing a result's shown rows to a file through core's encoders; nothing re-runs.

use std::fmt::Display;
use std::path::{Path, PathBuf};

use dbento_core::export::{
    ExportCut, ExportFormatKind, ExportOptions, ExportWriter, RowView, RowWritten,
};
use dbento_core::{Engine, LandError, Landing, Over, TempRecords, busy_hint};

use crate::labels::group_digits;
use crate::results::ResultStore;
use crate::results_pane::{file_label, format_rows};

/// What an export left behind in its result beyond the loaded rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rest {
    /// The loaded rows are the whole result.
    None,
    /// The result is parked with more rows that Fetch all would load.
    Fetchable,
    /// The result has more rows but Fetch all is not on offer: it was cut short or is still arriving.
    Withheld,
}

/// How a finished export went: rows written, what the result held beyond them, and what the
/// XLSX limits left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Done {
    /// Rows written.
    pub rows: u64,
    /// What the result has beyond the loaded rows.
    pub rest: Rest,
    /// Whether the Export dialog offers this result's Whole result scope.
    pub whole: bool,
    /// Whether the XLSX workbook filled its last sheet before the last row.
    pub sheet_full: bool,
    /// Cells cut to the XLSX cell limit.
    pub cells_cut: u64,
    /// Searched rows the column filters left out; None without a filter.
    pub left_out: Option<u64>,
    /// Loaded rows that arrived under the filter and no scan had searched yet.
    pub unsearched: u64,
}

/// The completion notice for `done` written to `file`; when the result has more, it says only
/// the loaded rows went and points at Whole result when offered, else at Fetch all when that
/// would load the rest. A filtered one counts what the column filters left out and what they had not
/// searched yet instead. Then it names what the XLSX limits left out.
pub fn export_notice(done: &Done, file: &str) -> String {
    let rows = done.rows;
    let loaded = || {
        format!(
            "Exported the {} loaded {file_rows} to {file}; the result has more.",
            group_digits(rows),
            file_rows = if rows == 1 { "row" } else { "rows" }
        )
    };
    let filtered = |left_out| {
        let kind = |n| plural(n, "row", "rows");
        let unsearched = match done.unsearched {
            0 => String::new(),
            1 => " 1 loaded row was not searched yet.".to_owned(),
            n => format!(" {} loaded rows were not searched yet.", group_digits(n)),
        };
        let more = match done.rest {
            Rest::None => "",
            Rest::Fetchable | Rest::Withheld => " More rows are not loaded.",
        };
        format!(
            "Exported {} filtered {} to {file}; the column filters left out {} loaded {}.{unsearched}{more}",
            group_digits(rows),
            kind(rows),
            group_digits(left_out),
            kind(left_out)
        )
    };
    let mut text = match (done.left_out, done.rest) {
        (Some(left_out), _) => filtered(left_out),
        (None, Rest::None) => format!("Exported {} to {file}", format_rows(rows)),
        (None, Rest::Fetchable | Rest::Withheld) if done.whole => format!(
            "{} Pick Whole result in Export to write everything.",
            loaded()
        ),
        (None, Rest::Fetchable) => format!("{} Fetch all first to export everything.", loaded()),
        (None, Rest::Withheld) => loaded(),
    };
    let mut extra = Vec::new();
    if done.sheet_full {
        extra.push("XLSX holds no more sheets; the rest was left out.".to_owned());
    }
    if done.cells_cut > 0 {
        let n = group_digits(done.cells_cut);
        extra.push(if done.cells_cut == 1 {
            format!("{n} cell was cut to 32,767 characters, the XLSX limit.")
        } else {
            format!("{n} cells were cut to 32,767 characters, the XLSX limit.")
        });
    }
    if !extra.is_empty() && !text.ends_with('.') {
        text.push('.');
    }
    for sentence in extra {
        text.push(' ');
        text.push_str(&sentence);
    }
    text
}

/// The notice for an export that failed after `rows` rows; the destination `file` is untouched.
pub fn failed_notice(rows: u64, file: &str, reason: &str) -> String {
    format!(
        "Export failed after {}: {reason}; {file} was not changed",
        format_rows(rows)
    )
}

/// The notice for an export whose file could not be made or put in place; `reason` names the file.
pub fn refused_notice(reason: &str) -> String {
    format!("Nothing exported: {reason}")
}

/// `e` as a notice or an error line says it. A failed write adds what to try, and that the old
/// file is still there; a refusal's own text already says that nothing was written.
pub fn land_error_text(e: &LandError) -> String {
    if let LandError::Io { path, source } = e {
        let hint = busy_hint(source);
        format!("{e}{hint}; {} was not changed", file_label(path))
    } else {
        e.to_string()
    }
}

/// How a whole-result export ended, for its notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportEnd {
    /// Every row reached the file.
    Done {
        /// The destination's file name.
        file: String,
        /// Rows in the file.
        rows: u64,
        /// The XLSX workbook filled its last sheet before the last row.
        full: bool,
        /// Cells cut to the XLSX cell limit.
        cells_cut: u64,
        /// Result sets after the exported one, left out.
        extra_results: u32,
    },
    /// Cancelled; the file was not changed.
    Cancelled {
        /// The destination's file name.
        file: String,
        /// Rows written to the temp file before the cancel.
        rows: u64,
    },
    /// Failed; the file was not changed.
    Failed {
        /// The destination's file name.
        file: String,
        /// Rows written before the failure.
        rows: u64,
        /// The failure, for the notice.
        reason: String,
    },
    /// The file may not be replaced, or its folder takes no file; nothing was changed.
    Refused {
        /// Why, naming the file or the folder.
        reason: String,
    },
}

/// Why an export of a result from a session that has since closed wrote nothing.
pub const SESSION_REOPENED: &str =
    "the session that produced this result has closed; run the statement again, then export";

/// Why an export the runner refused, while the result still ran or loaded, wrote nothing.
pub const EXPORT_REFUSED: &str = "the result is still running or loading; nothing was exported";

/// The notice text and whether it is a plain success (else a warning).
pub fn whole_export_notice(end: &ExportEnd) -> (String, bool) {
    match end {
        ExportEnd::Done {
            file,
            rows,
            full,
            cells_cut,
            extra_results,
        } => {
            let mut parts = vec![format!("Exported {} to {file}", format_rows(*rows))];
            if *full {
                parts.push("XLSX holds no more sheets".to_owned());
            }
            if *cells_cut > 0 {
                let (n, verb) = (
                    group_digits(*cells_cut),
                    plural(*cells_cut, "cell was", "cells were"),
                );
                parts.push(format!(
                    "{n} {verb} cut to 32,767 characters, the XLSX limit"
                ));
            }
            if *extra_results > 0 {
                let n = u64::from(*extra_results);
                parts.push(format!(
                    "the statement returned {} more {}, which {} left out",
                    group_digits(n),
                    plural(n, "result set", "result sets"),
                    plural(n, "was", "were")
                ));
            }
            let plain = parts.len() == 1;
            (parts.join("; "), plain)
        }
        ExportEnd::Cancelled { file, rows } => (
            format!(
                "Export cancelled after {}; {file} was not changed",
                format_rows(*rows)
            ),
            false,
        ),
        ExportEnd::Failed {
            file,
            rows: 0,
            reason,
        } => (
            format!("Export failed: {reason}; {file} was not changed"),
            false,
        ),
        ExportEnd::Failed { file, rows, reason } => (failed_notice(*rows, file, reason), false),
        ExportEnd::Refused { reason } => (refused_notice(reason), false),
    }
}

fn plural(n: u64, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

/// Options for a file export on `engine`: headers, a final newline, documents on MongoDB, and
/// CSV and TSV formula cells escaped when `escape_formulas` asks.
pub fn file_options(engine: Engine, escape_formulas: bool) -> ExportOptions {
    ExportOptions::default()
        .with_headers(true)
        .with_trailing_newline(true)
        .with_documents(engine == Engine::Mongodb)
        .with_escape_formulas(escape_formulas)
}

/// What the save dialog's `reply` leaves to export: the chosen path, None when it was cancelled
/// or dropped, or the notice text when the dialog itself failed.
pub fn chosen_path<E: Display, C>(
    reply: Result<Result<Option<PathBuf>, E>, C>,
) -> Result<Option<PathBuf>, String> {
    match reply {
        Ok(Ok(path)) => Ok(path),
        Ok(Err(e)) => Err(format!("Export failed: {e}")),
        Err(_) => Ok(None),
    }
}

/// The kind a known extension of `path` asks for, in any case, else `chosen`.
pub fn export_kind(chosen: ExportFormatKind, path: &Path) -> ExportFormatKind {
    ExportFormatKind::from_extension(path).unwrap_or(chosen)
}

/// `<table or "result">.<extension>`, the name the save dialog proposes.
pub fn export_file_name(table: Option<&str>, kind: ExportFormatKind) -> String {
    format!("{}.{}", table.unwrap_or("result"), kind.extension())
}

/// What a finished `export_rows` wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    /// Rows in the file.
    pub rows: u64,
    /// Whether the XLSX workbook filled its last sheet and the rows after it were left out.
    pub sheet_full: bool,
    /// Cells cut to the XLSX cell limit.
    pub cells_cut: u64,
}

/// Why `export_rows` failed, after how many rows; the destination was not touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    /// Rows written to the temp file before the failure.
    pub rows: u64,
    /// The failure, for the notice.
    pub reason: String,
    /// Whether the file could not be made or put in place, which `reason` then names.
    pub refused: bool,
}

impl Failed {
    fn landing(rows: u64, e: &LandError) -> Self {
        Self {
            rows,
            reason: land_error_text(e),
            refused: true,
        }
    }

    /// The notice for this failure of an export to `file`.
    pub fn notice(&self, file: &str) -> String {
        if self.refused {
            refused_notice(&self.reason)
        } else {
            failed_notice(self.rows, file, &self.reason)
        }
    }
}

/// Every shown row of `store`, all loaded ones without a filter, as `format`, CSV and TSV formula
/// cells escaped when `escape_formulas` asks, through a [`Landing`], so a reader never sees half a
/// file and a failed export leaves the old one whole. A database file and a read-only one are
/// refused. The temporary file is noted in `records`.
pub fn export_rows(
    store: &ResultStore,
    format: &dbento_core::export::ExportFormat,
    path: &Path,
    escape_formulas: bool,
    records: Option<&TempRecords>,
) -> Result<Written, Failed> {
    let mut rows = 0;
    let failed = |rows, e: &dyn Display| Failed {
        rows,
        reason: e.to_string(),
        refused: false,
    };
    let landing = Landing::begin_recorded(path, Over::Writable, false, records)
        .map_err(|e| Failed::landing(0, &e))?;
    // Stored documents replace the cells only when every row has one, as copying does.
    let documents = store.shown() > 0 && (0..store.shown()).all(|r| store.document(r).is_some());
    let options = ExportOptions::default()
        .with_documents(documents)
        .with_escape_formulas(escape_formulas)
        .with_temp_dir(landing.folder());
    let mut writer = ExportWriter::new(format, store.columns(), options, landing.file())
        .map_err(|e| failed(0, &e))?;
    let width = store.columns().len();
    for row in 0..store.shown() {
        // A row the store cannot supply whole is skipped rather than given a made-up cell.
        let Some(cells) = (0..width)
            .map(|c| store.cell(row, c))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let numbers: Vec<bool> = (0..width).map(|c| store.is_number(row, c)).collect();
        let mut view = RowView::new(&cells, &numbers);
        if let Some(doc) = store.document(row) {
            view = view.with_document(doc);
        }
        if writer.write_row(view).map_err(|e| failed(rows, &e))? == RowWritten::Full {
            break;
        }
        rows += 1;
    }
    let summary = writer.finish().map_err(|e| failed(rows, &e))?;
    landing.land().map_err(|e| Failed::landing(rows, &e))?;
    Ok(Written {
        rows: summary.rows,
        sheet_full: summary.truncated == Some(ExportCut::XlsxRowLimit),
        cells_cut: summary.cells_cut,
    })
}
