//! Dates and timestamps read from the text drivers write and people type.

use std::cmp::Ordering;

use crate::numtext::civil;

/// The most digits of a year and of a fraction that are read; no engine shows more.
const YEAR_DIGITS: usize = 7;
const FRACTION_DIGITS: usize = 9;

/// A date, or a date and a time, as its text shows it. Reading one allocates nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    /// -1 for -infinity, 0 for a real one, 1 for infinity.
    end: i8,
    /// Astronomical: 0 is 1 BC.
    year: i64,
    month: u32,
    day: u32,
    /// Whether a time follows the date.
    timed: bool,
    seconds: u32,
    nanos: u32,
    /// Seconds ahead of UTC; None when the text names no zone.
    offset: Option<i32>,
}

impl Stamp {
    /// Reads `2026-12-28`, or that and a time after a space or a `T`: `14:30`, `14:30:05.25`,
    /// and `Z` or an offset behind it. Early years end in `BC` or have `(BC)` after the date, and
    /// `infinity` may carry a minus. A month or day may be zero, as MySQL stores them.
    pub(super) fn parse(text: &str) -> Option<Stamp> {
        let bytes = text.as_bytes();
        if !bytes.first()?.is_ascii_digit() {
            return Stamp::endless(text);
        }
        let (mut rest, mut early) = match bytes.strip_suffix(b" BC") {
            Some(rest) => (rest, true),
            None => (bytes, false),
        };
        let shown = number(&mut rest, 4, YEAR_DIGITS)?;
        take(&mut rest, b"-")?;
        let month = number(&mut rest, 1, 2)?;
        take(&mut rest, b"-")?;
        let day = number(&mut rest, 1, 2)?;
        early |= take(&mut rest, b" (BC)").is_some();
        let mut stamp = Stamp {
            end: 0,
            year: if early {
                1 - i64::from(shown)
            } else {
                shown.into()
            },
            month,
            day,
            timed: false,
            seconds: 0,
            nanos: 0,
            offset: None,
        };
        if month > 12 || day > 31 {
            return None;
        }
        if rest.is_empty() {
            return Some(stamp);
        }
        take(&mut rest, b" ").or_else(|| take(&mut rest, b"T"))?;
        stamp.timed = true;
        stamp.read_time(&mut rest)?;
        stamp.offset = offset(&mut rest)?;
        rest.is_empty().then_some(stamp)
    }

    fn endless(text: &str) -> Option<Stamp> {
        let (end, word) = match text.strip_prefix('-') {
            Some(word) => (-1, word),
            None => (1, text),
        };
        word.eq_ignore_ascii_case("infinity").then_some(Stamp {
            end,
            year: 0,
            month: 0,
            day: 0,
            timed: false,
            seconds: 0,
            nanos: 0,
            offset: None,
        })
    }

    fn read_time(&mut self, rest: &mut &[u8]) -> Option<()> {
        let hour = number(rest, 1, 2)?;
        take(rest, b":")?;
        let minute = number(rest, 2, 2)?;
        let second = match take(rest, b":") {
            Some(()) => number(rest, 2, 2)?,
            None => 0,
        };
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        self.seconds = hour * 3_600 + minute * 60 + second;
        if take(rest, b".").is_some() {
            let before = rest.len();
            let digits = number(rest, 1, FRACTION_DIGITS)?;
            self.nanos = digits * 10u32.pow((FRACTION_DIGITS - (before - rest.len())) as u32);
        }
        Some(())
    }

    /// Whether the text is a date without a time, `infinity` included.
    pub(super) fn is_date(&self) -> bool {
        !self.timed
    }

    /// Whether the text names its zone.
    pub(super) fn has_offset(&self) -> bool {
        self.offset.is_some()
    }

    /// The same clock in UTC, unless the text names another zone.
    pub(super) fn or_utc(self) -> Stamp {
        Stamp {
            offset: self.offset.or(Some(0)),
            ..self
        }
    }

    /// Whether the calendar has this day after Christ, which its parts alone do not say.
    pub(super) fn is_real(&self) -> bool {
        self.end != 0 || civil(self.days()) == (self.year, self.month, self.day)
    }

    /// Whether its month or day is zero, which only MySQL stores.
    pub(super) fn has_zero(&self) -> bool {
        self.end == 0 && (self.month == 0 || self.day == 0)
    }

    /// Whether it lies outside what every engine holds: endless or before Christ.
    pub(super) fn is_early_or_endless(&self) -> bool {
        self.end != 0 || self.year < 0
    }

    /// Where this one sorts against `value`: by instant when `value` names its zone, else by the
    /// clock both show.
    pub(super) fn cmp(&self, value: &Stamp) -> Ordering {
        if (self.end, value.end) != (0, 0) {
            return self.end.cmp(&value.end);
        }
        let when = if value.has_offset() {
            self.instant().cmp(&value.instant())
        } else {
            let clock = |s: &Stamp| (s.year, s.month, s.day, s.seconds);
            clock(self).cmp(&clock(value))
        };
        when.then(self.nanos.cmp(&value.nanos))
    }

    /// Whole seconds since 1970 in UTC, which text without a zone is taken for.
    fn instant(&self) -> i64 {
        self.days() * 86_400 + i64::from(self.seconds) - i64::from(self.offset.unwrap_or(0))
    }

    /// Days since 1970-01-01, the inverse of `civil`.
    fn days(&self) -> i64 {
        // Counted in years that start in March, so a leap day is the last of its year.
        let (month, day) = (i64::from(self.month), i64::from(self.day));
        let year = self.year - i64::from(month <= 2);
        let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let of_era = year.rem_euclid(400);
        let days = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
        year.div_euclid(400) * 146_097 + days - 719_468
    }
}

/// `Z`, or `±H[H][:MM[:SS]]` with or without a space before it, short of 16 hours; the inner
/// None when nothing is left.
fn offset(rest: &mut &[u8]) -> Option<Option<i32>> {
    if rest.is_empty() {
        return Some(None);
    }
    if take(rest, b"Z").is_some() {
        return Some(Some(0));
    }
    _ = take(rest, b" ");
    let sign = match take(rest, b"-") {
        Some(()) => -1,
        None => take(rest, b"+").map(|()| 1)?,
    };
    let mut parts = [number(rest, 1, 2)?, 0, 0];
    for part in &mut parts[1..] {
        if take(rest, b":").is_none() {
            break;
        }
        *part = number(rest, 2, 2)?;
    }
    let [hours, minutes, seconds] = parts;
    (hours < 16 && minutes < 60 && seconds < 60)
        .then(|| Some(sign * (hours * 3_600 + minutes * 60 + seconds) as i32))
}

/// Takes `expected` off the front of `rest`.
fn take(rest: &mut &[u8], expected: &[u8]) -> Option<()> {
    *rest = rest.strip_prefix(expected)?;
    Some(())
}

/// Takes a number of `min` to `max` digits off the front of `rest`; a longer one is none.
fn number(rest: &mut &[u8], min: usize, max: usize) -> Option<u32> {
    let mut value = 0;
    let mut len = 0;
    while let Some(digit) = rest.get(len).filter(|b| b.is_ascii_digit()) {
        if len == max {
            return None;
        }
        value = value * 10 + u32::from(digit - b'0');
        len += 1;
    }
    *rest = &rest[len..];
    (len >= min).then_some(value)
}
