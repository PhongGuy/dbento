//! Hrana wire values: one cell as the server sends it, and its mapping to what a result can hold.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD_INDIFFERENT;

use crate::session::ExecuteError;

/// A cell on the wire: `type` names its kind; `value` holds integers (as a string), floats and
/// text; `base64` holds a blob.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct HValue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) value: Option<Box<serde_json::value::RawValue>>,
    #[serde(default)]
    pub(crate) base64: Option<String>,
}

/// A mapped cell. Numbers keep the text SQLite would show, so integers and floats share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cell {
    Null,
    Number(String),
    Text(String),
    Bytes(Vec<u8>),
}

/// Why a wire value has no cell: never mapped to NULL, always refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ValueError {
    /// A float the server sent as JSON `null`, because JSON cannot carry an infinity.
    Infinite,
    /// A value whose shape does not match its kind; the text names what was wrong.
    Malformed(String),
}

pub(crate) const INFINITE: &str =
    "the server sent an infinite float it cannot encode; CAST(col AS TEXT) shows it";

/// The spec's value table: integer is a JSON string checked as i64 and rendered `{n}`; float is
/// the raw JSON number parsed as f64 and rendered `{:?}` (null is `Infinite`); blob is standard
/// base64 decoded with padding optional; anything else is `Malformed`.
pub(crate) fn cell(v: &HValue) -> Result<Cell, ValueError> {
    let malformed = |what: &str| ValueError::Malformed(format!("{} {what}", v.kind));
    // `value: null` deserializes to `None`, so a missing value and a null one read alike.
    let raw = v.value.as_deref().map(serde_json::value::RawValue::get);
    match v.kind.as_str() {
        "null" => Ok(Cell::Null),
        "integer" => {
            let text = raw.and_then(|r| serde_json::from_str::<String>(r).ok());
            let n = text.and_then(|t| t.parse::<i64>().ok());
            n.map(|n| Cell::Number(format!("{n}")))
                .ok_or_else(|| malformed("is not a 64-bit integer string"))
        }
        "float" => {
            let Some(r) = raw else {
                return Err(ValueError::Infinite);
            };
            r.parse::<f64>()
                .map(|f| Cell::Number(format!("{f:?}")))
                .map_err(|_| malformed("is not a number"))
        }
        "text" => raw
            .and_then(|r| serde_json::from_str::<String>(r).ok())
            .map(Cell::Text)
            .ok_or_else(|| malformed("has no string value")),
        "blob" => v
            .base64
            .as_deref()
            .and_then(|b| STANDARD_NO_PAD_INDIFFERENT.decode(b).ok())
            .map(Cell::Bytes)
            .ok_or_else(|| malformed("has no valid base64")),
        _ => Err(ValueError::Malformed(format!(
            "a value of type {:?}",
            v.kind
        ))),
    }
}

impl From<ValueError> for ExecuteError {
    fn from(e: ValueError) -> Self {
        let reason = match e {
            ValueError::Infinite => INFINITE.to_owned(),
            ValueError::Malformed(what) => {
                format!("the server sent a value Dbento cannot read: {what}")
            }
        };
        ExecuteError::Unsupported { reason }
    }
}

#[cfg(test)]
mod tests;
