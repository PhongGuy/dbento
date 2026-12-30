//! Reading and atomically writing the app's JSON files (from Apinata).

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
    try_load_json(path).unwrap_or_else(|_| Loaded {
        value: T::default(),
        recovered: Some(format!(
            "{} could not be read; defaults are in use",
            file_name(path)
        )),
    })
}

/// As `load_json`, giving any read error but a missing file back, for a caller about to write.
fn try_load_json<T: DeserializeOwned + Default>(path: &Path) -> io::Result<Loaded<T>> {
    let name = file_name(path);
    let defaults = |recovered| Loaded {
        value: T::default(),
        recovered,
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(defaults(None)),
        Err(e) => return Err(e),
    };
    Ok(match serde_json::from_slice(&bytes) {
        Ok(value) => Loaded {
            value,
            recovered: None,
        },
        Err(_) => {
            // Set the corrupt file aside so the next save does not destroy what the
            // user may want to recover; an older `.bad` is replaced.
            let message = match std::fs::rename(path, bad_path(path)) {
                Ok(()) => format!(
                    "{name} could not be read and was moved to {name}.bad; defaults are in use"
                ),
                Err(_) => format!("{name} could not be read; defaults are in use"),
            };
            defaults(Some(message))
        }
    })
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
const LOCK_WAIT: Duration = Duration::from_millis(250);

/// A change to the value of a `ChangeQueue`'s file.
pub type Change<T> = Box<dyn FnOnce(&mut T) + Send>;

/// Changes to one JSON file, queued from any thread and replayed in order onto the file as it
/// is now, so another process's edits to fields these changes leave alone survive.
pub struct ChangeQueue<T> {
    path: PathBuf,
    other_writers: WriteLock,
    queued: Mutex<Vec<Change<T>>>,
    // Held through each load, replay and save, so batches reach the file in queue order; it
    // counts the writes.
    writing: Mutex<usize>,
    drop_bad: AtomicBool,
}

impl<T: Serialize + DeserializeOwned + Default> ChangeQueue<T> {
    /// An empty queue for the file at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            other_writers: WriteLock::new(LOCK_WAIT),
            queued: Mutex::default(),
            writing: Mutex::default(),
            drop_bad: AtomicBool::new(false),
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
        lock(&self.queued).push(change);
    }

    /// Has the next write delete an older `<name>.bad` before it loads the file, so one that this
    /// load makes stays. A failed delete is ignored.
    pub fn drop_bad_first(&self) {
        self.drop_bad.store(true, Ordering::Relaxed);
    }

    /// Whether any change waits for a write.
    pub fn pending(&self) -> bool {
        !lock(&self.queued).is_empty()
    }

    /// Loads the file, applies every queued change in order and saves it atomically; nothing
    /// queued writes nothing. A failed read or save drops the batch and leaves the file as it is.
    pub fn write(&self) -> io::Result<()> {
        let mut writes = lock(&self.writing);
        let batch = std::mem::take(&mut *lock(&self.queued));
        // From before the load until after the save, so no other process saves in between.
        let _held = (!batch.is_empty()).then(|| self.other_writers.hold(&self.path));
        if batch.is_empty() {
            return Ok(());
        }
        if self.drop_bad.swap(false, Ordering::Relaxed) {
            let _ = std::fs::remove_file(bad_path(&self.path));
        }
        let mut value = try_load_json::<T>(&self.path)?.value;
        for change in batch {
            change(&mut value);
        }
        save_json(&self.path, &value)?;
        *writes += 1;
        Ok(())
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
