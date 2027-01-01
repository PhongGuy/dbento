//! Records of the temporary files a [`Landing`](crate::Landing) makes among the user's own files,
//! so that a later run can remove the ones a cut-off run left behind.
//!
//! A record is one small file in Dbento's own folder. It names one temporary file and stays locked
//! while that file is in use. A lock ends with its process, so an unlocked record means a leftover.
//! It is marked before a finished file gets its real name, and a finished file is never removed.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tempfile::{NamedTempFile, TempPath};

use crate::landing::folder_of;

/// How the name of every temporary file starts. The export folder's sweep and quota know it too.
pub(crate) const PREFIX: &str = ".dbento-export-";
/// How many random characters follow. They are the proof that a file is the one recorded.
const RANDOM: usize = 16;

const SUFFIX: &str = ".rec";
/// How a record starts; one byte that says how far its file is, and the end of the line, follow. A
/// newer format starts in another way, which this version leaves alone.
const HEAD: &[u8] = b"dbento-temp 1 ";
/// The file is being written, so without its run it is worth nothing. Any other byte counts as
/// finished: a state that is not known never removes a file.
const WRITING: u8 = b'w';
/// The file is complete. Just one byte differs, so no power cut leaves half a mark.
const FINISHED: u8 = b'f';
/// The longest record that is written or read.
const MAX_RECORD: u64 = 64 * 1024;
/// Covers the moment between making a record and locking it.
const HALF_MADE: Duration = Duration::from_secs(60);
/// How long a record waits for a file that is out of reach, as on an unplugged disk.
const GIVEN_UP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The folder that holds the records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempRecords {
    dir: PathBuf,
}

/// What a [`TempRecords::sweep`] did.
#[non_exhaustive]
#[derive(Debug, Default)]
pub struct Swept {
    /// How many leftovers were removed.
    pub removed: usize,
    /// The leftovers the user should hear of.
    pub kept: Vec<KeptTemp>,
}

/// A leftover a sweep did not remove. Its path is for the user only, never for a log.
#[non_exhaustive]
#[derive(Debug)]
pub struct KeptTemp {
    /// The temporary file.
    pub path: PathBuf,
    /// Why it was kept.
    pub why: KeptWhy,
    record: PathBuf,
}

/// Why a sweep kept a leftover.
#[non_exhaustive]
#[derive(Debug)]
pub enum KeptWhy {
    /// It is a complete export under its temporary name, perhaps the only copy, whoever owns it.
    Finished,
    /// It was cut off and belongs to another user.
    OtherOwner,
    /// It could not be looked at or removed; a later sweep tries again.
    Failed(io::Error),
}

/// The steps of a landing whose order keeps a finished file safe from a sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    TempSync,
    Mark,
    MarkSync,
    Check,
    Rename,
    FolderSync,
    Release,
}

/// Called as each step starts, for a test to see it or make it fail.
#[cfg(not(test))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn step(_: Step, _: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) use tests::step;

type Lock<'a> = &'a dyn Fn(&File) -> Result<(), TryLockError>;

/// What a sweep asks the system, so a test can answer instead.
struct System<'a> {
    now: SystemTime,
    lock: Lock<'a>,
    owner: &'a dyn Fn(&Path, &Metadata) -> u32,
    remove: &'a dyn Fn(&Path) -> io::Result<()>,
}

impl System<'_> {
    fn real() -> Self {
        System {
            now: SystemTime::now(),
            lock: &File::try_lock,
            owner: &owner,
            remove: &|path| fs::remove_file(path),
        }
    }
}

impl TempRecords {
    /// Records in `dir`, which is made when the first one is written.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Removes the temporary files that runs which were cut off left behind, best effort. Whatever
    /// is in use, is complete, is not certainly Dbento's or cannot be checked is kept. Blocks on
    /// every disk that has a leftover.
    pub fn sweep(&self) -> Swept {
        self.sweep_with(&System::real())
    }

    /// Says that the user was told of `kept`, so no later sweep lists it. Without this it is
    /// listed each time, as a message that was lost cannot be made up for. A leftover that a later
    /// sweep may still remove stays recorded.
    pub fn told(&self, kept: &KeptTemp) {
        match kept.why {
            KeptWhy::Finished | KeptWhy::OtherOwner => {}
            KeptWhy::Failed(_) => return,
        }
        let Some(file) = lock_record(&kept.record, &File::try_lock) else {
            return;
        };
        let same = read_record(&file).is_some_and(
            |content| matches!(content, Content::Temp { path, .. } if path == kept.path),
        );
        if same {
            let _ = fs::remove_file(&kept.record);
        }
        let _ = file.unlock();
    }

    fn sweep_with(&self, system: &System<'_>) -> Swept {
        let mut swept = Swept::default();
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let stem = name.to_str().and_then(|n| n.strip_suffix(SUFFIX));
            if stem.is_some_and(is_random) {
                sweep_one(&entry.path(), system, &mut swept);
            }
        }
        swept
    }

    /// Makes a temporary file in `folder` with `open`, each name recorded before its file is
    /// there. None when no name can be recorded or no file made under one, and then nothing is
    /// left of either.
    pub(crate) fn make_in(
        &self,
        folder: &Path,
        open: impl Fn(&Path) -> io::Result<File>,
    ) -> Option<Temp> {
        let real = fs::canonicalize(folder).ok()?;
        // Only the canonical form lets Windows rename a file whose path is long.
        let at = if cfg!(windows) { &real } else { folder };
        let mut builder = tempfile::Builder::new();
        builder.prefix(PREFIX).rand_bytes(RANDOM);
        let mut record = None;
        let tmp = builder.make_in(at, |path| {
            let name = path.file_name().unwrap_or_default();
            let Some(noted) = self.record(&real.join(name), &File::try_lock) else {
                return Err(io::ErrorKind::Other.into());
            };
            match open(path) {
                Ok(file) => {
                    record = Some(noted);
                    Ok(file)
                }
                // What is at the path now may be somebody else's file.
                Err(e) => {
                    noted.discard();
                    Err(e)
                }
            }
        });
        Some(Temp::new(tmp.ok()?, record))
    }

    /// A locked record on the disk for `temp`, a canonical path where nothing is yet.
    fn record(&self, temp: &Path, lock: Lock<'_>) -> Option<Record> {
        let text = record_text(temp)?;
        let mut dir = DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.create(&self.dir).ok()?;

        let record = self.claim(lock)?;
        // The record has to outlive a power cut that the temporary file outlives.
        let written = (&record.file)
            .write_all(&text)
            .and_then(|()| record.file.sync_all())
            .and_then(|()| sync_folder(&self.dir));
        if written.is_err() {
            record.discard();
            return None;
        }
        Some(record)
    }

    /// A new, empty record that this process holds locked.
    fn claim(&self, lock: Lock<'_>) -> Option<Record> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("").suffix(SUFFIX).rand_bytes(RANDOM);
        builder.disable_cleanup(true);
        // A sweep may look at the new file before it is locked, or have removed it already.
        for _ in 0..8 {
            let made = builder.make_in(&self.dir, |path| {
                let mut options = OpenOptions::new();
                options.read(true).write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                options.open(path)
            });
            let (file, path) = made.ok()?.into_parts();
            let record = Record {
                file,
                path: path.to_path_buf(),
            };
            match lock(&record.file) {
                Ok(()) if is_at(&record.file, &record.path) => return Some(record),
                Ok(()) | Err(TryLockError::WouldBlock) => record.discard(),
                Err(TryLockError::Error(_)) => {
                    record.discard();
                    return None;
                }
            }
        }
        None
    }
}

/// A landing's temporary file and its record. Dropped, it removes the file. The record goes only
/// when the file was moved or deleted here and its old name is gone: one that is merely not found
/// may be on a disk that is unplugged, so its record is left for a sweep.
#[derive(Debug)]
pub(crate) struct Temp {
    file: File,
    /// None once the file has moved.
    path: Option<TempPath>,
    /// Whether there was a record at first, which is given up when it cannot be marked.
    recorded: bool,
    record: Option<Record>,
}

impl Temp {
    pub(crate) fn new(tmp: NamedTempFile, record: Option<Record>) -> Self {
        let (file, path) = tmp.into_parts();
        Self {
            file,
            path: Some(path),
            recorded: record.is_some(),
            record,
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or(Path::new(""))
    }

    /// Syncs what was written.
    pub(crate) fn sync(&self) -> io::Result<()> {
        step(Step::TempSync, self.path())?;
        self.file.sync_all()
    }

    /// Syncs what was written and marks the file as complete, so that no sweep removes it even if
    /// a power cut undoes what follows. Without the mark the record would have to go.
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        self.sync()?;
        if let Some(record) = self.record.take() {
            if record.mark().is_ok() {
                self.record = Some(record);
            } else {
                record.discard();
            }
        }
        Ok(())
    }

    /// Renames the file to `to`, over a file there only if `replace` says so. On an error the
    /// file is removed.
    pub(crate) fn persist(mut self, to: &Path, replace: bool) -> io::Result<()> {
        let Some(path) = self.path.take() else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let old = path.to_path_buf();
        let _ = step(Step::Rename, to);
        let moved = if replace {
            path.persist(to)
        } else {
            path.persist_noclobber(to)
        };
        match moved {
            Ok(()) => {
                if self.recorded {
                    // Before the record goes: a power cut that undoes the rename would leave the
                    // finished file under its hidden name with nothing to tell the user of it. The
                    // file has landed, so a failure is no error.
                    let _ = sync_folder(folder_of(to));
                }
                if let Some(record) = self.record.take() {
                    // Some disks move a file by a second name, and the first may stay.
                    let gone = fs::symlink_metadata(&old);
                    if gone.is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                        record.release();
                    }
                }
                Ok(())
            }
            Err(e) => {
                self.path = Some(e.path);
                Err(e.error)
            }
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let deleted = self.path.take().is_some_and(|path| path.close().is_ok());
        if deleted && let Some(record) = self.record.take() {
            record.release();
        }
    }
}

/// The record of one temporary file, locked while this value lives and left for a sweep when it is
/// dropped.
#[derive(Debug)]
pub(crate) struct Record {
    file: File,
    path: PathBuf,
}

impl Record {
    /// Says on the disk that the file is complete.
    fn mark(&self) -> io::Result<()> {
        step(Step::Mark, &self.path)?;
        let mut file = &self.file;
        file.seek(SeekFrom::Start(HEAD.len() as u64))?;
        file.write_all(&[FINISHED])?;
        step(Step::MarkSync, &self.path)?;
        file.sync_data()
    }

    /// Removes the record, as its file is known to be gone.
    fn release(self) {
        let _ = step(Step::Release, &self.path);
        let _ = fs::remove_file(&self.path);
    }

    /// Gives the record up because it must not lead a sweep to its file.
    fn discard(self) {
        // Emptied first, so it names nothing even if it cannot be removed or comes back.
        let _ = self.file.set_len(0).and_then(|()| self.file.sync_data());
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        // By hand, since a program being started at this moment has a copy of the handle until
        // it runs, and a record that is left would look in use.
        let _ = self.file.unlock();
    }
}

/// Removes the leftover the record at `path` names, and the record, if every rule allows it.
fn sweep_one(path: &Path, system: &System<'_>, swept: &mut Swept) {
    // The lock is held until the record is gone, so no other sweep acts on it too.
    let Some(file) = lock_record(path, system.lock) else {
        return;
    };
    if is_done(path, &file, system, swept) {
        let _ = fs::remove_file(path);
    }
    let _ = file.unlock();
}

/// Opens and locks the record at `path`; none when it is in use or not certainly a record.
fn lock_record(path: &Path, lock: Lock<'_>) -> Option<File> {
    // lstat first, so a link or a pipe is not even opened.
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let file = open_record(path).ok()?;
    // A disk without locks cannot say what is in use, so everything there is kept.
    lock(&file).ok()?;
    // A record that was given up meanwhile may name somebody else's file.
    is_at(&file, path).then_some(file)
}

/// Reads a record from its start; none when it cannot be read.
fn read_record(file: &File) -> Option<Content> {
    let mut text = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut text).ok()?;
    Some(content(&text))
}

/// What a record says.
enum Content {
    /// It was cut off before it was whole, so no temporary file was made.
    HalfMade,
    /// Another version wrote it, or something else did.
    Unknown,
    /// It names this file.
    Temp { path: PathBuf, finished: bool },
}

/// Whether the locked record `file` has served, after removing the leftover it names.
fn is_done(path: &Path, file: &File, system: &System<'_>, swept: &mut Swept) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    // A time that cannot be read or lies ahead says nothing, so the record is not old.
    let written = meta.modified().ok();
    let age = written.and_then(|t| system.now.duration_since(t).ok());
    let waited = |least| age.is_some_and(|age| age >= least);
    let Some(content) = read_record(file) else {
        return false;
    };
    match content {
        Content::HalfMade => waited(HALF_MADE),
        Content::Unknown => waited(GIVEN_UP),
        Content::Temp {
            path: temp,
            finished,
        } => {
            let owner = (system.owner)(path, &meta);
            let (why, done) = match remove_temp(&temp, finished, owner, system) {
                Outcome::Removed => {
                    swept.removed += 1;
                    return true;
                }
                Outcome::Kept => return waited(GIVEN_UP),
                // These wait for the user to know, however long that takes.
                Outcome::Finished => (KeptWhy::Finished, false),
                Outcome::OtherOwner => (KeptWhy::OtherOwner, false),
                Outcome::Failed(e) => (KeptWhy::Failed(e), waited(GIVEN_UP)),
            };
            swept.kept.push(KeptTemp {
                path: temp,
                why,
                record: path.to_owned(),
            });
            done
        }
    }
}

/// What became of a leftover.
enum Outcome {
    Removed,
    /// A rule keeps it, or it is out of reach.
    Kept,
    /// It is complete, and it is not known to be a spare name of our own file.
    Finished,
    /// It was cut off and belongs to another user.
    OtherOwner,
    /// It could not be looked at or removed.
    Failed(io::Error),
}

/// Removes the leftover at `temp` if every rule allows it.
fn remove_temp(temp: &Path, finished: bool, owner: u32, system: &System<'_>) -> Outcome {
    let (Some(folder), Some(name)) = (temp.parent(), temp.file_name()) else {
        return Outcome::Kept;
    };
    if !is_temp_name(name) {
        return Outcome::Kept;
    }
    // The folder must still be the real one that was recorded, with no link on the way. This
    // refuses a relative path too.
    if !fs::canonicalize(folder).is_ok_and(|real| real.join(name).as_os_str() == temp.as_os_str()) {
        return Outcome::Kept;
    }
    let outcome = fs::symlink_metadata(temp).and_then(|meta| {
        if !meta.is_file() {
            return Ok(Outcome::Kept);
        }
        let ours = (system.owner)(temp, &meta) == owner;
        // Of a complete file only a spare name of our own may go, never the last one.
        if finished && !(ours && has_other_name(&meta)) {
            return Ok(Outcome::Finished);
        }
        if !ours {
            return Ok(Outcome::OtherOwner);
        }
        (system.remove)(temp).map(|()| Outcome::Removed)
    });
    outcome.unwrap_or_else(|e| {
        if is_out_of_reach(&e) {
            Outcome::Kept
        } else {
            Outcome::Failed(e)
        }
    })
}

/// Whether a file is known to have more names than the one it was found by.
#[cfg(unix)]
fn has_other_name(meta: &Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) > 1
}

// std tells no link count here.
#[cfg(not(unix))]
fn has_other_name(_: &Metadata) -> bool {
    false
}

/// Whether `e` means that the file is gone or only in use, which is nothing to tell the user.
fn is_out_of_reach(e: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION: another program has the file open.
    let shared = cfg!(windows) && e.raw_os_error() == Some(32);
    let kinds = [
        io::ErrorKind::NotFound,
        io::ErrorKind::NotADirectory,
        io::ErrorKind::ResourceBusy,
    ];
    shared || kinds.contains(&e.kind())
}

/// Whether `name` is, as a whole, one a landing gives its temporary file.
fn is_temp_name(name: &OsStr) -> bool {
    let random = name.to_str().and_then(|n| n.strip_prefix(PREFIX));
    random.is_some_and(is_random)
}

fn is_random(text: &str) -> bool {
    text.len() == RANDOM && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The whole record for `temp`; none when it could not be read back.
fn record_text(temp: &Path) -> Option<Vec<u8>> {
    #[cfg(unix)]
    let path = std::os::unix::ffi::OsStrExt::as_bytes(temp.as_os_str());
    #[cfg(not(unix))]
    let path = temp.to_str()?.as_bytes();
    let text = [HEAD, &[WRITING], b"\n", path, b"\n"].concat();
    (text.len() as u64 <= MAX_RECORD).then_some(text)
}

/// Reads a record's text back. A path may itself have line breaks, so only the last one ends it.
fn content(text: &[u8]) -> Content {
    if text.len() as u64 > MAX_RECORD {
        return Content::Unknown;
    }
    let (state, path) = match text.strip_prefix(HEAD) {
        Some([state, b'\n', path @ .., b'\n']) => (*state, path),
        Some([] | [_] | [_, b'\n', ..]) => return Content::HalfMade,
        None if !text.contains(&b'\n') => return Content::HalfMade,
        Some(_) | None => return Content::Unknown,
    };
    #[cfg(unix)]
    let path = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path);
    #[cfg(not(unix))]
    let Ok(path) = std::str::from_utf8(path) else {
        return Content::Unknown;
    };
    Content::Temp {
        path: path.into(),
        finished: state != WRITING,
    }
}

/// Opens a record for a sweep. Never follows a link, nor waits for a pipe that took its place. For
/// writing too, as a lock on a network disk needs that.
fn open_record(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    options.open(path)
}

/// Syncs a folder's entries to the disk. Windows opens no folder as a file, so it does nothing
/// there.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps, unused_variables))]
fn sync_folder(dir: &Path) -> io::Result<()> {
    step(Step::FolderSync, dir)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn owner(_: &Path, meta: &Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::uid(meta)
}

// std tells no owner here, so every file has the same one.
#[cfg(not(unix))]
fn owner(_: &Path, _: &Metadata) -> u32 {
    0
}

/// Whether `path` still names `file` itself.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |m: Metadata| (m.dev(), m.ino());
    let now = fs::symlink_metadata(path).map(id).ok();
    now.is_some() && now == file.metadata().map(id).ok()
}

#[cfg(not(unix))]
fn is_at(_: &File, path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

#[cfg(test)]
mod tests;
