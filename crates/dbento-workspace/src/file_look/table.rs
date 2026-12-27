//! The table of kept descriptors. Every descriptor in it closes in [`State::close_unused`], so
//! always under the mutex, which is a leaf: nothing is opened, read or locked while it is held.

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{DUCKDB_MAGIC, SQLITE_MAGIC, TooManyFiles};

#[cfg(test)]
mod tests;

/// How many descriptors may be kept or about to open at once.
const CAP: usize = 64;

/// The table every look and hold of the process shares.
pub(super) static TABLE: Table = Table::new();

/// Which files a look takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// Regular files only.
    Regular,
    /// Pipes and devices too.
    Any,
}

/// The file a descriptor is open on, whatever its names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Id {
    dev: u64,
    ino: u64,
}

impl Id {
    fn of(meta: &Metadata) -> Id {
        Id {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[derive(Debug)]
struct Kept {
    /// `None` when the open file could not be asked; such an entry is never reused.
    id: Option<Id>,
    /// Cloned and given back only under the mutex, so a count of one means unused.
    file: Arc<File>,
    /// What the looks that overlapped on it saw: `Some(true)` once one saw a possible database.
    may_be_database: Option<bool>,
    /// Whether the file had a name when it was opened, so that none later means deleted. Some
    /// filesystems never count names.
    was_linked: bool,
}

impl Kept {
    fn unused(&self) -> bool {
        Arc::strong_count(&self.file) == 1
    }
}

#[derive(Debug)]
struct State {
    /// Live engine connections.
    holds: usize,
    /// Opens under way, each of which may add an entry.
    reserved: usize,
    kept: Vec<Kept>,
}

impl State {
    fn give_back(&mut self, file: Arc<File>) {
        drop(file);
        self.close_unused();
    }

    /// The closing rule, and the only place a kept descriptor is closed: an unused one goes when
    /// no engine connection is live, or when its last looks saw that it is no database.
    fn close_unused(&mut self) {
        let no_holds = self.holds == 0;
        self.kept.retain_mut(|k| {
            if !k.unused() {
                return true;
            }
            let seen = k.may_be_database.take();
            !no_holds && seen != Some(false)
        });
    }

    /// Records what a look at `file` saw, for every descriptor of the same file: closing any of
    /// them drops the locks. A look that saw a possible database outweighs those it overlapped.
    fn saw(&mut self, file: &Arc<File>, may_be_database: bool) {
        let is_it = |k: &Kept| Arc::ptr_eq(&k.file, file);
        let id = self.kept.iter().find(|k| is_it(k)).and_then(|k| k.id);
        let same = |k: &Kept| is_it(k) || (id.is_some() && k.id == id);
        let mut seen = self.kept.iter().filter(|k| same(k));
        let any = may_be_database || seen.any(|k| k.may_be_database == Some(true));
        for k in self.kept.iter_mut().filter(|k| same(k)) {
            k.may_be_database = Some(any);
        }
    }
}

/// The system calls of a look, which tests replace to run one race in a fixed order.
struct Sys<'a> {
    open: &'a dyn Fn(&Path, bool) -> io::Result<File>,
    identify: &'a dyn Fn(&File) -> io::Result<Metadata>,
}

/// Opens `path` for reading; without `wait`, a FIFO with no writer opens at once.
fn open_file(path: &Path, wait: bool) -> io::Result<File> {
    let flags = if wait { 0 } else { libc::O_NONBLOCK };
    File::options().read(true).custom_flags(flags).open(path)
}

#[derive(Debug)]
pub(super) struct Table(Mutex<State>);

impl Table {
    const fn new() -> Table {
        Table(Mutex::new(State {
            holds: 0,
            reserved: 0,
            kept: Vec::new(),
        }))
    }

    // Every change is complete before anything can panic, so a poisoned state is taken over.
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn hold(&'static self) -> Hold {
        self.state().holds += 1;
        Hold(self)
    }

    pub(super) fn look(&'static self, path: &Path, kind: Kind) -> io::Result<Look> {
        let sys = Sys {
            open: &open_file,
            identify: &File::metadata,
        };
        self.look_through(path, kind, &sys)
    }

    fn look_through(&'static self, path: &Path, kind: Kind, sys: &Sys<'_>) -> io::Result<Look> {
        self.close_deleted();
        let meta = std::fs::metadata(path)?;
        if kind == Kind::Regular {
            if !meta.is_file() {
                return Err(not_regular(&meta));
            }
            if meta.len() == 0 {
                return Ok(self.reading(Source::Empty));
            }
        }
        if let Some(file) = self.reuse_or_reserve(meta.is_file().then(|| Id::of(&meta)))? {
            return Ok(self.reading(Source::Kept { file, at: 0 }));
        }
        let mut wait = !meta.is_file();
        loop {
            let file = (sys.open)(path, wait).inspect_err(|_| self.state().reserved -= 1)?;
            // The path may name another file than it did above, so only the open one is trusted.
            match (sys.identify)(&file) {
                Err(e) => {
                    let file = self.register(None, file);
                    self.state().give_back(file);
                    return Err(e);
                }
                Ok(meta) if meta.is_file() => {
                    let file = self.register(Some(&meta), file);
                    return Ok(self.reading(Source::Kept { file, at: 0 }));
                }
                Ok(meta) if kind == Kind::Regular => {
                    self.state().reserved -= 1;
                    return Err(not_regular(&meta));
                }
                // A pipe took the file's place: open it again, now waiting for its writer.
                Ok(_) if !wait => wait = true,
                Ok(_) => {
                    self.state().reserved -= 1;
                    return Ok(self.reading(Source::Stream(file)));
                }
            }
        }
    }

    fn reading(&'static self, from: Source) -> Look {
        Look { table: self, from }
    }

    /// The kept descriptor of `id`, or `None` with a slot reserved for the caller's open.
    fn reuse_or_reserve(&self, id: Option<Id>) -> io::Result<Option<Arc<File>>> {
        let mut state = self.state();
        if let Some(k) = state.kept.iter().find(|k| id.is_some() && k.id == id) {
            return Ok(Some(Arc::clone(&k.file)));
        }
        if state.kept.len() + state.reserved >= CAP {
            return Err(io::Error::other(TooManyFiles));
        }
        state.reserved += 1;
        Ok(None)
    }

    /// Turns the caller's slot into an entry, never merged with one of the same file: merging
    /// would close a descriptor. Give the clone back with [`State::give_back`].
    fn register(&self, meta: Option<&Metadata>, file: File) -> Arc<File> {
        let file = Arc::new(file);
        let mut state = self.state();
        state.reserved -= 1;
        state.kept.push(Kept {
            id: meta.map(Id::of),
            file: Arc::clone(&file),
            may_be_database: None,
            was_linked: meta.is_some_and(|m| m.nlink() > 0),
        });
        file
    }

    /// Ends a look at `file`. Its head is read outside the mutex, and only while a hold is live.
    fn end(&self, file: Arc<File>, read: impl FnOnce(&File) -> io::Result<Vec<u8>>) {
        let mut state = self.state();
        if state.holds > 0 {
            drop(state);
            let may_be = read(&file).map_or(true, |head| may_be_database(&head));
            state = self.state();
            state.saw(&file, may_be);
        }
        state.give_back(file);
    }

    /// Closes the unused descriptors of deleted files.
    fn close_deleted(&self) {
        let unused: Vec<_> = {
            let state = self.state();
            let unused = state.kept.iter().filter(|k| k.was_linked && k.unused());
            unused.map(|k| Arc::clone(&k.file)).collect()
        };
        for file in unused {
            let deleted = file.metadata().is_ok_and(|m| m.nlink() == 0);
            let mut state = self.state();
            // Two owners are the table and this loop; a third is a look that began meanwhile.
            if deleted && Arc::strong_count(&file) == 2 {
                state.saw(&file, false);
            }
            state.give_back(file);
        }
    }
}

/// One live engine connection.
#[derive(Debug)]
pub(super) struct Hold(&'static Table);

impl Drop for Hold {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.holds -= 1;
        state.close_unused();
    }
}

#[derive(Debug)]
enum Source {
    /// A file that held nothing, never opened.
    Empty,
    /// A regular file, whose descriptor the table owns.
    Kept { file: Arc<File>, at: u64 },
    /// A pipe or device, which takes no locks and closes with its look.
    Stream(File),
}

#[derive(Debug)]
pub(super) struct Look {
    table: &'static Table,
    from: Source,
}

impl Read for Look {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.from {
            Source::Empty => Ok(0),
            Source::Kept { file, at } => {
                let n = file.read_at(buf, *at)?;
                *at += n as u64;
                Ok(n)
            }
            Source::Stream(file) => file.read(buf),
        }
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        if let Source::Kept { file, .. } = std::mem::replace(&mut self.from, Source::Empty) {
            self.table.end(file, head_of);
        }
    }
}

/// The error of a look that takes regular files only; a directory's is that of reading one.
fn not_regular(meta: &Metadata) -> io::Error {
    if meta.is_dir() {
        io::Error::from_raw_os_error(libc::EISDIR)
    } else {
        io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
    }
}

/// The first 16 bytes of `file`, fewer for a shorter one.
fn head_of(file: &File) -> io::Result<Vec<u8>> {
    let mut head = [0; 16];
    let mut len = 0;
    while let Some(rest) = head.get_mut(len..).filter(|r| !r.is_empty()) {
        match file.read_at(rest, len as u64) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(head.into_iter().take(len).collect())
}

/// Whether a file starting with `head`, its first 16 bytes or all of a shorter one, may be a
/// database file an engine here has locked, one still being created included.
fn may_be_database(head: &[u8]) -> bool {
    let zeros = |bytes: &[u8]| bytes.iter().all(|b| *b == 0);
    let shm = 3_007_000_u32.to_ne_bytes();
    // SQLite may write later pages before page 1, and on some volumes a lone `S` first.
    zeros(head)
        || head.strip_prefix(b"S").is_some_and(zeros)
        || SQLITE_MAGIC.starts_with(head)
        || head.get(8..12) == Some(DUCKDB_MAGIC.as_slice())
        // The -shm file, which SQLite cuts to 3 bytes while it holds its lock.
        || head.starts_with(&shm)
        || shm.starts_with(head)
}
