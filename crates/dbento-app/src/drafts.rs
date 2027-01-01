//! Drafts of edited SQL: one private JSON file per edited tab, so a crash, a forced quit or
//! a window close loses at most the last pause's worth of typing.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::drafts::claim::DraftOwner;
use crate::file_lock::private_dir;
use crate::persist::save_json;
use crate::quit_save::report;

pub use slot::{DraftSlot, Dropped, Moved, Why};

pub mod claim;
mod slot;

/// How long a tab's text must rest before its draft is written.
pub const DRAFT_DEBOUNCE: Duration = Duration::from_millis(500);

// The format version a draft file carries; any other is skipped on load.
const VERSION: u32 = 1;

/// One edited tab's text and where it belongs. These fields are all a draft file holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// The format version, 1.
    pub v: u32,
    /// The tab's draft id, also the file's name.
    pub id: String,
    /// The workspace folder the tab belongs to.
    pub workspace: PathBuf,
    /// The connection's name in that workspace.
    pub connection: String,
    /// The saved query the tab edits, relative to the workspace.
    pub file: Option<PathBuf>,
    /// The editor's text.
    pub sql: String,
    /// When the draft was made, in milliseconds since the Unix epoch.
    pub saved_at_ms: u64,
    /// The name the user gave the tab; absent from the file when None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The script outside the workspace the tab is bound to, canonical; absent when None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_file: Option<PathBuf>,
}

impl Draft {
    /// A version 1 draft stamped with the current time.
    pub fn new(
        id: &str,
        workspace: &Path,
        connection: &str,
        file: Option<&Path>,
        sql: &str,
    ) -> Draft {
        Draft {
            v: VERSION,
            id: id.to_owned(),
            workspace: workspace.to_path_buf(),
            connection: connection.to_owned(),
            file: file.map(Path::to_path_buf),
            sql: sql.to_owned(),
            saved_at_ms: since_epoch().as_millis().try_into().unwrap_or(u64::MAX),
            label: None,
            outside_file: None,
        }
    }

    /// This draft carrying the tab's user-given name.
    pub fn with_label(self, label: Option<&str>) -> Draft {
        Draft {
            label: label.map(str::to_owned),
            ..self
        }
    }

    /// This draft carrying the outside script the tab is bound to.
    pub fn with_outside_file(self, path: Option<&Path>) -> Draft {
        Draft {
            outside_file: path.map(Path::to_path_buf),
            ..self
        }
    }
}

/// A draft write or removal, ready to run off the main thread.
pub(crate) type DraftOp = Box<dyn FnOnce() -> io::Result<()> + Send>;

/// One tab's draft operations on their way to the disk: one runs and the newest waits. One that
/// is replaced loses nothing, since its [`DraftSlot`] skips it once a newer one was made.
#[derive(Default)]
pub(crate) struct OpQueue {
    next: Mutex<Option<DraftOp>>,
    // Held through each operation, so a disk that hangs holds one waiting job and no more.
    turn: Mutex<()>,
}

impl OpQueue {
    /// Puts `op` in the place of one that waits; true when the caller must start a job that calls
    /// `run_job`, false when one already waits that will take this operation.
    #[must_use]
    pub(crate) fn push_for_job(&self, op: DraftOp) -> bool {
        lock(&self.next).replace(op).is_none()
    }

    /// Runs the newest operation, after any under way.
    pub(crate) fn run_job(&self) -> io::Result<()> {
        let _turn = lock(&self.turn);
        let op = lock(&self.next).take();
        op.map_or(Ok(()), |op| op())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// The file of one draft at one moment.
enum OnDisk {
    Missing,
    Draft(Draft),
    Unreadable,
}

/// The drafts folder, as one process sees it.
#[derive(Debug, Clone)]
pub struct Drafts {
    dir: PathBuf,
    owner: Arc<DraftOwner>,
}

impl Drafts {
    /// Drafts kept in `dir`, which is created on the first claim or write.
    pub fn new(dir: PathBuf) -> Drafts {
        Drafts::with_owner(dir, DraftOwner::process())
    }

    /// As `new`, claiming for `owner`: to every other owner its claims are another process's.
    pub fn with_owner(dir: PathBuf, owner: Arc<DraftOwner>) -> Drafts {
        Drafts { dir, owner }
    }

    /// A fresh draft id, unique within and across runs, made only of `[0-9a-f-]`.
    pub fn new_id() -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        format!(
            "{:x}-{:x}-{:x}",
            since_epoch().as_nanos(),
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// The file of draft `id`, or None unless `id` is 1 to 64 of `[0-9a-z-]`, so no id can
    /// name a path outside the folder.
    pub fn path_of(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.json")))
    }

    /// Writes `draft` atomically as a 0600 file in a 0700 folder. An invalid id is
    /// `InvalidInput`.
    pub fn write(&self, draft: &Draft) -> io::Result<()> {
        let path = self.path_of(&draft.id).ok_or_else(invalid_id)?;
        private_dir(&self.dir)?;
        // save_json's temporary file is 0600 and its rename replaces a link, never follows it.
        save_json(&path, draft)?;
        // Sync the folder so the rename itself survives a crash. The draft is already in place,
        // so a failed sync is logged rather than reported as a draft that was not kept.
        #[cfg(unix)]
        if let Err(e) = std::fs::File::open(&self.dir).and_then(|d| d.sync_all()) {
            report(&format!("cannot sync the drafts folder: {e}"));
        }
        Ok(())
    }

    /// When draft `id` was made, None when it cannot be read.
    pub fn saved_at_ms(&self, id: &str) -> Option<u64> {
        self.read(id).map(|d| d.saved_at_ms)
    }

    fn read(&self, id: &str) -> Option<Draft> {
        let path = self.path_of(id)?;
        twice(|| read_draft(&path))
    }

    // What the file of draft `id` holds now.
    fn on_disk(&self, id: &str) -> OnDisk {
        let Some(path) = self.path_of(id) else {
            return OnDisk::Unreadable;
        };
        let now = twice(|| match read_draft(&path) {
            Some(draft) => Some(OnDisk::Draft(draft)),
            None => (std::fs::symlink_metadata(&path).err())
                .filter(|e| e.kind() == io::ErrorKind::NotFound)
                .map(|_| OnDisk::Missing),
        });
        now.unwrap_or(OnDisk::Unreadable)
    }

    /// Removes draft `id`; a missing file is Ok. An invalid id is `InvalidInput`.
    pub fn remove(&self, id: &str) -> io::Result<()> {
        let path = self.path_of(id).ok_or_else(invalid_id)?;
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The drafts of `workspace`, oldest first. Anything that is not a regular
    /// `<id>.json` file holding a version 1 draft with that id is skipped.
    pub fn load(&self, workspace: &Path) -> Vec<Draft> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut drafts: Vec<Draft> = entries
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                let id = name.strip_suffix(".json").filter(|id| valid_id(id))?;
                let path = self.dir.join(&name);
                twice(|| read_draft(&path))
                    .filter(|d| d.v == VERSION && d.id == id && d.workspace == workspace)
            })
            .collect();
        drafts.sort_by_key(|d| d.saved_at_ms);
        drafts
    }
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() || b == b'-')
}

fn invalid_id() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid draft id")
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

// Asks `read` once more when it fails, since a disk may fail once and be fine again.
fn twice<T>(mut read: impl FnMut() -> Option<T>) -> Option<T> {
    read().or_else(read)
}

fn read_draft(path: &Path) -> Option<Draft> {
    serde_json::from_str(&read_regular(path)?).ok()
}

// Reads `path` only when it is a regular file both before and after the open. As in core's
// history, O_NOFOLLOW refuses a link swapped in between and O_NONBLOCK keeps a FIFO from
// blocking the open before the check rejects it.
fn read_regular(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let before = std::fs::symlink_metadata(path).ok()?;
    if !before.file_type().is_file() {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    let after = file.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
            return None;
        }
    }
    if !after.file_type().is_file() {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::{OpQueue, twice};
    use std::sync::{Arc, Mutex, mpsc};

    #[test]
    fn a_failed_read_is_tried_once_more() {
        for (works_at, got, tries) in [(1, Some(1), 1), (2, Some(2), 2), (3, None, 2)] {
            let mut n = 0;
            let read = || {
                n += 1;
                (n >= works_at).then_some(n)
            };
            assert_eq!(twice(read), got);
            assert_eq!(n, tries);
        }
    }

    #[test]
    fn a_hanging_draft_write_holds_one_waiting_job_that_runs_the_newest() {
        let queue = OpQueue::default();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let op = |n: u32| -> super::DraftOp {
            let ran = Arc::clone(&ran);
            Box::new(move || {
                ran.lock().unwrap().push(n);
                Ok(())
            })
        };
        let (started, starts) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            let first = op(1);
            let hangs = Box::new(move || {
                started.send(()).unwrap();
                let _ = released.recv();
                first()
            });
            assert!(queue.push_for_job(hangs), "nothing waits");
            s.spawn(|| queue.run_job().unwrap());
            starts.recv().unwrap();
            assert!(queue.push_for_job(op(2)), "the first has begun");
            s.spawn(|| queue.run_job().unwrap());
            for n in 3..5 {
                assert!(!queue.push_for_job(op(n)), "one waits");
            }
            drop(release);
        });
        assert_eq!(*ran.lock().unwrap(), [1, 4]);
        assert!(queue.push_for_job(op(5)), "all ended");
    }
}
