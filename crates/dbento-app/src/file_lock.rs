//! Locks on files that keep other processes out. The kernel frees one when its process ends.
//! Asking for a lock can block for good on a network disk, so a helper thread asks.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fmt, io};

use crate::quit_save::report;

// How often a held lock is asked for again.
pub(crate) const POLL: Duration = Duration::from_millis(10);
// How often one try starts over when the lock file is swapped or deleted under it.
const TRIES: usize = 8;
// How long a `WriteLock` asks for nothing after a disk that did not answer.
const QUIET: Duration = Duration::from_secs(30);

type Take = Arc<dyn Fn(&Path) -> io::Result<Option<File>> + Send + Sync>;

/// The answer to asking for a lock.
#[derive(Debug)]
pub enum Locked {
    /// The lock is held until the file is closed.
    Held(File),
    /// Another process holds it.
    Busy,
    /// Locks do not work here, the lock file cannot be opened, or the process is out of file
    /// handles.
    Unavailable(io::Error),
    /// Nothing is known: no answer came in time, or an earlier request still hangs.
    NoAnswer,
}

/// Asks for locks one at a time. While a request it gave up on still hangs it asks for nothing
/// more, so at most one thread hangs.
pub struct Locker {
    take: Take,
    stuck: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for Locker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Locker").finish_non_exhaustive()
    }
}

impl Default for Locker {
    fn default() -> Locker {
        Locker::with_try(try_take)
    }
}

impl Locker {
    /// A locker that asks through `ask` in place of [`try_take`], as a slow disk's stand-in.
    pub fn with_try(
        ask: impl Fn(&Path) -> io::Result<Option<File>> + Send + Sync + 'static,
    ) -> Locker {
        Locker {
            take: Arc::new(ask),
            stuck: Mutex::default(),
        }
    }

    /// Locks the file at `path`, made as an empty 0600 file, its folder too, when missing. A lock
    /// another process holds is asked for again until `wait` has passed. Without any answer
    /// within `limit` it is `NoAnswer`, and a lock that comes later is freed at once.
    pub fn lock_within(&self, path: &Path, wait: Duration, limit: Duration) -> Locked {
        let start = Instant::now();
        let mut stuck = self.stuck.lock().unwrap_or_else(PoisonError::into_inner);
        stuck.take_if(|asking| asking.is_finished());
        if stuck.is_some() || limit.is_zero() {
            return Locked::NoAnswer;
        }
        let (tell, told) = mpsc::channel();
        let (take, path) = (Arc::clone(&self.take), path.to_path_buf());
        let asking = thread::Builder::new()
            .name("dbento-file-lock".into())
            .spawn(move || {
                loop {
                    let taken = take(&path);
                    let busy = matches!(taken, Ok(None));
                    // Nobody listens after the limit, and the answer is dropped with its lock.
                    if tell.send(taken).is_err() || !busy || start.elapsed() >= wait {
                        return;
                    }
                    thread::sleep(POLL);
                }
            });
        let asking = match asking {
            Ok(asking) => asking,
            Err(e) => {
                report(&format!("cannot ask for a file lock: {e}"));
                return Locked::NoAnswer;
            }
        };
        let mut busy = false;
        loop {
            match told.recv_timeout(limit.saturating_sub(start.elapsed())) {
                Ok(Ok(Some(file))) => return Locked::Held(file),
                Ok(Ok(None)) if start.elapsed() >= wait => return Locked::Busy,
                Ok(Ok(None)) => busy = true,
                Ok(Err(e)) => return Locked::Unavailable(e),
                Err(_) if busy => return Locked::Busy,
                Err(_) => {
                    *stuck = Some(asking);
                    return Locked::NoAnswer;
                }
            }
        }
    }
}

/// Keeps other processes from writing a file while this one loads, changes and saves it, through
/// a lock on `<name>.lock` beside it, which is empty and never deleted.
pub struct WriteLock {
    locker: Locker,
    wait: Duration,
    // Until when none is asked for, after a request that got no answer.
    quiet_until: Mutex<Option<Instant>>,
    told: AtomicBool,
}

/// The lock that keeps other processes from writing a file, freed when dropped.
pub struct WriteHeld(pub(crate) File);

impl Drop for WriteHeld {
    fn drop(&mut self) {
        // A child process being started may hold a copy of the handle for a moment.
        let _ = self.0.unlock();
    }
}

impl WriteLock {
    /// A lock that waits up to `wait` for another process.
    pub fn new(wait: Duration) -> WriteLock {
        WriteLock {
            locker: Locker::default(),
            wait,
            quiet_until: Mutex::default(),
            told: AtomicBool::new(false),
        }
    }

    /// Locks the file at `path` against other writers. None when that cannot be had in time, which
    /// is logged once: writing anyway may lose another's change, not writing loses ours.
    pub fn hold(&self, path: &Path) -> Option<WriteHeld> {
        let mut quiet = (self.quiet_until.lock()).unwrap_or_else(PoisonError::into_inner);
        if quiet.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let lock = lock_path(path);
        let why = match self.locker.lock_within(&lock, self.wait, self.wait) {
            Locked::Held(file) => return Some(WriteHeld(file)),
            Locked::Busy => "another process holds it".to_owned(),
            Locked::Unavailable(e) => e.to_string(),
            Locked::NoAnswer => {
                *quiet = Some(Instant::now() + QUIET);
                "the disk did not answer".to_owned()
            }
        };
        if !self.told.swap(true, Ordering::Relaxed) {
            let name = lock.file_name().unwrap_or_default().display();
            report(&format!("writing without {name}: {why}"));
        }
        None
    }
}

/// Where the lock for writing the file at `path` is: `<name>.lock` beside it.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".lock");
    path.with_file_name(name)
}

/// Creates `dir` and its parents where missing, open to this user only.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder.create(dir)
}

/// Deletes the file at `path` and frees its lock, `file`.
pub(crate) fn release(file: File, path: &Path) {
    // Deleted while still locked, so whoever opened it before finds that out and starts over.
    #[cfg(unix)]
    {
        if is_at(&file, path) {
            let _ = std::fs::remove_file(path);
        }
        // A child process being started may hold a copy of the handle for a moment.
        let _ = file.unlock();
    }
    // An open file cannot be deleted here, so it goes after the close, unless another has it.
    #[cfg(not(unix))]
    {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
}

/// Opens and locks the file at `path`, None when another process has it. An error means that
/// locks do not work here, that the file cannot be opened, such as a folder or another user's, or
/// that the process is out of file handles.
pub fn try_take(path: &Path) -> io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let mut failed = None;
    for _ in 0..TRIES {
        let (file, made) = match open(path) {
            Ok(Some(opened)) => opened,
            // Its owner deleted it just now, so somebody is using it.
            Ok(None) => {
                failed = None;
                continue;
            }
            Err(e) if out_of_handles(&e) => return Err(e),
            Err(e) if in_use(&e) => return Ok(None),
            Err(e) => {
                failed = Some(e);
                continue;
            }
        };
        failed = None;
        match file.try_lock() {
            Ok(()) if is_at(&file, path) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if is_at(&file, path) => return Ok(None),
            // Its owner deleted it after the open, so this lock guards nothing.
            Ok(()) | Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(TryLockError::Error(e)) => {
                drop(file);
                if made {
                    let _ = std::fs::remove_file(path);
                }
                return Err(e);
            }
        }
    }
    failed.map_or(Ok(None), Err)
}

/// Locks the file at `path`, which must exist, as one of several that share it; None when another
/// process has it for itself.
pub(crate) fn try_share(path: &Path) -> io::Result<Option<File>> {
    let file = File::open(path)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

// The lock file, opened for writing as NFS wants it for an exclusive lock, and whether this
// call created it; None when it was there and is gone again. A link is refused and a FIFO
// never blocks.
fn open(path: &Path) -> io::Result<Option<(File, bool)>> {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    // Shared for reading and writing but not for deleting, so a release cannot delete the file
    // while another process has it open.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x1 | 0x2);
    match options.clone().create_new(true).open(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match options.open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            opened => opened.map(|file| Some((file, false))),
        },
        made => made.map(|file| Some((file, true))),
    }
}

// Whether `path` still names `file`: on Unix an owner deletes the file while others may have it
// open, and a lock on a deleted file keeps nobody out.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_at(_: &File, _: &Path) -> bool {
    true
}

// Whether another process has the file open and shares it with nobody.
fn in_use(e: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION
    cfg!(windows) && e.raw_os_error() == Some(32)
}

fn out_of_handles(e: &io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::EMFILE, libc::ENFILE];
    // ERROR_TOO_MANY_OPEN_FILES
    #[cfg(not(unix))]
    let codes = [4];
    e.raw_os_error().is_some_and(|code| codes.contains(&code))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn a_lock_that_does_not_answer_is_given_up_and_freed_when_it_comes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.lock");
        let slow = Locker::with_try(|path| {
            thread::sleep(Duration::from_millis(500));
            try_take(path)
        });
        let limit = Duration::from_millis(50);
        let late = slow.lock_within(&path, Duration::ZERO, limit);
        assert!(matches!(late, Locked::NoAnswer));
        // The next one is not asked for at all, so it does not wait either.
        let start = Instant::now();
        let next = slow.lock_within(&path, Duration::ZERO, LONG);
        assert!(matches!(next, Locked::NoAnswer));
        assert!(start.elapsed() < Duration::from_millis(400));
        let start = Instant::now();
        while !path.exists()
            || slow
                .stuck
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|a| !a.is_finished())
        {
            assert!(start.elapsed() < LONG, "the late request never ended");
            thread::sleep(POLL);
        }
        let again = slow.lock_within(&path, Duration::ZERO, LONG);
        assert!(matches!(again, Locked::Held(_)), "{again:?}");
    }

    #[test]
    fn a_held_lock_is_asked_for_once_without_a_wait() {
        let asked = Arc::new(Mutex::new(0));
        let count = Arc::clone(&asked);
        let locker = Locker::with_try(move |_| {
            *count.lock().unwrap() += 1;
            Ok(None)
        });
        let busy = locker.lock_within(Path::new("a.lock"), Duration::ZERO, LONG);
        assert!(matches!(busy, Locked::Busy), "{busy:?}");
        thread::sleep(POLL * 10);
        assert_eq!(*asked.lock().unwrap(), 1);
    }

    #[test]
    fn a_write_lock_rests_after_a_silent_disk_and_is_then_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        let asked = Arc::new(Mutex::new(0));
        let count = Arc::clone(&asked);
        let lock = WriteLock {
            locker: Locker::with_try(move |path| {
                let mut asked = count.lock().unwrap();
                *asked += 1;
                if *asked == 1 {
                    thread::sleep(Duration::from_millis(500));
                }
                try_take(path)
            }),
            ..WriteLock::new(Duration::from_millis(200))
        };
        assert!(lock.hold(&path).is_none());
        // By now the late request has ended, so only the lock's own memory keeps it from asking.
        thread::sleep(Duration::from_millis(1000));
        assert!(lock.hold(&path).is_none());
        assert_eq!(*asked.lock().unwrap(), 1);
        *lock.quiet_until.lock().unwrap() = Some(Instant::now());
        assert!(lock.hold(&path).is_some(), "the rest is over");
    }

    #[test]
    fn a_held_lock_is_waited_for_as_long_as_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/a.lock");
        let (a, b) = (Locker::default(), Locker::default());
        let Locked::Held(file) = a.lock_within(&path, Duration::ZERO, LONG) else {
            panic!("a free lock");
        };
        let now = b.lock_within(&path, Duration::ZERO, LONG);
        assert!(matches!(now, Locked::Busy), "{now:?}");
        let wait = Duration::from_millis(60);
        let start = Instant::now();
        let still = b.lock_within(&path, wait, wait);
        assert!(matches!(still, Locked::Busy), "{still:?}");
        assert!(start.elapsed() >= wait);
        thread::scope(|s| {
            s.spawn(move || {
                thread::sleep(wait);
                drop(file);
            });
            let freed = b.lock_within(&path, LONG, LONG);
            assert!(matches!(freed, Locked::Held(_)), "{freed:?}");
        });
    }
}
