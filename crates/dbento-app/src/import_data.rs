//! The import dialog's model: the format, encoding and reader options, the file preview, the
//! per-column mapping and the words the import flow shows. GPUI-free; the dialog view drives it.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use dbento_core::data_import::{
    ColumnMapping, CsvOptions, ExtraKey, FileFormat, ImportError, ImportRequest, JsonLayout,
    JsonOptions, MissingKey, NullMarker, Preview, PreviewError, ReadError, TextEncoding,
};
use dbento_core::{EditTarget, EditValue, RelationRef, display_sql};

use crate::confirm::{Ask, Choice};
use crate::record::display_text;
use crate::staged::on_production;

/// Data records the preview reads.
pub const PREVIEW_ROWS: usize = 20;

/// How the file holds its records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatChoice {
    /// Delimited text.
    Csv,
    /// One JSON array of objects.
    JsonArray,
    /// One JSON object per line.
    JsonLines,
}

impl FormatChoice {
    /// The choice a file format stands for; any format the dialog cannot offer reads as CSV.
    pub fn of(format: &FileFormat) -> Self {
        match format {
            FileFormat::Json(o) if o.layout == JsonLayout::Lines => Self::JsonLines,
            FileFormat::Json(_) => Self::JsonArray,
            FileFormat::Csv(_) | _ => Self::Csv,
        }
    }
}

/// The byte between fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delimiter {
    /// `,`
    Comma,
    /// `;`
    Semicolon,
    /// A tab.
    Tab,
    /// `|`
    Pipe,
}

/// The byte that quotes a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quote {
    /// `"`
    Double,
    /// `'`
    Single,
}

/// Which unquoted fields read as NULL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NullChoice {
    /// An empty unquoted field.
    EmptyUnquoted,
    /// An unquoted field equal to this text.
    Text(String),
    /// None; every field is text.
    Never,
}

/// One import being set up: a file, the table it fills, how the file reads and which file
/// column fills which table column.
pub struct ImportForm {
    /// How the file holds its records.
    pub kind: FormatChoice,
    /// The file's text encoding, for every format.
    pub encoding: TextEncoding,
    /// JSON: a record without a mapped key reads NULL there instead of failing.
    pub missing_null: bool,
    /// JSON: a key outside the previewed columns is skipped instead of failing.
    pub ignore_extra: bool,
    /// The first record names the columns.
    pub header: bool,
    /// The byte between fields.
    pub delimiter: Delimiter,
    /// The byte that quotes a field.
    pub quote: Quote,
    /// Which fields read as NULL.
    pub null: NullChoice,
    path: PathBuf,
    target: EditTarget,
    preview: Option<Result<Preview, PreviewError>>,
    mapping: Vec<Option<String>>,
}

impl ImportForm {
    /// A form for `path` into `target` with dbento's own CSV defaults and no preview yet.
    pub fn new(path: PathBuf, target: EditTarget) -> Self {
        Self {
            kind: FormatChoice::Csv,
            encoding: TextEncoding::auto(),
            missing_null: false,
            ignore_extra: false,
            header: true,
            delimiter: Delimiter::Comma,
            quote: Quote::Double,
            null: NullChoice::EmptyUnquoted,
            path,
            target,
            preview: None,
            mapping: Vec::new(),
        }
    }

    /// [`Self::new`] with the format preset to `guess`, the format the file most likely has.
    pub fn guessed(path: PathBuf, target: EditTarget, guess: &FileFormat) -> Self {
        Self {
            kind: FormatChoice::of(guess),
            ..Self::new(path, target)
        }
    }

    /// The file imported.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The table filled, as described when the form opened.
    pub fn target(&self) -> &EditTarget {
        &self.target
    }

    /// The CSV reader options the form's choices stand for.
    pub fn csv_options(&self) -> CsvOptions {
        let mut options = CsvOptions::default();
        options.encoding = self.encoding;
        options.header = self.header;
        options.delimiter = match self.delimiter {
            Delimiter::Comma => b',',
            Delimiter::Semicolon => b';',
            Delimiter::Tab => b'\t',
            Delimiter::Pipe => b'|',
        };
        options.quote = match self.quote {
            Quote::Double => b'"',
            Quote::Single => b'\'',
        };
        options.null = match &self.null {
            NullChoice::EmptyUnquoted => NullMarker::EmptyUnquoted,
            NullChoice::Text(marker) => NullMarker::Text(marker.clone()),
            NullChoice::Never => NullMarker::Never,
        };
        options
    }

    /// The JSON reader options the form's choices stand for.
    pub fn json_options(&self) -> JsonOptions {
        let mut options = JsonOptions::default();
        options.layout = if self.kind == FormatChoice::JsonLines {
            JsonLayout::Lines
        } else {
            JsonLayout::Array
        };
        options.encoding = self.encoding;
        options.missing = if self.missing_null {
            MissingKey::Null
        } else {
            MissingKey::Error
        };
        options.extra = if self.ignore_extra {
            ExtraKey::Ignore
        } else {
            ExtraKey::Error
        };
        options
    }

    /// The file format the form's choices stand for.
    pub fn format(&self) -> FileFormat {
        match self.kind {
            FormatChoice::Csv => FileFormat::Csv(self.csv_options()),
            FormatChoice::JsonArray | FormatChoice::JsonLines => {
                FileFormat::Json(self.json_options())
            }
        }
    }

    /// Stores the preview and resets the mapping: by_name with a header or JSON keys, else
    /// by_position.
    pub fn set_preview(&mut self, preview: Result<Preview, PreviewError>) {
        self.mapping = match &preview {
            Ok(p) => {
                let mapping = if self.header || self.kind != FormatChoice::Csv {
                    ColumnMapping::by_name(p, &self.target)
                } else {
                    ColumnMapping::by_position(p, &self.target)
                };
                let mut per_column = vec![None; p.columns.len()];
                for (index, column) in mapping.pairs() {
                    if let Some(slot) = per_column.get_mut(*index) {
                        *slot = Some(column.clone());
                    }
                }
                per_column
            }
            Err(_) => Vec::new(),
        };
        self.preview = Some(preview);
    }

    /// The preview read, if one was and it succeeded.
    pub fn preview(&self) -> Option<&Preview> {
        self.preview.as_ref().and_then(|p| p.as_ref().ok())
    }

    /// Why the file could not be previewed, as the dialog shows it.
    pub fn preview_error(&self) -> Option<String> {
        match &self.preview {
            Some(Err(e)) => Some(e.to_string()),
            Some(Ok(_)) | None => None,
        }
    }

    /// The file's column names: the header, or column1..N.
    pub fn file_columns(&self) -> &[String] {
        self.preview().map_or(&[], |p| p.columns.as_slice())
    }

    /// The file's column names as the dialog shows them, hidden characters escaped.
    pub fn file_column_labels(&self) -> Vec<String> {
        self.file_columns().iter().map(|c| one_line(c)).collect()
    }

    /// Every column of the table, in table order.
    pub fn table_columns(&self) -> Vec<String> {
        self.target
            .columns()
            .iter()
            .map(|c| c.name().to_owned())
            .collect()
    }

    /// A table column's name as the dialog shows it, hidden characters escaped.
    pub fn table_column_label(name: &str) -> String {
        one_line(name)
    }

    /// The table column each file column fills, None where it is skipped.
    pub fn mapping(&self) -> &[Option<String>] {
        &self.mapping
    }

    /// Points `file_column` at `table_column`, or skips it with None.
    pub fn set_mapping(&mut self, file_column: usize, table_column: Option<String>) {
        if let Some(slot) = self.mapping.get_mut(file_column) {
            *slot = table_column;
        }
    }

    /// The request the form stands for, or why it cannot run: the preview's error, or the
    /// mapping's.
    pub fn request(&self) -> Result<ImportRequest, String> {
        if let Some(error) = self.preview_error() {
            return Err(error);
        }
        let pairs = self
            .mapping
            .iter()
            .enumerate()
            .filter_map(|(i, column)| column.clone().map(|c| (i, c)))
            .collect();
        let mapping = ColumnMapping::new(pairs);
        mapping
            .check(&self.target, self.file_columns().len())
            .map_err(|e| e.to_string())?;
        Ok(ImportRequest::new(
            self.path.clone(),
            self.format(),
            self.target.relation().clone(),
            mapping,
        )
        .with_columns(self.file_columns().to_vec()))
    }
}

/// One preview cell: a real NULL, or the field's text escaped onto one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewCell {
    /// A field the NULL choice read as NULL.
    Null,
    /// The field's text, hidden characters escaped.
    Text(String),
}

/// A preview record as one cell per value, so a comma inside a field or a field reading
/// "NULL" is never mistaken for a cell boundary or a real NULL.
pub fn preview_cells(row: &[EditValue]) -> Vec<PreviewCell> {
    row.iter()
        .map(|v| match v {
            EditValue::Null => PreviewCell::Null,
            EditValue::Default | EditValue::Text(_) | EditValue::Bytes(_) | _ => {
                PreviewCell::Text(one_line(&display_text(v, "")))
            }
        })
        .collect()
}

/// `text` shown escaped on one line: hidden characters as [`display_sql`] shows them, and line
/// breaks and tabs, which it keeps as layout, in the same `\u{hex}` form. A backslash run right
/// before one of those is doubled, as `display_sql` does before its own escapes.
pub(crate) fn one_line(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['\n', '\r', '\t']) {
        let (part, tail) = rest.split_at(at);
        shown.push_str(&display_sql(part));
        let run = part.len() - part.trim_end_matches('\\').len();
        shown.extend(std::iter::repeat_n('\\', run));
        let mut chars = tail.chars();
        if let Some(c) = chars.next() {
            let _ = write!(shown, "\\u{{{:x}}}", u32::from(c));
        }
        rest = chars.as_str();
    }
    shown.push_str(&display_sql(rest));
    shown
}

/// A failed import as the dialog shows it: a missing or unexpected JSON key also names the
/// checkbox that lets the import past it.
pub fn error_text(e: &ImportError) -> String {
    let hint = if let ImportError::Read {
        error: ReadError::MissingKey { .. },
        ..
    } = e
    {
        "; tick \"Missing keys are NULL\" to read it as NULL"
    } else if let ImportError::Read {
        error: ReadError::UnexpectedKey { .. },
        ..
    } = e
    {
        "; tick \"Ignore keys not in the preview\" to skip it"
    } else {
        ""
    };
    format!("{e}{hint}")
}

/// "1 row" or "N rows", without digit grouping.
fn rows(n: u64) -> String {
    format!("{n} {}", if n == 1 { "row" } else { "rows" })
}

/// The running import's progress: "N rows sent".
pub fn progress_text(sent: u64) -> String {
    format!("{} sent", rows(sent))
}

/// The prompt after the rows are in: roll back or commit the open transaction, the commit
/// painted destructive on production.
pub fn commit_ask(rel: &RelationRef, added: u64, production: Option<&str>) -> Ask {
    let on = production.map(on_production).unwrap_or_default();
    Ask {
        title: format!("Import into {}.{}{on}", rel.schema(), rel.name()).into(),
        detail: Some(format!("{} added. Locks are held until you choose.", rows(added)).into()),
        sql: None,
        language: "sql",
        choices: vec![
            Choice {
                id: "apply-rollback",
                label: "Roll back".into(),
                danger: false,
            },
            Choice {
                id: "apply-commit",
                label: "Commit".into(),
                danger: production.is_some(),
            },
        ],
        default: 0,
        cancel: 0,
    }
}

/// The question before an import into a production connection starts.
pub fn production_ask(connection: &str, rel: &RelationRef) -> Ask {
    Ask {
        title: format!("Import into production '{connection}'?").into(),
        detail: Some(
            format!(
                "The rows go into {}.{} in one transaction, and you commit or roll back at the end.",
                rel.schema(),
                rel.name()
            )
            .into(),
        ),
        sql: None,
        language: "sql",
        choices: vec![
            Choice {
                id: "import-ask-cancel",
                label: "Cancel".into(),
                danger: false,
            },
            Choice {
                id: "import-ask-run",
                label: "Import".into(),
                danger: true,
            },
        ],
        default: 0,
        cancel: 0,
    }
}

/// The notice once the import ends: rows added after a commit, else that it rolled back.
pub fn done_notice(rel: &RelationRef, added: u64, committed: bool) -> String {
    if committed {
        format!("{} added to {}", rows(added), rel.name())
    } else {
        format!("Import into {} rolled back", rel.name())
    }
}
