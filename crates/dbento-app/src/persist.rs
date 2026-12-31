//! Reading and atomically writing the app's JSON files (from Apinata).

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::file_lock::WriteLock;

/// A loaded value and, when the file could not be used, a message for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded<T> {
    /// The file's value, or the defaults.
    pub value: T,
    /// Set when defaults replaced an unreadable file; names the file, never its content.
    pub recovered: Option<String>,
}

/// Reads `path` as JSON. A missing file gives defaults silently; an unparsable one is
/// moved to `<name>.bad` and gives defaults with a message; another read error gives
/// defaults with a message and leaves the file alone.
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> Loaded<T> {
    try_load_json(path).unwrap_or_else(|_| unread(path))
}

/// As `load_json`, for a file other processes write under a `ChangeQueue`'s lock: one that does
/// not parse is moved only while that lock is held, which it waits for up to `wait`, and only
/// if it still does not. Without the lock the file stays.
pub fn load_shared_json<T: DeserializeOwned + Default>(path: &Path, wait: Duration) -> Loaded<T> {
    match read_json(path) {
        Ok(Some(value)) => Loaded {
            value,
            recovered: None,
        },
        Ok(None) => match WriteLock::new(wait).hold(path) {
            Some(_held) => load_json(path),
            None => unread(path),
        },
        Err(_) => unread(path),
    }
}

// The defaults, for a file that stays where it is.
fn unread<T: Default>(path: &Path) -> Loaded<T> {
    let name = file_name(path);
    Loaded {
        value: T::default(),
        recovered: Some(format!("{name} could not be read; defaults are in use")),
    }
}

// The file's value, the default without a file, None when it does not parse.
pub(crate) fn read_json<T: DeserializeOwned + Default>(path: &Path) -> io::Result<Option<T>> {
    Ok(match read_bytes(path)? {
        Some(bytes) => serde_json::from_slice(&bytes).ok(),
        None => Some(T::default()),
    })
}

/// The file's bytes, None without a file.
pub(crate) fn read_bytes(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// As `load_json`, giving back any read error but a missing file, and an unparsable file that
/// could not be moved, for a caller about to write.
fn try_load_json<T: DeserializeOwned + Default>(path: &Path) -> io::Result<Loaded<T>> {
    if let Some(value) = read_json(path)? {
        return Ok(Loaded {
            value,
            recovered: None,
        });
    }
    // Set the corrupt file aside so the next save does not destroy what the user may want to
    // recover; an older `.bad` is replaced.
    set_aside(path)?;
    let name = file_name(path);
    Ok(Loaded {
        value: T::default(),
        recovered: Some(format!(
            "{name} could not be read and was moved to {name}.bad; defaults are in use"
        )),
    })
}

// Moves the unparsable file at `path` to its `.bad`; one that is gone was moved by another
// process first.
fn set_aside(path: &Path) -> io::Result<()> {
    match std::fs::rename(path, bad_path(path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        moved => moved,
    }
}

/// Writes `value` as pretty JSON to `path`, creating the parent directory. The write
/// goes to a temporary sibling that is synced and renamed over `path`, so a reader
/// sees either the old file or the new one.
pub fn save_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    save_json_with(path, value, None)
}

/// As `save_json`, giving the new file `permissions` before it replaces `path` (None keeps the
/// temp file's own, 0600 on Unix).
pub fn save_json_with<T: Serialize>(
    path: &Path,
    value: &T,
    permissions: Option<std::fs::Permissions>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    if let Some(permissions) = permissions {
        file.as_file().set_permissions(permissions)?;
    }
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

// How long a write waits for another process's, well within the second a quit has.
pub(crate) const LOCK_WAIT: Duration = Duration::from_millis(250);

/// A change to the value of a `ChangeQueue`'s file.
pub type Change<T> = Box<dyn FnOnce(&mut T) + Send>;

/// Changes to one JSON file, queued from any thread and replayed in order onto the file as it
/// is now, so another process's edits to fields these changes leave alone survive.
pub struct ChangeQueue<T> {
    path: PathBuf,
    other_writers: WriteLock,
    queued: Mutex<Queued<T>>,
    // Held through each load, replay and save, so batches reach the file in queue order; it
    // counts the writes.
    writing: Mutex<usize>,
    // Whether a job was asked for that has not taken its batch.
    waiting: AtomicBool,
    drop_bad: AtomicBool,
    // The number of the newest change a failed write dropped, set while `writing` is held.
    lost: AtomicU64,
}

struct Queued<T> {
    changes: Vec<Change<T>>,
    // How many were ever queued, so the number of the last one.
    newest: u64,
}

impl<T: Serialize + DeserializeOwned + Default> ChangeQueue<T> {
    /// An empty queue for the file at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            other_writers: WriteLock::new(LOCK_WAIT),
            queued: Mutex::new(Queued {
                changes: Vec::new(),
                newest: 0,
            }),
            writing: Mutex::default(),
            waiting: AtomicBool::new(false),
            drop_bad: AtomicBool::new(false),
            lost: AtomicU64::new(0),
        }
    }

    /// As `new`, waiting up to `wait` for another process that writes the file.
    pub fn with_wait(path: PathBuf, wait: Duration) -> Self {
        Self {
            other_writers: WriteLock::new(wait),
            ..Self::new(path)
        }
    }

    /// Queues `change` for the next `write`.
    pub fn push(&self, change: Change<T>) {
        let mut queued = lock(&self.queued);
        queued.changes.push(change);
        queued.newest += 1;
    }

    /// Queues `change` for a job that calls [`ChangeQueue::write_job`]; true when the caller must
    /// start one, false when one already waits that will take this change too.
    #[must_use]
    pub fn push_for_job(&self, change: Change<T>) -> bool {
        self.push(change);
        !self.waiting.swap(true, Ordering::SeqCst)
    }

    /// Has the next write delete an older `<name>.bad` before it loads the file, so one that this
    /// load makes stays. A failed delete is ignored.
    pub fn drop_bad_first(&self) {
        self.drop_bad.store(true, Ordering::Relaxed);
    }

    /// The number of the change queued last, counted from 1; 0 before any.
    pub fn newest(&self) -> u64 {
        lock(&self.queued).newest
    }

    /// Whether no failed write has dropped change number `change` or a later one, which may build
    /// on it. Says nothing yet of a change that still waits: ask after a `write`.
    pub fn kept(&self, change: u64) -> bool {
        self.lost.load(Ordering::SeqCst) < change
    }

    /// Whether any change waits for a write.
    pub fn pending(&self) -> bool {
        !lock(&self.queued).changes.is_empty()
    }

    /// Loads the file, applies every queued change in order and saves it atomically; nothing
    /// queued writes nothing. A failed read or save drops the batch and leaves the file as it is;
    /// only the write that took a change fails for it, so a later one asks `kept`.
    pub fn write(&self) -> io::Result<()> {
        self.write_held(lock(&self.writing))
    }

    /// As `write`, for the job `push_for_job` asked for.
    pub fn write_job(&self) -> io::Result<()> {
        let writes = lock(&self.writing);
        // Before the batch is taken, so a change this job misses asks for the next one; after the
        // lock, so a disk that hangs holds one waiting job and no more.
        self.waiting.store(false, Ordering::SeqCst);
        self.write_held(writes)
    }

    fn write_held(&self, mut writes: MutexGuard<'_, usize>) -> io::Result<()> {
        let (batch, newest) = {
            let mut queued = lock(&self.queued);
            (std::mem::take(&mut queued.changes), queued.newest)
        };
        if batch.is_empty() {
            return Ok(());
        }
        let saved = self.replay(batch);
        match saved {
            Ok(()) => *writes += 1,
            Err(_) => self.lost.store(newest, Ordering::SeqCst),
        }
        saved
    }

    fn replay(&self, batch: Vec<Change<T>>) -> io::Result<()> {
        // From before the load until after the save, so no other process saves in between.
        let _held = self.other_writers.hold(&self.path);
        if self.drop_bad.swap(false, Ordering::Relaxed) {
            let _ = std::fs::remove_file(bad_path(&self.path));
        }
        let mut value = try_load_json::<T>(&self.path)?.value;
        for change in batch {
            change(&mut value);
        }
        save_json(&self.path, &value)
    }

    /// How many writes have reached the file.
    pub fn writes(&self) -> usize {
        *lock(&self.writing)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where `load_json` moves an unreadable file at `path`.
fn bad_path(path: &Path) -> PathBuf {
    path.with_file_name(format!("{}.bad", file_name(path)))
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_corrupt_file_another_process_moved_first_counts_as_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "not json").unwrap();
        set_aside(&path).unwrap();
        set_aside(&path).unwrap();
        assert_eq!(std::fs::read(bad_path(&path)).unwrap(), b"not json");
        // One that cannot be moved is still an error.
        std::fs::remove_file(bad_path(&path)).unwrap();
        std::fs::create_dir(bad_path(&path)).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(set_aside(&path).is_err());
    }

    #[test]
    fn a_hanging_write_holds_one_waiting_job_that_takes_every_later_change() {
        let dir = tempfile::tempdir().unwrap();
        let queue = ChangeQueue::<Vec<u32>>::new(dir.path().join("list.json"));
        let (started, starts) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            let hangs = Box::new(move |_: &mut Vec<u32>| {
                started.send(()).unwrap();
                let _ = released.recv();
            });
            assert!(queue.push_for_job(hangs), "nothing waits");
            s.spawn(|| queue.write_job().unwrap());
            starts.recv().unwrap();
            assert!(queue.push_for_job(Box::new(|v| v.push(1))), "it began");
            s.spawn(|| queue.write_job().unwrap());
            for n in 2..5 {
                assert!(!queue.push_for_job(Box::new(move |v| v.push(n))));
            }
            drop(release);
        });
        assert_eq!(load_json::<Vec<u32>>(&queue.path).value, [1, 2, 3, 4]);
        assert_eq!(queue.writes(), 2);
        assert!(queue.push_for_job(Box::new(|v| v.push(5))), "all ended");
    }

    #[test]
    fn a_change_a_failed_write_dropped_is_not_kept_and_a_later_one_is() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("state");
        let queue = ChangeQueue::<Vec<u32>>::new(folder.join("list.json"));
        let push = |n| queue.push_for_job(Box::new(move |v| v.push(n)));
        assert!(push(1));
        let first = queue.newest();
        queue.write_job().unwrap();
        assert!(queue.kept(first));
        // A file where the folder belongs, so nothing can be read or written.
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "").unwrap();
        assert!(push(2));
        let second = queue.newest();
        assert!(queue.write_job().is_err());
        queue.write().expect("nothing is queued any more");
        assert!(!queue.kept(second), "a write with nothing to do hides it");
        std::fs::remove_file(&folder).unwrap();
        assert!(push(3));
        let third = queue.newest();
        queue.write_job().unwrap();
        assert!(queue.kept(third) && !queue.kept(second));
        assert_eq!(load_json::<Vec<u32>>(&queue.path).value, [3]);
    }
}
