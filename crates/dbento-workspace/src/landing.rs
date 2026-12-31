//! The one way Dbento replaces a file at a chosen path: check it, write beside it, check again,
//! rename.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::file_look;
use crate::temp_records::{PREFIX, RANDOM, Record, TempRecords};

/// Which existing files a [`Landing`] may replace. A database file never is, whatever this says.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// None: the file must be new.
    Nothing,
    /// Any but a read-only one.
    Writable,
    /// Read-only ones too, though Windows itself may refuse to replace one.
    Anything,
}

/// Why a file was not replaced. The text names the file without its folder.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum LandError {
    /// The file is a database.
    #[error("{} is a database file; choose another name", name(path))]
    Database {
        /// The path as given.
        path: PathBuf,
    },
    /// The file is empty and has a database's extension, so it may be a database just made.
    #[error(
        "{} is empty and may be a new database; choose another name",
        name(path)
    )]
    EmptyDatabase {
        /// The path as given.
        path: PathBuf,
    },
    /// A database's working file sits beside the file, so it may be a database in use.
    #[error(
        "{} has a database's working file beside it ({sidecar}) and may be in use; choose another \
         name",
        name(path)
    )]
    InUse {
        /// The path as given.
        path: PathBuf,
        /// The working file's name.
        sidecar: String,
    },
    /// The name is that of a database's working file.
    #[error(
        "{} belongs to the database {database}; choose another name",
        name(path)
    )]
    DatabasePart {
        /// The path as given.
        path: PathBuf,
        /// The database's file name.
        database: String,
    },
    /// The path is a folder, a pipe or a device.
    #[error("{} is not a regular file; choose another name", name(path))]
    NotAFile {
        /// The path as given.
        path: PathBuf,
    },
    /// The path is a link to nothing.
    #[error(
        "{} is a link to a file that does not exist; choose another name, or delete the link first",
        name(path)
    )]
    BrokenLink {
        /// The path as given.
        path: PathBuf,
    },
    /// The file is read-only and [`Over::Writable`] was asked for.
    #[error(
        "{} is read-only; choose another name, or make it writable first",
        name(path)
    )]
    ReadOnly {
        /// The path as given.
        path: PathBuf,
    },
    /// The file exists and [`Over::Nothing`] was asked for.
    #[error(
        "{} already exists; choose another name, or delete it first",
        name(path)
    )]
    Exists {
        /// The path as given.
        path: PathBuf,
    },
    /// The file could not be looked at, so it may be a database.
    #[error(
        "{} could not be checked for a database, so nothing was written to it: {source}",
        name(path)
    )]
    Unchecked {
        /// The path as given.
        path: PathBuf,
        /// The operating system's error.
        source: io::Error,
    },
    /// The path names a folder, by a slash or dots at its end, and none is there.
    #[error(
        "{}/ names a folder; leave out the slash, or add a file name",
        name(path)
    )]
    FolderName {
        /// The path as given.
        path: PathBuf,
    },
    /// The folder does not exist.
    #[error(
        "the folder `{}` does not exist; create it first, or choose another",
        folder.display()
    )]
    NoFolder {
        /// The folder.
        folder: PathBuf,
    },
    /// No file can be made in the folder.
    #[error("no file can be created in {}, so choose another folder: {source}", folder.display())]
    Folder {
        /// The folder.
        folder: PathBuf,
        /// The operating system's error.
        source: io::Error,
    },
    /// Another file system error.
    #[error("cannot write {}: {source}", name(path))]
    Io {
        /// The path as given.
        path: PathBuf,
        /// The operating system's error.
        source: io::Error,
    },
}

/// What to add to the text of `e`, a failed write or rename: on Windows, a file another program
/// holds open cannot be replaced. Empty when that is not why.
pub fn busy_hint(e: &io::Error) -> &'static str {
    let busy = e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32);
    if cfg!(windows) && busy {
        "; close it in other programs"
    } else {
        ""
    }
}

/// The file name `path` is shown by; the whole path when it has none.
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// A new file on its way to a chosen path. It is written as a temporary file beside the target
/// and [`land`](Self::land) renames it over; dropped before that, it is deleted and the target
/// stays as it was.
///
/// A database file or its working file is never replaced, open or not: whether another program
/// has it open cannot be seen from outside. Only a rename that follows the last check at once is
/// left to chance. Every call may block on the file system.
#[derive(Debug)]
pub struct Landing {
    given: PathBuf,
    over: Over,
    follow: bool,
    #[cfg_attr(not(unix), allow(dead_code))]
    private: bool,
    folder: PathBuf,
    tmp: NamedTempFile,
    /// Below `tmp`, so it is dropped after the temporary file is gone.
    _record: Option<Record>,
}

impl Landing {
    /// Checks `dest` and makes the temporary file. A link at `dest` stays and the file it leads
    /// to is replaced. The new file keeps the old one's mode, owner and group as far as the
    /// system allows; a `private` one is owner-only instead.
    pub fn begin(dest: &Path, over: Over, private: bool) -> Result<Landing, LandError> {
        Self::start(dest, over, true, private, None)
    }

    /// Like [`begin`](Self::begin), and with `records` it notes the temporary file there before
    /// making it, so a sweep can remove what a run that is cut off leaves. A note that cannot be
    /// made is left out: Dbento's own folder is no reason to refuse the user's file.
    pub fn begin_recorded(
        dest: &Path,
        over: Over,
        private: bool,
        records: Option<&TempRecords>,
    ) -> Result<Landing, LandError> {
        Self::start(dest, over, true, private, records)
    }

    /// Like [`begin`](Self::begin), but a link at `dest` is itself replaced, dangling or not,
    /// and the file it leads to is neither looked at nor changed.
    pub fn begin_unfollowed(dest: &Path, over: Over) -> Result<Landing, LandError> {
        Self::start(dest, over, false, false, None)
    }

    fn start(
        dest: &Path,
        over: Over,
        follow: bool,
        private: bool,
        records: Option<&TempRecords>,
    ) -> Result<Landing, LandError> {
        let (landing, target) = Self::prepare(dest, over, follow, private, records)?;
        // Before the first byte, so what is written is never more readable than the old file.
        landing.keep_attributes(&target)?;
        Ok(landing)
    }

    /// The landing and what it replaces, before the temporary file has the old one's attributes.
    fn prepare(
        dest: &Path,
        over: Over,
        follow: bool,
        private: bool,
        records: Option<&TempRecords>,
    ) -> Result<(Landing, Target), LandError> {
        let target = check(dest, over, follow)?;
        let folder = folder_of(&target.path).to_owned();
        // Whoever opens the file while it is still open to all could read every later byte, so
        // one that takes over an old file's mode starts closed.
        let closed = private || target.old.is_some();
        let (tmp, record) = temp_in(&folder, closed, records).map_err(|e| {
            let folder = folder.clone();
            if e.kind() == io::ErrorKind::NotFound {
                return LandError::NoFolder { folder };
            }
            let source = without_path(e);
            LandError::Folder { folder, source }
        })?;
        let landing = Landing {
            given: dest.to_owned(),
            over,
            follow,
            private,
            folder,
            tmp,
            _record: record,
        };
        Ok((landing, target))
    }

    /// The temporary file, to write to.
    pub fn file(&self) -> &File {
        self.tmp.as_file()
    }

    /// The folder of the real target, for scratch files.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The temporary file's path, for a cleanup when the process ends early.
    pub fn temp_path(&self) -> &Path {
        self.tmp.path()
    }

    /// Checks the target again and moves it to `aside`, a free path on the same disk. From then on
    /// the target has to be free: [`land`](Self::land) gives `Exists` when something is there. The
    /// new file still keeps the old one's mode, owner and group. Returns whether there was a file
    /// to move. Only for a landing that does not follow a link.
    pub fn move_aside(&mut self, aside: &Path) -> Result<bool, LandError> {
        let io = |source| LandError::Io {
            path: self.given.clone(),
            source,
        };
        // A sync can take long, so it comes before the check.
        self.tmp.as_file().sync_all().map_err(io)?;
        let target = check(&self.given, self.over, self.follow)?;
        self.keep_attributes(&target)?;
        let moved = match fs::rename(&target.path, aside) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            moved => moved.map(|()| true).map_err(io)?,
        };
        self.over = Over::Nothing;
        Ok(moved)
    }

    /// Syncs the file, checks the target again and renames the file over it. On an error the
    /// target is untouched and the temporary file is gone.
    pub fn land(self) -> Result<(), LandError> {
        let dest = self.given.clone();
        self.land_at(&dest)
    }

    /// Like [`land`](Self::land), at another name in the same folder, which gets the same checks.
    pub fn land_at(self, dest: &Path) -> Result<(), LandError> {
        let io = |source| LandError::Io {
            path: dest.to_owned(),
            source,
        };
        // A sync can take long, so it comes before the check, not between it and the rename.
        self.tmp.as_file().sync_all().map_err(io)?;
        let target = check(dest, self.over, self.follow)?;
        self.keep_attributes(&target)?;
        let landed = match self.over {
            Over::Nothing => self.tmp.persist_noclobber(&target.path),
            Over::Writable | Over::Anything => self.tmp.persist(&target.path),
        };
        landed.map(drop).map_err(|e| {
            if self.over == Over::Nothing && e.error.kind() == io::ErrorKind::AlreadyExists {
                let path = dest.to_owned();
                LandError::Exists { path }
            } else {
                io(e.error)
            }
        })
    }

    /// Gives the temporary file the owner, group and mode of the file it will replace.
    #[cfg(unix)]
    fn keep_attributes(&self, target: &Target) -> Result<(), LandError> {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown};
        let Some(old) = target.old.as_ref().filter(|_| !self.private) else {
            return Ok(());
        };
        let file = self.tmp.as_file();
        let keep = || {
            let new = file.metadata()?;
            let same = (new.uid(), new.gid()) == (old.uid(), old.gid());
            // Only root may give a file away, but its owner may pick any group they are in.
            let group_kept = same
                || fchown(file, Some(old.uid()), Some(old.gid())).is_ok()
                || new.gid() == old.gid()
                || fchown(file, None, Some(old.gid())).is_ok();
            let mode = mode_to_keep(old.mode(), group_kept);
            file.set_permissions(std::fs::Permissions::from_mode(mode))
        };
        keep().map_err(|source| LandError::Io {
            path: self.given.clone(),
            source,
        })
    }

    #[cfg(not(unix))]
    #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
    fn keep_attributes(&self, _target: &Target) -> Result<(), LandError> {
        Ok(())
    }
}

/// The rights in `mode` a new file takes over. When it is in another group than the old one, that
/// group gets no more than everyone has.
#[cfg(unix)]
fn mode_to_keep(mode: u32, group_kept: bool) -> u32 {
    let everyone = mode & 0o007;
    let group = if group_kept { 0o070 } else { everyone << 3 };
    mode & (0o707 | group)
}

/// Whether the file at `path`, a link followed, may be deleted: an error when it is a database
/// or a database's working file, is no regular file, or cannot be looked at. The error's text is
/// about writing the file, so a caller that deletes says it in its own words.
pub fn refuse_database(path: &Path) -> Result<(), LandError> {
    check(path, Over::Anything, true).map(drop)
}

/// What a landing replaces, once checked.
struct Target {
    /// The path to rename over.
    path: PathBuf,
    /// The regular file there now.
    #[cfg_attr(not(unix), allow(dead_code))]
    old: Option<Metadata>,
}

/// Endings SQLite and DuckDB give the files they keep beside a database.
const SIDECARS: [&str; 4] = ["-wal", "-shm", "-journal", ".wal"];

/// Extensions under which an empty file is taken as a new database.
const DATABASE_EXTENSIONS: [&str; 5] = ["db", "db3", "sqlite", "sqlite3", "duckdb"];

/// The checks of [`Landing`], which make and change nothing.
fn check(dest: &Path, over: Over, follow: bool) -> Result<Target, LandError> {
    let given = || dest.to_owned();
    let io = |source| LandError::Io {
        path: given(),
        source,
    };
    // Nothing can be renamed to such a name, which would show only after the work is done.
    if names_a_folder(dest) && !dest.is_dir() {
        return Err(LandError::FolderName { path: given() });
    }
    let entry = existing(fs::symlink_metadata(dest)).map_err(io)?;
    let linked = entry.as_ref().is_some_and(Metadata::is_symlink);
    let mut target = Target {
        path: given(),
        old: None,
    };
    if linked && follow {
        let old = existing(fs::metadata(dest)).map_err(io)?;
        target.old = Some(old.ok_or_else(|| LandError::BrokenLink { path: given() })?);
    } else if !linked {
        target.old = entry;
    }
    // The kind comes first: nothing below may open a pipe or a device, and a link to a pipe
    // has no real path to resolve.
    if target.old.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(LandError::NotAFile { path: given() });
    }
    if linked && follow {
        // From here on only the real path counts: the link may lead elsewhere at any time.
        target.path = fs::canonicalize(dest).map_err(io)?;
        target.old = Some(fs::metadata(&target.path).map_err(io)?);
    }

    let mut paths = vec![dest];
    if target.path != dest {
        paths.push(&target.path);
    }
    if let Some(old) = &target.old {
        not_a_database(dest, &target.path, &paths, old)?;
    }
    for path in paths {
        not_a_sidecar(dest, path)?;
    }

    match over {
        Over::Writable
            if target
                .old
                .as_ref()
                .is_some_and(|m| m.permissions().readonly()) =>
        {
            Err(LandError::ReadOnly { path: given() })
        }
        Over::Nothing if target.old.is_some() || linked => Err(LandError::Exists { path: given() }),
        Over::Nothing | Over::Writable | Over::Anything => Ok(target),
    }
}

/// Refuses `dest`, whose existing file is at `real` and has the names `paths`, when it is a
/// database: by its header, by a working file beside it, or as an empty file with a database's
/// extension.
fn not_a_database(
    dest: &Path,
    real: &Path,
    paths: &[&Path],
    old: &Metadata,
) -> Result<(), LandError> {
    let path = || dest.to_owned();
    match file_look::header(real) {
        Ok(None) => {}
        Ok(Some(_)) => return Err(LandError::Database { path: path() }),
        Err(source) => {
            return Err(LandError::Unchecked {
                path: path(),
                source,
            });
        }
    }
    // A database under creation is empty until its first commit; the rest is in its journal.
    let mut sidecars = paths
        .iter()
        .flat_map(|p| SIDECARS.iter().map(|end| beside(p, end)));
    if let Some(sidecar) = sidecars.find(|p| is_no_folder(p)) {
        return Err(LandError::InUse {
            path: path(),
            sidecar: name(&sidecar),
        });
    }
    if old.len() == 0 && paths.iter().any(|p| has_database_extension(p)) {
        return Err(LandError::EmptyDatabase { path: path() });
    }
    Ok(())
}

/// Refuses `path`, one of the names of `dest`, when it is a working file's name and the database
/// it would belong to is there, even if the working file is not.
fn not_a_sidecar(dest: &Path, path: &Path) -> Result<(), LandError> {
    for base in SIDECARS.iter().filter_map(|end| base_of(path, end)) {
        // The file that could not be read is the base, so the reason names it.
        let unchecked = |e: io::Error| {
            let base = name(&base);
            let why = format!("{base}, the database it may belong to, cannot be read: {e}");
            LandError::Unchecked {
                path: dest.to_owned(),
                source: io::Error::new(e.kind(), why),
            }
        };
        let Some(meta) = existing(fs::metadata(&base)).map_err(unchecked)? else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let is_database = if meta.len() == 0 {
            has_database_extension(&base) || is_no_folder(path)
        } else {
            file_look::header(&base).map_err(unchecked)?.is_some()
        };
        if is_database {
            return Err(LandError::DatabasePart {
                path: dest.to_owned(),
                database: name(&base),
            });
        }
    }
    Ok(())
}

/// `None` for a path where nothing is.
fn existing(meta: io::Result<Metadata>) -> io::Result<Option<Metadata>> {
    match meta {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether `path` ends in a separator, `.` or `..`, which `Path` itself hides.
fn names_a_folder(path: &Path) -> bool {
    let whole = path.as_os_str().as_encoded_bytes();
    let last = whole
        .rsplit(|&b| std::path::is_separator(char::from(b)))
        .next();
    matches!(last, Some(b"" | b"." | b".."))
}

/// Whether something other than a folder is at `path`.
fn is_no_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir())
}

fn has_database_extension(path: &Path) -> bool {
    let is = |ext: &OsStr| {
        DATABASE_EXTENSIONS
            .iter()
            .any(|d| ext.eq_ignore_ascii_case(d))
    };
    path.extension().is_some_and(is)
}

/// `path` with `end` after its name.
fn beside(path: &Path, end: &str) -> PathBuf {
    let mut whole = path.as_os_str().to_owned();
    whole.push(end);
    whole.into()
}

/// The path whose working file ending in `end` is `path`, in any case, as some file systems
/// ignore it.
fn base_of(path: &Path, end: &str) -> Option<PathBuf> {
    let name = path.file_name()?;
    let cut = name.len().checked_sub(end.len()).filter(|&cut| cut > 0)?;
    let (base, tail) = name.as_encoded_bytes().split_at(cut);
    if !tail.eq_ignore_ascii_case(end.as_bytes()) {
        return None;
    }
    #[cfg(unix)]
    let base = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(base);
    // A name that is not Unicode cannot be cut here, and no engine opens a database by one.
    #[cfg(not(unix))]
    let base = std::str::from_utf8(base).ok()?;
    Some(path.with_file_name(base))
}

/// The folder `path` is in, `.` for a bare name.
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// A temporary file in `folder`, open to others as far as the umask lets a new file be, or only
/// to its owner when `closed`, and its record when there is one.
fn temp_in(
    folder: &Path,
    closed: bool,
    records: Option<&TempRecords>,
) -> io::Result<(NamedTempFile, Option<Record>)> {
    let mode = if closed { 0o600 } else { 0o666 };
    let mut builder = tempfile::Builder::new();
    builder.prefix(PREFIX).rand_bytes(RANDOM);
    if let Some(records) = records {
        return records.make_in(&builder, folder, |path| open_new(path, mode));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    Ok((builder.tempfile_in(folder)?, None))
}

/// Makes the file at `path` just as `tempfile` does.
fn open_new(path: &Path, mode: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    // Off Unix there is no mode to set: the file takes its folder's access list.
    #[cfg(not(unix))]
    let _ = mode;
    // FILE_ATTRIBUTE_TEMPORARY, which `tempfile` takes off again when the file lands.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x100);
    options.open(path)
}

/// `e` without the temporary file's random path, which means nothing to the user.
fn without_path(e: io::Error) -> io::Error {
    use io::ErrorKind::{
        NotADirectory, PermissionDenied, QuotaExceeded, ReadOnlyFilesystem, StorageFull,
    };
    let plain = [
        NotADirectory,
        PermissionDenied,
        QuotaExceeded,
        ReadOnlyFilesystem,
        StorageFull,
    ];
    if plain.contains(&e.kind()) {
        e.kind().into()
    } else {
        e
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn a_group_that_is_lost_never_leaves_its_rights_to_another() {
        for (had, kept, lost) in [
            (0o660, 0o660, 0o600),
            (0o640, 0o640, 0o600),
            (0o664, 0o664, 0o644),
            (0o604, 0o604, 0o604),
            (0o4755, 0o755, 0o755),
        ] {
            assert_eq!(mode_to_keep(had, true), kept, "{had:o}, group kept");
            assert_eq!(mode_to_keep(had, false), lost, "{had:o}, group lost");
        }
    }

    #[test]
    fn a_temporary_file_over_an_old_one_is_never_open_to_others() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a.csv");
        fs::write(&dest, "old").unwrap();
        let (landing, _) = Landing::prepare(&dest, Over::Writable, true, false, None).unwrap();
        let mode = landing.file().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "before it has the old one's mode");
    }

    #[test]
    fn the_file_that_would_be_replaced_is_the_one_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let (dest, real) = (dir.path().join("link.csv"), dir.path().join("real.csv"));
        // As when the link led to the database and leads to a plain file by now.
        fs::write(&dest, "plain").unwrap();
        fs::write(&real, b"SQLite format 3\0pages").unwrap();
        let old = fs::metadata(&real).unwrap();
        let checked = not_a_database(&dest, &real, &[&dest, &real], &old);
        assert!(
            matches!(checked, Err(LandError::Database { .. })),
            "{checked:?}"
        );
    }
}
