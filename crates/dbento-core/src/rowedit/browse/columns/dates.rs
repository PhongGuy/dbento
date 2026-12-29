//! The date and time texts a filter accepts: ISO forms only, which read alike under every
//! session setting.

use crate::rowedit::browse::sorted::ascii_digits;

// The last years Postgres holds in a date and in a timestamp.
const LAST_DATE_YEAR: u32 = 5_874_897;
const LAST_TIMESTAMP_YEAR: u32 = 294_276;

/// A Postgres date: `2026-12-28`, or `infinity` with or without a minus.
pub(super) fn date(text: &str) -> bool {
    endless(text) || day(text, LAST_DATE_YEAR)
}

/// A Postgres time of day: `14:30`, `14:30:05` or `14:30:05.25`, and the end of the day.
pub(super) fn time(text: &str) -> bool {
    clock(text) || matches!(text, "24:00" | "24:00:00")
}

/// A Postgres timestamp: a date, or a date and a time after a space or a `T`; with `zone`, the
/// time may end in `Z` or an offset.
pub(super) fn timestamp(text: &str, zone: bool) -> bool {
    let Some((date, time)) = text.split_once([' ', 'T']) else {
        return endless(text) || day(text, LAST_TIMESTAMP_YEAR);
    };
    let (time, zone_ok) = match time.find(['Z', '+', '-']) {
        Some(at) if zone => (&time[..at], offset(&time[at..])),
        _ => (time, true),
    };
    day(date, LAST_TIMESTAMP_YEAR) && clock(time) && zone_ok
}

/// Whether some Postgres date or time may contain `text` as it is shown, `-infinity` and the
/// `BC` of early years among them.
pub(super) fn searchable(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.chars()
        .all(|c| c.is_ascii_digit() || "-:.+/ ".contains(c))
        || ["-infinity", "bc"].iter().any(|word| word.contains(&lower))
}

/// What can be ordered among dates stored as ISO text: `2026-12`, `2026-12-28`, or that and a time,
/// each part in full width. [`lite_span`] gives the texts to compare with.
pub(super) fn lite_date(text: &str) -> bool {
    let (date, time) = match text.split_once([' ', 'T']) {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let full = |date: &str| date.len() == 10 && date.find('-') == Some(4) && day(date, 9_999);
    match time {
        Some(time) => full(date) && lite_time(time),
        None => full(date) || full(&format!("{date}-01")),
    }
}

/// What can be ordered among times stored as ISO text: `09:30[:05[.25]]`.
pub(super) fn lite_time(text: &str) -> bool {
    text.find(':') == Some(2) && clock(text)
}

/// The shortest and the longest spelling of the date or time `text`, which [`lite_date`] or
/// [`lite_time`] accepts. Every stored spelling of it without a zone starts with the shortest and
/// goes on with zeros only, so as text it is neither before the shortest nor, to nine digits of a
/// second, after the longest. A month alone is a mere beginning and stays as it is.
pub(super) fn lite_span(text: &str) -> (String, String) {
    let (date, time) = match text.split_once([' ', 'T']) {
        Some((date, time)) => (Some(date), time),
        None if text.contains(':') => (None, text),
        None if text.len() == 10 => (Some(text), "00:00"),
        None => return (text.to_owned(), text.to_owned()),
    };
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let (minute, second) = match clock.rsplit_once(':') {
        Some((minute, second)) if minute.contains(':') => (minute, second),
        _ => (clock, "00"),
    };
    let fraction = fraction.trim_end_matches('0');
    let short = if !fraction.is_empty() {
        format!("{minute}:{second}.{fraction}")
    } else if second != "00" {
        format!("{minute}:{second}")
    } else {
        minute.to_owned()
    };
    let long = format!("{minute}:{second}.{fraction:0<9}");
    match date {
        Some(date) if short == "00:00" => (date.to_owned(), format!("{date} {long}")),
        Some(date) => (format!("{date} {short}"), format!("{date} {long}")),
        None => (short, long),
    }
}

fn endless(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    unsigned.eq_ignore_ascii_case("infinity")
}

/// A MySQL date: `2026-12-28`, or one whose year, month or day is zero.
pub(super) fn my_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let [year, month, day] = parts[..] else {
        return false;
    };
    let (Some(year), Some(month), Some(day)) =
        (number(year, 4, 4), number(month, 1, 2), number(day, 1, 2))
    else {
        return false;
    };
    let last = match (year, month) {
        (_, 0) => 31,
        // To MySQL the year zero is no leap year.
        (0, 2) => 28,
        _ => days_in(year, month),
    };
    month <= 12 && day <= last
}

/// A MySQL DATETIME or TIMESTAMP: a date, or a date and a time after a space or a `T`.
pub(super) fn my_datetime(text: &str) -> bool {
    match text.split_once([' ', 'T']) {
        Some((date, time)) => my_date(date) && clock(time),
        None => my_date(text),
    }
}

/// A MySQL TIME, which is a span: `14:30[:05[.25]]` to 838 hours, either way.
pub(super) fn my_time(text: &str) -> bool {
    clock_to(text.strip_prefix('-').unwrap_or(text), 838)
}

/// A MySQL YEAR: four digits, 1901 to 2155 or 0000.
pub(super) fn my_year(text: &str) -> bool {
    number(text, 4, 4).is_some_and(|y| y == 0 || (1901..=2155).contains(&y))
}

/// Whether some MySQL date or time may contain `text` as it is shown.
pub(super) fn my_searchable(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_ascii_digit() || "-:. ".contains(c))
}

// A real day of a year from 1 to `last_year`.
fn day(text: &str, last_year: u32) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let [year, month, day] = parts[..] else {
        return false;
    };
    let (Some(year), Some(month), Some(day)) =
        (number(year, 4, 7), number(month, 1, 2), number(day, 1, 2))
    else {
        return false;
    };
    (1..=last_year).contains(&year)
        && (1..=12).contains(&month)
        && (1..=days_in(year, month)).contains(&day)
}

fn days_in(year: u32, month: u32) -> u32 {
    let leap = year.is_multiple_of(4) && !year.is_multiple_of(100) || year.is_multiple_of(400);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// `H:MM[:SS[.f{1,6}]]` before midnight.
fn clock(text: &str) -> bool {
    clock_to(text, 23)
}

// The same with hours up to `last_hour`, in no more digits than that has.
fn clock_to(text: &str, last_hour: u32) -> bool {
    let digits = if last_hour > 99 { 3 } else { 2 };
    let mut parts = text.splitn(3, ':');
    let hour = parts.next().and_then(|t| number(t, 1, digits));
    let minute = parts.next().and_then(|t| number(t, 2, 2));
    let second = parts.next().is_none_or(|t| {
        let (whole, fraction) = t.split_once('.').unwrap_or((t, "0"));
        number(whole, 2, 2).is_some_and(|s| s < 60) && number(fraction, 1, 6).is_some()
    });
    hour.is_some_and(|h| h <= last_hour) && minute.is_some_and(|m| m < 60) && second
}

// `Z` or `±H[H][:MM]`, short of the 16 hours Postgres stops at.
fn offset(text: &str) -> bool {
    let Some(ahead) = text.strip_prefix(['+', '-']) else {
        return text == "Z";
    };
    let (hours, minutes) = ahead.split_once(':').unwrap_or((ahead, "00"));
    number(hours, 1, 2).is_some_and(|h| h < 16) && number(minutes, 2, 2).is_some_and(|m| m < 60)
}

// `text` as a number written with `min` to `max` digits.
fn number(text: &str, min: usize, max: usize) -> Option<u32> {
    let sized = (min..=max).contains(&text.len()) && ascii_digits(text);
    sized.then(|| text.parse().ok())?
}
