//! `dbento import-data`: a CSV, JSON or JSON Lines file into a table in one transaction, then
//! commit on `--yes` or a terminal's yes, and roll back on anything else.

use std::path::PathBuf;

use dbento_core::data_import::{
    ColumnMapping, CsvOptions, ExtraKey, FileFormat, ImportError, ImportProgress, ImportRequest,
    JsonLayout, JsonOptions, MissingKey, NullMarker, ReadError, TextEncoding, describe,
    guess_format, import_file, json_layout, preview_file,
};
use dbento_core::{ConnectionConfig, Engine, SessionOptions, Workspace, default_schema};

use crate::Exit;
use crate::confirm::{confirm, stdin_is_terminal};
use crate::exec::{connect_inputs, explain_connect};
use crate::export_sink::parse_table;
use crate::interrupt::Interrupt;

/// Arguments of `dbento import-data`.
#[derive(clap::Args)]
pub(crate) struct ImportDataArgs {
    /// The connection name from dbento.toml.
    conn: String,
    /// The table to fill, as SCHEMA.NAME or a NAME in the connection's default schema.
    table: String,
    /// The file to read.
    #[arg(value_hint = clap::ValueHint::FilePath)]
    file: PathBuf,
    /// The file's format; without it the extension decides, and CSV when it does not. `json`
    /// reads an array when the file starts with `[`, else one object per line.
    #[arg(long, value_enum)]
    format: Option<DataFormat>,
    /// The file's text encoding, such as utf-8, windows-1252 or utf-16le; `auto` reads a byte
    /// order mark and otherwise UTF-8.
    #[arg(long, value_name = "NAME", value_parser = parse_encoding)]
    encoding: Option<TextEncoding>,
    /// CSV: the first record is data, not column names.
    #[arg(long)]
    no_header: bool,
    /// CSV: the character between fields, or `tab`.
    #[arg(long, value_name = "CHAR", value_parser = parse_delimiter)]
    delimiter: Option<u8>,
    /// CSV: the character that quotes a field.
    #[arg(long, value_name = "CHAR", value_parser = parse_char)]
    quote: Option<u8>,
    /// CSV: which unquoted fields are NULL: `empty`, `never` or `text:<marker>`.
    #[arg(long, value_name = "WHICH", value_parser = parse_null)]
    null: Option<NullMarker>,
    /// JSON: what a record without a mapped column's key does.
    #[arg(long, value_enum, value_name = "WHAT")]
    missing_keys: Option<MissingChoice>,
    /// JSON: what a key the first records did not have does.
    #[arg(long, value_enum, value_name = "WHAT")]
    extra_keys: Option<ExtraChoice>,
    /// Fill the table's columns in order instead of by name.
    #[arg(long)]
    by_position: bool,
    /// Commit without asking; required without a terminal.
    #[arg(long)]
    yes: bool,
}

impl ImportDataArgs {
    /// The connection name.
    pub(crate) fn conn(&self) -> &str {
        &self.conn
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum DataFormat {
    Csv,
    Json,
    Jsonl,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum MissingChoice {
    Error,
    Null,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ExtraChoice {
    Error,
    Ignore,
}

/// Data records previewed; only the header or the discovered JSON keys are used.
const PREVIEW_ROWS: usize = 1;

fn parse_encoding(text: &str) -> Result<TextEncoding, String> {
    if text.eq_ignore_ascii_case("auto") {
        return Ok(TextEncoding::auto());
    }
    TextEncoding::from_label(text).ok_or_else(|| format!("'{text}' is not a known text encoding"))
}

fn parse_char(text: &str) -> Result<u8, String> {
    match text.as_bytes() {
        [b] if b.is_ascii() => Ok(*b),
        _ => Err(format!("'{text}' is not one ASCII character")),
    }
}

fn parse_delimiter(text: &str) -> Result<u8, String> {
    if text.eq_ignore_ascii_case("tab") {
        return Ok(b'\t');
    }
    parse_char(text)
}

fn parse_null(text: &str) -> Result<NullMarker, String> {
    match text {
        "empty" => Ok(NullMarker::EmptyUnquoted),
        "never" => Ok(NullMarker::Never),
        _ => text
            .strip_prefix("text:")
            .map(|marker| NullMarker::Text(marker.to_owned()))
            .ok_or_else(|| format!("'{text}' is not empty, never or text:<marker>")),
    }
}

/// The file format the flags ask for, starting from `--format` or the guess. A flag of the
/// other format is refused rather than silently ignored.
fn file_format(args: &ImportDataArgs) -> anyhow::Result<FileFormat> {
    let mut format = match args.format {
        None => guess_format(&args.file),
        Some(DataFormat::Csv) => FileFormat::Csv(CsvOptions::default()),
        Some(DataFormat::Json) => {
            let mut options = JsonOptions::default();
            options.layout = json_layout(&args.file);
            FileFormat::Json(options)
        }
        Some(DataFormat::Jsonl) => {
            let mut options = JsonOptions::default();
            options.layout = JsonLayout::Lines;
            FileFormat::Json(options)
        }
    };
    let csv_flags =
        args.no_header || args.delimiter.is_some() || args.quote.is_some() || args.null.is_some();
    let json_flags = args.missing_keys.is_some() || args.extra_keys.is_some();
    match &mut format {
        FileFormat::Csv(options) => {
            if json_flags {
                anyhow::bail!("--missing-keys and --extra-keys apply to JSON files only");
            }
            options.header = !args.no_header;
            options.delimiter = args.delimiter.unwrap_or(options.delimiter);
            options.quote = args.quote.unwrap_or(options.quote);
            if let Some(null) = &args.null {
                options.null = null.clone();
            }
            options.encoding = args.encoding.unwrap_or(options.encoding);
        }
        FileFormat::Json(options) => {
            if csv_flags {
                anyhow::bail!(
                    "--no-header, --delimiter, --quote and --null apply to CSV files only"
                );
            }
            if let Some(MissingChoice::Null) = args.missing_keys {
                options.missing = MissingKey::Null;
            }
            if let Some(ExtraChoice::Ignore) = args.extra_keys {
                options.extra = ExtraKey::Ignore;
            }
            options.encoding = args.encoding.unwrap_or(options.encoding);
        }
        _ => anyhow::bail!("this file format cannot be imported from the command line"),
    }
    Ok(format)
}

/// Imports `args.file` into `args.table` on `conn`. Bad flags or table text are usage errors
/// (exit 3); without a terminal or `--yes` it refuses before connecting (exit 2).
pub(crate) async fn import_data(
    ws: &Workspace,
    conn: &ConnectionConfig,
    args: &ImportDataArgs,
) -> anyhow::Result<Exit> {
    let format = file_format(args)?;
    // SQL Server's login may default to another schema, so a bare name there is never guessed.
    let default = match conn.engine() {
        Engine::Mssql => None,
        _ => default_schema(conn.engine(), conn),
    };
    let table = parse_table(conn.engine(), &args.table, default.as_deref()).ok_or_else(|| {
        anyhow::anyhow!(
            "{:?} is not a [SCHEMA.]NAME this connection can resolve",
            args.table
        )
    })?;
    if !args.yes && !stdin_is_terminal() {
        eprintln!(
            "refused: import-data asks before it commits, and there is no terminal to ask; \
             pass --yes to commit without asking"
        );
        return Ok(Exit::Refused);
    }
    let shown = format!("{}.{}", table.schema(), table.name());
    let preview = match preview_file(&args.file, &format, PREVIEW_ROWS) {
        Ok(preview) => preview,
        Err(e) => return Ok(failed(format!("{}: {e}", args.file.display()))),
    };
    let interrupt =
        Interrupt::install().map_err(|e| anyhow::Error::new(e).context("cannot handle Ctrl-C"))?;
    let (secret, options) = match connect_inputs(ws, conn, SessionOptions::default()) {
        Ok(inputs) => inputs,
        Err(e) => return Ok(failed(format!("{e:#}"))),
    };
    let supplied = secret.is_some();
    let explain = |e: ImportError| failed(error_text(ws, conn, e, supplied));
    let described = tokio::select! {
        r = describe(ws, conn, secret.clone(), options.clone(), &table) => r,
        () = interrupt.wait() => {
            eprintln!("interrupted");
            return Ok(interrupted());
        }
    };
    let target = match described {
        Ok(target) => target,
        Err(e) => return Ok(explain(e)),
    };
    let mapping = if args.by_position {
        ColumnMapping::by_position(&preview, &target)
    } else {
        ColumnMapping::by_name(&preview, &target)
    };
    // Name every file column left out, so a typo in a header is not lost silently.
    for (i, name) in preview.columns.iter().enumerate() {
        if !mapping.pairs().iter().any(|(at, _)| *at == i) {
            eprintln!("warning: file column {name:?} matches no column of {shown}; it is skipped");
        }
    }
    if mapping.pairs().is_empty() && !args.by_position {
        return Ok(failed(format!(
            "no file column matches a column of {shown} by name; \
             pass --by-position to fill the columns in order"
        )));
    }
    if let Err(e) = mapping.check(&target, preview.columns.len()) {
        return Ok(failed(e.to_string()));
    }
    let req =
        ImportRequest::new(args.file.clone(), format, table, mapping).with_columns(preview.columns);
    // The first Ctrl-C cancels the import, which then rolls back and reports Cancelled.
    let progress = ImportProgress::new();
    let run = import_file(ws, conn, secret, options, req, &progress);
    tokio::pin!(run);
    let result = tokio::select! {
        r = &mut run => r,
        () = interrupt.wait() => {
            progress.cancel();
            run.await
        }
    };
    let applied = match result {
        Ok(applied) => applied,
        Err(ImportError::Cancelled { .. }) => {
            eprintln!("interrupted; nothing was imported");
            return Ok(interrupted());
        }
        Err(e) => return Ok(explain(e)),
    };
    // A press that lands as the import finishes still means stop, never commit.
    if interrupt.stopped() {
        let _ = applied.rollback().await;
        eprintln!("interrupted; nothing was imported");
        return Ok(interrupted());
    }
    let place = if conn.is_production() {
        format!("production '{}'", conn.name())
    } else {
        format!("'{}'", conn.name())
    };
    let added = rows(applied.affected());
    let question = format!("Imported {added} into {shown} on {place}; commit?");
    if confirm(&question, args.yes, &interrupt).await {
        if let Err(e) = applied.commit().await {
            return Ok(failed(format!("the commit failed: {e}")));
        }
        eprintln!("imported {added} into {shown} on {place}");
        Ok(Exit::Ok)
    } else {
        if let Err(e) = applied.rollback().await {
            return Ok(failed(format!("the rollback failed: {e}")));
        }
        eprintln!("rolled back; nothing was imported");
        Ok(Exit::Refused)
    }
}

/// Prints `message` as an error and returns the failure exit.
fn failed(message: String) -> Exit {
    eprintln!("error: {message}");
    Exit::Failed
}

/// The exit after a Ctrl-C: 130 as a shell reports it on Unix.
#[cfg(unix)]
fn interrupted() -> Exit {
    Exit::Interrupted
}

/// The exit after a Ctrl-C where no signal code exists.
#[cfg(not(unix))]
fn interrupted() -> Exit {
    Exit::Failed
}

/// A failed import's text: a connect failure with its fix, and a JSON key error with the flag
/// that lets the import past it.
fn error_text(ws: &Workspace, conn: &ConnectionConfig, e: ImportError, supplied: bool) -> String {
    let hint = match &e {
        ImportError::Connect(_) => "",
        ImportError::Read {
            error: ReadError::MissingKey { .. },
            ..
        } => "; pass --missing-keys null to read it as NULL",
        ImportError::Read {
            error: ReadError::UnexpectedKey { .. },
            ..
        } => "; pass --extra-keys ignore to skip it",
        _ => "",
    };
    match e {
        ImportError::Connect(c) => format!("{:#}", explain_connect(ws, conn, c, supplied)),
        other => format!("{other}{hint}"),
    }
}

/// "1 row" or "N rows".
fn rows(n: u64) -> String {
    format!("{n} {}", if n == 1 { "row" } else { "rows" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_character_flags_take_one_ascii_byte() {
        assert_eq!(parse_char(";"), Ok(b';'));
        assert_eq!(parse_delimiter("tab"), Ok(b'\t'));
        for bad in ["", "ab", "é"] {
            assert!(parse_char(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn null_markers_parse() {
        assert_eq!(parse_null("never"), Ok(NullMarker::Never));
        assert_eq!(parse_null("text:\\N"), Ok(NullMarker::Text("\\N".into())));
        assert!(parse_null("nul").is_err());
    }
}
