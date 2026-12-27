//! Plain-text table rendering for `--format table`.

use std::io::{self, Write};
use std::time::Duration;

use unicode_width::UnicodeWidthStr;

use dbento_core::{CapacityUnits, ColumnInfo, Engine, ExecuteError, Outcome, ResultBatch};

use crate::cell::cell_text;
use crate::confirm::Refusal;
use crate::exec::{Sink, WriteFate};
use crate::json::{error_code, error_sqlstate, hinted};

/// Renders `headers` and `rows` as left-aligned columns joined by ` | `, with a `-+-` rule
/// under the header. Widths are display columns, so CJK and emoji align. Lines are
/// right-trimmed and the result has no trailing newline.
pub(crate) fn render(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.width()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.width());
        }
    }
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c}{}", " ".repeat(w.saturating_sub(c.width()))))
            .collect();
        padded.join(" | ").trim_end().to_owned()
    };
    let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    let mut lines = vec![line(headers.to_vec()), rule.join("-+-")];
    lines.extend(
        rows.iter()
            .map(|r| line(r.iter().map(String::as_str).collect())),
    );
    lines.join("\n")
}

/// The stderr line for a failed statement; `index` counts from 0, the message from 1. `fate` is
/// the error's text when it says what became of the statement's write; `read_only` as for
/// [`hinted`].
pub(crate) fn error_note(
    index: usize,
    error: &ExecuteError,
    fate: Option<&WriteFate>,
    engine: Engine,
    read_only: bool,
) -> String {
    let (code, message) = error_code(error, engine);
    let message = fate.map_or(message, |fate| fate.text().to_owned());
    let message = hinted(error, message, read_only);
    match error_sqlstate(error) {
        Some(s) => format!(
            "error: statement {}: {message} ({code}, SQLSTATE {s})",
            index + 1
        ),
        None => format!("error: statement {}: {message} ({code})", index + 1),
    }
}

/// The note for result sets a statement returned past its first, or None when there were none.
pub(crate) fn more_results(n: u32) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 more result set not shown".to_owned()),
        n => Some(format!("{n} more result sets not shown")),
    }
}

/// `consumed 1 capacity unit` or `consumed 2.5 capacity units`.
pub(crate) fn capacity_phrase(units: CapacityUnits) -> String {
    let text = units.to_string();
    let plural = if text == "1" { "" } else { "s" };
    format!("consumed {text} capacity unit{plural}")
}

/// `1 row` or `3 rows`.
fn rows_phrase(n: u64) -> String {
    format!("{n} row{}", if n == 1 { "" } else { "s" })
}

/// Escapes control characters, ESC and DEL included, so a result cannot inject terminal codes.
fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Prints each result as an aligned table on `out` and the row counts and failures on `err`.
pub(crate) struct TableSink<W: Write, E: Write> {
    out: W,
    err: E,
    engine: Engine,
    read_only: bool,
    printed: bool,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    default_cap: bool,
}

impl<W: Write, E: Write> TableSink<W, E> {
    pub(crate) fn new(out: W, err: E, engine: Engine, read_only: bool) -> Self {
        Self {
            out,
            err,
            engine,
            read_only,
            printed: false,
            headers: Vec::new(),
            rows: Vec::new(),
            default_cap: false,
        }
    }

    /// Marks the row limit as the table's own default, so a truncation note says how to change it.
    pub(crate) fn with_default_cap(mut self, default_cap: bool) -> Self {
        self.default_cap = default_cap;
        self
    }

    /// Writes the buffered result, if the statement had columns, after a blank separator line.
    fn flush_table(&mut self) -> io::Result<()> {
        if !self.headers.is_empty() {
            if self.printed {
                self.out.write_all(b"\n")?;
            }
            let headers: Vec<&str> = self.headers.iter().map(String::as_str).collect();
            writeln!(self.out, "{}", render(&headers, &self.rows))?;
            self.printed = true;
        }
        self.headers.clear();
        self.rows.clear();
        self.out.flush()
    }
}

impl<W: Write, E: Write> Sink for TableSink<W, E> {
    fn begin(&mut self, _connection: &str) -> io::Result<()> {
        Ok(())
    }

    fn started(&mut self, _index: usize, _sql: &str, columns: &[ColumnInfo]) -> io::Result<()> {
        // Column names come from the server and are as untrusted as cells.
        self.headers = columns.iter().map(|c| escape_text(c.name())).collect();
        self.rows.clear();
        Ok(())
    }

    fn batch(&mut self, batch: &ResultBatch) -> io::Result<()> {
        for row in 0..batch.len() {
            let cells: io::Result<Vec<String>> = (0..batch.column_count())
                // NULL is an empty field; control characters are escaped.
                .map(|col| {
                    Ok(cell_text(batch.cell(row, col))?
                        .map_or_else(String::new, |t| escape_text(&t)))
                })
                .collect();
            self.rows.push(cells?);
        }
        Ok(())
    }

    fn finished(&mut self, outcome: &Outcome, elapsed: Duration) -> io::Result<()> {
        let had_columns = !self.headers.is_empty();
        self.flush_table()?;
        let ms = elapsed.as_millis();
        let mut more =
            more_results(outcome.extra_results).map_or_else(String::new, |m| format!(", {m}"));
        if outcome.rolled_back {
            more.push_str(", any changes were rolled back");
        }
        if let Some(units) = outcome.consumed_capacity {
            more.push_str(&format!(", {}", capacity_phrase(units)));
        }
        if had_columns {
            let cut = if outcome.truncated && self.default_cap {
                ", showing the first 1000 rows; pass --max-rows to change"
            } else if outcome.truncated {
                ", truncated by --max-rows"
            } else {
                ""
            };
            writeln!(
                self.err,
                "({}{cut}{more}, {ms} ms)",
                rows_phrase(outcome.rows)
            )
        } else {
            match outcome.rows_affected {
                Some(n) => writeln!(self.err, "OK, {} affected{more} ({ms} ms)", rows_phrase(n)),
                None => writeln!(self.err, "OK{more} ({ms} ms)"),
            }
        }
    }

    fn failed(
        &mut self,
        index: usize,
        _sql: Option<&str>,
        error: &ExecuteError,
        fate: Option<&WriteFate>,
        _elapsed: Duration,
    ) -> io::Result<()> {
        // Rows that arrived before the failure are still worth showing.
        self.flush_table()?;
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
    use super::{TableSink, capacity_phrase, error_note, more_results, render};
    use crate::exec::Sink;
    use dbento_core::{CapacityUnits, Engine, ExecuteError, Outcome};
    use std::time::Duration;

    fn row(a: &str, b: &str) -> Vec<String> {
        vec![a.to_owned(), b.to_owned()]
    }

    #[test]
    fn columns_align_by_display_width() {
        let rows = vec![
            row("日本", "1"),
            row("🍱 box", "22"),
            row("e\u{301}", "3"),
            row("👨\u{200d}👩\u{200d}👧", "4"),
        ];
        assert_eq!(
            render(&["name", "n"], &rows),
            "name   | n\n-------+---\n日本   | 1\n🍱 box | 22\ne\u{301}      | 3\n👨\u{200d}👩\u{200d}👧     | 4"
        );
    }

    #[test]
    fn a_wide_header_sets_the_column_width() {
        assert_eq!(
            render(&["名前", "x"], &[row("a", "b")]),
            "名前 | x\n-----+--\na    | b"
        );
    }

    #[test]
    fn a_failed_statement_note_is_worded_for_the_engine() {
        assert_eq!(
            error_note(
                0,
                &ExecuteError::StoppedAtDrainCap,
                None,
                Engine::Mysql,
                false
            ),
            "error: statement 1: the statement was still running when the row limit was hit, \
             so it was stopped; a transactional write was rolled back, but a non-transactional \
             one may have kept part of its changes; use --read-only for plain reads \
             (session_closed)"
        );
        assert_eq!(
            error_note(2, &ExecuteError::Timeout, None, Engine::Sqlite, false),
            "error: statement 3: the statement timed out (timeout)"
        );
        assert_eq!(
            error_note(
                0,
                &ExecuteError::Timeout,
                Some(&crate::exec::WriteFate::Unsure(
                    "timed out, in doubt".to_owned()
                )),
                Engine::Redis,
                false
            ),
            "error: statement 1: timed out, in doubt (timeout)"
        );
        assert_eq!(
            error_note(
                0,
                &ExecuteError::StoppedAtDrainCap,
                Some(&crate::exec::WriteFate::Unsure("it may stand".to_owned())),
                Engine::Mysql,
                false
            ),
            "error: statement 1: it may stand; use --read-only for plain reads (session_closed)"
        );
    }

    #[test]
    fn an_unconfirmed_write_note_says_to_check_before_running_it_again() {
        assert_eq!(
            error_note(
                0,
                &ExecuteError::WriteUnconfirmed,
                None,
                Engine::Postgres,
                false
            ),
            "error: statement 1: the connection closed before the database confirmed the last \
             write, so it may or may not have been saved; check the data before running it again \
             (session_closed)"
        );
    }

    #[test]
    fn a_lost_answer_note_gives_the_reason_and_the_warning_once() {
        let warning = "the database never confirmed the last write, so it may or may not have \
                       been saved; check the data before running it again";
        let note = |open| {
            let e = ExecuteError::answer_lost("broken pipe", open);
            error_note(0, &e, None, Engine::Redis, false)
        };
        assert_eq!(
            note(false),
            format!(
                "error: statement 1: the session is closed: broken pipe; {warning} (session_closed)"
            )
        );
        assert_eq!(
            note(true),
            format!("error: statement 1: broken pipe; {warning} (transport)")
        );
    }

    #[test]
    fn an_error_without_a_sqlstate_ends_with_its_code_alone() {
        assert_eq!(
            error_note(
                0,
                &ExecuteError::database("42P01", "relation \"x\" does not exist"),
                None,
                Engine::Postgres,
                false
            ),
            "error: statement 1: relation \"x\" does not exist (42P01)"
        );
    }

    #[test]
    fn unshown_result_sets_are_counted_in_words() {
        assert_eq!(more_results(0), None);
        assert_eq!(
            more_results(1).as_deref(),
            Some("1 more result set not shown")
        );
        assert_eq!(
            more_results(3).as_deref(),
            Some("3 more result sets not shown")
        );
    }

    #[test]
    fn the_footer_names_the_consumed_capacity() {
        assert_eq!(
            capacity_phrase(CapacityUnits::from_thousandths(1_000)),
            "consumed 1 capacity unit"
        );
        assert_eq!(
            capacity_phrase(CapacityUnits::from_thousandths(2_500)),
            "consumed 2.5 capacity units"
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut sink = TableSink::new(&mut out, &mut err, Engine::Dynamodb, false);
        sink.begin("dy").unwrap();
        sink.started(0, "UPDATE \"h\" SET n = 1 WHERE id = 'a'", &[])
            .unwrap();
        let mut o = Outcome::complete(0);
        o.consumed_capacity = Some(CapacityUnits::from_thousandths(1_000));
        sink.finished(&o, Duration::from_millis(3)).unwrap();
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "OK, consumed 1 capacity unit (3 ms)\n"
        );
    }
}
