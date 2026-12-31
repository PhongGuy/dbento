//! The private folder an app bundle is unpacked into, beside the app it replaces.

use std::fs::DirBuilder;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use super::folder;

/// The folder in the work folder where the old app stands if the disk needs two renames.
#[cfg(unix)]
pub(super) const PREVIOUS: &str = "previous";

/// Covers the moment between making a file or folder and locking it.
pub(super) const LOCKED: Duration = Duration::from_secs(60);
/// Without a lock nothing tells what is in use, so only a day does.
pub(super) const NEVER_LOCKED: Duration = Duration::from_secs(24 * 60 * 60);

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

/// Whether `text` is a release's version, `X.Y.Z`.
pub(super) fn is_version(text: &str) -> bool {
    text.split('.').count() == 3 && text.split('.').all(is_number)
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// How old a leftover named by `stem` must be before it may go. The stem is all of what
/// [`unique`] makes, or the bare version older releases used without a lock; none for others.
pub(super) fn least_age(stem: &str) -> Option<Duration> {
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match stem.split('-').collect::<Vec<_>>()[..] {
        [version] if is_version(version) => Some(NEVER_LOCKED),
        [version, pid, nanos, seq]
            if is_version(version) && is_number(pid) && hex(nanos) && is_number(seq) =>
        {
            Some(LOCKED)
        }
        _ => None,
    }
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

    /// Removes the folder unless it holds the only copy of the app or its path names
    /// something else.
    #[cfg(unix)]
    fn clear(&self) {
        let (Some(parent), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return;
        };
        // A folder that cannot be read counts as holding the app.
        let holds_the_app = !self.spent
            && match folder::open(&self.hold, PREVIOUS).and_then(|f| folder::names(&f)) {
                Ok(names) => !names.is_empty(),
                Err(e) => e != rustix::io::Errno::NOENT,
            };
        if !holds_the_app && let Ok(at) = File::open(parent) {
            let _ = folder::remove(&at, Path::new(name), &self.hold);
        }
    }

    /// No system but macOS swaps apps, so nothing here can be the only copy.
    #[cfg(not(unix))]
    fn clear(&self) {
        if !self.spent {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Opens and locks the folder at `path`.
#[cfg(unix)]
fn hold(path: &Path) -> io::Result<File> {
    let folder = folder::open(rustix::fs::CWD, path)?;
    match folder.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        // A disk without locks goes on unlocked, and a sweep keeps what it cannot lock.
        Ok(()) | Err(std::fs::TryLockError::Error(_)) => Ok(folder),
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        self.clear();
        // By hand, since a program being started at this moment has a copy of the handle until
        // it runs, and a kept folder would look in use.
        #[cfg(unix)]
        let _ = self.hold.unlock();
    }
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

    // The lock is what tells a sweep that the folder is in use.
    #[test]
    fn the_folder_is_locked_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let work = WorkDir::create(dir.path(), V).unwrap();
        let other = File::open(work.path()).unwrap();
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        drop(work);
        assert!(other.try_lock().is_ok());
    }

    // Closing the handle is not enough while another process has a copy.
    #[test]
    fn a_program_started_meanwhile_does_not_get_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = super::hold(dir.path()).unwrap();
        let other = File::open(dir.path()).unwrap();
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        drop(held);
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
