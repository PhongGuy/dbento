//! The private folder an app bundle is unpacked into, beside the app it replaces.

use std::fs::DirBuilder;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The folder in the work folder where the old app stands if the disk needs two renames.
pub(super) const PREVIOUS: &str = "previous";

/// `<version>-<pid>-<nanos hex>-<sequence>`, so two running copies never share a name.
pub(super) fn unique(version: &str) -> String {
    // Nanosecond clocks are coarser on some platforms, so a process-wide counter breaks ties.
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{version}-{}-{nanos:x}-{seq}", std::process::id())
}

/// A work folder only this process uses: its name is unique, nobody else may enter it, and it
/// stays locked while this value lives. Dropping it removes the folder with the lock still
/// held, but never one that holds the only copy of the app or another folder at its path.
#[derive(Debug)]
pub(super) struct WorkDir {
    path: PathBuf,
    #[cfg(unix)]
    hold: File,
    spent: bool,
}

impl WorkDir {
    /// Creates the folder in `parent` for `version`.
    pub(super) fn create(parent: &Path, version: &str) -> io::Result<WorkDir> {
        let path = parent.join(format!(".dbento-update-{}", unique(version)));
        #[cfg_attr(not(unix), expect(unused_mut, reason = "only unix sets a mode"))]
        let mut dir = DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.create(&path)?;
        #[cfg(unix)]
        let hold = hold(&path).inspect_err(|_| {
            // Removes an empty folder only.
            let _ = std::fs::remove_dir(&path);
        })?;
        Ok(WorkDir {
            path,
            #[cfg(unix)]
            hold,
            spent: false,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The open folder, for steps that must reach this folder and not what stands at its path.
    #[cfg(unix)]
    pub(super) fn folder(&self) -> &File {
        &self.hold
    }

    /// Says that a new app is in place, so whatever this folder holds may go.
    pub(super) fn spend(&mut self) {
        self.spent = true;
    }

    /// Whether the old app was moved in here and no new one took its place. A folder that
    /// cannot be read counts as holding it.
    fn holds_the_app(&self) -> bool {
        !self.spent
            && match std::fs::read_dir(self.path.join(PREVIOUS)) {
                Ok(mut entries) => entries.next().is_some(),
                Err(e) => e.kind() != io::ErrorKind::NotFound,
            }
    }

    /// Whether the path still names the folder made here, not a link or another folder.
    #[cfg(unix)]
    fn in_place(&self) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let same = |held: std::fs::Metadata, now: std::fs::Metadata| {
            now.is_dir() && (held.dev(), held.ino()) == (now.dev(), now.ino())
        };
        self.hold
            .metadata()
            .and_then(|held| Ok(same(held, std::fs::symlink_metadata(&self.path)?)))
            .unwrap_or(false)
    }

    #[cfg(not(unix))]
    fn in_place(&self) -> bool {
        std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.is_dir())
    }
}

/// Opens the folder at `path`, never through a link, and locks it. The handle closes in a
/// program this one starts, so that program cannot keep the lock.
#[cfg(unix)]
fn hold(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let folder = File::from(rustix::fs::open(path, flags, Mode::empty())?);
    match folder.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        // A disk without locks goes on unlocked, and a sweep keeps what it cannot lock.
        Ok(()) | Err(std::fs::TryLockError::Error(_)) => Ok(folder),
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if self.in_place() && !self.holds_the_app() {
            remove_tree(&self.path);
        }
    }
}

/// Best-effort removal of `path` without following a link at it.
fn remove_tree(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => {
            allow_owner_write(path, &m);
            drop(std::fs::remove_dir_all(path));
        }
        Ok(_) => drop(std::fs::remove_file(path)),
        Err(_) => {}
    }
}

/// Gives every real directory under `dir` owner write, so an update carrying a read-only
/// directory can still be emptied. Links are never followed; `meta` is `dir`'s own lstat.
fn allow_owner_write(dir: &Path, meta: &std::fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if let Ok(m) = std::fs::symlink_metadata(entry.path())
                && m.is_dir()
            {
                allow_owner_write(&entry.path(), &m);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, meta);
}

// Two attributes, not `all(test, unix)`: clippy's allow-unwrap-in-tests matches only `cfg(test)`.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::{PREVIOUS, WorkDir};
    use std::fs::{File, TryLockError};
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    const V: &str = "99.0.0";

    #[test]
    fn the_folder_is_private_and_its_name_is_not_shared() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            WorkDir::create(dir.path(), V).unwrap(),
            WorkDir::create(dir.path(), V).unwrap(),
        );
        assert_ne!(a.path(), b.path());
        for w in [&a, &b] {
            let mode = std::fs::metadata(w.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            let name = w.path().file_name().unwrap().to_str().unwrap();
            let start = format!(".dbento-update-{V}-{}-", std::process::id());
            assert!(name.starts_with(&start), "{name}");
        }
        drop((a, b));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    // The lock is what tells a sweep that the folder is in use; a program Dbento started
    // must not keep it after the folder is done with.
    #[test]
    fn the_folder_is_locked_until_dropped_and_a_child_does_not_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        let work = WorkDir::create(dir.path(), V).unwrap();
        let other = File::open(work.path()).unwrap();
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        drop(work);
        // Another test's child holds every descriptor for the moment before it runs its program.
        let start = Instant::now();
        while other.try_lock().is_err() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let free = start.elapsed() < Duration::from_secs(10);
        let running = child.try_wait().unwrap().is_none();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(running, "the child outlives the folder");
        assert!(free, "the child kept the lock");
    }

    #[test]
    fn an_app_moved_aside_is_kept_until_the_new_one_is_in_place() {
        let dir = tempfile::tempdir().unwrap();
        for spent in [false, true] {
            let mut work = WorkDir::create(dir.path(), V).unwrap();
            let path = work.path().to_path_buf();
            std::fs::create_dir_all(path.join(PREVIOUS).join("Dbento.app")).unwrap();
            if spent {
                work.spend();
            }
            drop(work);
            assert_eq!(path.join(PREVIOUS).join("Dbento.app").exists(), !spent);
        }
    }

    #[test]
    fn an_empty_previous_folder_does_not_keep_the_work_folder() {
        let dir = tempfile::tempdir().unwrap();
        let work = WorkDir::create(dir.path(), V).unwrap();
        std::fs::create_dir(work.path().join(PREVIOUS)).unwrap();
        drop(work);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    // Whatever now stands at the path, a folder or a link, is not the one that was made here.
    #[test]
    fn another_folder_or_link_at_the_path_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        for link in [false, true] {
            let work = WorkDir::create(dir.path(), V).unwrap();
            let path = work.path().to_path_buf();
            let away = dir.path().join(format!("away-{link}"));
            std::fs::rename(&path, &away).unwrap();
            std::fs::write(away.join("file"), b"x").unwrap();
            if link {
                std::os::unix::fs::symlink(&away, &path).unwrap();
            } else {
                std::fs::create_dir(&path).unwrap();
            }
            drop(work);
            assert!(std::fs::symlink_metadata(&path).is_ok(), "link: {link}");
            assert!(away.join("file").exists(), "link: {link}");
        }
    }
}
