//! Reads a date, time or timestamp column's text as a value an Excel cell holds exactly.
//! Anything Excel would alter (an offset other than UTC, digits below a millisecond, a year
//! outside 1900..=9999, a leap second) is refused, so the cell stays text instead.

use rust_xlsxwriter::ExcelDateTime;

/// The kind of cell a column's type makes of its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DateKind {
    Date,
    Time,
    Stamp,
}

/// The kind a column's type writes, from the Postgres type oid when there is one, else from
/// the type name with any `(n)` precision dropped; `None` for every other type.
pub(super) fn date_kind(type_name: &str, pg_oid: Option<u32>) -> Option<DateKind> {
    if let Some(oid) = pg_oid {
        return match oid {
            1082 => Some(DateKind::Date),
            1083 => Some(DateKind::Time),
            1114 | 1184 => Some(DateKind::Stamp),
            _ => None,
        };
    }
    let base = type_name.split('(').next().unwrap_or(type_name).trim();
    let is = |names: &[&str]| names.iter().any(|n| base.eq_ignore_ascii_case(n));
    if is(&["date"]) {
        Some(DateKind::Date)
    } else if is(&["time", "time without time zone", "time_ns"]) {
        Some(DateKind::Time)
    } else if is(&[
        "timestamp",
        "timestamptz",
        "timestamp with time zone",
        "timestamp without time zone",
        "timestamp_s",
        "timestamp_ms",
        "timestamp_ns",
        "datetime",
        "datetime2",
        "smalldatetime",
        "datetimeoffset",
    ]) {
        Some(DateKind::Stamp)
    } else {
        None
    }
}

/// A value as Excel holds it.
pub(super) struct ExcelDate {
    pub(super) cell: ExcelDateTime,
    /// Whether the value carries milliseconds, so its format shows them.
    pub(super) millis: bool,
}

/// `text` as an Excel date-time, or `None` when it is not
/// exactly ISO `YYYY-MM-DD`, `HH:MM:SS[.f]` or the two joined by a space or `T`, with a
/// timestamp's offset absent or UTC.
pub(super) fn excel_date(text: &str, kind: DateKind) -> Option<ExcelDate> {
    if !text.is_ascii() {
        return None;
    }
    match kind {
        DateKind::Date => {
            let (y, m, d) = date(text)?;
            Some(ExcelDate {
                cell: ExcelDateTime::from_ymd(y, m, d).ok()?,
                millis: false,
            })
        }
        DateKind::Time => {
            let (h, min, s, ms) = time(text)?;
            let cell = ExcelDateTime::from_hms_milli(h.into(), min, s, ms).ok()?;
            Some(ExcelDate {
                cell,
                millis: ms > 0,
            })
        }
        DateKind::Stamp => {
            let (day, rest) = (text.get(..10)?, text.get(10..)?);
            let rest = rest.strip_prefix([' ', 'T'])?;
            // SQL Server sets its offset off with a space.
            let clock = ["Z", " +00:00", "+00:00", "+00"]
                .iter()
                .find_map(|utc| rest.strip_suffix(utc))
                .unwrap_or(rest);
            let (y, m, d) = date(day)?;
            let (h, min, s, ms) = time(clock)?;
            let cell = ExcelDateTime::from_ymd(y, m, d)
                .ok()?
                .and_hms_milli(h.into(), min, s, ms)
                .ok()?;
            Some(ExcelDate {
                cell,
                millis: ms > 0,
            })
        }
    }
}

/// `YYYY-MM-DD` as a real calendar day Excel can show.
fn date(text: &str) -> Option<(u16, u8, u8)> {
    let b = text.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: u16 = digits(&text[..4])?;
    let m: u8 = digits(&text[5..7])?;
    let d: u8 = digits(&text[8..])?;
    let leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    ((1900..=9999).contains(&y) && (1..=days).contains(&d)).then_some((y, m, d))
}

/// `HH:MM:SS` with up to nine fractional digits, none of them past the millisecond nonzero.
fn time(text: &str) -> Option<(u8, u8, u8, u16)> {
    let b = text.as_bytes();
    if b.len() < 8 || b[2] != b':' || b[5] != b':' {
        return None;
    }
    let h: u8 = digits(&text[..2])?;
    let m: u8 = digits(&text[3..5])?;
    let s: u8 = digits(&text[6..8])?;
    let ms = match &text[8..] {
        "" => 0,
        frac => {
            let frac = frac.strip_prefix('.')?;
            if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let (milli, below) = frac.split_at(frac.len().min(3));
            if below.bytes().any(|c| c != b'0') {
                return None;
            }
            format!("{milli:0<3}").parse().ok()?
        }
    };
    (h <= 23 && m <= 59 && s <= 59).then_some((h, m, s, ms))
}

/// A field of ASCII digits only, so no sign or space slips through `parse`.
fn digits<T: std::str::FromStr>(field: &str) -> Option<T> {
    field
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| field.parse().ok())
        .flatten()
}
