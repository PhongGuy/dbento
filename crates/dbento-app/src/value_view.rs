//! The value panel's pure rules: what kind a cell is, whether its JSON is valid, and how much of
//! it a view shows. No gpui here, so every rule is testable on its own.

use std::borrow::Cow;
use std::io::{Read, Write as _};
use std::path::Path;

use dbento_core::file_look::Look;
use dbento_core::{CellRef, ColumnInfo, LandError, Landing, Over, TempRecords};

use crate::object_view::{HEX_ROW, MAX_HEX_ROWS, hex_line, hidden, safe_text};
use crate::objects::size_words;
use crate::record::{parse_hex, pretty_json};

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

    fn codec(self) -> image::ImageFormat {
        match self {
            Self::Png => image::ImageFormat::Png,
            Self::Jpeg => image::ImageFormat::Jpeg,
            Self::Gif => image::ImageFormat::Gif,
            Self::Webp => image::ImageFormat::WebP,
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

/// The bounds an image preview decodes under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewLimits {
    /// Largest encoded size read, in bytes.
    pub max_encoded: usize,
    /// Largest width times height the header may claim.
    pub max_pixels: u64,
    /// Largest allocation the decoder may make, in bytes.
    pub max_alloc: u64,
    /// Longest edge of the preview; larger images are scaled down to it.
    pub max_edge: u32,
}

/// The limits the value panel previews images under.
pub const IMAGE_LIMITS: PreviewLimits = PreviewLimits {
    max_encoded: 32 << 20,
    max_pixels: 40_000_000,
    max_alloc: 256 << 20,
    max_edge: 2048,
};

/// A decoded preview: BGRA pixels at the preview size, with the source's own size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaPreview {
    /// Preview width in pixels.
    pub width: u32,
    /// Preview height in pixels.
    pub height: u32,
    /// The image's own width.
    pub source_width: u32,
    /// The image's own height.
    pub source_height: u32,
    /// `width * height` BGRA pixels, row by row.
    pub bgra: Vec<u8>,
}

/// Why an image did not preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewError {
    /// The header claims more pixels than the limit.
    TooLarge {
        /// Claimed width.
        width: u32,
        /// Claimed height.
        height: u32,
    },
    /// The encoded bytes exceed the limit; holds their length.
    EncodedTooLarge(usize),
    /// The codec rejected the bytes.
    Decode(String),
    /// The codec panicked.
    Panicked,
}

impl PreviewError {
    /// The error as the panel shows it.
    pub fn message(&self) -> String {
        match self {
            Self::TooLarge { width, height } => {
                format!("Image too large to preview: {width} \u{d7} {height}")
            }
            Self::EncodedTooLarge(n) => format!(
                "Image too large to preview: {}",
                size_words(u64::try_from(*n).unwrap_or(u64::MAX))
            ),
            Self::Decode(m) => format!("Cannot decode the image: {m}"),
            Self::Panicked => "Cannot decode the image".to_owned(),
        }
    }
}

/// Decodes the first frame of `bytes` under `limits`, downscaled to `max_edge`, as BGRA.
pub fn decode_preview(
    bytes: &[u8],
    format: ImageFormat,
    limits: PreviewLimits,
) -> Result<RgbaPreview, PreviewError> {
    if bytes.len() > limits.max_encoded {
        return Err(PreviewError::EncodedTooLarge(bytes.len()));
    }
    // A codec bug on hostile input must cost one preview, not the app.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decode_bounded(bytes, format, limits)
    }))
    .unwrap_or(Err(PreviewError::Panicked))
}

// The header is read first and an oversized image refused before any pixel buffer exists;
// only `max_alloc` is set, so the reader reports any header size instead of failing on it.
fn decode_bounded(
    bytes: &[u8],
    format: ImageFormat,
    limits: PreviewLimits,
) -> Result<RgbaPreview, PreviewError> {
    let reader = || {
        let mut r = image::ImageReader::with_format(std::io::Cursor::new(bytes), format.codec());
        let mut l = image::Limits::default();
        l.max_alloc = Some(limits.max_alloc);
        r.limits(l);
        r
    };
    let decode_err = |e: image::ImageError| PreviewError::Decode(e.to_string());
    let (width, height) = reader().into_dimensions().map_err(decode_err)?;
    if u64::from(width) * u64::from(height) > limits.max_pixels {
        return Err(PreviewError::TooLarge { width, height });
    }
    let image = reader().decode().map_err(decode_err)?;
    // Shrink before widening to RGBA, so the full-size RGBA copy never exists.
    let image = if width.max(height) > limits.max_edge {
        image.thumbnail(limits.max_edge, limits.max_edge)
    } else {
        image
    };
    let mut rgba = image.into_rgba8();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Ok(RgbaPreview {
        width: rgba.width(),
        height: rgba.height(),
        source_width: width,
        source_height: height,
        bgra: rgba.into_raw(),
    })
}

/// Most bytes of one cell the panel copies, except an image's, which goes to `max_encoded`.
pub const VIEW_INPUT_CAP: usize = 4 << 20;

/// An owned copy of a cell, taken so preparation can run off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellCopy {
    /// SQL NULL.
    Null,
    /// Text, possibly a prefix.
    Text(String),
    /// Bytes, possibly a prefix.
    Bytes(Vec<u8>),
    /// A cell variant this build does not know.
    Unsupported,
}

/// A cell copy with how much of the stored form it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    /// The copied value.
    pub value: CellCopy,
    /// Bytes copied and bytes in the stored form.
    pub cap: ViewCap,
}

/// At most VIEW_INPUT_CAP of `cell` (text cut on a char boundary), or up to `image_cap` when
/// its first bytes, or the first decoded bytes of a bytea text, are an image's magic.
pub fn copy_cell(cell: CellRef<'_>, declared: &Declared, image_cap: usize) -> Copied {
    let none = |value| Copied {
        value,
        cap: ViewCap::whole(0),
    };
    match cell {
        CellRef::Null => none(CellCopy::Null),
        CellRef::Bytes(bytes) => {
            let limit = cap_for(sniff_image(bytes), image_cap);
            let shown = bytes.len().min(limit);
            Copied {
                value: CellCopy::Bytes(bytes.get(..shown).unwrap_or(bytes).to_vec()),
                cap: ViewCap {
                    shown,
                    total: bytes.len(),
                },
            }
        }
        CellRef::Text(text) => {
            copy_bytea_text(text, declared, image_cap).unwrap_or_else(|| copy_text(text))
        }
        _ => none(CellCopy::Unsupported),
    }
}

fn cap_for(image: Option<ImageFormat>, image_cap: usize) -> usize {
    if image.is_some() {
        image_cap
    } else {
        VIEW_INPUT_CAP
    }
}

// Bytea text is sniffed by decoding its first 16 bytes, then copied as `\x` plus two hex
// digits per byte allowed. None when it is not bytea, the head does not decode or the cut
// is not on a char boundary; the caller then copies it as plain text.
fn copy_bytea_text(text: &str, declared: &Declared, image_cap: usize) -> Option<Copied> {
    const SNIFF_CHARS: usize = 34;
    if !declared.is_bytea() {
        return None;
    }
    let head = if text.len() <= SNIFF_CHARS {
        text
    } else {
        text.get(..SNIFF_CHARS)?
    };
    let limit = cap_for(sniff_image(&parse_hex(head)?), image_cap);
    let end = limit.saturating_mul(2).saturating_add(2);
    let shown = if text.len() <= end {
        text
    } else {
        text.get(..end)?
    };
    Some(Copied {
        value: CellCopy::Text(shown.to_owned()),
        cap: ViewCap {
            shown: shown.len(),
            total: text.len(),
        },
    })
}

fn copy_text(text: &str) -> Copied {
    let end = text.floor_char_boundary(VIEW_INPUT_CAP);
    let shown = text.get(..end).unwrap_or_default();
    Copied {
        value: CellCopy::Text(shown.to_owned()),
        cap: ViewCap {
            shown: shown.len(),
            total: text.len(),
        },
    }
}

/// One of the panel's views of a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueTab {
    /// Wrapped text.
    Text,
    /// Pretty, foldable JSON.
    Json,
    /// A hex dump.
    Hex,
    /// An image preview.
    Image,
}

impl ValueTab {
    /// The tab's element id.
    pub fn id(self) -> &'static str {
        match self {
            Self::Text => "value-panel-tab-text",
            Self::Json => "value-panel-tab-json",
            Self::Hex => "value-panel-tab-hex",
            Self::Image => "value-panel-tab-image",
        }
    }

    /// The tab's label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Json => "JSON",
            Self::Hex => "Hex",
            Self::Image => "Image",
        }
    }
}

/// The views a kind offers, in tab order; none for NULL and unsupported cells.
pub fn tabs_for(kind: &ValueKind) -> Vec<ValueTab> {
    match kind {
        ValueKind::Null | ValueKind::Unsupported => Vec::new(),
        ValueKind::Text | ValueKind::Binary => vec![ValueTab::Text, ValueTab::Hex],
        ValueKind::Json => vec![ValueTab::Text, ValueTab::Json, ValueTab::Hex],
        ValueKind::Image(_) => vec![ValueTab::Text, ValueTab::Hex, ValueTab::Image],
    }
}

/// The view a kind opens on.
pub fn default_tab(kind: &ValueKind) -> Option<ValueTab> {
    match kind {
        ValueKind::Null | ValueKind::Unsupported => None,
        ValueKind::Text => Some(ValueTab::Text),
        ValueKind::Json => Some(ValueTab::Json),
        ValueKind::Binary => Some(ValueTab::Hex),
        ValueKind::Image(_) => Some(ValueTab::Image),
    }
}

/// Everything the panel's views show for one copied cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The value's kind.
    pub kind: ValueKind,
    /// Bytes shown and in the whole value; decoded bytes for a bytea.
    pub cap: ViewCap,
    /// The Text view: the text made safe, or the first bytes as lossy UTF-8.
    pub text: Option<String>,
    /// The JSON view, for whole JSON nested no deeper than the pretty printer allows.
    pub pretty: Option<String>,
    /// What the Hex view shows: the bytes, or the raw text's UTF-8.
    pub bytes: Option<Vec<u8>>,
    /// Characters of the raw text, for Text and Json.
    pub chars: Option<usize>,
    /// The image preview, for Image only.
    pub preview: Option<Result<RgbaPreview, PreviewError>>,
}

/// Prepares every view of a copy. A whole copy is detected; a capped one is never parsed as
/// JSON, and a capped image is refused rather than decoded from a prefix.
pub fn prepare(copy: Copied, declared: &Declared, limits: PreviewLimits) -> Prepared {
    let cap = copy.cap;
    match copy.value {
        CellCopy::Null => empty(ValueKind::Null, cap),
        CellCopy::Unsupported => empty(ValueKind::Unsupported, cap),
        CellCopy::Bytes(bytes) if cap.is_whole() => of_whole_bytes(bytes, limits),
        CellCopy::Bytes(bytes) => of_capped_bytes(bytes, cap),
        CellCopy::Text(text) if cap.is_whole() => {
            let detected = detect(CellRef::Text(&text), declared);
            match (detected.kind, detected.bytes) {
                (ValueKind::Json, _) => {
                    let pretty = pretty_json(&text).map(|p| safe_text(&p));
                    Prepared {
                        pretty,
                        ..of_text(text, ValueKind::Json, cap)
                    }
                }
                (ValueKind::Binary | ValueKind::Image(_), Some(bytes)) => {
                    of_whole_bytes(bytes.into_owned(), limits)
                }
                (
                    ValueKind::Null
                    | ValueKind::Text
                    | ValueKind::Binary
                    | ValueKind::Image(_)
                    | ValueKind::Unsupported,
                    _,
                ) => of_text(text, ValueKind::Text, cap),
            }
        }
        // A capped bytea prefix is hex-decoded and its cap rescaled to decoded bytes.
        CellCopy::Text(text) => match declared.is_bytea().then(|| parse_hex(&text)).flatten() {
            Some(bytes) => {
                let total = cap.total.saturating_sub(2) / 2;
                let shown = bytes.len();
                of_capped_bytes(bytes, ViewCap { shown, total })
            }
            None => of_text(text, ValueKind::Text, cap),
        },
    }
}

fn empty(kind: ValueKind, cap: ViewCap) -> Prepared {
    Prepared {
        kind,
        cap,
        text: None,
        pretty: None,
        bytes: None,
        chars: None,
        preview: None,
    }
}

fn of_text(text: String, kind: ValueKind, cap: ViewCap) -> Prepared {
    Prepared {
        text: Some(safe_text(&text)),
        chars: Some(text.chars().count()),
        bytes: Some(text.into_bytes()),
        ..empty(kind, cap)
    }
}

fn bytes_view(bytes: Vec<u8>, kind: ValueKind, cap: ViewCap) -> Prepared {
    let head = bytes.get(..VIEW_INPUT_CAP).unwrap_or(&bytes);
    Prepared {
        text: Some(safe_text(&String::from_utf8_lossy(head))),
        bytes: Some(bytes),
        ..empty(kind, cap)
    }
}

fn of_whole_bytes(bytes: Vec<u8>, limits: PreviewLimits) -> Prepared {
    let cap = ViewCap::whole(bytes.len());
    match sniff_image(&bytes) {
        Some(format) => {
            let preview = decode_preview(&bytes, format, limits);
            Prepared {
                preview: Some(preview),
                ..bytes_view(bytes, ValueKind::Image(format), cap)
            }
        }
        None => bytes_view(bytes, ValueKind::Binary, cap),
    }
}

fn of_capped_bytes(bytes: Vec<u8>, cap: ViewCap) -> Prepared {
    match sniff_image(&bytes) {
        Some(format) => Prepared {
            preview: Some(Err(PreviewError::EncodedTooLarge(cap.total))),
            ..bytes_view(bytes, ValueKind::Image(format), cap)
        },
        None => bytes_view(bytes, ValueKind::Binary, cap),
    }
}

/// The size line under the views: characters and size, or how much of the value is shown.
pub fn count_label(p: &Prepared) -> Option<String> {
    let words = |n: usize| size_words(u64::try_from(n).unwrap_or(u64::MAX));
    match p.kind {
        ValueKind::Null | ValueKind::Unsupported => None,
        ValueKind::Text | ValueKind::Json | ValueKind::Binary | ValueKind::Image(_) => {
            Some(if !p.cap.is_whole() {
                format!("First {} of {}", words(p.cap.shown), words(p.cap.total))
            } else if let Some(chars) = p.chars {
                let unit = if chars == 1 { "char" } else { "chars" };
                format!("{chars} {unit} \u{b7} {}", words(p.cap.total))
            } else {
                words(p.cap.total)
            })
        }
    }
}

/// An image's caption: its format and its own size, not the preview's.
pub fn image_caption(format: ImageFormat, source_width: u32, source_height: u32) -> String {
    format!(
        "{} \u{b7} {source_width} \u{d7} {source_height}",
        format.name()
    )
}

/// Rows the Hex view has for `len` bytes, at most MAX_HEX_ROWS.
pub fn hex_row_count(len: usize) -> usize {
    len.div_ceil(HEX_ROW).min(MAX_HEX_ROWS)
}

/// Row `i` of the Hex view, or None past the last row.
pub fn hex_row(bytes: &[u8], i: usize) -> Option<String> {
    if i >= hex_row_count(bytes.len()) {
        return None;
    }
    let start = i * HEX_ROW;
    let chunk = bytes.get(start..bytes.len().min(start + HEX_ROW))?;
    Some(hex_line(chunk, u64::try_from(start).ok()?))
}

/// Most bytes of a value the panel edits as text.
pub const EDIT_TEXT_CAP: usize = 1 << 20;
/// Why a text value over the edit cap, or shown cut, is not edited here.
pub const TOO_LARGE_TO_EDIT: &str = "Too large to edit here; save it to a file";
/// Why a binary value is not edited as text.
pub const BINARY_NOT_TEXT: &str = "Binary values are replaced from a file";
/// Why a NULL is not edited as text.
pub const NULL_NOT_TEXT: &str = "NULL is set to a value in the grid or the record form";
/// Why a value of an unsupported type is not edited.
pub const UNSUPPORTED_NOT_TEXT: &str = "This value's type cannot be edited here";
/// Why Format refused a draft nested past the formatter's depth.
pub const TOO_DEEP_TO_FORMAT: &str = "Too deeply nested to format";
/// The warning shown while a draft holds hidden characters.
pub const HIDDEN_CHARACTERS: &str = "Contains hidden characters; they are kept as stored";

/// What the panel may change on a cell the model lets it set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditOffer {
    /// Ok when the value is edited as text, else why not.
    pub text: Result<(), &'static str>,
    /// Whether Set NULL is offered.
    pub set_null: bool,
    /// Whether Replace from file is offered.
    pub replace: bool,
}

/// What the panel offers on a settable cell of this kind, view cap and declared type.
pub fn edit_offer(kind: &ValueKind, cap: ViewCap, declared: &Declared) -> EditOffer {
    // A bytea shown as Text (its hex failed to decode) is still binary, so it is replaced, not typed.
    let text = match kind {
        ValueKind::Text | ValueKind::Json if declared.is_bytea() => Err(BINARY_NOT_TEXT),
        ValueKind::Text | ValueKind::Json if cap.is_whole() && cap.total <= EDIT_TEXT_CAP => Ok(()),
        ValueKind::Text | ValueKind::Json => Err(TOO_LARGE_TO_EDIT),
        ValueKind::Binary | ValueKind::Image(_) => Err(BINARY_NOT_TEXT),
        ValueKind::Null => Err(NULL_NOT_TEXT),
        ValueKind::Unsupported => Err(UNSUPPORTED_NOT_TEXT),
    };
    EditOffer {
        text,
        set_null: !matches!(kind, ValueKind::Null),
        replace: is_binary_column(kind, declared),
    }
}

/// Binary or Image kind, or a column named bytea (by `is_bytea`) or a binary string type.
fn is_binary_column(kind: &ValueKind, declared: &Declared) -> bool {
    // A NULL carries no bytes, so only the declared name tells a binary column apart.
    matches!(kind, ValueKind::Binary | ValueKind::Image(_))
        || declared.is_bytea()
        || is_binary_type_name(&declared.name)
}

/// A binary string type name in any case, with or without a length: binary, varbinary or a
/// blob of any size. The value panel and the record form both decide bytes by this one list.
pub fn is_binary_type_name(name: &str) -> bool {
    const BINARY: [&str; 6] = [
        "binary",
        "varbinary",
        "tinyblob",
        "blob",
        "mediumblob",
        "longblob",
    ];
    let base = name.split(['(', ' ']).next().unwrap_or_default();
    BINARY.iter().any(|b| base.eq_ignore_ascii_case(b))
}

/// A bidi or control character other than tab, LF and CR (`object_view::hidden`).
pub fn has_hidden(text: &str) -> bool {
    text.chars()
        .any(|c| !matches!(c, '\t' | '\n' | '\r') && hidden(c))
}

/// The draft check's verdict: stage freely, refuse to stage, or stage with a warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftCheck {
    /// Nothing to say.
    Fine,
    /// Apply is refused, with the reason.
    Blocks(String),
    /// Apply is allowed, with a warning.
    Warns(String),
}

/// Checks a draft: invalid JSON blocks on a declared JSON column and only warns on JSON-looking text.
pub fn check_draft(text: &str, kind: &ValueKind, declared: &Declared) -> DraftCheck {
    if !declared.is_json() && !matches!(kind, ValueKind::Json) {
        return DraftCheck::Fine;
    }
    match check_json(text) {
        JsonCheck::Valid => DraftCheck::Fine,
        JsonCheck::Invalid {
            line,
            column,
            message,
        } => {
            let at = format!("line {line}, column {column}: {message}");
            if declared.is_json() {
                DraftCheck::Blocks(format!("Invalid JSON at {at}"))
            } else {
                DraftCheck::Warns(format!("Not valid JSON at {at}; the column takes any text"))
            }
        }
    }
}

/// `record::pretty_json` of `text`, else why not: TOO_DEEP_TO_FORMAT or the invalid position.
pub fn format_draft(text: &str) -> Result<String, String> {
    // check_json takes any depth, so valid JSON that pretty_json refuses is too deep for it.
    if let JsonCheck::Invalid {
        line,
        column,
        message,
    } = check_json(text)
    {
        return Err(format!(
            "Invalid JSON at line {line}, column {column}: {message}"
        ));
    }
    pretty_json(text).ok_or_else(|| TOO_DEEP_TO_FORMAT.to_owned())
}

/// Largest file Replace from file reads.
pub const REPLACE_FILE_CAP: u64 = 32 << 20;

/// "value.json", "value.txt", "value.bin" or the image's extension; None for Null and Unsupported.
pub fn suggested_name(kind: &ValueKind, declared: &Declared) -> Option<&'static str> {
    // A capped JSON value is shown as Text, so the declared type names it too.
    match kind {
        ValueKind::Json => Some("value.json"),
        ValueKind::Text if declared.is_json() => Some("value.json"),
        ValueKind::Text => Some("value.txt"),
        ValueKind::Binary => Some("value.bin"),
        ValueKind::Image(ImageFormat::Png) => Some("value.png"),
        ValueKind::Image(ImageFormat::Jpeg) => Some("value.jpg"),
        ValueKind::Image(ImageFormat::Gif) => Some("value.gif"),
        ValueKind::Image(ImageFormat::Webp) => Some("value.webp"),
        ValueKind::Null | ValueKind::Unsupported => None,
    }
}

/// The whole cell, uncapped, for saving.
pub fn whole_copy(cell: CellRef<'_>) -> CellCopy {
    match cell {
        CellRef::Null => CellCopy::Null,
        CellRef::Text(text) => CellCopy::Text(text.to_owned()),
        CellRef::Bytes(bytes) => CellCopy::Bytes(bytes.to_vec()),
        _ => CellCopy::Unsupported,
    }
}

/// The bytes a file of the value holds: decoded bytea, the raw bytes, or the text's UTF-8.
pub fn file_bytes(copy: CellCopy, declared: &Declared) -> Option<Vec<u8>> {
    // Bytea text that does not decode is shown as text, so it is saved as that text.
    match copy {
        CellCopy::Text(text) if declared.is_bytea() => {
            Some(parse_hex(&text).unwrap_or_else(|| text.into_bytes()))
        }
        CellCopy::Text(text) => Some(text.into_bytes()),
        CellCopy::Bytes(bytes) => Some(bytes),
        CellCopy::Null | CellCopy::Unsupported => None,
    }
}

/// Writes `bytes` to the file at `path` whole or not at all. A database file, one of its working
/// files and a read-only file are refused; any other old file is replaced. The temporary file is
/// noted in `records`.
pub fn save_bytes(
    path: &Path,
    bytes: &[u8],
    records: Option<&TempRecords>,
) -> Result<(), LandError> {
    let landing = Landing::begin_recorded(path, Over::Writable, false, records)?;
    landing
        .file()
        .write_all(bytes)
        .map_err(|source| LandError::Io {
            path: path.to_owned(),
            source,
        })?;
    landing.land()
}

/// Why Replace from file read nothing.
#[derive(Debug)]
pub enum ReadCapped {
    /// The file holds more than the cap.
    TooLarge {
        /// The cap it went over, in bytes.
        cap: u64,
    },
    /// The file could not be opened or read.
    Io(std::io::Error),
}

impl std::fmt::Display for ReadCapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { cap } => write!(f, "The file is larger than {}", size_words(*cap)),
            Self::Io(e) => write!(f, "Could not read the file: {e}"),
        }
    }
}

/// The file's bytes when it is a regular file of at most `cap`: the kind and size are checked
/// first, the open never blocks, and the read stops at cap + 1.
pub fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>, ReadCapped> {
    let meta = std::fs::metadata(path).map_err(ReadCapped::Io)?;
    if !meta.is_file() {
        let e = std::io::Error::other("not a regular file");
        return Err(ReadCapped::Io(e));
    }
    if meta.len() > cap {
        return Err(ReadCapped::TooLarge { cap });
    }
    // The file may be a database a session has open. The look also refuses a FIFO or device
    // swapped in after the check.
    let look = Look::regular(path).map_err(ReadCapped::Io)?;
    read_bounded(look, cap)
}

/// At most `cap` bytes of `r`; TooLarge when it yields more.
pub fn read_bounded(r: impl Read, cap: u64) -> Result<Vec<u8>, ReadCapped> {
    // One byte past the cap is enough to tell a file that grew since its size was checked.
    let mut out = Vec::new();
    r.take(cap.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(ReadCapped::Io)?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > cap {
        return Err(ReadCapped::TooLarge { cap });
    }
    Ok(out)
}
