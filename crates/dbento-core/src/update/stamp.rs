//! Telling whether an install is still the one this process started from, so an update that
//! waited never replaces a newer version another copy put there meanwhile.

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{InstallError, InstallKind};

/// What an install looked like at one moment. Take it when the process starts, before anything
/// about an update is asked, and hand it to [`super::check_replaceable`] and
/// [`super::install`], which refuse an install that has changed since.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallStamp(Option<Look>);

/// One file as the disk describes it. Its content is never read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Look {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

impl InstallStamp {
    /// The install `kind` as it is now: its file, the `Info.plist` of a `.app`, or this
    /// program's own executable for the Windows installer. A missing one is a stamp too.
    pub fn of(kind: &InstallKind) -> Self {
        InstallStamp(file(kind).and_then(|(_, file)| look(&file)))
    }

    /// Refuses with [`InstallError::Replaced`] when something other than the stamped install
    /// now stands at its path. A missing install passes, since the swap has its own error.
    pub(super) fn check(&self, kind: &InstallKind) -> Result<(), InstallError> {
        let Some((install, file)) = file(kind) else {
            return Ok(());
        };
        // Something at the path whose file cannot be looked at is not the stamped install either.
        let there = std::fs::symlink_metadata(&install).is_ok();
        if there && InstallStamp(look(&file)) != *self {
            return Err(InstallError::Replaced(install));
        }
        Ok(())
    }
}

/// The install's path, and the file in it that every update changes.
fn file(kind: &InstallKind) -> Option<(PathBuf, PathBuf)> {
    match kind {
        InstallKind::Standalone(file) | InstallKind::AppImage(file) => {
            Some((file.clone(), file.clone()))
        }
        InstallKind::MacApp(bundle) => Some((bundle.clone(), bundle.join("Contents/Info.plist"))),
        InstallKind::WindowsNsis => std::env::current_exe().ok().map(|exe| (exe.clone(), exe)),
        InstallKind::NotOwned(_) => None,
    }
}

fn look(path: &Path) -> Option<Look> {
    let meta = std::fs::metadata(path).ok()?;
    let (dev, ino) = id(&meta);
    Some(Look {
        dev,
        ino,
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

#[cfg(unix)]
fn id(meta: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

// std tells no file identity on Windows, so the length and the time have to do.
#[cfg(not(unix))]
fn id(_: &Metadata) -> (u64, u64) {
    (0, 0)
}
