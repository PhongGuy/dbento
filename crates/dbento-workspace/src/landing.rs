//! The one way Dbento replaces a file at a chosen path: check it, write beside it, check again,
//! rename.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::file_look;

/// Which existing files a [`Landing`] may replace. A database file never is, whatever this says.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// None: the file must be new.
    Nothing,
    /// Any but a read-only one.
    Writable,
    /// Read-only ones too.
    Anything,
}

/// Why a file was not replaced. The text names the file without its folder.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum LandError {
    /// The file is a database.
    #[error(
        "{} is a database file; choose another name, or delete it first",
        name(path)
    )]
    Database {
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
}

impl Landing {
    /// Checks `dest` and makes the temporary file. A link at `dest` stays and the file it leads
    /// to is replaced. The new file keeps the old one's mode, owner and group as far as the
    /// system allows; a `private` one is owner-only instead.
    pub fn begin(dest: &Path, over: Over, private: bool) -> Result<Landing, LandError> {
        Self::start(dest, over, true, private)
    }

    /// Like [`begin`](Self::begin), but a link at `dest` is itself replaced, dangling or not,
    /// and the file it leads to is neither looked at nor changed.
    pub fn begin_unfollowed(dest: &Path, over: Over) -> Result<Landing, LandError> {
        Self::start(dest, over, false, false)
    }

    fn start(dest: &Path, over: Over, follow: bool, private: bool) -> Result<Landing, LandError> {
        let target = check(dest, over, follow)?;
        let folder = folder_of(&target.path).to_owned();
        let tmp = temp_in(&folder, private).map_err(|e| LandError::Folder {
            folder: folder.clone(),
            source: without_path(e),
        })?;
        let landing = Landing {
            given: dest.to_owned(),
            over,
            follow,
            private,
            folder,
            tmp,
        };
        // Before the first byte, so a long write is never more readable than the file it replaces.
        landing.keep_attributes(&target)?;
        Ok(landing)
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
            let mut mode = old.mode() & 0o777;
            let same = (new.uid(), new.gid()) == (old.uid(), old.gid());
            // Only root may give a file away, but its owner may pick any group they are in. A
            // group that cannot be kept must not leave its rights to another one.
            if !same
                && fchown(file, Some(old.uid()), Some(old.gid())).is_err()
                && new.gid() != old.gid()
                && fchown(file, None, Some(old.gid())).is_err()
            {
                mode = without_group(mode);
            }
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

/// `mode` with the group's rights cut to those everyone has.
#[cfg(unix)]
fn without_group(mode: u32) -> u32 {
    let everyone = mode & 0o007;
    mode & (0o707 | everyone << 3)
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
        target.path = fs::canonicalize(dest).map_err(io)?;
    }

    let mut paths = vec![dest];
    if target.path != dest {
        paths.push(&target.path);
    }
    if let Some(old) = &target.old {
        not_a_database(dest, &paths, old)?;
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

/// Refuses the existing file `dest`, reached by each of `paths`, when it is a database: by its
/// header, by a working file beside it, or as an empty file with a database's extension.
fn not_a_database(dest: &Path, paths: &[&Path], old: &Metadata) -> Result<(), LandError> {
    let database = || LandError::Database {
        path: dest.to_owned(),
    };
    let header = file_look::header(dest).map_err(|source| LandError::Unchecked {
        path: dest.to_owned(),
        source,
    })?;
    if header.is_some() {
        return Err(database());
    }
    // A database under creation is empty until its first commit; the rest is in its journal.
    for path in paths {
        if let Some(sidecar) = SIDECARS
            .iter()
            .map(|end| beside(path, end))
            .find(|p| exists(p))
        {
            return Err(LandError::InUse {
                path: dest.to_owned(),
                sidecar: name(&sidecar),
            });
        }
    }
    if old.len() == 0 && paths.iter().any(|p| has_database_extension(p)) {
        return Err(database());
    }
    Ok(())
}

/// Refuses `path`, one of the names of `dest`, when it is a working file's name and the database
/// it would belong to is there, even if the working file is not.
fn not_a_sidecar(dest: &Path, path: &Path) -> Result<(), LandError> {
    let unchecked = |source| LandError::Unchecked {
        path: dest.to_owned(),
        source,
    };
    for base in SIDECARS.iter().filter_map(|end| base_of(path, end)) {
        let Some(meta) = existing(fs::metadata(&base)).map_err(unchecked)? else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let is_database = if meta.len() == 0 {
            has_database_extension(&base) || exists(path)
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

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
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

/// A temporary file in `folder`, readable as the umask lets a new file be unless `private`.
fn temp_in(folder: &Path, private: bool) -> io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    // The export folder's sweep and quota know a leftover by this prefix.
    builder.prefix(".dbento-export-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if private { 0o600 } else { 0o666 };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    // Off Unix there is no mode to set: the file takes its folder's access list.
    #[cfg(not(unix))]
    let _ = private;
    builder.tempfile_in(folder)
}

/// `e` without the temporary file's random path, which means nothing to the user.
fn without_path(e: io::Error) -> io::Error {
    use io::ErrorKind::{
        NotADirectory, NotFound, PermissionDenied, QuotaExceeded, ReadOnlyFilesystem, StorageFull,
    };
    let plain = [
        NotADirectory,
        NotFound,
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
    use super::without_group;

    #[test]
    fn a_lost_group_never_leaves_its_rights_to_another() {
        for (had, left) in [
            (0o660, 0o600),
            (0o640, 0o600),
            (0o664, 0o644),
            (0o604, 0o604),
            (0o755, 0o755),
        ] {
            assert_eq!(without_group(had), left, "{had:o}");
        }
    }
}
