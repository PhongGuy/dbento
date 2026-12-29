//! The values a condition compares with. [`SqlLiteral`] keeps its text private to this file, so
//! no other code can turn typed text into SQL.

use std::fmt;
use std::net::IpAddr;

use crate::rowedit::browse::sorted::number_ok;
use crate::rowedit::browse::tail::Tail;

/// A value as SQL text: a checked number or a quoted text.
pub(super) struct SqlLiteral(String);

impl SqlLiteral {
    /// `text` as a text literal of `tail`, whatever it holds.
    pub(super) fn quoted(tail: Tail, text: &str) -> SqlLiteral {
        SqlLiteral(tail.literal(text))
    }

    /// `number` without quotes.
    pub(super) fn bare(number: Number) -> SqlLiteral {
        SqlLiteral(number.0)
    }
}

impl fmt::Display for SqlLiteral {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A number in the form [`number_ok`] accepts, which every engine reads as one number.
pub(super) struct Number(String);

impl Number {
    /// Reads `+5`, `.5` and `5.` too, written as `5`, `0.5` and `5`.
    pub(super) fn read(text: &str) -> Option<Number> {
        // Only a sign that a digit or a point follows is dropped, so `+-5` stays no number.
        let unsigned = text
            .strip_prefix('+')
            .filter(|rest| !rest.starts_with('-'))
            .unwrap_or(text);
        let (sign, body) = match unsigned.strip_prefix('-') {
            Some(body) => ("-", body),
            None => ("", unsigned),
        };
        let (mantissa, exponent) = body.split_at(body.find(['e', 'E']).unwrap_or(body.len()));
        let mantissa = match mantissa.split_once('.') {
            Some(("", fraction)) => format!("0.{fraction}"),
            Some((whole, "")) => whole.to_owned(),
            _ => mantissa.to_owned(),
        };
        let number = format!("{sign}{mantissa}{exponent}");
        number_ok(&number).then_some(Number(number))
    }

    /// The same number with an exponent, which MySQL reads as a double and not as a decimal.
    pub(super) fn double(self) -> Number {
        if self.0.contains(['e', 'E']) {
            self
        } else {
            Number(format!("{}e0", self.0))
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether it has neither a fraction nor an exponent.
    pub(super) fn whole(&self) -> bool {
        !self.0.contains(['.', 'e', 'E'])
    }

    /// Whether every digit before the exponent is 0.
    pub(super) fn zero(&self) -> bool {
        let mantissa = self.0.split(['e', 'E']).next().unwrap_or_default();
        !mantissa.contains(|c| matches!(c, '1'..='9'))
    }
}

/// Whether `value` is one of the words Postgres reads as a float or numeric: `nan`, or `inf` or
/// `infinity` with or without a sign.
pub(super) fn not_finite(value: &str) -> bool {
    let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
    value.eq_ignore_ascii_case("nan")
        || ["inf", "infinity"]
            .iter()
            .any(|w| unsigned.eq_ignore_ascii_case(w))
}

/// `true` or `false` for a word Postgres reads as one of them, in any case.
pub(super) fn bool_word(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "t" | "true" | "y" | "yes" | "on" | "1" => Some("true"),
        "f" | "false" | "n" | "no" | "off" | "0" => Some("false"),
        _ => None,
    }
}

/// `text` as a lower-case uuid with hyphens, read with all four of them or none.
pub(super) fn uuid(text: &str) -> Option<String> {
    let hyphens: Vec<usize> = text.match_indices('-').map(|(at, _)| at).collect();
    let mut uuid = text.replace('-', "").to_ascii_lowercase();
    let placed = hyphens.is_empty() || hyphens == [8, 13, 18, 23];
    if !placed || uuid.len() != 32 || !uuid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for at in [8, 13, 18, 23] {
        uuid.insert(at, '-');
    }
    Some(uuid)
}

/// Whether `text` is an IP address with an optional prefix length; as a `network` it may have no
/// bit set right of that length.
pub(super) fn address(text: &str, network: bool) -> bool {
    let (host, prefix) = match text.split_once('/') {
        Some((host, prefix)) => (host, Some(prefix)),
        None => (text, None),
    };
    // The address in the low bits of a number, and how many of them it takes.
    let (bits, width) = match host.parse() {
        Ok(IpAddr::V4(ip)) => (u128::from(ip.to_bits()), 32),
        Ok(IpAddr::V6(ip)) => (ip.to_bits(), 128),
        Err(_) => return false,
    };
    let length = match prefix {
        None => Some(width),
        // A leading zero or a sign is an error to Postgres.
        Some(p) => p
            .parse()
            .ok()
            .filter(|l: &u32| *l <= width && l.to_string() == p),
    };
    length.is_some_and(|l| !network || bits.trailing_zeros() >= width - l)
}
