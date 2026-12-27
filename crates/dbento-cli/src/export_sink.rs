//! The `jsonl`, `markdown`, `sql` and `xlsx` output formats: each result through its own core
//! `ExportWriter` on stdout or the `--output` file, with notes and errors on stderr as `csv`
//! writes them.

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use dbento_core::export::{
    ExportCut, ExportError, ExportFormat, ExportFormatKind, ExportOptions, ExportWriter,
    InsertTarget, RowWritten,
};
use dbento_core::{ColumnInfo, Engine, ExecuteError, Outcome, RelationRef, ResultBatch};

use crate::confirm::Refusal;
use crate::exec::{Sink, WriteFate};
use crate::table::{capacity_phrase, error_note, more_results};

/// `[SCHEMA.]NAME` split at the first dot outside double quotes; quotes removed and `""`
/// unescaped; an unquoted part folded to lower case on Postgres; a bare name takes
/// `default_schema`. None when empty, unbalanced, or bare with no default.
pub(crate) fn parse_table(
    engine: Engine,
    text: &str,
    default_schema: Option<&str>,
) -> Option<RelationRef> {
    let fold = engine == Engine::Postgres;
    let (first, rest) = identifier(text, fold)?;
    match rest {
        None => Some(RelationRef::new(default_schema?, first)),
        Some(rest) => {
            let (name, more) = identifier(rest, fold)?;
            more.is_none().then(|| RelationRef::new(first, name))
        }
    }
}

/// Reads one identifier from the start of `text`: the identifier, and what follows its dot if
/// one follows. A quoted part runs to its closing quote; an unquoted one to the next dot and
/// holds no quote. None when empty, unbalanced, or followed by anything but a dot.
fn identifier(text: &str, fold: bool) -> Option<(String, Option<&str>)> {
    let (part, after) = if let Some(quoted) = text.strip_prefix('"') {
        let mut part = String::new();
        let mut chars = quoted.char_indices().peekable();
        loop {
            let (i, c) = chars.next()?;
            if c != '"' {
                part.push(c);
            } else if chars.next_if(|&(_, c)| c == '"').is_some() {
                part.push('"');
            } else {
                break (part, &quoted[i + 1..]);
            }
        }
    } else {
        let end = text.find('.').unwrap_or(text.len());
        let part = &text[..end];
        if part.contains('"') {
            return None;
        }
        let part = if fold {
            part.to_ascii_lowercase()
        } else {
            part.to_owned()
        };
        (part, &text[end..])
    };
    if part.is_empty() {
        return None;
    }
    match after.strip_prefix('.') {
        Some(rest) => Some((part, Some(rest))),
        None => after.is_empty().then_some((part, None)),
    }
}

/// Why `--format xlsx` cannot run: a terminal stdout first (pass false when writing to a
/// file), then more than one statement.
pub(crate) fn xlsx_refusal(stdout_is_terminal: bool, statements: usize) -> Option<&'static str> {
    if stdout_is_terminal {
        Some("xlsx output is binary; redirect stdout to a file")
    } else if statements > 1 {
        Some("xlsx output holds one statement's result; use csv for scripts")
    } else {
        None
    }
}

/// Streams each result with columns as one export format into `out`; notes go to `err`.
/// `out` is a shared handle such as `&Stdout` or `&File`, copied into each result's writer.
pub(crate) struct ExportSink<O: Write + Copy + Send, E: Write> {
    kind: ExportFormatKind,
    out: O,
    /// Where XLSX keeps its scratch files; the system temp folder when None.
    temp_dir: Option<PathBuf>,
    /// The INSERT target table, the same for every result of the run.
    table: Option<RelationRef>,
    engine: Engine,
    read_only: bool,
    err: E,
    /// The current result's writer, until the output refuses a row as full.
    writer: Option<ExportWriter<O>>,
    /// Results written so far, so the next Markdown table starts after a blank line.
    results: usize,
    /// The statement in progress, for the notes.
    index: usize,
}

impl<O: Write + Copy + Send, E: Write> ExportSink<O, E> {
    /// A sink writing `kind` into `out`; INSERT needs `table`, the other formats ignore it.
    pub(crate) fn new(
        kind: ExportFormatKind,
        table: Option<RelationRef>,
        engine: Engine,
        read_only: bool,
        out: O,
        err: E,
    ) -> Self {
        Self {
            kind,
            out,
            temp_dir: None,
            table,
            engine,
            read_only,
            err,
            writer: None,
            results: 0,
            index: 0,
        }
    }

    /// This sink with XLSX's scratch files kept in `dir`.
    pub(crate) fn with_temp_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.temp_dir = dir;
        self
    }

    /// The format for a result of `columns`; INSERT maps each column to its own name.
    fn format(&self, columns: &[ColumnInfo]) -> Option<ExportFormat> {
        if self.kind != ExportFormatKind::Insert {
            return ExportFormat::from_kind(self.kind);
        }
        let names = columns.iter().map(|c| Some(c.name().to_owned())).collect();
        InsertTarget::new(self.engine, self.table.clone()?, names).map(ExportFormat::Insert)
    }

    /// Closes the current result's writer and notes what the format left out.
    fn close(&mut self) -> io::Result<()> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        let summary = writer.finish().map_err(output_error)?;
        let n = self.index + 1;
        if summary.truncated == Some(ExportCut::XlsxRowLimit) {
            writeln!(
                self.err,
                "statement {n}: XLSX holds no more sheets; the rest was left out"
            )?;
        }
        if summary.cells_cut > 0 {
            writeln!(
                self.err,
                "statement {n}: {} cells were cut to 32,767 characters, the XLSX limit",
                summary.cells_cut
            )?;
        }
        Ok(())
    }
}

/// An export failure as the output failure that ends the run; a write keeps its own error.
fn output_error(e: ExportError) -> io::Error {
    match e {
        ExportError::Io { source } => source,
        other => io::Error::other(other.to_string()),
    }
}

impl<O: Write + Copy + Send, E: Write> Sink for ExportSink<O, E> {
    fn begin(&mut self, _connection: &str) -> io::Result<()> {
        Ok(())
    }

    fn started(&mut self, index: usize, _sql: &str, columns: &[ColumnInfo]) -> io::Result<()> {
        self.index = index;
        if columns.is_empty() {
            return Ok(());
        }
        let Some(format) = self.format(columns) else {
            return Err(io::Error::other("no INSERT target for this result"));
        };
        if self.kind == ExportFormatKind::Markdown && self.results > 0 {
            let mut out = self.out;
            out.write_all(b"\n")?;
            out.flush()?;
        }
        self.results += 1;
        let mut options = ExportOptions::default();
        if let Some(dir) = &self.temp_dir {
            options = options.with_temp_dir(dir);
        }
        let writer = ExportWriter::new(&format, columns, options, self.out);
        self.writer = Some(writer.map_err(output_error)?);
        Ok(())
    }

    fn batch(&mut self, batch: &ResultBatch) -> io::Result<()> {
        let Some(writer) = &mut self.writer else {
            return Ok(());
        };
        // A full workbook takes no more rows, so the rest of the result is drained unwritten.
        if writer.write_batch(batch).map_err(output_error)? == RowWritten::Full {
            self.close()?;
        }
        Ok(())
    }

    fn finished(&mut self, outcome: &Outcome, _elapsed: Duration) -> io::Result<()> {
        self.close()?;
        let n = self.index + 1;
        if outcome.truncated {
            writeln!(self.err, "statement {n} truncated by --max-rows")?;
        }
        if let Some(more) = more_results(outcome.extra_results) {
            writeln!(self.err, "statement {n}: {more}")?;
        }
        if outcome.rolled_back {
            writeln!(self.err, "statement {n}: any changes were rolled back")?;
        }
        if let Some(units) = outcome.consumed_capacity {
            writeln!(self.err, "statement {n}: {}", capacity_phrase(units))?;
        }
        Ok(())
    }

    /// The rows written before the failure are closed into a well-formed result first; the
    /// statement's error is noted even when that close fails, which then ends the run.
    fn failed(
        &mut self,
        index: usize,
        _sql: Option<&str>,
        error: &ExecuteError,
        fate: Option<&WriteFate>,
        _elapsed: Duration,
    ) -> io::Result<()> {
        let closed = self.close();
        writeln!(
            self.err,
            "{}",
            error_note(index, error, fate, self.engine, self.read_only)
        )?;
        closed
    }

    fn refused(&mut self, index: usize, _sql: &str, refusal: &Refusal) -> io::Result<()> {
        writeln!(self.err, "{}", refusal.note(index))
    }

    /// A closing failure is already on stderr, where these formats report every error.
    fn end(&mut self, _closing: Option<&ExecuteError>, _unsure: Option<&str>) -> io::Result<()> {
        self.close()
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_table, xlsx_refusal};
    use dbento_core::{Engine, RelationRef};

    #[test]
    fn a_table_name_splits_at_the_first_dot_outside_quotes() {
        let r = |s: &str, n: &str| Some(RelationRef::new(s, n));
        assert_eq!(
            parse_table(Engine::Sqlite, "t", Some("main")),
            r("main", "t")
        );
        assert_eq!(
            parse_table(Engine::Postgres, "Shop.Orders", Some("public")),
            r("shop", "orders")
        );
        assert_eq!(
            parse_table(Engine::Postgres, "\"Shop\".\"Orders\"", Some("public")),
            r("Shop", "Orders")
        );
        assert_eq!(
            parse_table(Engine::Postgres, "\"my.schema\".\"t\"", Some("public")),
            r("my.schema", "t")
        );
        assert_eq!(
            parse_table(Engine::Sqlite, "\"a\"\"b\"", Some("main")),
            r("main", "a\"b")
        );
        assert_eq!(
            parse_table(Engine::Mysql, "Shop.Orders", None),
            r("Shop", "Orders")
        );
        assert_eq!(
            parse_table(Engine::Mssql, "orders", None),
            None,
            "SQL Server needs SCHEMA.NAME"
        );
        assert_eq!(
            parse_table(Engine::Mysql, "orders", None),
            None,
            "no database to default to"
        );
        for bad in ["", ".t", "s.", "\"open"] {
            assert_eq!(
                parse_table(Engine::Sqlite, bad, Some("main")),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn xlsx_needs_a_redirect_and_one_statement() {
        assert_eq!(
            xlsx_refusal(true, 1),
            Some("xlsx output is binary; redirect stdout to a file")
        );
        assert_eq!(
            xlsx_refusal(false, 2),
            Some("xlsx output holds one statement's result; use csv for scripts")
        );
        assert_eq!(xlsx_refusal(false, 1), None);
    }
}
