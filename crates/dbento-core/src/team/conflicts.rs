//! The local side of every pull conflict, kept in the workspace's git folder until the user
//! settles it. Each conflict is a numbered folder of its own, so none replaces another.

use std::fs;
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::settle::second_name;
use crate::file_look::Look;
use crate::git::{ConflictKind, GitOptions, SyncError, folders_of, git_dir, ids_on_disk, on_disk};
use crate::paths::StatePaths;

/// The store's folder in the git folder.
const ROOT: &str = "dbento-conflicts";
/// In an entry, the folder that holds the local text at its own path.
const MINE: &str = "mine";
/// In an entry, the folder that holds an empty file at the path of a local delete.
const DELETED: &str = "deleted";
/// In an entry, the kind and the git id of what the pull put at the path, a line each.
const ABOUT: &str = "about";
/// An entry that is being written. Nothing refers to it yet.
const NEW: &str = "new-";
/// An entry that is settled and being deleted.
const OLD: &str = "old-";
/// A file taken out of the workspace while a conflict is settled.
const MOVING: &str = "moving-";

/// One conflict that waits for the user's choice, with the local side it keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenConflict {
    /// The path relative to the workspace, `/`-separated; what is not UTF-8 in it is replaced.
    pub path: String,
    /// How the two sides differed.
    pub kind: ConflictKind,
    /// Eight hex digits that stand for this version of this path.
    pub code: String,
    /// The file that keeps the local text; `None` when the local side is a delete.
    pub copy: Option<PathBuf>,
    /// Whether the folder now holds a text that is neither the one the pull put there nor the
    /// local side, so that keeping mine has to ask.
    pub changed: bool,
    /// Why the user's last choice for it failed, as far as the running sync knows.
    pub why: Option<String>,
}

impl OpenConflict {
    /// The code of `text` in the folder at this conflict's path, for
    /// [`Settle::replace`](super::Settle::replace): with it, keeping mine replaces that text and no
    /// other. For a path that is not UTF-8 it matches nothing.
    pub fn code_there(&self, text: &[u8]) -> String {
        code_on_disk(self.path.as_bytes(), &hex::encode(Sha256::digest(text)))
    }

    /// Whether [`KeepBoth`](super::Resolution::KeepBoth) can save the local side under a second name.
    pub fn can_keep_both(&self) -> bool {
        self.copy.is_some() && second_name(&self.path).is_some()
    }
}

/// What a pull put at a conflicted path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Put {
    /// The team has nothing there.
    Nothing,
    /// The git id of the team's file.
    Id(String),
    /// Nobody knows, so every text there has to be asked about.
    Unknown,
}

impl Put {
    fn word(&self) -> &str {
        match self {
            Put::Nothing => "-",
            Put::Id(id) => id,
            Put::Unknown => "?",
        }
    }

    fn from_word(word: &str) -> Put {
        match word {
            "-" => Put::Nothing,
            id if id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Put::Id(id.to_owned())
            }
            _ => Put::Unknown,
        }
    }
}

/// One saved version of a path.
#[derive(Debug, Clone)]
pub(crate) struct Saved {
    /// The path relative to the workspace, `/`-separated, as git's bytes.
    pub(crate) path: Vec<u8>,
    pub(crate) kind: ConflictKind,
    pub(crate) put: Put,
    /// Where the local text is, or the empty mark of a delete.
    pub(crate) file: PathBuf,
    pub(crate) deleted: bool,
    /// The SHA-256 of the local text, in hex.
    pub(crate) sum: String,
    /// The entry's folder; `None` for a file of a released version.
    entry: Option<PathBuf>,
}

impl Saved {
    /// The file that keeps the local text; `None` for a delete.
    pub(crate) fn copy(&self) -> Option<PathBuf> {
        (!self.deleted).then(|| self.file.clone())
    }

    pub(crate) fn code(&self) -> String {
        let what = if self.deleted { DELETED } else { MINE };
        code(&self.path, what, &self.sum)
    }
}

/// The eight hex digits for a text of `path`, by its sum. `what` tells apart a saved text, a saved
/// delete and the text in the folder.
fn code(path: &[u8], what: &str, sum: &str) -> String {
    let mut all = Sha256::new();
    for part in [path, what.as_bytes(), sum.as_bytes()] {
        all.update(part);
        all.update(b"\0");
    }
    hex::encode(&all.finalize()[..4])
}

/// The code of the text with `sum` that stands at `path` in the workspace.
pub(crate) fn code_on_disk(path: &[u8], sum: &str) -> String {
    code(path, "disk", sum)
}

/// What stands at a path, no link followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum There {
    /// Nothing, or no folder to hold it.
    Nothing,
    Folder,
    /// A regular file, by the SHA-256 of its text.
    File(String),
    /// A link, by the SHA-256 of where it leads, which is never that of a file's text.
    Link(String),
    /// A pipe, a device or the like.
    Other,
}

impl There {
    pub(crate) fn at(path: &Path) -> io::Result<There> {
        let looked = path.symlink_metadata().and_then(|meta| {
            Ok(if meta.is_symlink() {
                let to = fs::read_link(path)?;
                let text = [b"link\0", to.as_os_str().as_encoded_bytes()].concat();
                There::Link(sum(&mut text.as_slice())?)
            } else if meta.is_dir() {
                There::Folder
            } else if meta.is_file() {
                There::File(sum(&mut Look::regular(path)?)?)
            } else {
                There::Other
            })
        });
        match looked {
            Err(e) if is_missing(&e) => Ok(There::Nothing),
            looked => looked,
        }
    }

    /// The sum of a file's or a link's text.
    pub(crate) fn sum(&self) -> Option<&str> {
        match self {
            There::File(sum) | There::Link(sum) => Some(sum),
            There::Nothing | There::Folder | There::Other => None,
        }
    }
}

fn is_missing(e: &io::Error) -> bool {
    use io::ErrorKind::{NotADirectory, NotFound};
    matches!(e.kind(), NotFound | NotADirectory)
}

fn sum(text: &mut dyn Read) -> io::Result<String> {
    let mut all = Sha256::new();
    let mut buf = [0; 16 * 1024];
    loop {
        match text.read(&mut buf) {
            Ok(0) => return Ok(hex::encode(all.finalize())),
            Ok(n) => all.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The conflicts of one workspace that wait for the user. It is part of the clone: it moves with
/// the folder, and every clone and worktree has its own.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConflictStore {
    /// The workspace.
    dir: PathBuf,
    root: PathBuf,
    /// Where released versions kept copies, and beside it marks of deletes, each at its own path.
    /// Read, never written.
    released: Option<(PathBuf, PathBuf)>,
}

impl ConflictStore {
    /// The store of workspace `dir`. Copies that released versions kept under
    /// `paths.team_conflicts` belong to it as long as the folder has not moved since.
    pub fn open(
        paths: &StatePaths,
        dir: &Path,
        opts: &GitOptions,
    ) -> Result<ConflictStore, SyncError> {
        Ok(ConflictStore::at(paths, dir, &git_dir(dir, opts)?)?)
    }

    /// The same where the git folder is known.
    pub(crate) fn at(paths: &StatePaths, dir: &Path, git_dir: &Path) -> io::Result<ConflictStore> {
        let canonical = fs::canonicalize(dir)?;
        let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
        let name = hex::encode(&digest[..8]);
        Ok(ConflictStore {
            released: Some((
                paths.team_conflicts.join(&name),
                paths.team_conflicts.join(format!("{name}.deleted")),
            )),
            ..ConflictStore::without_released(dir, git_dir)
        })
    }

    fn without_released(dir: &Path, git_dir: &Path) -> ConflictStore {
        ConflictStore {
            dir: dir.to_owned(),
            root: git_dir.join(ROOT),
            released: None,
        }
    }

    /// Every open conflict, by path and newest first. It asks git at most once about the files in
    /// the folder, and not at all when no conflict is open.
    pub fn list(&self, opts: &GitOptions) -> Result<Vec<OpenConflict>, SyncError> {
        let mut all = self.saved()?;
        all.sort_by(|a, b| a.path.cmp(&b.path));
        // Of a file that cannot be read, nobody can say that it is the one the pull put there.
        let there: Vec<There> = all
            .iter()
            .map(|s| There::at(&on_disk(&self.dir, &s.path)).unwrap_or(There::Other))
            .collect();
        let mut asked = Vec::new();
        for (saved, there) in all.iter().zip(&there) {
            if let (Put::Id(_), There::File(_)) = (&saved.put, there) {
                asked.push(saved.path.as_slice());
            }
        }
        let mut ids = ids_on_disk(&self.dir, &asked, opts)?.into_iter();
        let list = all.iter().zip(&there).map(|(saved, there)| {
            let as_put = match (&saved.put, there) {
                (Put::Id(put), There::File(_)) => ids.next().flatten().as_ref() == Some(put),
                _ => false,
            };
            let as_mine = !saved.deleted && *there == There::File(saved.sum.clone());
            OpenConflict {
                path: String::from_utf8_lossy(&saved.path).into_owned(),
                kind: saved.kind,
                code: saved.code(),
                copy: saved.copy(),
                changed: match there {
                    There::Nothing | There::Folder => false,
                    There::File(_) | There::Link(_) | There::Other => !as_put && !as_mine,
                },
                why: None,
            }
        });
        Ok(list.collect())
    }

    /// Every saved version, newest first, each text of a path once.
    pub(crate) fn saved(&self) -> io::Result<Vec<Saved>> {
        let mut codes = std::collections::HashSet::new();
        let mut all = self.all()?;
        all.retain(|saved| codes.insert(saved.code()));
        Ok(all)
    }

    /// Every entry, newest first, then the marks and the copies of released versions.
    fn all(&self) -> io::Result<Vec<Saved>> {
        let mut numbers = numbers(&self.root)?;
        numbers.sort_unstable_by(|a, b| b.cmp(a));
        let mut all = Vec::new();
        for n in numbers {
            let entry = self.root.join(n.to_string());
            match read_entry(&entry) {
                Ok(saved) => all.push(saved),
                // Settled by another process since the folder was listed.
                Err(_) if !entry.exists() => {}
                Err(e) => {
                    let text = format!(
                        "the saved conflict in {} cannot be read ({e}); update Dbento, or move \
                         that folder away, then try again",
                        entry.display()
                    );
                    return Err(io::Error::new(e.kind(), text));
                }
            }
        }
        let Some((copies, marks)) = &self.released else {
            return Ok(all);
        };
        for (folder, deleted) in [(marks, true), (copies, false)] {
            for (path, file) in files_in(folder)? {
                if !file.is_file() {
                    continue;
                }
                all.push(Saved {
                    path,
                    kind: kind_of(deleted),
                    put: Put::Unknown,
                    sum: sum(&mut fs::File::open(&file)?)?,
                    file,
                    deleted,
                    entry: None,
                });
            }
        }
        Ok(all)
    }

    /// Saves `mine`, a delete when `None`, as the newest version of `path`. An older entry with the
    /// same text goes, as this one knows what the team has now. Needs the repository lock.
    pub(crate) fn add(
        &self,
        path: &[u8],
        kind: ConflictKind,
        put: &Put,
        mine: Option<&[u8]>,
    ) -> io::Result<()> {
        self.sweep()?;
        let sum = sum(&mut mine.unwrap_or_default())?;
        let n = numbers(&self.root)?.into_iter().max().unwrap_or(0) + 1;
        let new = self.root.join(format!("{NEW}{n}"));
        let below = if mine.is_some() { MINE } else { DELETED };
        write_synced(
            &on_disk(&new.join(below), path),
            mine.unwrap_or_default(),
            &self.root,
        )?;
        let about = format!("{}\n{}\n", word(kind), put.word());
        write_synced(&new.join(ABOUT), about.as_bytes(), &self.root)?;
        let entry = self.root.join(n.to_string());
        fs::rename(&new, &entry)?;
        sync_folder(&self.root);
        // An entry nobody can read is told when the conflicts are listed; it must not stop a pull.
        for old in self.all().unwrap_or_default() {
            let same = old.path == path && old.deleted == mine.is_none() && old.sum == sum;
            if same && old.entry.as_ref() != Some(&entry) {
                self.discard(&old)?;
            }
        }
        Ok(())
    }

    /// Drops the version `settled`, wherever the same text of the path is saved. Needs the lock.
    pub(crate) fn forget(&self, settled: &Saved) -> io::Result<()> {
        let code = settled.code();
        for saved in self.all()? {
            if saved.code() == code {
                self.discard(&saved)?;
            }
        }
        Ok(())
    }

    fn discard(&self, saved: &Saved) -> io::Result<()> {
        if let Some(entry) = &saved.entry {
            // In one step, so that half an entry is never taken for a whole one.
            let name = entry.file_name().unwrap_or_default().to_string_lossy();
            let old = self.root.join(format!("{OLD}{name}"));
            fs::rename(entry, &old)?;
            return fs::remove_dir_all(old);
        }
        fs::remove_file(&saved.file)?;
        // Every folder that is empty now, up to the one of this workspace.
        let above = self
            .released
            .as_ref()
            .map(|(copies, marks)| [copies, marks]);
        let mut at = saved.file.parent();
        while let Some(folder) = at
            && above.iter().flatten().any(|root| folder.starts_with(root))
            && fs::remove_dir(folder).is_ok()
        {
            at = folder.parent();
        }
        Ok(())
    }

    /// Deletes what a stopped call left of entries that were never finished or already settled.
    fn sweep(&self) -> io::Result<()> {
        for name in names(&self.root)? {
            if name.starts_with(NEW) || name.starts_with(OLD) {
                fs::remove_dir_all(self.root.join(name))?;
            }
        }
        Ok(())
    }

    /// Prepares to take the file at `path` out of the workspace, in favour of a text with the sum
    /// `mine` or of nothing. `agreed` is the sum of the text that may go, and `known` tells that
    /// the team's history holds it.
    pub(crate) fn begin_move(
        &self,
        path: &[u8],
        agreed: &str,
        known: bool,
        mine: Option<&str>,
    ) -> io::Result<Moving> {
        let mut n = 1;
        while self.root.join(format!("{MOVING}{n}")).exists() {
            n += 1;
        }
        let dir = self.root.join(format!("{MOVING}{n}"));
        let known = if known { "team" } else { "asked" };
        let about = format!("{agreed}\n{known}\n{}\n", mine.unwrap_or("-"));
        let file = on_disk(&dir.join(OLD), path);
        create_private(file.parent().unwrap_or(&dir))?;
        write_synced(&dir.join(ABOUT), about.as_bytes(), &self.root)?;
        Ok(Moving { dir, file })
    }

    /// Ends a move: the file goes back where it was, unless something else is there by now. Then it
    /// is deleted if its text may go, and saved as a version of its own if not.
    pub(crate) fn end_move(&self, moving: &Moving) -> io::Result<()> {
        for (path, file) in files_in(&moving.dir.join(OLD))? {
            let named = |e: io::Error| {
                let path = String::from_utf8_lossy(&path);
                let text = format!(
                    "{path} was set aside while a conflict was settled and cannot be put back: {e}"
                );
                io::Error::new(e.kind(), text)
            };
            let moved = There::at(&file).map_err(named)?;
            if self.put_back(&path, &file).map_err(named)? {
                continue;
            }
            let there = There::at(&on_disk(&self.dir, &path)).unwrap_or(There::Other);
            let about = fs::read_to_string(moving.dir.join(ABOUT)).unwrap_or_default();
            let mut about = about.lines();
            let agreed = about.next().is_some_and(|sum| moved.sum() == Some(sum));
            let known = about.next() == Some("team");
            let mine_is_there = about.next().is_some_and(|sum| there.sum() == Some(sum));
            if there != moved && !(agreed && (known || mine_is_there)) {
                self.add_moved(&path, &file).map_err(named)?;
            }
        }
        fs::remove_dir_all(&moving.dir)
    }

    /// Saves the text of the moved `file` as a version of `path`.
    pub(crate) fn add_moved(&self, path: &[u8], file: &Path) -> io::Result<()> {
        let mut text = Vec::new();
        if file.is_symlink() {
            text = fs::read_link(file)?.into_os_string().into_encoded_bytes();
        } else {
            Look::regular(file)?.read_to_end(&mut text)?;
        }
        self.add(path, ConflictKind::BothChanged, &Put::Unknown, Some(&text))
    }

    /// Moves `file` to `path` in the workspace, unless something is there or a folder above it is
    /// none any more. Returns whether it did.
    fn put_back(&self, path: &[u8], file: &Path) -> io::Result<bool> {
        for (_, folder) in folders_of(path) {
            match on_disk(&self.dir, folder).symlink_metadata() {
                Ok(meta) if !meta.is_dir() => return Ok(false),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let target = on_disk(&self.dir, path);
        if let Some(folder) = target.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut from = tempfile::TempPath::try_from_path(file)?;
        // It is the user's file, which must outlive a move that fails.
        from.disable_cleanup(true);
        match from.persist_noclobber(&target) {
            Ok(()) => Ok(true),
            Err(e) if target.symlink_metadata().is_ok() => {
                drop(e);
                Ok(false)
            }
            Err(e) => Err(e.error),
        }
    }
}

/// A file on its way out of the workspace.
#[derive(Debug)]
pub(crate) struct Moving {
    dir: PathBuf,
    /// Where the file goes.
    pub(crate) file: PathBuf,
}

impl Moving {
    /// Forgets the move and deletes the file, if it came.
    pub(crate) fn delete(&self) -> io::Result<()> {
        fs::remove_dir_all(&self.dir)
    }
}

/// Finishes what a stopped call left in the store of workspace `dir`: files it had set aside go
/// back or are saved, before anybody takes them for deleted. Needs the lock.
pub(crate) fn finish_moves(dir: &Path, git_dir: &Path) -> io::Result<()> {
    let store = ConflictStore::without_released(dir, git_dir);
    for name in names(&store.root)? {
        if name.starts_with(MOVING) {
            let dir = store.root.join(name);
            store.end_move(&Moving {
                file: PathBuf::new(),
                dir,
            })?;
        }
    }
    store.sweep()
}

fn read_entry(entry: &Path) -> io::Result<Saved> {
    let damaged = || io::Error::new(io::ErrorKind::InvalidData, "it is incomplete");
    let about = match fs::read_to_string(entry.join(ABOUT)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        about => about?,
    };
    let mut about = about.lines();
    let (kind, put) = (about.next().unwrap_or(""), about.next().unwrap_or(""));
    for (below, deleted) in [(MINE, false), (DELETED, true)] {
        let Some((path, file)) = files_in(&entry.join(below))?.into_iter().next() else {
            continue;
        };
        return Ok(Saved {
            path,
            // A kind of a later version reads as the plain one.
            kind: from_word(kind).unwrap_or(kind_of(deleted)),
            put: Put::from_word(put),
            sum: sum(&mut fs::File::open(&file)?)?,
            file,
            deleted,
            entry: Some(entry.to_owned()),
        });
    }
    Err(damaged())
}

fn kind_of(deleted: bool) -> ConflictKind {
    if deleted {
        ConflictKind::DeletedLocally
    } else {
        ConflictKind::BothChanged
    }
}

fn word(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::BothChanged => "both_changed",
        ConflictKind::DeletedLocally => "deleted_locally",
        ConflictKind::DeletedRemotely => "deleted_remotely",
    }
}

fn from_word(kind: &str) -> Option<ConflictKind> {
    use ConflictKind::{BothChanged, DeletedLocally, DeletedRemotely};
    [BothChanged, DeletedLocally, DeletedRemotely]
        .into_iter()
        .find(|k| word(*k) == kind)
}

/// The names in the folder `dir`; none when it is missing.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    entries
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// The numbers of the entries in `root`.
fn numbers(root: &Path) -> io::Result<Vec<u64>> {
    Ok(names(root)?.iter().filter_map(|n| n.parse().ok()).collect())
}

/// Everything but folders below `dir`, sorted, with its `/`-separated path as git's bytes; nothing
/// when `dir` is missing.
fn files_in(dir: &Path) -> io::Result<Vec<(Vec<u8>, PathBuf)>> {
    let mut found = Vec::new();
    let mut folders = vec![(Vec::new(), dir.to_owned())];
    while let Some((above, folder)) = folders.pop() {
        let entries = match fs::read_dir(&folder) {
            Err(e) if folder == dir && e.kind() == io::ErrorKind::NotFound => break,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let mut path = above.clone();
            path.extend(entry.file_name().as_encoded_bytes());
            if entry.file_type()?.is_dir() {
                path.push(b'/');
                folders.push((path, entry.path()));
            } else {
                found.push((path, entry.path()));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Creates `folder` and what is missing above it for the owner alone: somebody who may read the
/// workspace may not read what was in it once.
fn create_private(folder: &Path) -> io::Result<()> {
    let mut all = fs::DirBuilder::new();
    all.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut all, 0o700);
    all.create(folder)
}

/// Writes a new file for the owner alone, with the folders above it, and sees them to the disk up
/// to `root`.
fn write_synced(path: &Path, text: &[u8], root: &Path) -> io::Result<()> {
    let folders = path.ancestors().skip(1);
    let folders: Vec<&Path> = folders.take_while(|f| f.starts_with(root)).collect();
    if let Some(folder) = folders.first() {
        create_private(folder)?;
    }
    let mut file = fs::File::options();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    let mut file = file.open(path)?;
    file.write_all(text)?;
    file.sync_all()?;
    for folder in folders {
        sync_folder(folder);
    }
    Ok(())
}

/// Sees new names in `folder` to the disk, where the system has a way to.
fn sync_folder(folder: &Path) {
    #[cfg(unix)]
    let _ = fs::File::open(folder).and_then(|folder| folder.sync_all());
    #[cfg(not(unix))]
    let _ = folder;
}
