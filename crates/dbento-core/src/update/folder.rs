//! Steps on folders through open descriptors, so no link is followed and a folder that is
//! replaced meanwhile is never taken for the one that was looked at.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

/// Opens the folder `name` in `at`; a link or a file there is an error. The handle closes in
/// a program this one starts, so that program cannot keep a lock on it.
pub(super) fn open(at: impl AsFd, name: impl AsRef<Path>) -> Result<File, Errno> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::openat(at, name.as_ref(), flags, Mode::empty()).map(File::from)
}

/// Whether `name` in `at` is `folder` itself, not a link or another folder.
pub(super) fn is(at: impl AsFd, name: impl AsRef<Path>, folder: &File) -> bool {
    let id = |f: &File| f.metadata().map(|m| (m.dev(), m.ino())).ok();
    open(at, name).is_ok_and(|now| id(&now).is_some() && id(&now) == id(folder))
}

/// The names in `folder`.
pub(super) fn names(folder: &File) -> Result<Vec<OsString>, Errno> {
    let mut names = Vec::new();
    for entry in Dir::read_from(folder)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name != "." && name != ".." {
            names.push(name.to_os_string());
        }
    }
    Ok(names)
}

/// What `name` in `at` is; a link is a link.
pub(super) fn kind(at: impl AsFd, name: impl AsRef<Path>) -> Result<FileType, Errno> {
    let stat = rustix::fs::statat(at, name.as_ref(), AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(FileType::from_raw_mode(stat.st_mode))
}

/// Removes `folder`, which must be the one at `name` in `at`, with all it holds. Links in it
/// are removed, never followed, and a disk mounted inside is not entered. What cannot be
/// removed stays, and the first such error is returned.
pub(super) fn remove(at: &File, name: &Path, folder: &File) -> Result<(), Errno> {
    if !is(at, name, folder) {
        return Err(Errno::NOENT);
    }
    empty(folder, folder.metadata().map_err(errno)?.dev())?;
    // Takes only an empty folder, so nothing that came to stand here since can be lost.
    rustix::fs::unlinkat(at, name, AtFlags::REMOVEDIR)
}

/// Removes everything in `folder` that is on the disk `dev`.
fn empty(folder: &File, dev: u64) -> Result<(), Errno> {
    let meta = folder.metadata().map_err(errno)?;
    if meta.dev() != dev {
        return Err(Errno::XDEV);
    }
    // An update may carry a folder its owner cannot write to; emptying it takes that right.
    if meta.mode() & 0o700 != 0o700 {
        let _ = folder.set_permissions(Permissions::from_mode(meta.mode() & 0o7777 | 0o700));
    }
    let mut result = Ok(());
    for name in names(folder)? {
        let gone = match kind(folder, &name) {
            Ok(FileType::Directory) => open(folder, &name)
                .and_then(|inner| empty(&inner, dev))
                .and_then(|()| rustix::fs::unlinkat(folder, &name, AtFlags::REMOVEDIR)),
            Ok(_) => rustix::fs::unlinkat(folder, &name, AtFlags::empty()),
            Err(e) => Err(e),
        };
        result = result.and(gone);
    }
    result
}

fn errno(e: std::io::Error) -> Errno {
    Errno::from_io_error(&e).unwrap_or(Errno::IO)
}

#[cfg(test)]
mod tests {
    use super::{empty, names, open, remove};
    use rustix::io::Errno;
    use std::fs::Permissions;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    #[test]
    fn a_folder_goes_with_all_it_holds_and_links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (gone, kept) = (dir.path().join("gone"), dir.path().join("kept"));
        std::fs::create_dir_all(gone.join("a/b")).unwrap();
        std::fs::create_dir(&kept).unwrap();
        std::fs::write(kept.join("file"), b"x").unwrap();
        std::fs::write(gone.join("a/b/file"), b"x").unwrap();
        std::os::unix::fs::symlink(&kept, gone.join("a/link")).unwrap();
        std::os::unix::fs::symlink(kept.join("file"), gone.join("link")).unwrap();
        // An update may carry folders nobody may write to; a link's target keeps its mode.
        std::fs::set_permissions(&kept, Permissions::from_mode(0o555)).unwrap();
        std::fs::set_permissions(gone.join("a/b"), Permissions::from_mode(0o555)).unwrap();
        std::fs::set_permissions(gone.join("a"), Permissions::from_mode(0o444)).unwrap();
        let at = std::fs::File::open(dir.path()).unwrap();
        let folder = open(&at, "gone").unwrap();
        let got = remove(&at, Path::new("gone"), &folder);
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&kept, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(got, Ok(()));
        assert_eq!(names(&at).unwrap(), ["kept"]);
        assert!(kept.join("file").exists());
        assert_eq!(mode, 0o555);
    }

    #[test]
    fn another_folder_at_the_name_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (path, away) = (dir.path().join("work"), dir.path().join("away"));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("file"), b"x").unwrap();
        let at = std::fs::File::open(dir.path()).unwrap();
        let folder = open(&at, "work").unwrap();
        std::fs::rename(&path, &away).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("file"), b"x").unwrap();
        assert!(remove(&at, Path::new("work"), &folder).is_err());
        assert!(path.join("file").exists() && away.join("file").exists());
    }

    // What cannot go does not stop the rest, and the caller hears of it.
    #[test]
    fn what_cannot_be_removed_stays_and_is_reported() {
        if rustix::process::geteuid().is_root() {
            return; // root reads every folder
        }
        let dir = tempfile::tempdir().unwrap();
        let shut = dir.path().join("work/shut");
        // Made on both sides of the shut one, whichever way the disk lists them.
        std::fs::create_dir(dir.path().join("work")).unwrap();
        for n in 0..20 {
            if n == 10 {
                std::fs::create_dir(&shut).unwrap();
                std::fs::write(shut.join("file"), b"x").unwrap();
            }
            std::fs::write(dir.path().join(format!("work/{n}")), b"x").unwrap();
        }
        std::fs::set_permissions(&shut, Permissions::from_mode(0o000)).unwrap();
        let at = std::fs::File::open(dir.path()).unwrap();
        let folder = open(&at, "work").unwrap();
        let got = remove(&at, Path::new("work"), &folder);
        std::fs::set_permissions(&shut, Permissions::from_mode(0o755)).unwrap();
        assert!(got.is_err());
        assert_eq!(names(&folder).unwrap(), ["shut"]);
        assert!(shut.join("file").exists());
    }

    // A mount needs root, so the disk to stay on is named wrongly instead.
    #[test]
    fn another_disk_is_not_entered() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        let folder = std::fs::File::open(dir.path()).unwrap();
        let dev = folder.metadata().unwrap().dev();
        assert_eq!(empty(&folder, dev + 1), Err(Errno::XDEV));
        assert!(dir.path().join("file").exists());
    }
}
