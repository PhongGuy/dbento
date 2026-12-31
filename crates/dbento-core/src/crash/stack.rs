//! Function names out of the text std prints for a backtrace.

/// The most lines one stack keeps.
const MAX_FRAMES: usize = 64;
/// A longer name is cut here, so one deep generic cannot fill the whole link.
const MAX_NAME: usize = 160;
/// Shown for a frame whose name is not that of a Rust function.
const NATIVE: &str = "(native code)";

/// The checked function names in `backtrace`, the `Display` text of a
/// [`std::backtrace::Backtrace`]: from the code that panicked down to where its thread began.
///
/// At most 64 names, and none at all for a build that carries no names.
pub fn frames(backtrace: &str) -> Vec<String> {
    let names: Vec<&str> = backtrace.lines().filter_map(frame_name).collect();
    // The hook and the panic machinery sit on top. Without a panic in it, a backtrace starts
    // at its first name.
    let top = names
        .iter()
        .position(|name| starts_panic(name))
        .map_or(0, |panic| {
            let below = names[panic..].iter().position(|name| !is_machinery(name));
            below.map_or(names.len(), |n| panic + n)
        });
    checked(
        names[top..]
            .iter()
            .take_while(|name| !name.contains("__rust_begin_short_backtrace")),
    )
}

/// Every name brought to what a report may show, and no more of them than it may hold.
pub(super) fn checked<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> Vec<String> {
    names
        .into_iter()
        .take(MAX_FRAMES)
        .map(|name| checked_name(name.as_ref()))
        .collect()
}

/// The name on a `{index}: name` line. The `at` lines below it hold paths and are dropped, as
/// are frames std found no name for.
fn frame_name(line: &str) -> Option<&str> {
    let (index, name) = line.trim_start().split_once(": ")?;
    let numbered = !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit());
    (numbered && name != "<unknown>").then_some(name)
}

fn starts_panic(name: &str) -> bool {
    [
        "core::panicking::panic_fmt",
        "core::panicking::panic_nounwind_fmt",
        "std::panicking::begin_panic",
    ]
    .iter()
    .any(|start| name.starts_with(start))
}

fn is_machinery(name: &str) -> bool {
    name.starts_with("core::")
        || name.starts_with("std::panicking::")
        || name.contains("__rust_end_short_backtrace")
}

/// A name that was cut before passes unchanged, so a stored stack reads back as it was written.
fn checked_name(name: &str) -> String {
    let printable = name.bytes().all(|b| b == b' ' || b.is_ascii_graphic());
    // ASCII only from here on, so a cut never lands inside a character.
    let (kept, dots) = match name.get(..MAX_NAME) {
        Some(kept) if printable && name.len() > MAX_NAME => (kept, "..."),
        Some(_) | None => (name, ""),
    };
    if printable && kept.contains("::") {
        format!("{kept}{dots}")
    } else {
        NATIVE.to_owned()
    }
}
