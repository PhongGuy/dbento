//! One crash report as a small JSON file. A person or another program may have changed the file,
//! so everything in it is checked again when it is read.

use std::fs::OpenOptions;
use std::io::{self, Read as _, Write as _};
use std::ops::RangeInclusive;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Earlier, PROCESSORS, Place, Report, SYSTEMS, ThreadKind, known, stack};

/// The largest file a report is written to or read from, in bytes.
const MAX_FILE: usize = 16 * 1024;
/// The longest version a report shows, in bytes.
const MAX_VERSION: usize = 40;

/// Whether `run` is a name that a run of Dbento gives its files: the nanoseconds since 1970, the
/// process and a counter in lowercase hex, joined by dashes. No path and no other program's file.
pub fn valid_run(run: &str) -> bool {
    // Nine digits is a clock four seconds past 1970, and more than a date like 2026-12-31 has.
    const DIGITS: [RangeInclusive<usize>; 3] = [9..=32, 1..=8, 1..=16];
    let hex = |part: &str| part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let parts: Vec<_> = run.split('-').collect();
    parts.len() == DIGITS.len()
        && (parts.iter().zip(&DIGITS))
            .all(|(part, digits)| digits.contains(&part.len()) && hex(part))
}

/// Writes `report` to `<run>.json` in `dir` in one step, over an older one of the same run. The
/// file is open to this user only (0600), and so is a folder made here (0700); a folder that
/// exists keeps its mode. Stack lines that do not fit in 16 KiB are left out. A `run` that is not
/// a [`valid_run`] is `InvalidInput`.
pub fn write(dir: &Path, run: &str, report: &Report) -> io::Result<()> {
    if !valid_run(run) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid run name",
        ));
    }
    let json = bounded(Stored::from(report))?;
    private_dir(dir)?;
    // A fixed name, so whoever holds the run's lock can remove what a crash left half written.
    let temporary = dir.join(format!("{run}.tmp"));
    let written = replace(&temporary, &json)
        .and_then(|()| std::fs::rename(&temporary, dir.join(format!("{run}.json"))));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The report in the file at `path`, or `None` when [`try_read`] finds none or fails.
pub fn read(path: &Path) -> Option<Report> {
    try_read(path).ok().flatten()
}

/// The report in the file at `path`, or `None` when its content is larger than 16 KiB or not a
/// report. A path or a name that a report may not show is replaced by what the report says in its
/// place. An error means that nothing is known about the content: the file is missing, cannot be
/// read now, or is no regular file.
pub fn try_read(path: &Path) -> io::Result<Option<Report>> {
    let not_a_file = || io::Error::new(io::ErrorKind::InvalidInput, "not a regular file");
    // Asked before the open, since opening a FIFO waits for its other end.
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(not_a_file());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // The file may be swapped for a link or a FIFO right after the look above.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }
    let mut json = Vec::new();
    // One byte more than fits tells a file that is too large.
    let limit = MAX_FILE as u64 + 1;
    file.take(limit).read_to_end(&mut json)?;
    if json.len() > MAX_FILE {
        return Ok(None);
    }
    let stored = serde_json::from_slice::<Stored>(&json).ok();
    Ok(stored.and_then(Stored::checked))
}

/// The file's content, with lines taken off the end of the longer stack until it fits.
fn bounded(mut stored: Stored) -> io::Result<Vec<u8>> {
    loop {
        let json = serde_json::to_vec(&stored)?;
        if json.len() <= MAX_FILE {
            return Ok(json);
        }
        let own = &mut stored.stack;
        let longer = match &mut stored.earlier {
            Some(earlier) if earlier.stack.len() > own.len() => &mut earlier.stack,
            Some(_) | None => own,
        };
        if longer.pop().is_none() {
            return Err(io::Error::other("the report is too large"));
        }
    }
}

fn private_dir(dir: &Path) -> io::Result<()> {
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder.create(dir)
}

/// A new file at `path` with `content`, in place of what an earlier try left there.
fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        Ok(()) | Err(_) => {}
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(content)
}

/// A report as its file has it, with nothing checked yet.
#[derive(Serialize, Deserialize)]
struct Stored {
    version: String,
    os: String,
    arch: String,
    thread: StoredThread,
    place: StoredPlace,
    earlier: Option<StoredEarlier>,
    #[serde(default)]
    stack: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredEarlier {
    thread: StoredThread,
    place: StoredPlace,
    age_ms: u64,
    #[serde(default)]
    stack: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredPlace {
    file: Option<String>,
    line: u32,
    column: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StoredThread {
    Main,
    Background,
}

impl From<&Report> for Stored {
    fn from(r: &Report) -> Stored {
        Stored {
            version: r.version.clone(),
            os: r.os.to_owned(),
            arch: r.arch.to_owned(),
            thread: r.thread.into(),
            place: (&r.place).into(),
            earlier: r.earlier.as_ref().map(|e| StoredEarlier {
                thread: e.thread.into(),
                place: (&e.place).into(),
                age_ms: e.age_ms,
                stack: e.stack.clone(),
            }),
            stack: r.stack.clone(),
        }
    }
}

impl From<&Place> for StoredPlace {
    fn from(p: &Place) -> StoredPlace {
        StoredPlace {
            file: p.file.clone(),
            line: p.line,
            column: p.column,
        }
    }
}

impl From<ThreadKind> for StoredThread {
    fn from(thread: ThreadKind) -> StoredThread {
        match thread {
            ThreadKind::Main => StoredThread::Main,
            ThreadKind::Background => StoredThread::Background,
        }
    }
}

impl Stored {
    /// The report, if every field holds what Dbento itself could have written there.
    fn checked(self) -> Option<Report> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b".+-".contains(&b);
        let version = self.version;
        if !(1..=MAX_VERSION).contains(&version.len()) || !version.bytes().all(plain) {
            return None;
        }
        Some(Report {
            version,
            os: known(&self.os, &SYSTEMS)?,
            arch: known(&self.arch, &PROCESSORS)?,
            thread: self.thread.checked(),
            place: self.place.checked(),
            earlier: self.earlier.map(|e| Earlier {
                thread: e.thread.checked(),
                place: e.place.checked(),
                age_ms: e.age_ms,
                stack: stack::checked(e.stack),
            }),
            stack: stack::checked(self.stack),
        })
    }
}

impl StoredPlace {
    fn checked(self) -> Place {
        // An empty path is one that is left out.
        let file = self.file.unwrap_or_default();
        Place::new(&file, self.line, self.column)
    }
}

impl StoredThread {
    fn checked(self) -> ThreadKind {
        match self {
            StoredThread::Main => ThreadKind::Main,
            StoredThread::Background => ThreadKind::Background,
        }
    }
}

#[cfg(test)]
mod tests;
