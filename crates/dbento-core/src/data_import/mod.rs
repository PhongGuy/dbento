//! Importing rows from a file into a table.
//!
//! The CSV reader keeps each field's quotedness, so an empty quoted field stays text while an
//! empty unquoted one can mean NULL. The JSON reader takes an array of objects or one object per
//! line, and its keys name the file columns.

use std::io::Read;
use std::path::Path;

use crate::EditValue;

pub(crate) mod csv;
mod decode;
pub(crate) mod insert;
pub(crate) mod json;
mod mapping;
mod run;

pub use decode::TextEncoding;
pub use mapping::{ColumnMapping, MapError};
pub use run::{ImportError, ImportProgress, ImportRequest, describe, import_file};

#[cfg(test)]
mod tests;

/// How a CSV file is split into records and fields.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvOptions {
    /// The first record names the columns.
    pub header: bool,
    /// The ASCII byte between fields.
    pub delimiter: u8,
    /// The ASCII byte that quotes a field.
    pub quote: u8,
    /// Which unquoted fields read as NULL.
    pub null: NullMarker,
    /// The file's text encoding.
    pub encoding: TextEncoding,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            header: true,
            delimiter: b',',
            quote: b'"',
            null: NullMarker::EmptyUnquoted,
            encoding: TextEncoding::auto(),
        }
    }
}

/// Which fields read as SQL NULL. A quoted field is always text.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NullMarker {
    /// An empty unquoted field is NULL.
    EmptyUnquoted,
    /// An unquoted field equal to this text is NULL.
    Text(String),
    /// No field is NULL.
    Never,
}

/// The format of an import file.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileFormat {
    /// Comma (or other delimiter) separated values.
    Csv(CsvOptions),
    /// A JSON array of objects, or one object per line.
    Json(JsonOptions),
}

/// How a JSON file is read into records.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JsonOptions {
    /// Whether the file is one array or one object per line.
    pub layout: JsonLayout,
    /// The file's text encoding.
    pub encoding: TextEncoding,
    /// What a record without a mapped column's key does.
    pub missing: MissingKey,
    /// What a key outside the previewed columns does.
    pub extra: ExtraKey,
}

/// What a record without a mapped column's key does.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissingKey {
    /// The import stops.
    #[default]
    Error,
    /// The column reads NULL.
    Null,
}

/// What a key that is not among the previewed columns does.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExtraKey {
    /// The import stops.
    #[default]
    Error,
    /// The key is skipped.
    Ignore,
}

/// How a JSON file holds its records.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonLayout {
    /// One array whose elements are the records.
    #[default]
    Array,
    /// One record per line (JSON Lines).
    Lines,
}

/// One value read from a file: CSV gives NULL or text, JSON may also give a boolean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cell {
    Null,
    Text(String),
    Bool(bool),
}

/// The first records of a file, as the import would read them.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// The header's names, or `column1..N` without a header.
    pub columns: Vec<String>,
    /// The data records read, each field as NULL or text.
    pub rows: Vec<Vec<EditValue>>,
    /// More data records follow the ones in `rows`.
    pub more: bool,
}

/// Why a file could not be read as records.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Opening or reading the file failed.
    #[error("the file could not be read: {0}")]
    Io(String),
    /// A field holds bytes that are not UTF-8.
    #[error("the file is not valid UTF-8 at byte {offset}")]
    InvalidUtf8 {
        /// The file offset of the first invalid byte.
        offset: u64,
    },
    /// The file holds a sequence that is not valid in its encoding.
    #[error("the file is not valid {encoding} at byte {offset}")]
    InvalidEncoding {
        /// The encoding's shown name.
        encoding: &'static str,
        /// The file offset of the sequence's first byte.
        offset: u64,
    },
    /// The file's byte order mark names another encoding than the chosen one.
    #[error("the file starts with a {bom} byte order mark, but {chosen} is chosen")]
    BomMismatch {
        /// The encoding the mark names.
        bom: &'static str,
        /// The chosen encoding.
        chosen: &'static str,
    },
    /// A binary column's value is not `\x` followed by pairs of hex digits.
    #[error("column \"{column}\" is binary and takes \\x followed by hex digits")]
    InvalidHex {
        /// The table column.
        column: String,
    },
    /// A record's width differs from the first record's.
    #[error("record has {found} fields, expected {expected}")]
    FieldCount {
        /// The first record's field count.
        expected: usize,
        /// This record's field count.
        found: usize,
    },
    /// The file ends inside a quoted field.
    #[error("a quoted field is not closed before the end of the file")]
    UnclosedQuote,
    /// A record's field bytes pass the size limit.
    #[error("a record is larger than {limit} bytes")]
    RecordTooLarge {
        /// The limit in bytes.
        limit: usize,
    },
    /// The file is not well-formed JSON.
    #[error("invalid JSON: {message}")]
    InvalidJson {
        /// What is wrong.
        message: String,
    },
    /// A JSON array file does not start with an array.
    #[error("the file is not a JSON array; choose JSON Lines for one object per line")]
    NotAnArray,
    /// A JSON record is some other value than an object.
    #[error("the record is a JSON {found}, not an object")]
    NotAnObject {
        /// The kind of value found: array, string, number, boolean or null.
        found: &'static str,
    },
    /// A JSON record names one key twice.
    #[error("the record has the key \"{key}\" twice")]
    DuplicateKey {
        /// The repeated key, unescaped.
        key: String,
    },
    /// The JSON keys pass the column limit.
    #[error("the file has more than {limit} distinct keys")]
    TooManyKeys {
        /// The most keys allowed.
        limit: usize,
    },
    /// A record lacks the key of a mapped column.
    #[error("the record has no key \"{key}\"")]
    MissingKey {
        /// The missing key.
        key: String,
    },
    /// A record has a key that is not among the previewed columns.
    #[error("the key \"{key}\" is not among the columns found in the file's first records")]
    UnexpectedKey {
        /// The unexpected key.
        key: String,
    },
    /// The delimiter or quote cannot be used.
    #[error("invalid CSV options: {0}")]
    InvalidOptions(&'static str),
}

impl ReadError {
    /// Whether the fault is the whole file's rather than one record's: a missing opening
    /// bracket or too many keys. The preview and the run both place errors by this.
    pub(crate) fn is_whole_file(&self) -> bool {
        matches!(self, Self::NotAnArray | Self::TooManyKeys { .. })
    }
}

/// Why a file could not be previewed, and where in it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreviewError {
    /// The file could not be opened, or the problem is the whole file's.
    #[error("{0}")]
    File(ReadError),
    /// The header line could not be read.
    #[error("the header (line {line}): {error}")]
    Header {
        /// The line the header starts on.
        line: u64,
        /// What went wrong.
        error: ReadError,
    },
    /// A record could not be read.
    #[error("record {record} (line {line}): {error}")]
    Read {
        /// The data record, counted from 1.
        record: u64,
        /// The line the record starts on.
        line: u64,
        /// What went wrong.
        error: ReadError,
    },
}

/// The format a file most likely has: JSON Lines for `.jsonl` and `.ndjson`; for `.json` an
/// array when the first character after any byte order mark is `[`, else JSON Lines; else CSV.
pub fn guess_format(path: &Path) -> FileFormat {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let layout = match extension.as_deref() {
        Some("jsonl" | "ndjson") => JsonLayout::Lines,
        Some("json") => json_layout(path),
        _ => return FileFormat::Csv(CsvOptions::default()),
    };
    FileFormat::Json(JsonOptions {
        layout,
        ..JsonOptions::default()
    })
}

/// The layout a JSON file most likely has, whatever its name: an array when the first
/// character after any byte order mark is `[`, else JSON Lines.
pub fn json_layout(path: &Path) -> JsonLayout {
    if starts_with_bracket(path) {
        JsonLayout::Array
    } else {
        JsonLayout::Lines
    }
}

/// Whether the first non-space character in the file's first 4 KiB of text is `[`; any read
/// failure counts as no.
fn starts_with_bracket(path: &Path) -> bool {
    let Ok(text) = decode::open(path, TextEncoding::auto()) else {
        return false;
    };
    let mut head = Vec::new();
    if text.reader.take(4096).read_to_end(&mut head).is_err() {
        return false;
    }
    head.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'[')
}

/// The first `limit` data records; `columns` is the header, else column1..N, or for JSON the
/// keys of the records read.
pub fn preview_file(
    path: &Path,
    format: &FileFormat,
    limit: usize,
) -> Result<Preview, PreviewError> {
    let options = match format {
        FileFormat::Csv(options) => options,
        FileFormat::Json(options) => return json::preview(path, options, limit),
    };
    let text = decode::open(path, options.encoding).map_err(PreviewError::File)?;
    let mut records = csv::CsvRecords::new(text.reader, options)
        .map_err(PreviewError::File)?
        .starting_at(text.start);
    // A fault is placed as the import run places it: a header is not a record.
    let mut columns = Vec::new();
    if options.header
        && let Some(header) = records.next_record()
    {
        let header = header.map_err(|error| PreviewError::Header {
            line: records.line(),
            error,
        })?;
        columns = header.fields.into_iter().map(|f| f.text).collect();
    }
    // One record past the limit tells whether more follow.
    let mut rows = Vec::new();
    let mut more = false;
    let mut read = 0u64;
    while let Some(record) = records.next_record() {
        read += 1;
        let record = record.map_err(|error| PreviewError::Read {
            record: read,
            line: records.line(),
            error,
        })?;
        if !options.header && columns.is_empty() {
            columns = (1..=record.fields.len())
                .map(|i| format!("column{i}"))
                .collect();
        }
        if rows.len() >= limit {
            more = true;
            break;
        }
        let row = record
            .fields
            .into_iter()
            .map(|f| csv::field_value(f, &options.null).map_or(EditValue::Null, EditValue::Text))
            .collect();
        rows.push(row);
    }
    Ok(Preview {
        columns,
        rows,
        more,
    })
}
