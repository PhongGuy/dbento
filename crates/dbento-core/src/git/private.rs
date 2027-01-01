//! The note of what git hides in this workspace. It outlives the rules: a file that one of them kept
//! on this machine stays here once the rule is gone, until the user says otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::base::{Renamed, hold_renamed};
use super::commit::{
    WORKSPACE_PATHS, ensure_on_branch, local, rev, sendable, unstage, with_identity, with_paths,
};
use super::land::undo_landing;
use super::left_out::{
    By, Rule, by_name, has_own_rules, hidden, is_no_other, is_our_name, named_folder, our_name,
    own_rules,
};
use super::lock::{git_dir, hold, repo_lock};
use super::rules::hid_by;
use super::run::git_fed;
use super::scratch::private_folder;
use super::shape::{
    Held, Spot, folders_of, held, is_plain_file, missing_or_readable, on_disk, paths,
    pathspec_file, refuse_swapped, spot, under,
};
use super::way::{few, first};
use super::{GitError, GitOptions, SAVE_MESSAGE, SyncError};
use crate::team::{Binding, Role};
use crate::{Databases, Workspace};

const NOTE: &str = "dbento-private";
/// The version of the format, the note's first record.
const VERSION: &str = "1";
/// The last record, by which a note that was cut short is told from a whole one.
const END: &[u8] = b"end";

/// Why the note of the user's private files cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NoteTrouble {
    /// A newer Dbento wrote it.
    Newer,
    /// It is cut short or holds something else.
    Damaged,
    /// Reading it failed for this reason.
    Unreadable(String),
    /// Writing it failed for this reason.
    Unwritable(String),
}

/// The text of [`SyncError::PrivateNote`]. It never says to delete the note, as that would share the
/// files the user keeps here.
pub(super) fn told(path: &Path, why: &NoteTrouble) -> String {
    let path = path.display();
    match why {
        NoteTrouble::Newer => format!(
            "A newer Dbento wrote the list of your private files, {path}. Update Dbento, then sync \
             again. Nothing was sent."
        ),
        NoteTrouble::Damaged => format!(
            "The list of your private files, {path}, is damaged. Leave it there, or they could be \
             sent. To go on, join the workspace again in a new folder and copy over what you want \
             to share. Nothing was sent."
        ),
        NoteTrouble::Unreadable(why) => format!(
            "The list of your private files, {path}, cannot be read: {why}. Allow access to it, \
             then sync again. Nothing was sent."
        ),
        NoteTrouble::Unwritable(why) => format!(
            "The list of your private files, {path}, cannot be written: {why}. Make room or allow \
             access, then sync again. Nothing was sent."
        ),
    }
}

/// What is to happen with a file the note covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    /// The user has not said yet.
    Open,
    /// It stays here.
    Kept,
}

/// A path that was hidden, with a trailing `/` when it was a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: Vec<u8>,
    answer: Answer,
}

/// Where a file of the team's came from that moved with its connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Moved {
    from: Vec<u8>,
    /// Whether it is no longer there on disk. Until then the move has not come.
    is_gone: bool,
}

/// A file of the team's that was seen to have left its old name. Unlike [`Moved`] it outlives the copy
/// at the new name, for the question about it, and lets nothing at that name through.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    /// Its new name.
    to: Vec<u8>,
    /// Whether a rule was seen to keep the copy here. Once the copy is gone, the rules of the day decide
    /// otherwise.
    sure: bool,
}

/// Where the note writes a [`Kept`] that is sure, and one that is not: as a move to a path that no file
/// of git's ever has, which older versions read as a move that never came.
const SURE: &[u8] = b".git/dbento-kept/";
const UNSURE: &[u8] = b".git/dbento-gone/";

/// What is at the new name of a file that moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum At {
    /// The file itself.
    Copy,
    Nothing,
    /// Something else.
    Other,
}

/// A file of the team's that moved with its connection to where a rule keeps it here, unlike before:
/// a save would take it from the team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stuck {
    pub(super) from: Vec<u8>,
    pub(super) to: Vec<u8>,
    pub(super) at: At,
}

/// Which moves [`Note::arrived`] is to judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Those {
    All,
    /// Those whose file is at its new name.
    Copies,
}

/// A file of the team's that is no longer at its old name.
struct LeftOld<'a> {
    from: &'a [u8],
    to: &'a [u8],
    /// Whether it is at the new one.
    is_copy: bool,
    /// Whether a rule was seen to keep it here.
    sure: bool,
}

impl LeftOld<'_> {
    fn stuck(&self, dir: &Path) -> Result<Stuck, SyncError> {
        let at = match spot(dir, self.to)? {
            Spot::Missing => At::Nothing,
            Spot::File if self.is_copy => At::Copy,
            Spot::File | Spot::Folder | Spot::Other => At::Other,
        };
        Ok(Stuck {
            from: self.from.to_vec(),
            to: self.to.to_vec(),
            at,
        })
    }
}

/// The files of the team's that moved to a name under which git does not take them as new.
#[derive(Debug, Default)]
pub(super) struct Arrived {
    /// Those that go along for the team, by their new names.
    pub(super) follow: Vec<Vec<u8>>,
    pub(super) stuck: Vec<Stuck>,
    /// The old names of those that no rule keeps here.
    free: Vec<Vec<u8>>,
    /// The old and new names of those that one was seen to.
    kept: Vec<(Vec<u8>, Vec<u8>)>,
}

/// How the user sent a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// With a yes to all that waited, which ends their question.
    Yes,
    /// Added in git by itself, which says nothing of the others.
    Alone,
}

/// What the note says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Note {
    /// The commit up to which the new files were judged.
    pub(super) head: Option<String>,
    /// By [`folded`] path, so that a disk that ignores case cannot free a file.
    entries: BTreeMap<Vec<u8>, Entry>,
    /// The team's files that move with their connection, by their new names. Nothing holds them back,
    /// so they are kept apart from what is private and found by the very bytes of the name.
    moved: BTreeMap<Vec<u8>, Moved>,
    /// Those that have left their old names, by these: two of them may come to have one new name. With
    /// such a file back its move is over, and none that is still to come.
    kept: BTreeMap<Vec<u8>, Kept>,
    /// The files under an entry that are saved for the team, by their very names, until its branch has
    /// them. Until then the entries stay, and the user can take the files back.
    sent: BTreeMap<Vec<u8>, Sent>,
}

/// The folder `path` as a text names it, with a `/` at its end.
fn shown(path: &[u8]) -> String {
    format!("{}/", String::from_utf8_lossy(path))
}

/// `path` without a trailing `/` and without regard to case.
fn folded(path: &[u8]) -> Vec<u8> {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    let mut out = Vec::with_capacity(path.len());
    for chunk in path.utf8_chunks() {
        // By way of the capital, as some letters have two small forms, and first of the small one, as
        // some have two capitals.
        let chars = chunk.valid().chars().flat_map(char::to_lowercase);
        let chars = chars.flat_map(char::to_uppercase);
        let text: String = chars.flat_map(char::to_lowercase).collect();
        out.extend(text.as_bytes());
        out.extend(chunk.invalid());
    }
    out
}

/// The folder of the connection that the query `path` belongs to.
fn connection_folder(path: &[u8]) -> &[u8] {
    folders_of(path).nth(1).map_or(path, |(_, folder)| folder)
}

impl Note {
    /// What the longest entry that fits says of `path`: each covers its own path and all below it.
    pub(super) fn answer(&self, path: &[u8]) -> Option<Answer> {
        if self.has_moved(path) {
            return None;
        }
        let key = folded(path);
        let end = self.covering(&key)?;
        let entry = &self.entries[&key[..end]];
        // The answer about a file says nothing of a folder that took its place.
        let itself = end == key.len() || entry.path.ends_with(b"/");
        Some(if itself { entry.answer } else { Answer::Open })
    }

    /// Whether the user has said that `path` stays on this machine.
    pub(super) fn is_kept(&self, path: &[u8]) -> bool {
        self.answer(path) == Some(Answer::Kept)
    }

    /// Whether `path` is a file of the team's that has moved there with its connection.
    pub(super) fn has_moved(&self, path: &[u8]) -> bool {
        self.moved.get(path).is_some_and(|m| m.is_gone)
    }

    /// Notes that `path` waits for an answer, unless an entry covers it or it is the team's.
    fn ask_about(&mut self, path: &[u8]) {
        if !self.has_moved(path) {
            self.add(path);
        }
    }

    /// Whether `path` is where a file of the team's was that has moved with its connection.
    pub(super) fn has_left(&self, path: &[u8]) -> bool {
        let mut moved = self.moved.values();
        self.kept.contains_key(path) || moved.any(|m| m.is_gone && m.from == path)
    }

    /// The files of the team's that have moved with their connection to a name under which git does not
    /// take them as new, unlike those of `new`. They count while commit `head` has them under the old
    /// name and the index not yet under the new one. One follows where only its new name keeps it here,
    /// or one rule of the user's own alone that hid it before too; it is stuck below any other. One
    /// whose copy is gone from the new name is stuck where a rule was seen to keep it here, or would by
    /// now; with `Those::Copies` it is left out. Goes by the disk as it is now, not as the note was read.
    pub(super) fn arrived(
        &self,
        dir: &Path,
        head: &str,
        new: &[Vec<u8>],
        those: Those,
        opts: &GitOptions,
    ) -> Result<Arrived, SyncError> {
        if self.clone().on(dir)?.left(dir, those).is_empty() {
            return Ok(Arrived::default());
        }
        let new: BTreeSet<&[u8]> = new.iter().map(Vec::as_slice).collect();
        let team = queries_of(dir, head, opts)?;
        let held = local(&["ls-files", "-z", "--", "queries"], dir, opts)?;
        let held: BTreeSet<&[u8]> = paths(&held).collect();
        // Looked at again, as a copy may have gone during those calls.
        let now = self.clone().on(dir)?;
        let mut left = now.left(dir, those);
        left.retain(|left| team.contains(left.from));
        let mut arrived = Arrived::default();
        let mut due = Vec::new();
        for left in left {
            if left.is_copy && (new.contains(left.to) || held.contains(left.to)) {
                arrived.free.push(left.from.to_vec());
            } else if !left.is_copy && left.sure {
                arrived.stuck.push(left.stuck(dir)?);
            } else {
                due.push(left);
            }
        }
        let follow = follow(dir, head, &due, opts)?;
        for (left, follows) in due.into_iter().zip(follow) {
            // One that went meanwhile may have taken the rule along that was seen before.
            let is_lost = left.sure && !is_plain_file(dir, left.to);
            if !follows || is_lost {
                arrived.stuck.push(left.stuck(dir)?);
                if left.is_copy {
                    arrived.kept.push((left.from.to_vec(), left.to.to_vec()));
                }
            } else if left.is_copy {
                arrived.follow.push(left.to.to_vec());
                arrived.free.push(left.from.to_vec());
            }
        }
        Ok(arrived)
    }

    /// The files of the team's that have left their old names: each copy at a new one, and with
    /// `Those::All` each file without any, once.
    fn left(&self, dir: &Path, those: Those) -> Vec<LeftOld<'_>> {
        let (mut left, mut gone) = (Vec::new(), BTreeMap::new());
        let one = |from, to, is_copy| LeftOld {
            from,
            to,
            is_copy,
            sure: self.kept.get(from).is_some_and(|k| k.sure),
        };
        for (to, moved) in self.moved.iter().filter(|(_, m)| m.is_gone) {
            if is_plain_file(dir, to) {
                left.push(one(&moved.from[..], &to[..], true));
            } else {
                gone.insert(&moved.from[..], &to[..]);
            }
        }
        if those == Those::All {
            gone.extend(self.kept.iter().map(|(from, k)| (&from[..], &k.to[..])));
            gone.retain(|from, _| !left.iter().any(|copy| copy.from == *from));
            left.extend(gone.into_iter().map(|(from, to)| one(from, to, false)));
        }
        left
    }

    /// Goes by the disk as it is: which common folders there are now, and which files have moved. A
    /// move is still to come with the file where it was, and has come with it at its new name alone.
    /// It has ended with one at both or at neither, or with one back that had come: whatever is at the
    /// new name then is another file. With one at neither the question about it stays open, and ends
    /// with the file back.
    fn on(mut self, dir: &Path) -> Result<Note, SyncError> {
        self.ask_about_common(dir);
        let mut left = Vec::new();
        for (to, mut moved) in std::mem::take(&mut self.moved) {
            moved.is_gone = spot(dir, &moved.from)? == Spot::Missing;
            let is_there = spot(dir, &to)? != Spot::Missing;
            if moved.is_gone {
                left.push((moved.from.clone(), to.clone(), is_there));
            }
            if moved.is_gone == is_there && (is_there || !self.kept.contains_key(&moved.from)) {
                self.moved.insert(to, moved);
            }
        }
        // One that is at a new name goes by that.
        left.sort_by_key(|(.., is_there)| !is_there);
        for (from, to, is_there) in left {
            let kept = self.kept.entry(from).or_insert_with(|| Kept {
                to: to.clone(),
                sure: false,
            });
            if is_there && spot(dir, &kept.to)? == Spot::Missing {
                kept.to = to;
            }
        }
        for (from, kept) in std::mem::take(&mut self.kept) {
            // A folder in its place is no file that is back.
            if matches!(spot(dir, &from)?, Spot::Missing | Spot::Folder) {
                self.kept.insert(from, kept);
            }
        }
        Ok(self)
    }

    /// How much of `key` is the longest entry that fits.
    fn covering(&self, key: &[u8]) -> Option<usize> {
        let mut end = key.len();
        while !self.entries.contains_key(&key[..end]) {
            end = key[..end].iter().rposition(|&b| b == b'/')?;
        }
        Some(end)
    }

    /// Notes that `path` was hidden, unless an entry covers it.
    pub(super) fn add(&mut self, path: &[u8]) {
        if self.answer(path).is_none() {
            self.put(path.to_vec(), Answer::Open);
        }
    }

    fn put(&mut self, path: Vec<u8>, answer: Answer) {
        self.entries.insert(folded(&path), Entry { path, answer });
    }

    /// Takes out the open entries that cover `path`, up to the first that is kept: no yes ends that.
    fn end_question(&mut self, path: &[u8]) {
        let key = folded(path);
        while let Some(end) = self.covering(&key) {
            if self.entries[&key[..end]].answer == Answer::Kept {
                break;
            }
            self.entries.remove(&key[..end]);
        }
    }

    /// The user keeps `files` here, which open entries cover. A folder of their own is kept whole, with
    /// what will ever be in it. Of a common one only the files are, and its entry goes, which the
    /// second value tells.
    fn keep(&mut self, files: &Askable, common: &Common) -> (KeptHere, bool) {
        let mut kept = KeptHere::default();
        let mut gone = BTreeSet::new();
        for file in &files.all {
            let (key, mut whole) = (folded(file), false);
            for (_, folder) in folders_of(&key) {
                let Some(entry) = self.entries.get_mut(folder) else {
                    continue;
                };
                let name = entry.path.strip_suffix(b"/");
                // The answer about a file says nothing of a folder that took its place.
                let is_open = name.is_none() || entry.answer == Answer::Open;
                let name = [name.unwrap_or(&entry.path), b"/"].concat();
                if common.has(folder) {
                    if is_open {
                        gone.insert(folder.to_vec());
                    }
                    continue;
                }
                let shown = String::from_utf8_lossy(&name).into_owned();
                if is_open {
                    *entry = Entry {
                        path: name,
                        answer: Answer::Kept,
                    };
                }
                kept.own.insert(shown);
                whole = true;
            }
            if !whole {
                self.put(file.clone(), Answer::Kept);
                match named_folder(file).filter(|_| files.by_name.contains(file)) {
                    Some(folder) => drop(kept.named.insert(shown(folder))),
                    None => kept.files = true,
                }
            } else if let Some(entry) = self.entries.get_mut(&key) {
                entry.answer = Answer::Kept;
            }
        }
        self.entries.retain(|key, _| !gone.contains(key));
        (kept, !gone.is_empty())
    }

    /// Asks again about each folder that was kept whole and is a common one by now.
    fn ask_about_common(&mut self, dir: &Path) {
        let is_whole = |e: &Entry| e.answer == Answer::Kept && e.path.ends_with(b"/");
        if !self.entries.values().any(is_whole) {
            return;
        }
        let common = Common::of(dir);
        for (key, entry) in &mut self.entries {
            if is_whole(entry) && common.has(key) {
                entry.answer = Answer::Open;
            }
        }
    }

    /// Notes that the team's file `from` is to move to `to`.
    fn put_moved(&mut self, from: Vec<u8>, to: Vec<u8>) {
        let is_gone = false;
        self.moved.insert(to, Moved { from, is_gone });
    }

    /// Notes that `path` is about to be saved for the team. With an entry over it, it waits for an
    /// answer again if it leaves the save.
    fn send(&mut self, path: &[u8], how: Sent) {
        self.add(path);
        self.sent.insert(path.to_vec(), how);
    }

    /// The files that are saved for the team, or have moved away from where they are, and that its
    /// branch lacks. One that is gone from the disk is the next save's to delete.
    fn unsent(&self, binding: &Binding, opts: &GitOptions) -> Result<BTreeSet<Vec<u8>>, SyncError> {
        if self.sent.is_empty() {
            return Ok(BTreeSet::new());
        }
        let dir = binding.dir.as_path();
        let (team, mine) = (team_files(binding, opts)?, files_of(dir, "HEAD", opts)?);
        let mut unsent = BTreeSet::new();
        for path in self.sent.keys().filter(|path| !team.contains(*path)) {
            let is_saved = mine.contains(path) || self.has_moved(path);
            if is_saved && spot(dir, path)? != Spot::Missing {
                unsent.insert(path.clone());
            }
        }
        Ok(unsent)
    }

    /// Enters each entry at or below `from`, a [`folded`] path of two parts, at `to` as well.
    fn carry(&mut self, from: &[u8], to: &[u8]) {
        let all = self.entries.iter();
        let inside = all.filter(|(key, _)| *key == from || under(key, from));
        let moved: Vec<Entry> = inside
            .map(|(_, entry)| {
                // A folded path may have another length, but never another number of parts.
                let mut slashes = entry.path.iter().enumerate().filter(|(_, b)| **b == b'/');
                let rest = slashes.nth(1).map_or(&b""[..], |(at, _)| &entry.path[at..]);
                Entry {
                    path: [to, rest].concat(),
                    answer: entry.answer,
                }
            })
            .collect();
        for entry in moved {
            self.put(entry.path, entry.answer);
        }
    }

    /// Whether any entry has this answer. One about a file is open for what is below it.
    fn has(&self, answer: Answer) -> bool {
        let is =
            |e: &Entry| e.answer == answer || (answer == Answer::Open && !e.path.ends_with(b"/"));
        self.entries.values().any(is)
    }

    /// Those of `files` with this answer, sorted.
    fn those_of(&self, files: &[Vec<u8>], answer: Answer) -> Vec<Vec<u8>> {
        let those = files.iter().filter(|p| self.answer(p) == Some(answer));
        let mut those: Vec<Vec<u8>> = those.cloned().collect();
        those.sort_unstable();
        those
    }

    fn to_bytes(&self) -> Vec<u8> {
        let head = self.head.iter().map(|id| format!("head {id}").into_bytes());
        let entries = self.entries.values().map(|entry| {
            let mark = match entry.answer {
                Answer::Open => b"? ",
                Answer::Kept => b"k ",
            };
            [mark.as_slice(), &entry.path].concat()
        });
        let moved = self.moved.iter();
        let moved =
            moved.flat_map(|(to, m)| [[b"m ", &to[..]].concat(), [b"f ", &m.from[..]].concat()]);
        let kept = self.kept.iter().flat_map(|(from, k)| {
            let at = if k.sure { SURE } else { UNSURE };
            [[b"m ", at, &k.to[..]].concat(), [b"f ", &from[..]].concat()]
        });
        let sent = self.sent.iter().map(|(path, how)| {
            let mark = match how {
                Sent::Yes => b"s ",
                Sent::Alone => b"a ",
            };
            [mark.as_slice(), path].concat()
        });
        let all = [VERSION.into()].into_iter().chain(head);
        let all = all.chain(entries).chain(moved).chain(kept).chain(sent);
        let mut out = Vec::new();
        for record in all.chain([END.to_vec()]) {
            out.extend(record);
            out.push(0);
        }
        out
    }

    fn from_bytes(bytes: &[u8]) -> Result<Note, NoteTrouble> {
        let mut records = bytes.split(|&b| b == 0);
        let version = records.next().and_then(|v| std::str::from_utf8(v).ok());
        let version = version.and_then(|v| v.parse::<u32>().ok());
        match version {
            Some(1) => {}
            Some(2..) => return Err(NoteTrouble::Newer),
            Some(0) | None => return Err(NoteTrouble::Damaged),
        }
        let mut note = Note::default();
        while let Some(record) = records.next() {
            let (mark, rest) = record.split_at(record.len().min(2));
            match mark {
                _ if record == END => {
                    let rest: Vec<&[u8]> = records.collect();
                    return if rest == [b""] {
                        Ok(note)
                    } else {
                        Err(NoteTrouble::Damaged)
                    };
                }
                b"? " if !rest.is_empty() => note.put(rest.to_vec(), Answer::Open),
                b"k " if !rest.is_empty() => note.put(rest.to_vec(), Answer::Kept),
                b"s " if !rest.is_empty() => drop(note.sent.insert(rest.to_vec(), Sent::Yes)),
                b"a " if !rest.is_empty() => drop(note.sent.insert(rest.to_vec(), Sent::Alone)),
                b"m " if !rest.is_empty() => {
                    let from = records.next().and_then(|r| r.strip_prefix(b"f "));
                    let from = from.filter(|from| !from.is_empty());
                    let from = from.ok_or(NoteTrouble::Damaged)?;
                    let (sure, unsure) = (rest.strip_prefix(SURE), rest.strip_prefix(UNSURE));
                    match sure.or(unsure) {
                        Some(b"") => return Err(NoteTrouble::Damaged),
                        Some(to) => {
                            let (to, sure) = (to.to_vec(), sure.is_some());
                            note.kept.insert(from.to_vec(), Kept { to, sure });
                        }
                        None => note.put_moved(from.to_vec(), rest.to_vec()),
                    }
                }
                _ => {
                    let id = record.strip_prefix(b"head ");
                    let id = id.and_then(|id| std::str::from_utf8(id).ok());
                    let hex =
                        |id: &&str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
                    let id = id.filter(hex).ok_or(NoteTrouble::Damaged)?;
                    note.head = Some(id.to_owned());
                }
            }
        }
        Err(NoteTrouble::Damaged)
    }
}

/// The folders where Dbento itself puts queries: a new file there is meant for the team.
struct Common {
    all: BTreeSet<Vec<u8>>,
    /// Those that have the name of a connection.
    connections: BTreeSet<Vec<u8>>,
}

impl Common {
    /// Those of the workspace `dir`: the roots, and one for each connection it has now and for each
    /// database that such a one names. Without a `dbento.toml` that can be read, the roots alone.
    fn of(dir: &Path) -> Common {
        let mut all = BTreeSet::from([b"queries".to_vec(), b"snippets".to_vec()]);
        let mut connections = BTreeSet::new();
        let ws = Workspace::open(dir).ok();
        for connection in ws.iter().flat_map(|ws| ws.connections()) {
            let folder = format!("queries/{}", connection.name());
            if let Some(Databases::Listed(names)) = connection.databases() {
                all.extend(
                    names
                        .iter()
                        .map(|n| folded(format!("{folder}/{n}").as_bytes())),
                );
            }
            connections.insert(folded(folder.as_bytes()));
        }
        all.extend(connections.iter().cloned());
        Common { all, connections }
    }

    /// Whether the [`folded`] path `folder` is one.
    fn has(&self, folder: &[u8]) -> bool {
        self.all.contains(folder)
    }
}

/// What the user has just kept on this machine. Its text tells what becomes of new files beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptHere {
    /// The folders kept whole, each with a `/` at its end.
    own: BTreeSet<String>,
    /// The folders whose name keeps new files here too, in the same form: their queries that were
    /// there are kept one by one.
    named: BTreeSet<String>,
    /// Whether there are other files that are kept by themselves.
    files: bool,
}

impl fmt::Display for KeptHere {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |folders: &BTreeSet<String>| {
            let folders: Vec<String> = folders.iter().cloned().collect();
            few(&folders)
        };
        let (own, named) = (list(&self.own), list(&self.named));
        match (self.own.is_empty(), self.named.is_empty()) {
            (true, true) => return f.write_str("Kept here. New files go to the team."),
            (false, true) => write!(f, "Kept here. New files in {own} stay here too")?,
            (true, false) => write!(f, "Kept here. New queries in {named} are asked about again")?,
            (false, false) => write!(
                f,
                "Kept here. New files in {own} stay here too, and new queries in {named} are asked \
                 about again"
            )?,
        }
        f.write_str(if self.files {
            "; other new files go to the team."
        } else {
            "."
        })
    }
}

/// Where the files of a [`HeldBack`] stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stand {
    /// They wait for an answer.
    Asked,
    /// The user has said that they stay.
    Kept,
    /// They are saved for the team, which has them not yet.
    Unsent,
}

/// Whose queries a folder is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// A connection's own, which gets a new name with it.
    Connection,
    /// A database's that a connection names, so its name is not the user's to choose.
    Database,
    /// None that Dbento knows of.
    Nobody,
}

/// Folders that Dbento keeps here since their names match one of [`super::ALWAYS_LOCAL`], each with a
/// `/` at its end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Named(BTreeMap<String, Owner>);

impl Named {
    /// Those of `files` in the workspace `dir`.
    fn of<'a>(dir: &Path, files: impl Iterator<Item = &'a Vec<u8>>) -> Named {
        let folders: BTreeSet<&[u8]> = files.filter_map(|path| named_folder(path)).collect();
        if folders.is_empty() {
            return Named::default();
        }
        let common = Common::of(dir);
        let owner = |folder: &[u8]| {
            let folder = folded(folder);
            if common.connections.contains(&folder) {
                Owner::Connection
            } else if common.has(&folder) {
                Owner::Database
            } else {
                Owner::Nobody
            }
        };
        let all = folders.into_iter();
        Named(all.map(|f| (shown(f), owner(f))).collect())
    }

    /// Those of `owner`: how many there are, and a name for them all.
    fn those_of(&self, owner: Owner) -> (usize, String) {
        let those = self.0.iter().filter(|(_, is)| **is == owner);
        let names: Vec<String> = those.map(|(name, _)| name.clone()).collect();
        let more = match names.len() {
            0 => return (0, String::new()),
            1 => "",
            2 => " folder",
            _ => " folders",
        };
        (names.len(), first(&names, 1) + more)
    }
}

/// Why they stay and what a rename does, or nothing where there are none.
impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<String> = self.0.keys().cloned().collect();
        let all = first(&names, 1);
        match names.len() {
            0 => return Ok(()),
            1 => write!(
                f,
                "Dbento keeps {all} here because its name looks like that of a private file, such as \
                 a database or a key. "
            )?,
            n => write!(
                f,
                "Dbento keeps {all} folder{} here because their names look like those of private \
                 files, such as databases or keys. ",
                if n == 2 { "" } else { "s" }
            )?,
        }
        // With one kind alone there is no need to name them again.
        let (n, those) = self.those_of(Owner::Connection);
        let of = match n {
            0 => None,
            _ if n < names.len() => Some(format!("the connection of {those}")),
            1 => Some("the connection".to_owned()),
            _ => Some("a connection".to_owned()),
        };
        if let Some(of) = of {
            write!(
                f,
                "After you rename {of} in Dbento, new queries there sync as usual. "
            )?;
        }
        let (n, those) = self.those_of(Owner::Nobody);
        let folder = match n {
            0 => None,
            1 if names.len() == 1 => Some("the folder"),
            1 => Some(&*those),
            _ => Some("one of these folders"),
        };
        if let Some(folder) = folder {
            write!(
                f,
                "If you rename {folder}, everything in it but databases and keys goes to the team, \
                 also what you kept. "
            )?;
        }
        let (n, those) = self.those_of(Owner::Database);
        let it = if names.len() == 1 { "It" } else { &those };
        match n {
            0 => Ok(()),
            1 => {
                let of = those.split('/').nth(1).unwrap_or_default();
                write!(
                    f,
                    "{it} is for a database of the connection {of}, so leave its name. "
                )
            }
            _ if n == names.len() => {
                f.write_str("They are for databases of your connections, so leave their names. ")
            }
            _ => write!(
                f,
                "{those} are for databases of your connections, so leave their names. "
            ),
        }
    }
}

/// Files that a sync leaves on this machine though it could send them: a rule hid them until it went,
/// they are saved queries in a folder with a name that Dbento keeps here, or were in a repository of
/// their own. They stay until the user has said whether they go to the team, or for good once the user
/// keeps them. Its text is the question, or tells that they are kept or on their way.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeldBack {
    /// Sorted, and never empty.
    files: Vec<Vec<u8>>,
    stand: Stand,
    /// The folders whose names keep some of them here.
    named: Named,
}

impl HeldBack {
    /// The command that adds some of the files in git by themselves, but for their names: git takes
    /// one that a rule still hides only by force.
    pub fn add_command(&self) -> &'static str {
        if self.named.0.is_empty() {
            "git add"
        } else {
            "git add -f"
        }
    }

    /// The files relative to the workspace, `/`-separated and sorted.
    pub fn paths(&self) -> Vec<String> {
        let paths = self.files.iter().map(|path| String::from_utf8_lossy(path));
        paths.map(std::borrow::Cow::into_owned).collect()
    }

    /// Eight hex digits that stand for exactly these files.
    pub fn code(&self) -> String {
        let mut all = Sha256::new();
        for path in &self.files {
            all.update(path);
            all.update(b"\0");
        }
        hex::encode(&all.finalize()[..4])
    }
}

impl fmt::Display for HeldBack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let paths = self.paths();
        let named = first(&paths, 2);
        match (self.stand, paths.len()) {
            (Stand::Kept, 1) => f.write_str("kept here by you: 1 file"),
            (Stand::Kept, n) => write!(f, "kept here by you: {n} files"),
            (Stand::Asked, 1) => write!(
                f,
                "{named} stays on this machine for now. It was left out of the sync until now. \
                 {}Share it with the team, or keep it here?",
                self.named
            ),
            (Stand::Asked, n) => write!(
                f,
                "{n} files stay on this machine for now: {named}. They were left out of the sync \
                 until now. {}Share them with the team, or keep them here?",
                self.named
            ),
            (Stand::Unsent, 1) => write!(
                f,
                "{named} is saved for the team, but not sent yet. It goes with the next sync."
            ),
            (Stand::Unsent, n) => write!(
                f,
                "{n} files are saved for the team, but not sent yet: {named}. They go with the \
                 next sync."
            ),
        }
    }
}

/// What a sync of `binding` holds back, going by the note as it is; nothing for a reader, who sends
/// nothing. Takes no lock and writes nothing.
pub(crate) fn held_back(
    binding: &Binding,
    opts: &GitOptions,
) -> Result<Option<HeldBack>, SyncError> {
    with_answer(binding, Answer::Open, opts)
}

/// The files that would go with a sync of `binding` if the user had not kept them here, as
/// [`held_back`] finds those without an answer.
pub(crate) fn kept(binding: &Binding, opts: &GitOptions) -> Result<Option<HeldBack>, SyncError> {
    with_answer(binding, Answer::Kept, opts)
}

/// The new files that an answer may be about.
struct Askable {
    /// Those that a save would take, and those of `by_name`, sorted.
    all: Vec<Vec<u8>>,
    /// The saved queries that only the name of their folder keeps here.
    by_name: Vec<Vec<u8>>,
}

fn askable(dir: &Path, opts: &GitOptions) -> Result<Askable, SyncError> {
    let (mut all, by_name) = (sendable(dir, opts)?, by_name(dir, opts)?);
    all.extend(by_name.iter().cloned());
    all.sort_unstable();
    all.dedup();
    Ok(Askable { all, by_name })
}

fn with_answer(
    binding: &Binding,
    answer: Answer,
    opts: &GitOptions,
) -> Result<Option<HeldBack>, SyncError> {
    let dir = binding.dir.as_path();
    match binding.role {
        Role::Read => return Ok(None),
        Role::Write => {}
    }
    if !read(dir, opts)?.has(answer) {
        return Ok(None);
    }
    // First the files, then the note, so that it knows of all that was moved up to then.
    let files = askable(dir, opts)?;
    let note = read(dir, opts)?;
    let by_name = files.by_name;
    let mut files = note.those_of(&files.all, answer);
    // A `keep_here` that was cut short may leave one out of the index that is still in the save.
    let unsent = note.unsent(binding, opts)?;
    files.retain(|path| !unsent.contains(path));
    let stand = match answer {
        Answer::Open => Stand::Asked,
        Answer::Kept => Stand::Kept,
    };
    if files.is_empty() {
        return Ok(None);
    }
    let named = Named::of(dir, files.iter().filter(|path| by_name.contains(path)));
    Ok(Some(HeldBack {
        files,
        stand,
        named,
    }))
}

/// The files that the user has shared and that are saved for the team, but not sent yet: the next sync
/// sends them unless [`keep_here`] takes them back. Otherwise as [`held_back`].
pub(crate) fn unsent(binding: &Binding, opts: &GitOptions) -> Result<Option<HeldBack>, SyncError> {
    match binding.role {
        Role::Read => return Ok(None),
        Role::Write => {}
    }
    let files = read(&binding.dir, opts)?.unsent(binding, opts)?;
    let files: Vec<Vec<u8>> = files.into_iter().collect();
    let held = HeldBack {
        files,
        stand: Stand::Unsent,
        named: Named::default(),
    };
    Ok(Some(held).filter(|held| !held.files.is_empty()))
}

/// Stages the file at `path`, which the user has chosen for the team, where an entry would hold it
/// back otherwise. One that a rule hides stays as it is.
pub(crate) fn stage(dir: &Path, path: &[u8], opts: &GitOptions) -> Result<(), SyncError> {
    if read(dir, opts)?.answer(path).is_none() {
        return Ok(());
    }
    if sendable(dir, opts)?.iter().any(|new| new == path) {
        let list = pathspec_file([path])?;
        local(&with_paths(&["add"], &list), dir, opts)?;
    }
    Ok(())
}

/// The team's branch as last fetched or pushed.
pub(super) fn team_ref(binding: &Binding) -> String {
    format!("refs/remotes/origin/{}", binding.branch)
}

/// Every file of commit `rev`.
pub(super) fn files_of(
    dir: &Path,
    rev: &str,
    opts: &GitOptions,
) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    let list = local(&["ls-tree", "-r", "-z", "--name-only", rev], dir, opts)?;
    Ok(paths(&list).map(<[u8]>::to_vec).collect())
}

/// Every file below `queries/` in commit `rev`, links included. A repository there is none: Dbento never
/// deletes one, so its move is nobody's question.
fn queries_of(dir: &Path, rev: &str, opts: &GitOptions) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    let held = held(dir, rev, &["queries/"], opts)?.into_iter();
    Ok(held
        .filter(|h| !h.is_repository())
        .map(|h| h.path)
        .collect())
}

/// Every file the team has as last fetched or pushed; none where that is not known.
fn team_files(binding: &Binding, opts: &GitOptions) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    match rev(&binding.dir, &team_ref(binding), opts)? {
        Some(tip) => files_of(&binding.dir, &tip, opts),
        None => Ok(BTreeSet::new()),
    }
}

/// The commit below all unsent ones of `head` if a save of Dbento's own made each of them, so that one
/// may stand for all. A commit that the user made is not to be written anew.
fn below_saves(
    binding: &Binding,
    head: &str,
    opts: &GitOptions,
) -> Result<Option<String>, SyncError> {
    let dir = binding.dir.as_path();
    let Some(team) = rev(dir, &team_ref(binding), opts)? else {
        return Ok(None);
    };
    let range = format!("{team}..{head}");
    let list = [
        "log",
        "-z",
        "--no-show-signature",
        "--format=%P%n%B",
        &range,
    ];
    let list = local(&list, dir, opts)?;
    let mut below = None;
    for commit in paths(&list).map(String::from_utf8_lossy) {
        let (parent, message) = commit.split_once('\n').unwrap_or_default();
        if message.trim() != SAVE_MESSAGE || parent.is_empty() || parent.contains(' ') {
            return Ok(None);
        }
        below = Some(parent.to_owned());
    }
    Ok(below)
}

/// Takes `files` out of the unsent save and leaves them on disk. The commit it returns replaces
/// Dbento's own unsent saves; on top of one made by hand it is one more, which the next push joins with
/// those. Stopped anywhere, the files are still in the save, or wait for an answer.
fn take_out(
    binding: &Binding,
    head: &str,
    files: &BTreeSet<Vec<u8>>,
    opts: &GitOptions,
) -> Result<String, SyncError> {
    let dir = binding.dir.as_path();
    let list = pathspec_file(files.iter().map(Vec::as_slice))?;
    let remove = |opts: &GitOptions| {
        let args = ["update-index", "--force-remove", "-z", "--stdin"];
        git_fed(&args, dir, File::open(&list)?, opts).map_err(SyncError::from)
    };
    let below = below_saves(binding, head, opts)?;
    let parent = below.as_deref().unwrap_or(head);
    let scratch = private_folder()?;
    let aside = &opts.aside(&scratch);
    local(&["read-tree", head], dir, aside)?;
    remove(aside)?;
    let tree = local(&["write-tree"], dir, aside)?;
    let tree = String::from_utf8_lossy(&tree).trim().to_owned();
    let made = if rev(dir, &format!("{parent}^{{tree}}"), opts)?.as_ref() == Some(&tree) {
        parent.to_owned()
    } else {
        let commit = ["commit-tree", &tree, "-p", parent, "-m", SAVE_MESSAGE];
        let made = local(&commit, dir, &with_identity(binding, opts)?)?;
        String::from_utf8_lossy(&made).trim().to_owned()
    };
    // Before the branch moves: left in the index, they would count as added by hand.
    remove(opts)?;
    let branch = format!("refs/heads/{}", binding.branch);
    let why = "dbento: keep files here";
    match local(&["update-ref", "-m", why, &branch, &made, head], dir, opts) {
        Err(SyncError::Git(GitError::Failed { .. }))
            if rev(dir, &branch, opts)?.as_deref() != Some(head) =>
        {
            Err(SyncError::Moving)
        }
        done => done.map(|_| made),
    }
}

/// Keeps the files that [`held_back`] and [`unsent`] tell of on this machine, for good; the latter
/// leave the save they are in. `None` when there are none.
pub(crate) fn keep_here(
    binding: &Binding,
    opts: &GitOptions,
) -> Result<Option<KeptHere>, SyncError> {
    let dir = binding.dir.as_path();
    match binding.role {
        Role::Read => return Ok(None),
        Role::Write => {}
    }
    // What a landing has written by halves is none of the user's files.
    let _lock = repo_lock(dir, opts)?;
    undo_landing(dir, opts)?;
    let mut book = Notebook::open(dir, opts)?;
    // On another branch, or amid a merge, the index is not the one of a save.
    if ensure_on_branch(binding, opts).is_ok() {
        book.unstage_unsaved(dir, opts)?;
    }
    book.look(dir, opts)?;
    book.landed(binding, opts)?;
    let unsent = book.note.unsent(binding, opts)?;
    if !unsent.is_empty() {
        ensure_on_branch(binding, opts)?;
        // One that has moved since the save goes by the entry that moved with it.
        book.note.moved.retain(|to, _| !unsent.contains(to));
        let head = rev(dir, "HEAD", opts)?.unwrap_or_default();
        let mut saved = files_of(dir, &head, opts)?;
        saved.retain(|path| unsent.contains(path));
        if !saved.is_empty() {
            let made = take_out(binding, &head, &saved, opts)?;
            if book.note.head.as_ref() == Some(&head) {
                book.note.head = Some(made);
            }
        }
        book.note.sent.retain(|path, _| !unsent.contains(path));
    }
    let mut asked = askable(dir, opts)?;
    asked.all = book.note.those_of(&asked.all, Answer::Open);
    asked.all.retain(|path| !unsent.contains(path));
    asked.all.extend(unsent);
    asked.all.sort_unstable();
    if asked.all.is_empty() {
        book.save()?;
        return Ok(None);
    }
    let (kept, any_gone) = book.note.keep(&asked, &Common::of(dir));
    if any_gone {
        // What a rule still hides there gets an entry of its own.
        book.look(dir, opts)?;
    }
    book.save()?;
    Ok(Some(kept))
}

/// Notes what git hides in `dir` now, the files of the team's that have moved there included. It never
/// says that anything was judged.
pub(crate) fn look(dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
    let mut book = Notebook::open(dir, opts)?;
    book.look(dir, opts)?;
    let seen = book.look_at_copies(dir, opts);
    book.save()?;
    seen
}

/// Holds the note of private files while a connection's saved queries move, so that no sync judges
/// them halfway. Drop it once they have moved: that ends what the note said of the old name.
#[derive(Debug)]
#[non_exhaustive]
#[must_use = "the note is free again once this is dropped"]
pub struct PrivateHold {
    /// Boxed, as the app hands this around by value.
    rename: Option<Box<Rename>>,
}

#[derive(Debug)]
struct Rename {
    book: Notebook,
    dir: PathBuf,
    /// The folder that moves.
    old: Vec<u8>,
}

impl Rename {
    /// Once the folder has moved, no file of the team's is to come to its old name any more, and one
    /// that is back where it was has not moved. Otherwise the user may still move it by hand.
    fn end(&mut self) -> Result<(), SyncError> {
        if spot(&self.dir, &self.old)? != Spot::Missing {
            return Ok(());
        }
        let note = &mut self.book.note;
        let moved = &mut note.moved;
        moved.retain(|to, moved| !under(to, &self.old) && *to != moved.from);
        // Now that they have come, one that is back later is not still to come.
        *note = std::mem::take(note).on(&self.dir)?;
        self.book.save()
    }
}

impl Drop for PrivateHold {
    fn drop(&mut self) {
        // Where this fails, the next look at the disk still ends most of them.
        if let Some(rename) = &mut self.rename {
            let _ = rename.end();
        }
    }
}

impl PrivateHold {
    /// For a folder that no team syncs, which has no note.
    pub fn none() -> PrivateHold {
        PrivateHold { rename: None }
    }
}

/// How long a rename in the app waits for a sync to be done with the note, and how long all its git
/// calls may take together, as it runs on the UI thread.
const RENAME_WAIT: Duration = Duration::from_secs(2);

/// Those of `team` in whose place something from the folder `old` would stand, as `look` finds it: the
/// disk alone knows which names it takes for one. What cannot be looked at may be there.
fn standing<'a>(
    team: impl IntoIterator<Item = &'a Vec<u8>>,
    old: &[u8],
    opts: &GitOptions,
    look: impl Fn(&[u8]) -> io::Result<Spot>,
) -> Result<Vec<&'a Vec<u8>>, SyncError> {
    let mut there = Vec::new();
    for path in team {
        in_time(opts)?;
        let rest = &path[connection_folder(path).len()..];
        if !matches!(look(&[old, rest].concat()), Ok(Spot::Missing)) {
            there.push(path);
        }
    }
    Ok(there)
}

/// Those of `team` that the folder `old` of `dir` may have a file for that git passes over, as it
/// cannot list what is there.
fn unlisted<'a>(
    dir: &Path,
    team: impl IntoIterator<Item = &'a Vec<u8>>,
    old: &[u8],
    opts: &GitOptions,
) -> Result<Vec<&'a Vec<u8>>, SyncError> {
    let (mut may_be, mut is_known) = (Vec::new(), BTreeMap::new());
    for path in team {
        in_time(opts)?;
        let root = connection_folder(path).len();
        let mut all = true;
        for (_, folder) in folders_of(path).skip(1) {
            let rest = &folder[root..];
            all &= *is_known
                .entry(rest)
                .or_insert_with(|| missing_or_readable(&on_disk(dir, &[old, rest].concat())));
        }
        if !all {
            may_be.push(path);
        }
    }
    Ok(may_be)
}

/// Fails once the time for all of it is up, as a git call does: looks at a slow disk take time too.
fn in_time(opts: &GitOptions) -> Result<(), SyncError> {
    match opts.deadline {
        Some(end) if Instant::now() >= end => Err(GitError::Timeout(opts.timeout).into()),
        _ => Ok(()),
    }
}

/// The new names of those of `moved` that are still what the last commit, which has `saved`, holds at
/// the old one: a file of the very text, or a folder for a repository, as a save takes no unrelated
/// one. The note alone proves nothing, as any file may be at such a new name by now.
fn unchanged(
    dir: &Path,
    moved: &BTreeMap<Vec<u8>, Moved>,
    saved: &[Held],
    opts: &GitOptions,
) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    let saved: BTreeMap<&Vec<u8>, &Held> = saved.iter().map(|held| (&held.path, held)).collect();
    let (mut same, mut texts) = (BTreeSet::new(), Vec::new());
    for (at, moved) in moved {
        in_time(opts)?;
        match saved.get(&moved.from) {
            Some(held) if held.is_repository() => {
                if matches!(spot(dir, at), Ok(Spot::Folder)) {
                    same.insert(at.clone());
                }
            }
            Some(held) if held.is_file() && is_plain_file(dir, at) => texts.push(Renamed {
                at,
                to: &held.path,
                id: &held.id,
            }),
            _ => {}
        }
    }
    let hold = hold_renamed(dir, &texts, opts)?;
    let hold = texts.iter().zip(hold).filter(|(_, holds)| *holds);
    same.extend(hold.map(|(text, _)| text.at.to_vec()));
    Ok(same)
}

/// Refuses to rename the folder `old` to `new` where one of its files, private ones included, would
/// stand where commit `head` or the index has another: a save would send the one for the other, and no
/// note could tell them apart. Case counts nowhere, as the disk of a teammate may ignore it. A file
/// of the team's that goes back to where it was takes no other's place while it is [`unchanged`].
fn refuse_to_take_a_place(
    dir: &Path,
    note: &Note,
    head: Option<&str>,
    (old, new): (&str, &str),
    role: Role,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let index = local(&["ls-files", "-z", "--", "queries"], dir, opts)?;
    let saved = match head {
        Some(head) => held(dir, head, &["queries/"], opts)?,
        None => Vec::new(),
    };
    let all = paths(&index).chain(saved.iter().map(|h| h.path.as_slice()));
    let is_in = |path: &[u8], folder: &[u8]| folded(connection_folder(path)) == folder;
    let (from, to) = (folded(old.as_bytes()), folded(new.as_bytes()));
    let mut team: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for path in all {
        // Where the two names differ in case alone, those of the folder itself move away.
        if is_in(path, &to) && connection_folder(path) != old.as_bytes() {
            team.insert(folded(path), path.to_vec());
        }
    }
    if team.is_empty() {
        return Ok(());
    }

    // What moves, by its path below the folder. The index may have that in another case than the disk.
    let tracked = paths(&index).filter(|path| is_in(path, &from));
    let mut moving: BTreeSet<&[u8]> = BTreeSet::new();
    for path in tracked {
        in_time(opts)?;
        let rest = &path[connection_folder(path).len()..];
        if spot(dir, &[old.as_bytes(), rest].concat())? != Spot::Missing {
            moving.insert(rest);
        }
    }
    let others = local(&["ls-files", "-z", "-o", "--", old], dir, opts)?;
    let others = paths(&others).map(|path| path.strip_suffix(b"/").unwrap_or(path));
    moving.extend(others.filter_map(|path| path.strip_prefix(old.as_bytes())));

    let unlisted = unlisted(dir, team.values(), old.as_bytes(), opts)?;
    let mut taken: BTreeSet<&Vec<u8>> = unlisted.into_iter().collect();
    let mut back = note.moved.clone();
    back.retain(|at, moved| {
        let rest = at.strip_prefix(old.as_bytes());
        moved.is_gone && rest.is_some_and(|rest| moved.from == [new.as_bytes(), rest].concat())
    });
    let home = unchanged(dir, &back, &saved, opts);
    if let Err(SyncError::Git(GitError::Timeout(_))) = home {
        return Err(SyncError::SlowCheck {
            from: shown(old.as_bytes()),
            to: shown(new.as_bytes()),
            by_sync: role == Role::Write,
        });
    }
    let home = home?;
    let goes_home = |rest: &[u8]| home.contains(&[old.as_bytes(), rest].concat());
    let standing = standing(team.values(), old.as_bytes(), opts, |path| spot(dir, path));
    let standing = standing?.into_iter();
    taken.extend(standing.filter(|path| !goes_home(&path[connection_folder(path).len()..])));
    for rest in moving {
        if goes_home(rest) {
            continue;
        }
        let to = [new.as_bytes(), rest].concat();
        // A file takes the place of a folder with all in it too, and the other way round.
        let key = folded(&to);
        let above = folders_of(&key).map(|(_, folder)| folder);
        taken.extend(above.chain([&key[..]]).filter_map(|key| team.get(key)));
        let inside = [&key[..], b"/"].concat();
        let below = team.range(inside.clone()..);
        taken.extend(
            below
                .take_while(|(key, _)| key.starts_with(&inside))
                .map(|(_, path)| path),
        );
    }
    if taken.is_empty() {
        return Ok(());
    }
    let taken = taken.into_iter().map(|path| String::from_utf8_lossy(path));
    Err(SyncError::TakesPlace {
        paths: taken.map(std::borrow::Cow::into_owned).collect(),
        from: shown(old.as_bytes()),
        by_sync: role == Role::Write,
    })
}

/// Notes that what is private in `queries/<old>/` is so in `queries/<new>/` too, with the user's
/// answers, and that the team's files there are the team's under the new name. The old entries stay, as
/// nothing has moved yet. Refuses, with nothing noted, where a file would take the place of one the team
/// has.
pub(crate) fn carry(
    binding: &Binding,
    old: &str,
    new: &str,
    opts: &GitOptions,
) -> Result<PrivateHold, SyncError> {
    let dir = binding.dir.as_path();
    let opts = &GitOptions {
        lock_wait: opts.lock_wait.min(RENAME_WAIT),
        timeout: opts.timeout.min(RENAME_WAIT),
        deadline: Some(Instant::now() + RENAME_WAIT),
        ..opts.clone()
    };
    let (old, new) = (format!("queries/{old}"), format!("queries/{new}"));
    let mut book = Notebook::open(dir, opts)?;
    let head = rev(dir, "HEAD", opts)?;
    // A reader sends nothing, but may be allowed to write later.
    let (names, role) = ((&*old, &*new), binding.role);
    refuse_to_take_a_place(dir, &book.note, head.as_deref(), names, role, opts)?;
    let from = folded(old.as_bytes());
    let before = book.note.clone();
    book.look_past(dir, old.as_bytes(), opts)?;
    // Where the old name alone hid the folder, nothing in it is private but what is there now.
    let is_new_folder = |key: &Vec<u8>, entry: &Entry| {
        let is_new = entry.path.ends_with(b"/") && !before.entries.contains_key(key);
        is_new && (*key == from || under(key, &from))
    };
    let mut entries = book.note.entries.iter();
    if entries.any(|(key, entry)| is_new_folder(key, entry))
        && !has_own_rules(dir, old.as_bytes(), opts)?
    {
        let entries = &mut book.note.entries;
        entries.retain(|key, entry| !is_new_folder(key, entry));
    }
    // The old rules say nothing of the new name, so what they alone hid is judged now.
    let free = sendable(dir, opts)?;
    if let Some(head) = &head {
        // Nor can anyone tell later that a rule in the folder kept a copy here that is gone by now.
        let stuck = book.note.arrived(dir, head, &free, Those::All, opts)?.stuck;
        for Stuck { from, to, .. } in stuck.into_iter().filter(|s| s.at != At::Copy) {
            book.note.kept.insert(from, Kept { to, sure: true });
        }
    }
    let mut files = free.clone();
    files.retain(|path| under(&folded(path), &from) && book.note.answer(path).is_none());
    if let Some(head) = &head {
        let files: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
        let judged = book.note.head.as_deref();
        for path in hidden_since(dir, judged, head, &files, opts)? {
            book.note.add(&path);
        }
    }
    // The rest of the folder stays here by its name or by a rule, and either may end with the old name.
    // A database, a key or the like stays here under any.
    let free: BTreeSet<&[u8]> = free.iter().map(Vec::as_slice).collect();
    for path in paths(&local(&["ls-files", "-z", "-o", "--", &old], dir, opts)?) {
        let bare = path.strip_suffix(b"/").unwrap_or(path);
        let name = bare.rsplit(|&b| b == b'/').next().unwrap_or(bare);
        if !free.contains(path) && our_name(name).is_none() {
            book.note.ask_about(path);
        }
    }
    book.note.carry(&from, new.as_bytes());
    // The team's files that came here with another rename just now, then those git has here.
    let inside = [old.as_bytes(), b"/"].concat();
    let saved = match &head {
        Some(head) if !book.note.moved.is_empty() => files_of(dir, head, opts)?,
        _ => BTreeSet::new(),
    };
    for (at, moved) in book.note.moved.clone() {
        if let Some(rest) = at.strip_prefix(&inside[..]) {
            let to = [new.as_bytes(), b"/", rest].concat();
            if let Some(how) = book.note.sent.get(&at).copied() {
                book.note.sent.insert(to.clone(), how);
            }
            book.note.put_moved(moved.from, to);
        }
    }
    for path in paths(&local(&["ls-files", "-z", "--", &old], dir, opts)?) {
        // One that a stopped save has only staged here still comes from where it was.
        if before.moved.contains_key(path) && !saved.contains(path) {
            continue;
        }
        // One that is gone here does not move.
        if let Some(rest) = path.strip_prefix(old.as_bytes())
            && spot(dir, path)? != Spot::Missing
        {
            let to = [new.as_bytes(), rest].concat();
            if let Some(how) = book.note.sent.get(path).copied() {
                book.note.sent.insert(to.clone(), how);
            }
            book.note.put_moved(path.to_vec(), to);
        }
    }
    book.save()?;
    Ok(PrivateHold {
        rename: Some(Box::new(Rename {
            book,
            dir: dir.to_owned(),
            old: old.into_bytes(),
        })),
    })
}

/// Judges the new files of `dir` on commit `head` right after a landing put that there, so that what
/// it freed is asked about at once.
pub(super) fn judge_landed(dir: &Path, head: &str, opts: &GitOptions) -> Result<(), SyncError> {
    let mut book = Notebook::open(dir, opts)?;
    book.look(dir, opts)?;
    book.save()?;
    let new = sendable(dir, opts)?;
    book.judge(dir, &new, &[], Some(head), opts)?;
    book.save()
}

/// Tells the note which files are back in the folder, before they can go again. One that misses this
/// only asks more.
pub(super) fn back(dir: &Path, opts: &GitOptions) {
    let _ = Notebook::open(dir, opts).and_then(|mut book| book.save());
}

/// Tells the note that the team has what was pushed. The next save does it as well, so a failure is
/// nothing to tell.
pub(crate) fn pushed(binding: &Binding, opts: &GitOptions) {
    let tell = || Notebook::open(&binding.dir, opts)?.landed(binding, opts);
    let _: Result<(), SyncError> = tell();
}

/// Tells the note that the branch went from commit `old` to `new`, which has the same files. A note
/// that misses this only asks more, so nothing depends on it.
pub(super) fn moved(dir: &Path, old: &str, new: &str, opts: &GitOptions) {
    let tell = || -> Result<(), SyncError> {
        let mut book = Notebook::open(dir, opts)?;
        if book.note.head.as_deref() == Some(old) {
            book.note.head = Some(new.to_owned());
        }
        book.save()
    };
    let _ = tell();
}

/// Those of `files`, which git would take as new, that a rule of the commits since the one judged
/// last hid: `from`, `head` or any between them. Where `from` is none, or gone, all of `head`'s
/// history counts.
pub(super) fn hidden_since(
    dir: &Path,
    from: Option<&str>,
    head: &str,
    files: &[&[u8]],
    opts: &GitOptions,
) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    if files.is_empty() {
        return Ok(BTreeSet::new());
    }
    let since = |from: Option<&str>| {
        let mut commits = vec![head.to_owned()];
        if from != Some(head) {
            commits.extend(from.map(str::to_owned));
            let range = from.map_or_else(|| head.to_owned(), |from| format!("{from}..{head}"));
            let list = [
                "--no-literal-pathspecs",
                "rev-list",
                "--full-history",
                &range,
                "--",
                ".gitignore",
                ":(glob)**/.gitignore",
            ];
            let list = local(&list, dir, opts)?;
            commits.extend(String::from_utf8_lossy(&list).lines().map(str::to_owned));
        }
        hid_by(dir, &commits, files, opts)
    };
    match since(from) {
        // Git has cleaned that commit away.
        Err(SyncError::Git(GitError::Failed { .. })) if from.is_some() => since(None),
        done => done,
    }
}

/// Which of `due`, files that commit `head` has under their old names, may go along: no rule of the
/// user's own hides the new name, or just one that hid the old one too. One without a copy goes where
/// no rule hides it.
fn follow(
    dir: &Path,
    head: &str,
    due: &[LeftOld<'_>],
    opts: &GitOptions,
) -> Result<Vec<bool>, SyncError> {
    let mut follow = vec![false; due.len()];
    let to: Vec<&[u8]> = due.iter().map(|left| left.to).collect();
    let now = own_rules(dir, By::Folder, &to, opts)?;
    let is_hidden = |to: &[u8]| now.as_ref().is_some_and(|now| now.contains_key(to));
    let hidden = due.iter().filter(|left| is_hidden(left.to));
    let from: Vec<&[u8]> = hidden.map(|left| left.from).collect();
    // The rules in the old folder have moved away with it, but the commit still has them.
    let before = own_rules(dir, By::Commit(head), &from, opts)?;
    // Where git did not tell the rules, nothing follows.
    let (Some(now), Some(before)) = (&now, &before) else {
        return Ok(follow);
    };
    // Those that may follow, by the rule they have in common with their old name.
    let mut common: BTreeMap<Option<&Rule>, Vec<usize>> = BTreeMap::new();
    for (n, left) in due.iter().enumerate() {
        let rule = now.get(left.to);
        let may_follow = match (rule, before.get(left.from)) {
            (Some(rule), Some(old)) => {
                let (from, to) = (connection_folder(left.from), connection_folder(left.to));
                rule.is_after_move(old, from, to)
            }
            (Some(_), None) => false,
            // Without a name of Dbento's there is no telling why git leaves it out.
            (None, _) if left.is_copy => is_our_name(left.to),
            (None, _) => {
                follow[n] = true;
                false
            }
        };
        if may_follow {
            common.entry(rule).or_default().push(n);
        }
    }
    // Git tells one rule about a file, which may cover up another.
    for (rule, those) in common {
        let files: Vec<&[u8]> = those.iter().map(|n| due[*n].to).collect();
        if let Some(hidden) = own_rules(dir, By::Others(rule), &files, opts)? {
            for n in those {
                follow[n] = !hidden.contains_key(due[n].to);
            }
        }
    }
    Ok(follow)
}

/// Where the note of the work tree `dir` is. Asks git only where that is not plain, as in a linked
/// work tree.
fn place(dir: &Path, opts: &GitOptions) -> Result<PathBuf, SyncError> {
    let git = dir.join(".git");
    let git = if git.is_dir() {
        git
    } else {
        git_dir(dir, opts)?
    };
    Ok(git.join(NOTE))
}

/// The note at `path`, an empty one when there is none.
fn load(path: &Path) -> Result<Note, SyncError> {
    let trouble = |why| SyncError::PrivateNote {
        path: path.to_owned(),
        why,
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        // A link to nothing is no note that never was.
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() => {
            return Ok(Note::default());
        }
        Err(e) => return Err(trouble(NoteTrouble::Unreadable(e.to_string()))),
    };
    Note::from_bytes(&bytes).map_err(trouble)
}

/// What the note of `dir` says now. Takes no lock and writes nothing.
pub(super) fn read(dir: &Path, opts: &GitOptions) -> Result<Note, SyncError> {
    load(&place(dir, opts)?)?.on(dir)
}

/// Puts `bytes` at `path` in one step, by way of a file beside it. `after` is told of each step, and
/// an error of its own stops there.
fn replace(
    path: &Path,
    bytes: &[u8],
    after: &mut dyn FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let beside = path.with_extension("tmp");
    // One that a stopped write left is ours to replace.
    let mut file = File::create(&beside)?;
    after("made")?;
    file.write_all(bytes)?;
    after("written")?;
    file.sync_all()?;
    drop(file);
    after("flushed")?;
    fs::rename(&beside, path)?;
    after("renamed")?;
    // The rename has landed, so a folder that cannot be flushed is not worth an error.
    #[cfg(unix)]
    let _ = path.parent().map(|dir| File::open(dir)?.sync_all());
    Ok(())
}

/// The files of a yes that a save sends.
#[derive(Debug, Default)]
pub(super) struct Shared {
    /// Those that git takes as new.
    pub(super) new: Vec<Vec<u8>>,
    /// Those that a pattern of Dbento's own hides by the name of their folder.
    pub(super) by_name: Vec<Vec<u8>>,
}

/// The note under its lock, which is taken after the repository's where both are held. Whoever
/// moves private files or decides what goes holds it all the while.
#[derive(Debug)]
pub(crate) struct Notebook {
    path: PathBuf,
    note: Note,
    /// The note as the disk has it.
    on_disk: Note,
    _lock: File,
}

impl Notebook {
    /// Waits for the lock as long as the options say.
    pub(super) fn open(dir: &Path, opts: &GitOptions) -> Result<Notebook, SyncError> {
        let path = place(dir, opts)?;
        let lock = path.with_extension("lock");
        let lock = hold(&lock, opts).map_err(|e| {
            let SyncError::Io(e) = &e else {
                return e;
            };
            SyncError::PrivateNote {
                path: path.clone(),
                why: NoteTrouble::Unwritable(e.to_string()),
            }
        })?;
        let on_disk = load(&path)?;
        let note = on_disk.clone().on(dir)?;
        let mut book = Notebook {
            path,
            on_disk,
            note,
            _lock: lock,
        };
        book.end_unseen(dir, opts)?;
        Ok(book)
    }

    /// Ends each move that the rename itself did not see come, where a rule hides what is at the new
    /// name by now and it has another text than the team's file: that one is the user's own.
    fn end_unseen(&mut self, dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
        let seen =
            |to: &Vec<u8>, m: &Moved| (self.on_disk.kept.get(&m.from)).is_some_and(|k| k.to == *to);
        let mut new = self.note.moved.clone();
        new.retain(|to, moved| moved.is_gone && !seen(to, moved) && is_plain_file(dir, to));
        let hidden = hidden(dir, new.keys().map(Vec::as_slice), opts)?;
        new.retain(|to, _| hidden.contains_key(to));
        if new.is_empty() {
            return Ok(());
        }
        if let Some(head) = rev(dir, "HEAD", opts)? {
            let saved = held(dir, &head, &["queries/"], opts)?;
            let same = unchanged(dir, &new, &saved, opts)?;
            new.retain(|to, _| !same.contains(to));
            for (to, moved) in new {
                self.note.moved.remove(&to);
                self.note.add(&to);
                self.note.kept.insert(moved.from, Kept { to, sure: true });
            }
        }
        Ok(())
    }

    /// [`Note::arrived`], and notes which of the copies a rule keeps here.
    pub(super) fn arrived(
        &mut self,
        dir: &Path,
        head: &str,
        new: &[Vec<u8>],
        those: Those,
        opts: &GitOptions,
    ) -> Result<Arrived, SyncError> {
        let arrived = self.note.arrived(dir, head, new, those, opts)?;
        let kept = &mut self.note.kept;
        for from in &arrived.free {
            if let Some(kept) = kept.get_mut(from) {
                kept.sure = false;
            }
        }
        for (from, to) in arrived.kept.iter().cloned() {
            kept.insert(from, Kept { to, sure: true });
        }
        Ok(arrived)
    }

    /// Notes which of the team's files that have moved a rule keeps here, while they are there to be
    /// judged. Asks git nothing without such a move.
    fn look_at_copies(&mut self, dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
        if self.note.left(dir, Those::Copies).is_empty() {
            return Ok(());
        }
        if let Some(head) = rev(dir, "HEAD", opts)? {
            let new = sendable(dir, opts)?;
            self.arrived(dir, &head, &new, Those::Copies, opts)?;
        }
        Ok(())
    }

    /// The files that the user has said go to the team, if those are still exactly the ones here that
    /// wait for an answer, or exactly the ones that are kept. `new` are all that git would take as
    /// new. Refuses where something else took the place of one that git is given by its very name.
    pub(super) fn shared(
        &self,
        dir: &Path,
        new: &[Vec<u8>],
        opts: &GitOptions,
    ) -> Result<Shared, SyncError> {
        let Some(share) = &opts.share else {
            return Ok(Shared::default());
        };
        let by_folder = share.files.iter().filter(|p| named_folder(p).is_some());
        refuse_swapped(dir, by_folder.map(Vec::as_slice))?;
        let named = by_name(dir, opts)?;
        let mut all = [new, &named].concat();
        all.sort_unstable();
        all.dedup();
        let is_all = |answer| self.note.those_of(&all, answer) == share.files;
        if !is_all(Answer::Open) && !is_all(Answer::Kept) {
            return Ok(Shared::default());
        }
        let files = share.files.iter().cloned();
        let (by_name, new) = files.partition(|path| named.contains(path));
        Ok(Shared { new, by_name })
    }

    /// Notes what git hides now, but for databases, keys and what programs write beside a file: a
    /// folder counts as one where a rule hides the folder itself, but for one that has the name of
    /// such a file, whose saved queries count one by one. A repository inside the workspace is noted
    /// too.
    pub(super) fn look(&mut self, dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
        self.look_past(dir, b"", opts)
    }

    /// The same, but the name of the folder `past` counts for nothing, as it is about to change: what
    /// is hidden in it would be no key or database under the new one.
    fn look_past(&mut self, dir: &Path, past: &[u8], opts: &GitOptions) -> Result<(), SyncError> {
        let is_ours = |path: &[u8]| our_name(path.strip_prefix(past).unwrap_or(path)).is_some();
        let status = [
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            "--ignored=matching",
            "--untracked-files=all",
            "--",
        ];
        let status = local(&[&status, &WORKSPACE_PATHS[..]].concat(), dir, opts)?;
        let (mut files, mut folders) = (Vec::new(), BTreeSet::new());
        for record in paths(&status) {
            // A repository of its own: once it is none any more, its files are as new as private ones.
            if let Some(path) = record.strip_prefix(b"?? ").filter(|p| p.ends_with(b"/")) {
                self.note.add(path);
            }
            let Some(path) = record.strip_prefix(b"!! ") else {
                continue;
            };
            match path.strip_suffix(b"/") {
                Some(folder) if !is_ours(folder) => self.note.add(path),
                None if !is_no_other(path) && self.note.answer(path).is_none() => {
                    files.push(path);
                    folders.extend(folders_of(path).map(|(_, folder)| folder));
                }
                _ => {}
            }
        }
        // A folder with a file of the team's in it is told by its files alone, so git is asked about it
        // by name. Outer folders come first and cover the rest.
        let hidden = hidden(dir, folders.iter().copied(), opts)?;
        for folder in folders {
            if hidden.contains_key(folder) && !is_ours(folder) {
                self.note.add(&[folder, b"/"].concat());
            }
        }
        for path in files {
            self.note.add(path);
        }
        for path in by_name(dir, opts)? {
            self.note.ask_about(&path);
        }
        Ok(())
    }

    /// Returns those of `new`, all that git would take as new on commit `head`, that may go to the
    /// team, and notes the others: what an entry covers, and what a rule hid since the last time. The
    /// user has agreed to send `agreed`.
    pub(super) fn judge(
        &mut self,
        dir: &Path,
        new: &[Vec<u8>],
        agreed: &[Vec<u8>],
        head: Option<&str>,
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        self.end_moves(dir, head, opts)?;
        let mut free = new.to_vec();
        free.retain(|path| match self.note.answer(path) {
            Some(Answer::Kept) => false,
            Some(Answer::Open) => agreed.contains(path),
            None => true,
        });
        if let Some(head) = head {
            let known = |path: &Vec<u8>| agreed.contains(path) || self.note.has_moved(path);
            let unknown = free.iter().filter(|path| !known(path));
            let unknown: Vec<&[u8]> = unknown.map(Vec::as_slice).collect();
            let from = self.note.head.as_deref();
            let hidden = hidden_since(dir, from, head, &unknown, opts)?;
            free.retain(|path| !hidden.contains(path));
            for path in &hidden {
                self.note.add(path);
            }
            self.note.head = Some(head.to_owned());
        }
        Ok(free)
    }

    /// Forgets each move of a file that commit `head` no longer has where it came from: it went with
    /// the move or without one, and whatever comes to its new name later is another file. So ends the
    /// question about it.
    fn end_moves(
        &mut self,
        dir: &Path,
        head: Option<&str>,
        opts: &GitOptions,
    ) -> Result<(), SyncError> {
        if self.note.moved.is_empty() && self.note.kept.is_empty() {
            return Ok(());
        }
        let there = match head {
            Some(head) => queries_of(dir, head, opts)?,
            None => BTreeSet::new(),
        };
        self.note
            .moved
            .retain(|_, moved| there.contains(&moved.from));
        self.note.kept.retain(|from, _| there.contains(from));
        Ok(())
    }

    /// Writes down that the user has said yes to `files`, which are staged next.
    pub(super) fn agree(&mut self, files: &[Vec<u8>]) -> Result<(), SyncError> {
        for path in files {
            self.note.send(path, Sent::Yes);
        }
        self.save()
    }

    /// Writes down which other private files the commit that comes next takes along: those of `new`
    /// that an entry covers. Before it, so that no stop leaves one untold.
    pub(super) fn sends<'a>(
        &mut self,
        new: impl Iterator<Item = &'a [u8]>,
    ) -> Result<(), SyncError> {
        for path in new {
            if self.note.answer(path).is_some() && !self.note.sent.contains_key(path) {
                self.note.send(path, Sent::Alone);
            }
        }
        self.save()
    }

    /// Takes the files of a yes that came into no commit out of the index again, as a stopped save
    /// leaves them there, and forgets the yes. So it does with one of an unsent save that `HEAD` was moved
    /// back from. One staged by hand that no yes was about stays. `HEAD` has to be the bound branch.
    pub(super) fn unstage_unsaved(
        &mut self,
        dir: &Path,
        opts: &GitOptions,
    ) -> Result<(), SyncError> {
        let sent = self.note.sent.iter();
        let yes =
            sent.filter(|(path, how)| **how == Sent::Yes && !self.note.moved.contains_key(*path));
        let mut left: Vec<Vec<u8>> = yes.map(|(path, _)| path.clone()).collect();
        if left.is_empty() {
            return Ok(());
        }
        if let Some(head) = rev(dir, "HEAD", opts)? {
            let saved = files_of(dir, &head, opts)?;
            left.retain(|path| !saved.contains(path));
        }
        if left.is_empty() {
            return Ok(());
        }
        unstage(dir, left.iter().map(Vec::as_slice), opts)?;
        self.note.sent.retain(|path, _| !left.contains(path));
        self.save()
    }

    /// Ends the marks of the files that the team has by now, and the questions that a yes to them has
    /// answered. A file made before that was in no yes, so it is still asked about, by itself.
    pub(crate) fn landed(&mut self, binding: &Binding, opts: &GitOptions) -> Result<(), SyncError> {
        if self.note.sent.is_empty() {
            return Ok(());
        }
        let (team, mut there) = (team_files(binding, opts)?, self.note.sent.clone());
        there.retain(|path, _| {
            let moved = self.note.moved.get(path);
            team.contains(path) || moved.is_some_and(|m| team.contains(&m.from))
        });
        let dir = binding.dir.as_path();
        let ends = there.values().any(|how| *how == Sent::Yes);
        let asked = if ends {
            self.note.those_of(&askable(dir, opts)?.all, Answer::Open)
        } else {
            Vec::new()
        };
        for (path, how) in &there {
            self.note.sent.remove(path);
            if *how == Sent::Yes {
                self.note.end_question(path);
            }
        }
        if ends {
            // What another rule still hides there gets entries of its own.
            self.look(dir, opts)?;
        }
        // One that is not sent yet may still leave the save, and nobody has said yes to it.
        let left: Vec<_> = self.note.sent.keys().cloned().collect();
        for path in asked.iter().chain(&left) {
            self.note.add(path);
        }
        self.save()
    }

    /// The save that was judged is commit `head`. `held` are the files that stayed.
    pub(super) fn saved(
        &mut self,
        dir: &Path,
        head: String,
        held: &[Vec<u8>],
        opts: &GitOptions,
    ) -> Result<(), SyncError> {
        self.end_moves(dir, Some(&head), opts)?;
        if !self.note.sent.is_empty() {
            // One that left the save again is no longer on its way.
            let saved = files_of(dir, &head, opts)?;
            self.note.sent.retain(|path, _| saved.contains(path));
        }
        for path in held {
            self.note.add(path);
        }
        self.note.head = Some(head);
        self.save()
    }

    /// Writes the note if it says something new.
    pub(super) fn save(&mut self) -> Result<(), SyncError> {
        let bytes = self.note.to_bytes();
        if bytes == self.on_disk.to_bytes() {
            return Ok(());
        }
        let written = replace(&self.path, &bytes, &mut |_| Ok(()));
        written.map_err(|e| SyncError::PrivateNote {
            path: self.path.clone(),
            why: NoteTrouble::Unwritable(e.to_string()),
        })?;
        self.on_disk = self.note.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(head: Option<&str>, entries: &[(&[u8], Answer)]) -> Note {
        let mut note = Note {
            head: head.map(str::to_owned),
            ..Note::default()
        };
        for (path, answer) in entries {
            note.put(path.to_vec(), *answer);
        }
        note
    }

    use Answer::{Kept, Open};

    #[test]
    fn a_note_is_read_as_it_was_written() {
        for note in [
            Note::default(),
            note(Some("12ab"), &[]),
            Note {
                sent: BTreeMap::from([
                    (b"q/a".to_vec(), Sent::Yes),
                    (b"q/b".to_vec(), Sent::Alone),
                ]),
                ..note(None, &[(b"q/", Open)])
            },
            note(
                Some("12ab"),
                &[
                    (b"queries/Private/", Open),
                    (b"queries/a\nb \xff*[?.sql", Kept),
                    (b"end", Open),
                ],
            ),
        ] {
            assert_eq!(Note::from_bytes(&note.to_bytes()), Ok(note));
        }
    }

    #[test]
    fn a_moved_file_is_found_by_its_very_name_once_it_is_gone_from_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut all = note(None, &[(b"queries/new/", Kept)]);
        all.put_moved(b"queries/old/A.sql".to_vec(), b"queries/new/A.sql".to_vec());
        assert_eq!(Note::from_bytes(&all.to_bytes()), Ok(all.clone()));
        assert_eq!(all.answer(b"queries/new/A.sql"), Some(Kept));
        for folder in ["queries/new", "queries/old"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        // With a file at neither name or at both, the move has ended, and none at the new one is it.
        let ended = all.clone().on(dir.path()).unwrap();
        assert!(ended.moved.is_empty());
        fs::write(dir.path().join("queries/new/A.sql"), "x").unwrap();
        let came = all.clone().on(dir.path()).unwrap();
        assert_eq!(came.answer(b"queries/new/A.sql"), None);
        assert_eq!(came.answer(b"queries/new/a.sql"), Some(Kept));
        fs::write(dir.path().join("queries/old/A.sql"), "x").unwrap();
        let ended = all.clone().on(dir.path()).unwrap();
        assert_eq!(ended.answer(b"queries/new/A.sql"), Some(Kept));
        fs::remove_file(dir.path().join("queries/old/A.sql")).unwrap();
        let after = ended.on(dir.path()).unwrap();
        assert_eq!(after.answer(b"queries/new/A.sql"), Some(Kept));
    }

    #[test]
    fn a_question_about_a_moved_file_outlives_its_copy_and_ends_with_the_file_back() {
        let (old, new) = (b"queries/old/a.sql", b"queries/new/a.sql");
        let dir = tempfile::tempdir().unwrap();
        for folder in ["queries/new", "queries/old"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let mut all = Note::default();
        all.put_moved(old.to_vec(), new.to_vec());
        for sure in [false, true] {
            if sure {
                let to = new.to_vec();
                all.kept.insert(old.to_vec(), super::Kept { to, sure });
            }
            let gone = all.clone().on(dir.path()).unwrap();
            let kept = super::Kept {
                to: new.to_vec(),
                sure,
            };
            assert_eq!(gone.kept, BTreeMap::from([(old.to_vec(), kept)]));
            assert!(gone.moved.is_empty() && gone.has_left(old));
            assert_eq!(Note::from_bytes(&gone.to_bytes()), Ok(gone.clone()));
            // A file that comes there later is another one.
            fs::write(dir.path().join("queries/new/a.sql"), "x").unwrap();
            let later = gone.clone().on(dir.path()).unwrap();
            assert!(later == gone && !later.has_moved(new));
            fs::remove_file(dir.path().join("queries/new/a.sql")).unwrap();
            fs::write(dir.path().join("queries/old/a.sql"), "x").unwrap();
            assert_eq!(gone.on(dir.path()).unwrap(), Note::default());
            fs::remove_file(dir.path().join("queries/old/a.sql")).unwrap();
        }
    }

    #[test]
    fn a_move_that_has_come_is_over_with_the_file_back_and_one_that_has_not_may_still_come() {
        let (old, new) = (b"queries/old/a.sql", b"queries/new/a.sql");
        let dir = tempfile::tempdir().unwrap();
        for folder in ["queries/new", "queries/old"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let at = |name: &str| dir.path().join(format!("queries/{name}/a.sql"));
        let look = |note: &Note| {
            let seen = note.clone().on(dir.path()).unwrap();
            assert_eq!(
                Note::from_bytes(&seen.to_bytes())
                    .unwrap()
                    .on(dir.path())
                    .unwrap(),
                seen
            );
            seen
        };
        let mut all = Note::default();
        all.put_moved(old.to_vec(), new.to_vec());
        fs::write(at("old"), "x").unwrap();
        let to_come = look(&all);
        assert_eq!(to_come, all);
        fs::rename(at("old"), at("new")).unwrap();
        let come = look(&to_come);
        assert!(come.has_moved(new) && come.has_left(old));
        fs::rename(at("new"), at("old")).unwrap();
        assert_eq!(look(&come), Note::default());
        // With a folder in its place it is not back, and what comes to the new name is another file.
        fs::remove_file(at("old")).unwrap();
        fs::create_dir(at("old")).unwrap();
        let gone = look(&come);
        assert!(gone.moved.is_empty() && gone.has_left(old));
    }

    /// As macOS and Windows look a name up, which git's list of the folder says nothing of.
    #[test]
    fn a_disk_that_takes_two_names_for_one_finds_what_stands_in_a_place() {
        let as_one = |path: &[u8]| {
            let path = String::from_utf8(path.to_vec()).unwrap();
            path.to_lowercase().replace("e\u{301}", "\u{e9}")
        };
        let team = [
            "queries/a/q.sql",
            "queries/a/e\u{301}.sql",
            "queries/A/sub/R.sql",
            "queries/a/other.sql",
        ]
        .map(|path| path.as_bytes().to_vec());
        let there = [
            "queries/B/Q.sql",
            "queries/B/\u{e9}.sql",
            "queries/B/Sub/r.sql",
        ]
        .map(|path| as_one(path.as_bytes()));
        let look = |path: &[u8]| {
            let is_there = there.contains(&as_one(path));
            Ok(if is_there { Spot::File } else { Spot::Missing })
        };
        let opts = GitOptions::new();
        let found = standing(&team, b"queries/b", &opts, look).unwrap();
        assert_eq!(found, team[..3].iter().collect::<Vec<_>>());
        let denied = |_: &[u8]| Err(io::ErrorKind::PermissionDenied.into());
        let found = standing(&team, b"queries/b", &opts, denied).unwrap();
        assert_eq!(found.len(), team.len());
    }

    #[test]
    fn a_look_for_what_stands_in_a_place_fails_once_the_time_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let team = [b"queries/a/q.sql".to_vec()];
        for late in [false, true] {
            let opts = GitOptions {
                deadline: Some(Instant::now() + Duration::from_secs(if late { 0 } else { 3600 })),
                ..GitOptions::new()
            };
            let missing = |_: &[u8]| Ok(Spot::Missing);
            for got in [
                standing(&team, b"queries/b", &opts, missing),
                unlisted(dir.path(), &team, b"queries/b", &opts),
            ] {
                let is_late = matches!(got, Err(SyncError::Git(GitError::Timeout(_))));
                assert_eq!(is_late, late, "{got:?}");
                assert!(late || got.unwrap().is_empty());
            }
        }
    }

    #[test]
    fn two_questions_about_one_new_name_are_kept_apart() {
        let mut all = Note::default();
        for (from, sure) in [("queries/a/x.sql", true), ("queries/b/x.sql", false)] {
            let to = b"queries/new/x.sql".to_vec();
            all.kept.insert(from.into(), super::Kept { to, sure });
        }
        assert_eq!(Note::from_bytes(&all.to_bytes()), Ok(all));
    }

    /// How 0.10.0 reads a note, for the moves in it, and what it makes of them on the disk `dir`.
    fn read_by_0_10_0(bytes: &[u8], dir: &Path) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut records = bytes.split(|&b| b == 0);
        let version = records.next().and_then(|v| std::str::from_utf8(v).ok());
        if version.and_then(|v| v.parse::<u32>().ok()) != Some(1) {
            return None;
        }
        let mut moved = BTreeMap::new();
        while let Some(record) = records.next() {
            let (mark, rest) = record.split_at(record.len().min(2));
            match mark {
                _ if record == END => {
                    if records.collect::<Vec<_>>() != [b""] {
                        return None;
                    }
                    moved.retain(|to: &Vec<u8>, from: &mut Vec<u8>| {
                        let is_missing = |path: &[u8]| spot(dir, path).unwrap() == Spot::Missing;
                        is_missing(from) != is_missing(to)
                    });
                    return Some(moved);
                }
                b"? " | b"k " | b"s " | b"a " if !rest.is_empty() => {}
                b"m " if !rest.is_empty() => {
                    let from = records.next().and_then(|r| r.strip_prefix(b"f "));
                    let from = from.filter(|from| !from.is_empty())?;
                    moved.insert(rest.to_vec(), from.to_vec());
                }
                _ => {
                    let id = record.strip_prefix(b"head ")?;
                    if id.is_empty() || !id.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                }
            }
        }
        None
    }

    #[test]
    fn version_0_10_0_reads_a_note_with_such_questions_and_lets_nothing_through_for_them() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::create_dir_all(dir.path().join("queries/new")).unwrap();
        let mut all = note(Some("12ab"), &[(b"queries/new/", Kept)]);
        for (name, sure) in [("a", true), ("b", false)] {
            let to = format!("queries/new/{name}.sql").into_bytes();
            let from = format!("queries/old/{name}.sql").into_bytes();
            all.kept.insert(from, super::Kept { to, sure });
        }
        assert_eq!(
            read_by_0_10_0(&all.to_bytes(), dir.path()),
            Some(BTreeMap::new())
        );
        // A move whose file is there stays the one it is.
        let (old, new) = (b"queries/old/a.sql".to_vec(), b"queries/new/a.sql".to_vec());
        all.put_moved(old.clone(), new.clone());
        fs::write(dir.path().join("queries/new/a.sql"), "x").unwrap();
        assert_eq!(
            read_by_0_10_0(&all.to_bytes(), dir.path()),
            Some(BTreeMap::from([(new, old)]))
        );
    }

    #[test]
    fn a_note_cut_anywhere_or_of_another_version_is_refused() {
        let whole = note(Some("12ab"), &[(b"queries/private/", Open), (b"q/x", Kept)]).to_bytes();
        for end in 0..whole.len() {
            let cut = Note::from_bytes(&whole[..end]);
            assert_eq!(cut, Err(NoteTrouble::Damaged), "cut at {end}");
        }
        for (bytes, why) in [
            (&b"2\0anything\0"[..], NoteTrouble::Newer),
            (b"1\0! queries/a\0end\0", NoteTrouble::Damaged),
            (b"1\0? \0end\0", NoteTrouble::Damaged),
            (b"1\0m queries/a\0end\0", NoteTrouble::Damaged),
            (b"1\0m queries/a\0f \0end\0", NoteTrouble::Damaged),
            (
                b"1\0m .git/dbento-kept/\0f q/a\0end\0",
                NoteTrouble::Damaged,
            ),
            (b"1\0head --all\0end\0", NoteTrouble::Damaged),
            (b"1\0end\0? queries/a\0", NoteTrouble::Damaged),
            (b"\0\0\0\0", NoteTrouble::Damaged),
        ] {
            assert_eq!(Note::from_bytes(bytes), Err(why));
        }
    }

    #[test]
    fn the_longest_entry_decides_and_covers_all_below_it() {
        let note = note(
            None,
            &[
                (b"queries/private/", Open),
                (b"queries/private/mine/", Kept),
                (b"queries/private/mine/ask/", Open),
                (b"queries/link", Open),
                (b"queries/one.sql", Kept),
                (b"queries/\xffx", Kept),
            ],
        );
        for (path, answer) in [
            (&b"queries/private/a.sql"[..], Some(Open)),
            (b"queries/private/mine/deep/a.sql", Some(Kept)),
            (b"queries/private/mine", Some(Kept)),
            (b"queries/private/mine/ask/a.sql", Some(Open)),
            (b"queries/link/a.sql", Some(Open)),
            (b"queries/link", Some(Open)),
            (b"queries/one.sql", Some(Kept)),
            (b"queries/one.sql/a.sql", Some(Open)),
            (b"QUERIES/Private/A.sql", Some(Open)),
            (b"queries/private2/a.sql", None),
            (b"queries/private.sql", None),
            (b"queries/a.sql", None),
            (b"queries/\xffX", Some(Kept)),
            (b"queries/\xfex", None),
        ] {
            let shown = String::from_utf8_lossy(path);
            assert_eq!(note.answer(path), answer, "{shown}");
        }
    }

    #[test]
    fn case_does_not_matter_in_any_script() {
        let note = note(None, &[("queries/ÆBLE/ΟΔΟΣ/".as_bytes(), Open)]);
        for path in ["queries/æble/οδος/a", "queries/Æble/οδοσ/a"] {
            assert_eq!(note.answer(path.as_bytes()), Some(Open), "{path}");
        }
        for one in ["ß", "ẞ", "SS", "ss"] {
            for other in ["ß", "ẞ", "SS", "ss"] {
                assert_eq!(folded(one.as_bytes()), folded(other.as_bytes()));
            }
        }
    }

    #[test]
    fn entries_are_carried_to_a_new_name_with_their_answers() {
        let old: &[(&[u8], Answer)] = &[
            (b"queries/", Open),
            (b"queries/PG/private/", Kept),
            (b"queries/pg/private/ask/", Open),
            (b"queries/pg/a.local.sql", Kept),
            (b"queries/pg2/other/", Kept),
        ];
        let mut all = note(None, old);
        all.carry(b"queries/pg", b"queries/new");
        let more: &[(&[u8], Answer)] = &[
            (b"queries/new/private/", Kept),
            (b"queries/new/private/ask/", Open),
            (b"queries/new/a.local.sql", Kept),
        ];
        assert_eq!(all, note(None, &[old, more].concat()));

        let mut whole = note(None, &[(b"queries/pg/", Kept), (b"queries/link", Open)]);
        whole.carry(b"queries/pg", b"queries/new");
        whole.carry(b"queries/link", b"queries/to");
        assert_eq!(whole.answer(b"queries/new/x/y"), Some(Kept));
        assert_eq!(whole.answer(b"queries/pg/x"), Some(Kept));
        assert_eq!(whole.answer(b"queries/to/x"), Some(Open));
    }

    #[test]
    fn a_covered_path_is_not_noted_again() {
        let mut all = note(None, &[(b"queries/private/", Kept)]);
        let before = all.clone();
        all.add(b"queries/private/a.sql");
        all.add(b"queries/PRIVATE/");
        assert_eq!(all, before);
        all.add(b"queries/other/");
        assert_eq!(all.answer(b"queries/other/x"), Some(Open));
    }

    #[test]
    fn a_write_stopped_between_any_two_steps_leaves_the_old_note_or_the_new_one() {
        let steps = ["made", "written", "flushed", "renamed"];
        for old in [None, Some(note(Some("1"), &[(b"queries/old/", Kept)]))] {
            for (at, stop) in steps.iter().enumerate() {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(NOTE);
                if let Some(old) = &old {
                    replace(&path, &old.to_bytes(), &mut |_| Ok(())).unwrap();
                }
                let new = note(Some("2"), &[(b"queries/old/", Kept), (b"q/new/", Open)]);
                let mut seen = 0;
                let got = replace(&path, &new.to_bytes(), &mut |step| {
                    assert_eq!(step, steps[seen]);
                    seen += 1;
                    if step == *stop {
                        return Err(io::Error::other("stopped"));
                    }
                    Ok(())
                });
                assert!(got.is_err(), "{stop}");
                let left = load(&path).unwrap();
                let want = if at == 3 {
                    new.clone()
                } else {
                    old.clone().unwrap_or_default()
                };
                assert_eq!(left, want, "stopped after {stop}");
                // What was left beside it is in nobody's way.
                replace(&path, &new.to_bytes(), &mut |_| Ok(())).unwrap();
                assert_eq!(load(&path).unwrap(), new);
            }
        }
    }

    #[test]
    fn the_message_names_the_note_and_never_says_to_delete_it() {
        for why in [
            NoteTrouble::Newer,
            NoteTrouble::Damaged,
            NoteTrouble::Unreadable("no".to_owned()),
            NoteTrouble::Unwritable("full".to_owned()),
        ] {
            let path = Path::new("/w/.git/dbento-private");
            let said = told(path, &why);
            assert!(said.contains("/w/.git/dbento-private"), "{said}");
            assert!(!said.to_lowercase().contains("delete"), "{said}");
            assert!(!said.contains("remove"), "{said}");
        }
    }

    #[test]
    fn the_question_names_two_files_and_its_code_stands_for_all() {
        let held = |paths: &[&str]| HeldBack {
            files: paths.iter().map(|p| p.as_bytes().to_vec()).collect(),
            stand: Stand::Asked,
            named: Named::default(),
        };
        let one = held(&["queries/private/a.sql"]);
        assert_eq!(
            one.to_string(),
            "queries/private/a.sql stays on this machine for now. It was left out of the sync until \
             now. Share it with the team, or keep it here?"
        );
        let two = held(&["q/a", "q/b"]);
        assert!(two.to_string().contains(": q/a, q/b. "), "{two}");
        let three = held(&[
            "queries/private/a.sql",
            "queries/private/b.sql",
            "queries/private/c.sql",
        ]);
        assert_eq!(
            three.to_string(),
            "3 files stay on this machine for now: queries/private/a.sql, queries/private/b.sql and \
             1 more. They were left out of the sync until now. Share them with the team, or keep \
             them here?"
        );
        assert_eq!(three.code().len(), 8);
        assert_ne!(two.code(), held(&["q/a"]).code());
        assert_ne!(two.code(), held(&["q/a", "q/c"]).code());
    }

    #[test]
    fn the_question_says_which_names_keep_files_here_and_what_a_rename_does() {
        use Owner::{Connection, Database, Nobody};
        let said = |folders: &[(&str, Owner)]| {
            let named = folders
                .iter()
                .map(|(name, owner)| ((*name).to_owned(), *owner));
            Named(named.collect()).to_string()
        };
        let one = "here because its name looks like that of a private file, such as a database or a \
                   key.";
        let more = "here because their names look like those of private files, such as databases or \
                    keys.";
        let (a, b, c) = ("queries/a-wal/", "queries/b.key/", "queries/srv/c-journal/");
        for (folders, text) in [
            (&[][..], String::new()),
            (
                &[(a, Connection)],
                format!(
                    "Dbento keeps {a} {one} After you rename the connection \
                     in Dbento, new queries there sync \
                     as usual. "
                ),
            ),
            (
                &[(b, Nobody)],
                format!(
                    "Dbento keeps {b} {one} If you rename the folder, everything in it but \
                     databases and keys goes to the team, also what you kept. "
                ),
            ),
            (
                &[(c, Database)],
                format!(
                    "Dbento keeps {c} {one} It is for a database of the connection srv, so leave its \
                     name. "
                ),
            ),
            (
                &[(a, Connection), (b, Connection)],
                format!(
                    "Dbento keeps {a} and 1 more folder {more} After you rename a connection \
                     in Dbento, new \
                     queries there sync as usual. "
                ),
            ),
            (
                &[(a, Nobody), (b, Nobody), (c, Nobody)],
                format!(
                    "Dbento keeps {a} and 2 more folders {more} If you rename one of these folders, \
                     everything in it but databases and keys goes to the team, also what you kept. "
                ),
            ),
            (
                &[(a, Database), (c, Database)],
                format!(
                    "Dbento keeps {a} and 1 more folder {more} They are for databases of your \
                     connections, so leave their names. "
                ),
            ),
            (
                &[(a, Connection), (b, Nobody), (c, Database)],
                format!(
                    "Dbento keeps {a} and 2 more folders {more} After you rename the connection of \
                     {a} \
                     in Dbento, new queries there sync as usual. If you rename {b}, everything in it but \
                     databases and keys goes to the team, also what you kept. {c} is for a database of the connection srv, so leave its name. "
                ),
            ),
        ] {
            assert_eq!(said(folders), text);
        }
    }

    #[test]
    fn what_was_kept_says_what_becomes_of_new_files() {
        let set = |all: &[&str]| all.iter().map(|f| (*f).to_owned()).collect();
        let said = |own: &[&str], named: &[&str], files| {
            let (own, named) = (set(own), set(named));
            KeptHere { own, named, files }.to_string()
        };
        let (own, named) = (&["queries/private/"][..], &["queries/trade-journal/"][..]);
        for (kept, text) in [
            (said(&[], &[], true), "New files go to the team."),
            (
                said(own, &[], false),
                "New files in queries/private/ stay here too.",
            ),
            (
                said(own, &[], true),
                "New files in queries/private/ stay here too; other new files go to the team.",
            ),
            (
                said(&[], named, false),
                "New queries in queries/trade-journal/ are asked about again.",
            ),
            (
                said(&[], named, true),
                "New queries in queries/trade-journal/ are asked about again; other new files go to \
                 the team.",
            ),
            (
                said(own, named, false),
                "New files in queries/private/ stay here too, and new queries in \
                 queries/trade-journal/ are asked about again.",
            ),
            (
                said(own, named, true),
                "New files in queries/private/ stay here too, and new queries in \
                 queries/trade-journal/ are asked about again; other new files go to the team.",
            ),
        ] {
            assert_eq!(kept, format!("Kept here. {text}"));
        }
    }

    #[test]
    fn only_one_holds_the_note_and_the_other_waits_no_longer_than_told() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        let opts = GitOptions::new().lock_wait(std::time::Duration::from_millis(60));
        let mut first = Notebook::open(dir.path(), &opts).unwrap();
        first.note.add(b"queries/private/");
        first.save().unwrap();
        let second = Notebook::open(dir.path(), &opts);
        assert!(matches!(second, Err(SyncError::Busy { .. })), "{second:?}");
        assert!(
            read(dir.path(), &opts).unwrap().has(Open),
            "reading needs no lock"
        );
        drop(first);
        let again = Notebook::open(dir.path(), &opts).unwrap();
        assert_eq!(again.note.answer(b"queries/private/a"), Some(Open));
    }
}
