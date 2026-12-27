//! CSV output for `--format csv`, written the way Postgres `COPY ... CSV` does.

use std::io::{self, Write};
use std::time::Duration;

use dbento_core::{ColumnInfo, Engine, ExecuteError, Outcome, ResultBatch};

use crate::cell::cell_text;
use crate::confirm::Refusal;
use crate::exec::{Sink, WriteFate};
use crate::table::{capacity_phrase, error_note, more_results};

/// Streams each result as CSV on `out`; failures and truncation notes go to `err`.
/// NULL is an empty unquoted field and empty text is `""`, so the two stay apart.
pub(crate) struct CsvSink<W: Write, E: Write> {
    out: W,
    err: E,
    engine: Engine,
    read_only: bool,
    printed: bool,
    /// The statement in progress, for the truncation note.
    index: usize,
}

impl<W: Write, E: Write> CsvSink<W, E> {
    pub(crate) fn new(out: W, err: E, engine: Engine, read_only: bool) -> Self {
        Self {
            out,
            err,
            engine,
            read_only,
            printed: false,
            index: 0,
        }
    }
}

/// Appends `text` to `line`, quoted when empty or when it holds a comma, quote or line break.
fn push_field(line: &mut String, text: &str) {
    if text.is_empty() || text.contains([',', '"', '\r', '\n']) {
        line.push('"');
        line.push_str(&text.replace('"', "\"\""));
        line.push('"');
    } else {
        line.push_str(text);
    }
}

impl<W: Write, E: Write> Sink for CsvSink<W, E> {
    fn begin(&mut self, _connection: &str) -> io::Result<()> {
        Ok(())
    }

    fn started(&mut self, index: usize, _sql: &str, columns: &[ColumnInfo]) -> io::Result<()> {
        self.index = index;
        if columns.is_empty() {
            return Ok(());
        }
        let mut line = String::new();
        if self.printed {
            line.push('\n');
        }
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            push_field(&mut line, c.name());
        }
        line.push('\n');
        self.printed = true;
        self.out.write_all(line.as_bytes())?;
        self.out.flush()
    }

    fn batch(&mut self, batch: &ResultBatch) -> io::Result<()> {
        let mut text = String::new();
        for row in 0..batch.len() {
            for col in 0..batch.column_count() {
                if col > 0 {
                    text.push(',');
                }
                if let Some(field) = cell_text(batch.cell(row, col))? {
                    push_field(&mut text, &field);
                }
            }
            text.push('\n');
        }
        self.out.write_all(text.as_bytes())?;
        self.out.flush()
    }

    fn finished(&mut self, outcome: &Outcome, _elapsed: Duration) -> io::Result<()> {
        if outcome.truncated {
            writeln!(
                self.err,
                "statement {} truncated by --max-rows",
                self.index + 1
            )?;
        }
        if let Some(more) = more_results(outcome.extra_results) {
            writeln!(self.err, "statement {}: {more}", self.index + 1)?;
        }
        if outcome.rolled_back {
            writeln!(
                self.err,
                "statement {}: any changes were rolled back",
                self.index + 1
            )?;
        }
        if let Some(units) = outcome.consumed_capacity {
            writeln!(
                self.err,
                "statement {}: {}",
                self.index + 1,
                capacity_phrase(units)
            )?;
        }
        Ok(())
    }

    fn failed(
        &mut self,
        index: usize,
        _sql: Option<&str>,
        error: &ExecuteError,
        fate: Option<&WriteFate>,
        _elapsed: Duration,
    ) -> io::Result<()> {
        writeln!(
            self.err,
            "{}",
            error_note(index, error, fate, self.engine, self.read_only)
        )
    }

    fn refused(&mut self, index: usize, _sql: &str, refusal: &Refusal) -> io::Result<()> {
        writeln!(self.err, "{}", refusal.note(index))
    }

    /// A closing failure is already on stderr, where these formats report every error.
    fn end(&mut self, _closing: Option<&ExecuteError>, _unsure: Option<&str>) -> io::Result<()> {
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::CsvSink;
    use crate::exec::Sink;
    use dbento_core::{CapacityUnits, Engine, Outcome};
    use std::time::Duration;

    #[test]
    fn the_consumed_capacity_goes_to_stderr() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut sink = CsvSink::new(&mut out, &mut err, Engine::Dynamodb, false);
        sink.begin("dy").unwrap();
        sink.started(0, "SELECT * FROM \"t\"", &[]).unwrap();
        let mut o = Outcome::complete(1);
        o.consumed_capacity = Some(CapacityUnits::from_thousandths(1_500));
        sink.finished(&o, Duration::from_millis(3)).unwrap();
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "statement 1: consumed 1.5 capacity units\n"
        );
    }

    #[test]
    fn the_core_reader_reads_back_what_push_field_writes() {
        use super::push_field;
        use dbento_core::EditValue;
        use dbento_core::data_import::{CsvOptions, FileFormat, preview_file};
        // Every value of up to three pieces over the characters CSV treats specially.
        let pieces = ["a", " ", ",", "\"", "\r", "\n", "\r\n", "é"];
        let (mut values, mut frontier) = (vec![String::new()], vec![String::new()]);
        for _ in 0..3 {
            frontier = frontier
                .iter()
                .flat_map(|v| pieces.iter().map(move |p| format!("{v}{p}")))
                .collect();
            values.extend(frontier.iter().cloned());
        }
        let mut text = String::from("value,null,again\n");
        // A NULL cell is nothing between its delimiters, as CsvSink::batch writes it.
        for v in &values {
            push_field(&mut text, v);
            text.push_str(",,");
            push_field(&mut text, v);
            text.push('\n');
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("round.csv");
        std::fs::write(&path, &text).unwrap();
        let p = preview_file(&path, &FileFormat::Csv(CsvOptions::default()), usize::MAX).unwrap();
        assert_eq!(p.columns, ["value", "null", "again"]);
        let want: Vec<Vec<EditValue>> = values
            .iter()
            .map(|v| {
                vec![
                    EditValue::Text(v.clone()),
                    EditValue::Null,
                    EditValue::Text(v.clone()),
                ]
            })
            .collect();
        assert_eq!(p.rows, want);
    }
}
