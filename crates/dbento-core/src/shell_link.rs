//! The `~/.local/bin/dbento` link to the CLI inside the app bundle, so a terminal finds it.
//! Only a link this module could have written is ever replaced or removed.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, symlink};
use std::path::{Path, PathBuf};

use crate::bundle_path::mac_bundle;

/// The shell profile line that puts the link's folder on the `PATH`.
pub const PATH_LINE: &str = r#"export PATH="$HOME/.local/bin:$PATH""#;

/// The command's file name, both in the bundle and as the link.
const COMMAND: &str = "dbento";
/// Name prefix of the owner probe and of a link not yet moved into place.
const TEMP_PREFIX: &str = ".dbento-link-";

/// What [`install`] did.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installed {
    /// The link is new.
    Created,
    /// The link already pointed at this bundle.
    AlreadyLinked,
    /// The link pointed at another bundle and now points at this one.
    Repointed {
        /// Where the link pointed before.
        previous: PathBuf,
    },
}

/// What [`remove`] did.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removed {
    /// The link is gone; the command it pointed at is untouched.
    Removed {
        /// Where the link pointed.
        target: PathBuf,
    },
    /// There was no link.
    NotInstalled,
}

/// Why [`install`] refused or failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum InstallLinkError {
    /// The home folder is unknown or not an absolute path.
    #[error("no home folder was found")]
    NoHome,
    /// The app runs from a mounted volume, where a link would dangle once it is ejected.
    #[error(
        "Dbento runs from a disk image or an external volume. Move it to Applications and open it from there."
    )]
    DiskImage,
    /// macOS App Translocation runs the app from a temporary copy.
    #[error(
        "macOS runs Dbento from a temporary copy. Move it to Applications and open it from there."
    )]
    Translocated,
    /// The executable is not inside an app bundle.
    #[error("this copy of Dbento is not an app bundle")]
    NotInBundle,
    /// The bundle has no regular file at this path.
    #[error("the app bundle has no command at {}", .0.display())]
    CliMissing(PathBuf),
    /// Something other than a folder is in the link folder's place.
    #[error("{} is not a folder", .0.display())]
    NotADirectory(PathBuf),
    /// The link folder belongs to another user.
    #[error("{} belongs to another user", .0.display())]
    NotOwner(PathBuf),
    /// The link folder's group or everyone can write to it.
    #[error(
        "other users can write to {}, so they could replace the command. Run chmod go-w on it first.",
        .0.display()
    )]
    WritableByOthers(PathBuf),
    /// Something other than a link the app made has the link's name.
    #[error("{}{} is not a link the Dbento app made, so it was left alone", .path.display(), links_to(.target.as_deref()))]
    Foreign {
        /// The link's path.
        path: PathBuf,
        /// Where it points, when it is a symlink.
        target: Option<PathBuf>,
    },
    /// The filesystem refused an operation.
    #[error("{}: {source}", .path.display())]
    Io {
        /// What was being read or written.
        path: PathBuf,
        /// The system's reason.
        source: io::Error,
    },
}

/// Why [`remove`] refused or failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum RemoveLinkError {
    /// The home folder is unknown or not an absolute path.
    #[error("no home folder was found")]
    NoHome,
    /// Something other than a link the app made has the link's name.
    #[error("{}{} is not a link the Dbento app made, so it was left alone", .path.display(), links_to(.target.as_deref()))]
    Foreign {
        /// The link's path.
        path: PathBuf,
        /// Where it points, when it is a symlink.
        target: Option<PathBuf>,
    },
    /// The filesystem refused an operation.
    #[error("{}: {source}", .path.display())]
    Io {
        /// What was being read or removed.
        path: PathBuf,
        /// The system's reason.
        source: io::Error,
    },
}

fn links_to(target: Option<&Path>) -> String {
    target.map_or_else(String::new, |t| format!(" (it links to {})", t.display()))
}

/// `<home>/.local/bin/dbento`.
pub fn link_path(home: &Path) -> PathBuf {
    link_folder(home).join(COMMAND)
}

fn link_folder(home: &Path) -> PathBuf {
    home.join(".local/bin")
}

/// Links `<home>/.local/bin/dbento` to the CLI in the bundle `exe` runs from, creating the
/// folder when it is missing and repointing a link to another bundle. `exe` is the running
/// app's canonical executable. Refuses a bundle that will not stay where it is, a folder other
/// users can change, and anything at the link's name that Dbento did not create.
pub fn install(exe: &Path, home: &Path) -> Result<Installed, InstallLinkError> {
    if !home.is_absolute() {
        return Err(InstallLinkError::NoHome);
    }
    let cli = bundled_cli(exe)?;
    let folder = prepare_folder(home)?;
    place_link(&folder, &cli, &link_path(home))
}

/// Removes `<home>/.local/bin/dbento` when it is a link Dbento created, whichever bundle it
/// points at and whether or not that bundle still exists.
pub fn remove(home: &Path) -> Result<Removed, RemoveLinkError> {
    if !home.is_absolute() {
        return Err(RemoveLinkError::NoHome);
    }
    let path = link_path(home);
    match look(&path) {
        Ok(Entry::Absent) => Ok(Removed::NotInstalled),
        // A file where the folder belongs means nothing was ever installed there.
        Err(e) if e.kind() == ErrorKind::NotADirectory => Ok(Removed::NotInstalled),
        Ok(Entry::Foreign(target)) => Err(RemoveLinkError::Foreign { path, target }),
        Ok(Entry::Ours(target)) => match fs::remove_file(&path) {
            Ok(()) => Ok(Removed::Removed { target }),
            Err(source) => Err(RemoveLinkError::Io { path, source }),
        },
        Err(source) => Err(RemoveLinkError::Io { path, source }),
    }
}

/// The CLI beside `exe`, when the bundle sits somewhere a link to it will keep working.
fn bundled_cli(exe: &Path) -> Result<PathBuf, InstallLinkError> {
    if exe.starts_with("/Volumes") {
        return Err(InstallLinkError::DiskImage);
    }
    if exe.iter().any(|part| part == "AppTranslocation") {
        return Err(InstallLinkError::Translocated);
    }
    let bundle = mac_bundle(exe)
        .filter(|_| exe.is_absolute())
        .ok_or(InstallLinkError::NotInBundle)?;
    let cli = bundle.join("Contents/MacOS").join(COMMAND);
    match fs::symlink_metadata(&cli) {
        Ok(meta) if meta.is_file() => Ok(cli),
        Ok(_) => Err(InstallLinkError::CliMissing(cli)),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(InstallLinkError::CliMissing(cli)),
        Err(source) => Err(InstallLinkError::Io { path: cli, source }),
    }
}

/// Creates the link folder when it is missing, checks that only the user can change it, and
/// returns its real path. Errors name the path under `home`, which is the one the user knows.
fn prepare_folder(home: &Path) -> Result<PathBuf, InstallLinkError> {
    let path = link_folder(home);
    let io_error = |source| InstallLinkError::Io {
        path: path.clone(),
        source,
    };
    // Looked at without following, so a dangling link is refused below and not created through.
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&path)
            .map_err(io_error)?,
        Err(e) if e.kind() == ErrorKind::NotADirectory => {
            return Err(InstallLinkError::NotADirectory(path));
        }
        Err(e) => return Err(io_error(e)),
    }
    match fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(InstallLinkError::NotADirectory(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(InstallLinkError::NotADirectory(path));
        }
        Err(e) => return Err(io_error(e)),
    }

    // Resolved once: the checks and the link all use this folder, even if a link to it changes.
    let real = fs::canonicalize(&path).map_err(io_error)?;
    let meta = fs::metadata(&real).map_err(io_error)?;
    let check = |my_uid| match folder_fault(meta.mode(), meta.uid(), my_uid) {
        None => Ok(()),
        Some(FolderFault::WritableByOthers) => {
            Err(InstallLinkError::WritableByOthers(path.clone()))
        }
        Some(FolderFault::NotOwner) => Err(InstallLinkError::NotOwner(path.clone())),
    };
    // The mode is judged before anything is written; the owner needs a probe file, whose uid is
    // the user's own.
    check(meta.uid())?;
    let probe = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(&real);
    match probe.and_then(|file| file.as_file().metadata()) {
        Ok(mine) => check(mine.uid())?,
        // Another user's folder usually refuses the probe, so the home's owner stands in.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            check(fs::metadata(home).map_err(io_error)?.uid())?;
            return Err(io_error(e));
        }
        Err(e) => return Err(io_error(e)),
    }
    Ok(real)
}

/// Why a link in this folder could be swapped by someone else.
#[derive(Debug, PartialEq)]
enum FolderFault {
    WritableByOthers,
    NotOwner,
}

fn folder_fault(mode: u32, folder_uid: u32, my_uid: u32) -> Option<FolderFault> {
    if mode & 0o022 != 0 {
        Some(FolderFault::WritableByOthers)
    } else if folder_uid != my_uid {
        Some(FolderFault::NotOwner)
    } else {
        None
    }
}

/// Puts the link to `cli` in `folder`. `shown` is the link's path as errors name it.
fn place_link(folder: &Path, cli: &Path, shown: &Path) -> Result<Installed, InstallLinkError> {
    let at = folder.join(COMMAND);
    let io_error = |source| InstallLinkError::Io {
        path: shown.to_path_buf(),
        source,
    };
    let foreign = |target| InstallLinkError::Foreign {
        path: shown.to_path_buf(),
        target,
    };

    let mut entry = look(&at).map_err(io_error)?;
    if matches!(entry, Entry::Absent) {
        // Created straight at the name, since `symlink` fails where a rename would overwrite.
        match symlink(cli, &at) {
            Ok(()) => return Ok(Installed::Created),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                entry = look(&at).map_err(io_error)?;
            }
            Err(e) => return Err(io_error(e)),
        }
    }
    match entry {
        Entry::Ours(target) if target == cli => return Ok(Installed::AlreadyLinked),
        Entry::Ours(_) => {}
        Entry::Foreign(target) => return Err(foreign(target)),
        // It was there for `symlink` and gone again: something else is changing the name.
        Entry::Absent => return Err(io_error(ErrorKind::AlreadyExists.into())),
    }

    // Renaming a finished link over the old one leaves no moment without a command.
    let fresh = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .make_in(folder, |p| symlink(cli, p))
        .map_err(io_error)?;
    // The rename overwrites whatever is there, so the name is judged again right before it.
    let previous = match look(&at).map_err(io_error)? {
        Entry::Ours(target) => target,
        Entry::Foreign(target) => return Err(foreign(target)),
        Entry::Absent => return Err(io_error(ErrorKind::NotFound.into())),
    };
    fresh
        .into_temp_path()
        .persist(&at)
        .map_err(|e| io_error(e.error))?;
    Ok(Installed::Repointed { previous })
}

/// What is at the link's name.
enum Entry {
    Absent,
    /// A link Dbento could have written, with its target.
    Ours(PathBuf),
    /// Anything else, with its target when it is a symlink.
    Foreign(Option<PathBuf>),
}

/// Judges the name by the link's own text and never by its target, which may be gone.
fn look(path: &Path) -> io::Result<Entry> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Entry::Absent),
        Err(e) => return Err(e),
    };
    if !meta.is_symlink() {
        return Ok(Entry::Foreign(None));
    }
    let target = fs::read_link(path)?;
    let ours = target.is_absolute()
        && target.file_name().is_some_and(|name| name == COMMAND)
        && mac_bundle(&target).is_some();
    Ok(if ours {
        Entry::Ours(target)
    } else {
        Entry::Foreign(Some(target))
    })
}

#[cfg(test)]
mod tests;
