//! What a column's filter field means: its small text language.

/// The longest field text, in characters.
pub const MAX_FILTER_TEXT: usize = 8_192;

/// A comparison a field can ask for.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    /// `=`
    Eq,
    /// `!=` or `<>`
    Ne,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `<`
    Lt,
    /// `<=`
    Le,
}

impl CmpOp {
    /// The operator as SQL writes it.
    pub(crate) fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Lt => "<",
            Self::Le => "<=",
        }
    }

    /// Whether it asks which of two values comes first.
    pub(crate) fn orders(self) -> bool {
        !matches!(self, Self::Eq | Self::Ne)
    }
}

/// What one field asks of its column.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnTest {
    /// Plain text; whether it asks for equality or a search is the column's to decide.
    Contains(String),
    /// The value compares so with this one.
    Cmp(CmpOp, String),
    /// The value is NULL.
    IsNull,
    /// The value is not NULL.
    NotNull,
}

/// Why a field's text filters nothing.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FilterTextError {
    /// An operator without a value, an open quote or an empty `""`: more is to be typed.
    #[error("type a value")]
    Unfinished,
    /// More than [`MAX_FILTER_TEXT`] characters.
    #[error("too long: a filter holds at most 8,192 characters")]
    TooLong,
    /// The text holds a NUL character.
    #[error("a filter cannot hold a NUL character")]
    Nul,
    /// The column holds numbers and the value is not one.
    #[error("this column holds numbers")]
    NotANumber,
    /// The column holds true or false and the value is neither.
    #[error("this column holds true or false")]
    NotABoolean,
    /// The column holds bytes, which only `null` and `!null` can test.
    #[error("this column holds bytes: use null or !null")]
    Bytes,
    /// The column holds whole numbers and the value has a fraction or an exponent.
    #[error("this column holds whole numbers")]
    WholeNumber,
    /// The column holds decimals and the value has an exponent.
    #[error("write the number without an exponent")]
    Exponent,
    /// A number the column's type cannot hold.
    #[error("this number is out of the column's range")]
    OutOfRange,
    /// The value is no date.
    #[error("write a date as 2026-12-28, or compare it in WHERE")]
    Date,
    /// The value is no time.
    #[error("write a time as 14:30 or 14:30:05, or compare it in WHERE")]
    Time,
    /// The value is no date and time.
    #[error("write a date as 2026-12-28 or 2026-12-28 14:30, or compare it in WHERE")]
    DateTime,
    /// The value is no year.
    #[error("write a year as 2026")]
    Year,
    /// A search text that no date or time contains.
    #[error("dates are searched as shown, for example 2026-12")]
    DateSearch,
    /// The value is no uuid.
    #[error("this column holds uuids")]
    Uuid,
    /// The value is no IP address.
    #[error("this column cannot hold that address")]
    Address,
    /// The value is none of the type's labels.
    #[error("not one of this type's values; reload the table if it was added just now")]
    Label,
    /// The column's values have no order a comparison could use.
    #[error("use = or != on this column")]
    OnlyEquals,
    /// The column's type has no comparison here.
    #[error("this column can only be searched; compare it in WHERE")]
    NoCompare,
}

/// Reads a field's text; None when it is blank. `null` and `!null` test for NULL in any case;
/// `=`, `!=`, `<>`, `>`, `>=`, `<` and `<=` compare with the rest; any other text is plain.
/// Spaces around a value are dropped, and one outer pair of double quotes keeps it as written.
pub fn parse_column_filter(text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    if text.contains('\0') {
        return Err(FilterTextError::Nul);
    }
    if text.chars().nth(MAX_FILTER_TEXT).is_some() {
        return Err(FilterTextError::TooLong);
    }
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.eq_ignore_ascii_case("null") {
        return Ok(Some(ColumnTest::IsNull));
    }
    if text.eq_ignore_ascii_case("!null") {
        return Ok(Some(ColumnTest::NotNull));
    }
    // Two-character operators first, so `>=5` is never `>` with the value `=5`.
    const OPS: [(&str, CmpOp); 7] = [
        ("!=", CmpOp::Ne),
        ("<>", CmpOp::Ne),
        (">=", CmpOp::Ge),
        ("<=", CmpOp::Le),
        ("=", CmpOp::Eq),
        (">", CmpOp::Gt),
        ("<", CmpOp::Lt),
    ];
    for (sign, op) in OPS {
        if let Some(rest) = text.strip_prefix(sign) {
            let rest = rest.trim_start();
            if rest.is_empty() {
                return Err(FilterTextError::Unfinished);
            }
            return Ok(Some(ColumnTest::Cmp(op, unquoted(rest)?.to_owned())));
        }
    }
    match unquoted(text)? {
        "" => Err(FilterTextError::Unfinished),
        value => Ok(Some(ColumnTest::Contains(value.to_owned()))),
    }
}

/// `text` without its outer pair of double quotes; an opening quote needs its closing one.
fn unquoted(text: &str) -> Result<&str, FilterTextError> {
    match text.strip_prefix('"') {
        None => Ok(text),
        Some(rest) => rest.strip_suffix('"').ok_or(FilterTextError::Unfinished),
    }
}

/// One column's filter on a browsed table: the column's name and the field's text as typed,
/// neither checked yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnFilter {
    column: String,
    text: String,
}

impl ColumnFilter {
    /// The filter `text` on `column`; a blank text filters nothing.
    pub fn new(column: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            text: text.into(),
        }
    }

    /// The column's name.
    pub fn column(&self) -> &str {
        &self.column
    }

    /// The text as typed.
    pub fn text(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests;
