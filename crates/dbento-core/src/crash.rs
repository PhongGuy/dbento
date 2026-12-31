//! What a crash report says, as text and as a link to the bug form.
//!
//! A report is built from checked fields only: a place in the source, function names, the
//! version and the system. Nothing in it comes from a panic's message, which can quote data.

use std::fmt;
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

mod file;
mod stack;
pub use file::{read, try_read, valid_run, write};
pub use stack::frames;

/// The longest link a report gives, in bytes.
const MAX_URL: usize = 2000;
/// The longest path a place shows, in bytes.
const MAX_PATH: usize = 200;
/// What a build's own source paths start with. Any other path may name a person's folder.
const SOURCE_ROOTS: [&str; 8] = [
    "/rustc/",
    "/cargo/registry/",
    "/cargo/git/",
    "/cargo/deps/",
    "/cargo/build-dir/",
    "library/",
    "crates/",
    "vendor/",
];
/// The systems a report may name.
const SYSTEMS: [&str; 4] = ["linux", "macos", "windows", OTHER];
/// The processors a report may name.
const PROCESSORS: [&str; 3] = ["x86_64", "aarch64", OTHER];
/// Said for a build that Dbento does not ship.
const OTHER: &str = "other";
/// Everything a query value may not hold as it is.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A line of source code. A path outside the source trees of a build is not kept, only its
/// line and column.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Place {
    file: Option<String>,
    line: u32,
    column: u32,
}

impl Place {
    /// The place a panic names, with its path checked.
    pub fn new(file: &str, line: u32, column: u32) -> Place {
        Place {
            file: checked_path(file),
            line,
            column,
        }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let file = self.file.as_deref().unwrap_or("(path left out)");
        write!(f, "{file}:{}:{}", self.line, self.column)
    }
}

/// `file` with forward slashes and without the hash of its toolchain or registry, or `None`
/// when it is not a path a build gives its own sources.
fn checked_path(file: &str) -> Option<String> {
    // Windows builds mix both separators in one path.
    let mut path = file.replace('\\', "/");
    for root in ["/rustc/", "/cargo/registry/"] {
        let rest = path.strip_prefix(root).and_then(|r| r.split_once('/'));
        if let Some((segment, rest)) = rest
            && segment.len() >= 16
            && segment.bytes().all(|b| b.is_ascii_hexdigit())
        {
            path = format!("{root}{rest}");
            break;
        }
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_./+-".contains(&b);
    let allowed = path.len() <= MAX_PATH
        && SOURCE_ROOTS.iter().any(|root| path.starts_with(root))
        && path.bytes().all(plain)
        && path.split('/').all(|part| part != "..");
    allowed.then_some(path)
}

/// Which kind of thread panicked. Its name is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThreadKind {
    /// The thread that draws the windows.
    Main,
    /// Any other thread.
    Background,
}

impl fmt::Display for ThreadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ThreadKind::Main => "main thread",
            ThreadKind::Background => "background thread",
        })
    }
}

/// A panic the app survived shortly before the one that ended it, and often its cause.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Earlier {
    thread: ThreadKind,
    place: Place,
    age_ms: u64,
    stack: Vec<String>,
}

impl Earlier {
    /// A panic that came `age` before the crash, kept in whole milliseconds.
    pub fn new(thread: ThreadKind, place: Place, age: Duration) -> Earlier {
        Earlier {
            thread,
            place,
            age_ms: u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
            stack: Vec::new(),
        }
    }

    /// The same panic with its stack, each name checked as [`frames`] does.
    pub fn with_stack(mut self, frames: Vec<String>) -> Earlier {
        self.stack = stack::checked(frames);
        self
    }

    fn age(&self) -> String {
        match self.age_ms {
            ms @ 0..10_000 => format!("{ms} ms"),
            ms => format!("{} s", ms / 1000),
        }
    }
}

/// One crash, in fields that cannot hold text from a database or a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    version: String,
    os: &'static str,
    arch: &'static str,
    thread: ThreadKind,
    place: Place,
    earlier: Option<Earlier>,
    stack: Vec<String>,
}

impl Report {
    /// A crash of this build at `place`, without a stack.
    pub fn new(thread: ThreadKind, place: Place) -> Report {
        Report {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            os: known(std::env::consts::OS, &SYSTEMS).unwrap_or(OTHER),
            arch: known(std::env::consts::ARCH, &PROCESSORS).unwrap_or(OTHER),
            thread,
            place,
            earlier: None,
            stack: Vec::new(),
        }
    }

    /// The same report with the stack of the crash, each name checked as [`frames`] does.
    pub fn with_stack(mut self, frames: Vec<String>) -> Report {
        self.stack = stack::checked(frames);
        self
    }

    /// The same report with the panic that came shortly before.
    pub fn with_earlier(mut self, earlier: Earlier) -> Report {
        self.earlier = Some(earlier);
        self
    }

    /// The whole report as a person reads and copies it.
    pub fn text(&self) -> String {
        self.text_of(self.stack.len(), self.earlier_stack().len())
    }

    /// A link that opens the bug form with this report filled in, at most 2,000 bytes long.
    /// Stack lines that do not fit are left out, and the text then says how many.
    pub fn issue_url(&self) -> String {
        self.link().0
    }

    /// How many stack lines [`Report::issue_url`] leaves out.
    pub fn lines_cut(&self) -> usize {
        self.link().1
    }

    fn earlier_stack(&self) -> &[String] {
        self.earlier.as_ref().map_or(&[], |e| &e.stack)
    }

    /// The report with only the first `own` and `before` lines of its two stacks.
    fn text_of(&self, own: usize, before: usize) -> String {
        let mut text = format!(
            "Dbento {} crashed.\nSystem: {} {}\nWhere: {} ({})\n",
            self.version, self.os, self.arch, self.place, self.thread
        );
        if let Some(e) = &self.earlier {
            let (place, thread, age) = (&e.place, e.thread, e.age());
            text += &format!("Shortly before: {place} ({thread}, {age} earlier)\n");
        }
        text += "The error text is left out because it can quote data.\n\nStack:";
        push_stack(&mut text, &self.stack, own);
        if let Some(e) = &self.earlier {
            text += "\n\nStack of the earlier error:";
            push_stack(&mut text, &e.stack, before);
        }
        text
    }

    /// The link and the number of stack lines it leaves out.
    fn link(&self) -> (String, usize) {
        let form = format!(
            "https://github.com/PhongGuy/dbento/issues/new?template=1-bug.yml&version={}&os={}",
            encoded(&self.version),
            encoded(&format!("{} {}", self.os, self.arch)),
        );
        // Lines go from the end of whichever stack takes more room, so the two share the link
        // and a short one stays whole.
        let (mut own, mut before) = (self.stack.as_slice(), self.earlier_stack());
        let all = own.len() + before.len();
        loop {
            let cut = all - own.len() - before.len();
            let mut text = self.text_of(own.len(), before.len());
            if cut > 0 {
                let (lines, rest) = match cut {
                    1 => ("line", "it"),
                    _ => ("lines", "them all"),
                };
                text += &format!(
                    "\n({cut} more {lines} did not fit in the link. Copy details has {rest}.)"
                );
            }
            let url = format!("{form}&logs={}", encoded(&text));
            if url.len() <= MAX_URL {
                return (url, cut);
            }
            let longer = if room(before) > room(own) {
                &mut before
            } else {
                &mut own
            };
            match longer.split_last() {
                Some((_, rest)) => *longer = rest,
                None => return (form, all),
            }
        }
    }
}

/// The first `kept` lines of a stack below its heading. Only a stack that never had a line is
/// said to be missing from the build.
fn push_stack(text: &mut String, stack: &[String], kept: usize) {
    if stack.is_empty() {
        text.push_str("\n  not available in this build");
    }
    for name in stack.iter().take(kept) {
        text.push_str("\n  ");
        text.push_str(name);
    }
}

/// The bytes these stack lines take in a link.
fn room(lines: &[String]) -> usize {
    lines
        .iter()
        .map(|l| encoded("\n  ").len() + encoded(l).len())
        .sum()
}

fn encoded(value: &str) -> String {
    utf8_percent_encode(value, QUERY).to_string()
}

/// `value` as one of `names`, or `None` for any other.
fn known(value: &str, names: &[&'static str]) -> Option<&'static str> {
    names.iter().find(|n| **n == value).copied()
}

#[cfg(test)]
mod tests;
