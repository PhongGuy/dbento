//! Hrana wire values: one cell as the server sends it, its payload left raw until it is mapped.

/// A cell on the wire: `type` names its kind; `value` holds integers (as a string), floats and
/// text; `base64` holds a blob.
// Tests read only the kind so far; the payload waits for the cell mapping.
#[cfg_attr(test, allow(dead_code))]
#[derive(Debug, serde::Deserialize)]
pub(crate) struct HValue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) value: Option<Box<serde_json::value::RawValue>>,
    #[serde(default)]
    pub(crate) base64: Option<String>,
}
