//! The text encoders (CSV, TSV, JSON, JSON Lines, Markdown) and the cell literal helpers they and copy share.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::{CellRef, ColumnInfo, is_hidden_char, is_numeric_type};

/// The whole value: NULL is empty, text unclipped, bytes as `\x` and every byte in hex.
pub fn cell_text(cell: CellRef<'_>) -> String {
    match cell {
        CellRef::Null => String::new(),
        CellRef::Text(s) => s.to_owned(),
        CellRef::Bytes(b) => {
            let mut out = String::with_capacity(2 + 2 * b.len());
            out.push_str("\\x");
            for byte in b {
                let _ = write!(out, "{byte:02x}");
            }
            out
        }
    }
}

/// `cell` as a JSON value: null, a boolean for t/true/f/false in a `bool` or `boolean`
/// column, a bare number when the text is a JSON number and the column is numeric or the cell
/// was `stored_number`, else a string (bytes as their `\x` hex text).
pub fn json_literal(
    cell: CellRef<'_>,
    type_name: &str,
    pg_oid: Option<u32>,
    stored_number: bool,
) -> String {
    let text = match cell {
        CellRef::Null => return "null".to_owned(),
        CellRef::Bytes(_) => return json_string(&cell_text(cell)),
        CellRef::Text(text) => text,
    };
    if type_name.eq_ignore_ascii_case("bool") || type_name.eq_ignore_ascii_case("boolean") {
        match text {
            "t" | "true" => return "true".to_owned(),
            "f" | "false" => return "false".to_owned(),
            _ => {}
        }
    }
    if bare_number(text, type_name, pg_oid, stored_number) {
        text.to_owned()
    } else {
        json_string(text)
    }
}

/// Whether `text` may go unquoted: it reads as a JSON number (so NaN and Infinity do not) in
/// a numeric column, or the engine stored it as a number, as SQLite does per value in an
/// untyped or non-numeric column.
pub(crate) fn bare_number(
    text: &str,
    type_name: &str,
    pg_oid: Option<u32>,
    stored_number: bool,
) -> bool {
    let numeric = stored_number || is_numeric_type(type_name, pg_oid);
    numeric && text.trim() == text && serde_json::from_str::<serde_json::Number>(text).is_ok()
}

/// A document's relaxed Extended JSON as JSON: as is when it is an object, else (a document
/// that will not decode renders as a comment) quoted as a string.
pub fn document_json(ext_json: &str) -> String {
    if ext_json.starts_with('{') {
        ext_json.to_owned()
    } else {
        json_string(ext_json)
    }
}

pub(crate) fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

/// A TSV field: quoted, with `"` doubled, when it holds a tab, CR, LF or `"`.
fn tsv_quote(text: &str) -> String {
    if text.contains(['\t', '\r', '\n', '"']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

fn csv_quote(text: &str) -> String {
    if text.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

/// `text` with a `'` in front when a spreadsheet would read it as a formula: it starts with
/// `=`, `+`, `-`, `@`, or a tab or CR that a spreadsheet skips ahead of one.
fn formula_guard(text: &str) -> Cow<'_, str> {
    if text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        Cow::Owned(format!("'{text}"))
    } else {
        Cow::Borrowed(text)
    }
}

/// One CSV or TSV field of `cell` in `column`, guarded against formulas when `escape` holds and
/// the cell is not a number, as JSON tells one apart, so `-5` in a numeric column stays a
/// number for the spreadsheet. CSV writes NULL bare and empty text as `""`, as Postgres COPY
/// CSV does, so the two read back apart.
fn delimited_cell(
    csv: bool,
    column: &ColumnInfo,
    cell: CellRef<'_>,
    stored_number: bool,
    escape: bool,
) -> String {
    let number = |text| {
        bare_number(
            text,
            column.type_name(),
            column.pg_type_oid(),
            stored_number,
        )
    };
    let text = match cell {
        CellRef::Text("") if csv => return "\"\"".to_owned(),
        CellRef::Text(text) if escape && !number(text) => formula_guard(text),
        CellRef::Null | CellRef::Text(_) | CellRef::Bytes(_) => Cow::Owned(cell_text(cell)),
    };
    if csv {
        csv_quote(&text)
    } else {
        tsv_quote(&text)
    }
}

/// Markdown table text: `|` escaped and line breaks as `<br>`, so a value stays in its cell.
fn markdown_text(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\r', '\n'], "<br>")
}

fn markdown_cell(cell: CellRef<'_>) -> String {
    match cell {
        CellRef::Null => "NULL".to_owned(),
        CellRef::Text(_) | CellRef::Bytes(_) => markdown_text(&cell_text(cell)),
    }
}

/// One Markdown table line of `fields`.
fn markdown_line(fields: impl Iterator<Item = String>) -> String {
    format!("| {} |", join(fields, " | "))
}

/// One row as a JSON object keyed by column name.
fn json_object(columns: &[ColumnInfo], cells: &[CellRef<'_>], numbers: &[bool]) -> String {
    let pairs = columns
        .iter()
        .zip(cells)
        .enumerate()
        .map(|(i, (col, cell))| {
            let number = numbers.get(i).copied().unwrap_or(false);
            let value = json_literal(*cell, col.type_name(), col.pg_type_oid(), number);
            format!("{}: {value}", json_string(col.name()))
        });
    format!("{{{}}}", join(pairs, ", "))
}

/// The text formats: each row is one logical line, JSON's framed by its array brackets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextFormat {
    Csv,
    Tsv,
    Json,
    JsonLines,
    Markdown,
}

impl TextFormat {
    /// The header line, when the format has one and `headers` asks for it; Markdown's table
    /// head (names and `---` line) is written whatever `headers` says. `escape` guards CSV and
    /// TSV names against formulas.
    pub(super) fn header(
        self,
        columns: &[ColumnInfo],
        headers: bool,
        escape: bool,
    ) -> Option<String> {
        let sep = match self {
            Self::Csv if headers => ",",
            Self::Tsv if headers => "\t",
            Self::Markdown => {
                let names = markdown_line(columns.iter().map(|c| markdown_text(c.name())));
                let rule = markdown_line(columns.iter().map(|_| "---".to_owned()));
                return Some(format!("{names}\n{rule}"));
            }
            Self::Csv | Self::Tsv | Self::Json | Self::JsonLines => return None,
        };
        let quote = if self == Self::Csv {
            csv_quote
        } else {
            tsv_quote
        };
        let names: Vec<String> = columns
            .iter()
            .map(|c| {
                if escape {
                    quote(&formula_guard(c.name()))
                } else {
                    quote(c.name())
                }
            })
            .collect();
        Some(names.join(sep))
    }

    /// One row as its line: `cells` holds exactly one cell per column, `numbers` whether each
    /// was stored as a number (a missing flag is false). `escape` guards CSV and TSV text
    /// against formulas, sparing numbers.
    pub(super) fn row(
        self,
        columns: &[ColumnInfo],
        cells: &[CellRef<'_>],
        numbers: &[bool],
        escape: bool,
    ) -> String {
        let delimited = |csv: bool| {
            columns
                .iter()
                .zip(cells)
                .enumerate()
                .map(move |(i, (col, c))| {
                    let number = numbers.get(i).copied().unwrap_or(false);
                    delimited_cell(csv, col, *c, number, escape)
                })
        };
        match self {
            Self::Csv => join(delimited(true), ","),
            Self::Tsv => join(delimited(false), "\t"),
            Self::Json => format!("  {}", json_object(columns, cells, numbers)),
            Self::JsonLines => json_object(columns, cells, numbers),
            Self::Markdown => markdown_line(cells.iter().map(|c| markdown_cell(*c))),
        }
    }
}

/// JSON text with each hidden character (see `is_hidden_char`) written as a `\uXXXX` escape, one
/// per UTF-16 unit, so the file shows nothing a reader cannot see yet parses to the same value.
/// Sound only on encoder output, where every such character sits inside a string.
pub(super) fn escape_hidden_json(line: &str) -> Cow<'_, str> {
    if !line.chars().any(is_hidden_char) {
        return Cow::Borrowed(line);
    }
    let mut escaped = String::with_capacity(line.len() + 16);
    for c in line.chars() {
        if is_hidden_char(c) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(escaped, "\\u{unit:04x}");
            }
        } else {
            escaped.push(c);
        }
    }
    Cow::Owned(escaped)
}

/// Whether `text` holds a hidden character other than the tab and line breaks CSV data carries.
pub(super) fn holds_hidden_cell_char(text: &str) -> bool {
    text.chars()
        .any(|c| is_hidden_char(c) && !matches!(c, '\t' | '\n' | '\r'))
}

fn join(fields: impl Iterator<Item = String>, sep: &str) -> String {
    fields.collect::<Vec<_>>().join(sep)
}
