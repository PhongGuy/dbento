//! The value panel's pure rules: what kind a cell is, whether its JSON is valid, and how much of
//! it a view shows. No gpui here, so every rule is testable on its own.

use std::borrow::Cow;

use dbento_core::{CellRef, ColumnInfo};

use crate::record::parse_hex;

/// An image format the panel can preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    /// Portable Network Graphics.
    Png,
    /// JPEG.
    Jpeg,
    /// GIF, first frame only.
    Gif,
    /// WebP, first frame only.
    Webp,
}

impl ImageFormat {
    /// The format's name as a label shows it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::Webp => "WebP",
        }
    }
}

/// What a cell holds, which picks the panel's default view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueKind {
    /// SQL NULL.
    Null,
    /// A declared JSON type, or text that parses as an object or array.
    Json,
    /// Any other text.
    Text,
    /// Bytes that are not a known image.
    Binary,
    /// Bytes whose magic names an image format.
    Image(ImageFormat),
    /// A cell variant this build does not know; shown as a label, never as NULL.
    Unsupported,
}

/// A column's declared type as detection needs it: the engine's type name and, on Postgres, the OID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared {
    /// The type name as the engine reports it.
    pub name: String,
    /// The Postgres type OID, when the engine has one.
    pub oid: Option<u32>,
}

const BYTEA_OID: u32 = 17;
const JSON_OID: u32 = 114;
const JSONB_OID: u32 = 3802;

impl Declared {
    /// A declared type from a name and an optional OID.
    pub fn new(name: impl Into<String>, oid: Option<u32>) -> Self {
        Self {
            name: name.into(),
            oid,
        }
    }

    /// The declared type of a result column.
    pub fn of(col: &ColumnInfo) -> Self {
        Self::new(col.type_name(), col.pg_type_oid())
    }

    /// Postgres bytea, by OID, or by name when there is no OID.
    pub fn is_bytea(&self) -> bool {
        match self.oid {
            Some(oid) => oid == BYTEA_OID,
            None => self.name == "bytea",
        }
    }

    /// json or jsonb by OID, or with no OID a type named json or jsonb in any case (MySQL, SQLite).
    pub fn is_json(&self) -> bool {
        match self.oid {
            Some(oid) => oid == JSON_OID || oid == JSONB_OID,
            None => {
                self.name.eq_ignore_ascii_case("json") || self.name.eq_ignore_ascii_case("jsonb")
            }
        }
    }
}

/// What the panel shows for one cell; `bytes` is set for Binary and Image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected<'a> {
    /// The detected kind.
    pub kind: ValueKind,
    /// The value's bytes, borrowed from a blob or decoded from Postgres `\x` hex text.
    pub bytes: Option<Cow<'a, [u8]>>,
}

/// Detects a cell's kind from its value and its column's declared type.
pub fn detect<'a>(cell: CellRef<'a>, declared: &Declared) -> Detected<'a> {
    let plain = |kind| Detected { kind, bytes: None };
    match cell {
        CellRef::Null => plain(ValueKind::Null),
        CellRef::Bytes(bytes) => of_bytes(Cow::Borrowed(bytes)),
        // Bytea text that is not valid hex is shown raw rather than guessed at.
        CellRef::Text(text) if declared.is_bytea() => match parse_hex(text) {
            Some(bytes) => of_bytes(Cow::Owned(bytes)),
            None => plain(ValueKind::Text),
        },
        CellRef::Text(_) if declared.is_json() => plain(ValueKind::Json),
        // Untyped text is JSON only when it looks like an object or array and parses as one.
        CellRef::Text(text) => {
            let opens = text.trim_start().starts_with(['{', '[']);
            if opens && check_json(text) == JsonCheck::Valid {
                plain(ValueKind::Json)
            } else {
                plain(ValueKind::Text)
            }
        }
        _ => plain(ValueKind::Unsupported),
    }
}

fn of_bytes(bytes: Cow<'_, [u8]>) -> Detected<'_> {
    let kind = sniff_image(&bytes).map_or(ValueKind::Binary, ValueKind::Image);
    Detected {
        kind,
        bytes: Some(bytes),
    }
}

/// The image format the leading magic bytes name, if any.
pub fn sniff_image(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else {
        None
    }
}

/// Whether a text is a JSON document, with the first error's position when it is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonCheck {
    /// The text is one valid JSON value.
    Valid,
    /// The text is not JSON; line and column are 1-based.
    Invalid {
        /// The error's line.
        line: usize,
        /// The error's column.
        column: usize,
        /// The parser's message without its position suffix.
        message: String,
    },
}

/// Validates JSON without building it, so any nesting depth is accepted and nothing is reprinted.
pub fn check_json(text: &str) -> JsonCheck {
    match serde_json::from_str::<serde::de::IgnoredAny>(text) {
        Ok(_) => JsonCheck::Valid,
        Err(e) => {
            let (line, column) = (e.line(), e.column());
            let full = e.to_string();
            let suffix = format!(" at line {line} column {column}");
            let message = full.strip_suffix(&suffix).unwrap_or(&full).to_owned();
            JsonCheck::Invalid {
                line,
                column,
                message,
            }
        }
    }
}

/// How much of a value a view shows; a view is editable only when it shows the whole value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewCap {
    /// Bytes shown.
    pub shown: usize,
    /// Bytes in the whole value.
    pub total: usize,
}

impl ViewCap {
    /// A view of the whole value of this length.
    pub fn whole(len: usize) -> Self {
        Self {
            shown: len,
            total: len,
        }
    }

    /// True when nothing was cut.
    pub fn is_whole(self) -> bool {
        self.shown == self.total
    }
}
