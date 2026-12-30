//! Removing the files a cut-off update left behind: its download, or the Windows installer it
//! started. They lie among the user's own files, so a file goes only when every rule says so.

use std::fs::{File, Metadata, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::Format;
use super::fetch::suffix;
use super::work::{LOCKED, is_version, least_age};

/// Removes the leftovers in `dir`, best effort: regular files of this user with the whole name
/// an update gives them, old enough, that no running copy holds. True when one was kept only
/// because a copy holds it or it is too young.
pub(super) fn sweep_staged(dir: &Path) -> bool {
    #[cfg(unix)]
    let uid = rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0;
    sweep_as(dir, uid)
}

fn sweep_as(dir: &Path, uid: u32) -> bool {
    let mut waits = false;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if let Some(least) = entry.file_name().to_str().and_then(leftover) {
            waits |= sweep_one(&entry.path(), least, uid);
        }
    }
    waits
}

/// Reads a name that is a leftover's as a whole and says how old the file must be.
fn leftover(name: &str) -> Option<Duration> {
    let rest = name.strip_prefix("dbento-update-")?;
    if let Some(version) = rest.strip_suffix("-setup.exe") {
        return is_version(version).then_some(LOCKED);
    }
    let rest = rest.strip_suffix(".part").unwrap_or(rest);
    [Format::AppImage, Format::App, Format::Nsis, Format::Binary]
        .into_iter()
        .find_map(|format| least_age(rest.strip_suffix(suffix(format))?))
}

/// Removes the file at `path` if every rule allows it. True when it is only in use or young.
fn sweep_one(path: &Path, least: Duration, uid: u32) -> bool {
    // lstat first, so a link or a pipe is not even opened.
    let ours = |meta: &Metadata| meta.is_file() && owned_by(meta, uid);
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| ours(&meta)) {
        return false;
    }
    let Ok(file) = open(path) else {
        return false;
    };
    let Some(age) = file.metadata().ok().filter(ours).and_then(|m| age(&m)) else {
        return false;
    };
    if age < least {
        return true;
    }
    // The lock is held across the removal so no other copy can claim the file in between. A
    // filesystem without locks keeps everything.
    match file.try_lock() {
        Ok(()) => {
            if is_at(&file, path) {
                let _ = std::fs::remove_file(path);
            }
            false
        }
        Err(e) => matches!(e, TryLockError::WouldBlock),
    }
}

// Never follows a link, nor waits for a pipe that took the file's place.
fn open(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    options.open(path)
}

#[cfg(unix)]
fn owned_by(meta: &Metadata, uid: u32) -> bool {
    std::os::unix::fs::MetadataExt::uid(meta) == uid
}

// Windows stages in the user's own temporary folder, and std tells no owner there.
#[cfg(not(unix))]
fn owned_by(_: &Metadata, _: u32) -> bool {
    true
}

/// Whether `path` still names `file` itself.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |m: Metadata| (m.dev(), m.ino());
    let now = std::fs::symlink_metadata(path).map(id).ok();
    now.is_some() && now == file.metadata().map(id).ok()
}

#[cfg(not(unix))]
fn is_at(_: &File, path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

// An unreadable or future mtime is not trusted, so such a file is kept.
fn age(meta: &Metadata) -> Option<Duration> {
    let modified = meta.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::sweep_as;
    use super::sweep_staged;
    use crate::update::Format;
    use crate::update::fetch::suffix;
    use crate::update::work::unique;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const DAYS: Duration = Duration::from_secs(25 * 60 * 60);

    fn aged(dir: &Path, name: &str, age: Duration) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"x").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
        path
    }

    // The names of every release so far, the first of which had no process id in them.
    #[test]
    fn every_file_an_update_makes_is_swept() {
        let dir = tempfile::tempdir().unwrap();
        for format in [Format::AppImage, Format::App, Format::Nsis, Format::Binary] {
            for stem in [unique("99.0.0"), "0.2.0".into()] {
                let name = format!("dbento-update-{stem}{}", suffix(format));
                for name in [format!("{name}.part"), name] {
                    let path = aged(dir.path(), &name, DAYS);
                    assert!(!sweep_staged(dir.path()), "waits for {name}");
                    assert!(!path.exists(), "kept {name}");
                }
            }
        }
        let setup = aged(dir.path(), "dbento-update-99.0.0-setup.exe", HOUR);
        assert!(!sweep_staged(dir.path()), "waits for the installer");
        assert!(!setup.exists(), "kept the installer");
    }

    #[test]
    fn a_file_that_only_looks_like_ours_is_kept() {
        for name in [
            "dbento-update-notes.txt",
            "dbento-update-",
            "dbento-update-.AppImage",
            "dbento-update-99.0.0.txt",
            "dbento-update-99.0.0-notes.txt",
            "dbento-update-99.0.0 (1).AppImage",
            "dbento-update-99.0.0-copy.AppImage",
            "dbento-update-99.0.0.AppImage.bak",
            "dbento-update-99.0.0.AppImage.part.part",
            "dbento-update-99.0.0.appimage",
            "dbento-update-99.0.0.tar.gz",
            "dbento-update-99.0.0-beta.AppImage",
            "dbento-update-99.0.AppImage",
            "dbento-update-99.0.0.1.AppImage",
            "dbento-update-99.0.x.exe",
            "dbento-update-99.0.0-42-1a2b.AppImage",
            "dbento-update-99.0.0-42-1a2b-0-1.AppImage",
            "dbento-update-99.0.0-42-xyz-0.AppImage",
            "dbento-update-99.0.0-42-1A2B-0.AppImage",
            "dbento-update-99.0.0-42-1a2b-0.log",
            "dbento-update-99.0.0-setup.exe.part",
            "dbento-update-99.0.0-setup.log",
            "dbento-update-99.0.0-42-1a2b-0-setup.exe",
            "dbento-update-setup.exe",
            "my-dbento-update-99.0.0.AppImage",
            "Dbento-Update-99.0.0.AppImage",
            ".dbento-update-99.0.0.AppImage",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = aged(dir.path(), name, DAYS);
            assert!(!sweep_staged(dir.path()), "waits for {name}");
            assert!(path.exists(), "removed {name}");
        }
    }

    #[test]
    fn a_name_without_a_process_id_waits_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = aged(dir.path(), "dbento-update-0.2.0.AppImage.part", HOUR);
        assert!(sweep_staged(dir.path()), "it is not waited for");
        assert!(path.exists(), "removed after an hour");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_with_our_name_is_kept_and_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = aged(dir.path(), "own.AppImage", DAYS);
        let link = dir.path().join("dbento-update-99.0.0-42-1a2b-0.AppImage");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!sweep_staged(dir.path()), "waits for a link");
        assert!(std::fs::symlink_metadata(&link).is_ok(), "removed the link");
        assert!(target.exists(), "followed the link");
    }

    // Another user cannot be had here, so the sweep is told to be one.
    #[cfg(unix)]
    #[test]
    fn a_file_of_another_user_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = aged(dir.path(), "dbento-update-99.0.0-42-1a2b-0.AppImage", DAYS);
        let me = rustix::process::geteuid().as_raw();
        assert!(!sweep_as(dir.path(), me + 1), "waits for it");
        assert!(path.exists(), "removed it");
        sweep_as(dir.path(), me);
        assert!(!path.exists(), "kept the user's own");
    }
}
