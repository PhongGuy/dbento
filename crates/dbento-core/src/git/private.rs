//! The note of what git hides in this workspace. It outlives the rules: a file that one of them kept
//! on this machine stays here once the rule is gone, until the user says otherwise.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use super::lock::{git_dir, hold};
use super::{GitOptions, SyncError};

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

/// What the note says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Note {
    /// The commit up to which the new files were judged.
    pub(super) head: Option<String>,
    /// By [`folded`] path, so that a disk that ignores case cannot free a file.
    entries: BTreeMap<Vec<u8>, Entry>,
}

/// `path` without a trailing `/` and without regard to case.
fn folded(path: &[u8]) -> Vec<u8> {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    let mut out = Vec::with_capacity(path.len());
    for chunk in path.utf8_chunks() {
        // By way of the capital, as some letters have two small forms.
        let chars = chunk.valid().chars().flat_map(char::to_uppercase);
        let text: String = chars.flat_map(char::to_lowercase).collect();
        out.extend(text.as_bytes());
        out.extend(chunk.invalid());
    }
    out
}

impl Note {
    /// What the longest entry that fits says of `path`: each covers its own path and all below it.
    pub(super) fn answer(&self, path: &[u8]) -> Option<Answer> {
        let key = folded(path);
        let mut end = key.len();
        loop {
            if let Some(entry) = self.entries.get(&key[..end]) {
                // The answer about a file says nothing of a folder that took its place.
                let itself = end == key.len() || entry.path.ends_with(b"/");
                return Some(if itself { entry.answer } else { Answer::Open });
            }
            end = key[..end].iter().rposition(|&b| b == b'/')?;
        }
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

    /// Whether any entry waits for an answer.
    pub(super) fn has_open(&self) -> bool {
        self.entries.values().any(|e| e.answer == Answer::Open)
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
        let all = [VERSION.into()].into_iter().chain(head).chain(entries);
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
    load(&place(dir, opts)?)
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

/// The note under its lock, which is taken after the repository's where both are held. Whoever
/// moves private files or decides what goes holds it all the while.
#[derive(Debug)]
pub(crate) struct Notebook {
    path: PathBuf,
    pub(super) note: Note,
    /// The note as the disk has it.
    saved: Note,
    _lock: File,
}

impl Notebook {
    /// Waits for the lock as long as the options say.
    pub(super) fn open(dir: &Path, opts: &GitOptions) -> Result<Notebook, SyncError> {
        let path = place(dir, opts)?;
        let lock = path.with_extension("lock");
        let lock = hold(&lock, opts).map_err(|e| match e {
            SyncError::Io(e) => SyncError::PrivateNote {
                path: path.clone(),
                why: NoteTrouble::Unwritable(e.to_string()),
            },
            e => e,
        })?;
        let note = load(&path)?;
        Ok(Notebook {
            path,
            saved: note.clone(),
            note,
            _lock: lock,
        })
    }

    /// Writes the note if it says something new.
    pub(super) fn save(&mut self) -> Result<(), SyncError> {
        if self.note == self.saved {
            return Ok(());
        }
        let written = replace(&self.path, &self.note.to_bytes(), &mut |_| Ok(()));
        written.map_err(|e| SyncError::PrivateNote {
            path: self.path.clone(),
            why: NoteTrouble::Unwritable(e.to_string()),
        })?;
        self.saved = self.note.clone();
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
            read(dir.path(), &opts).unwrap().has_open(),
            "reading needs no lock"
        );
        drop(first);
        let again = Notebook::open(dir.path(), &opts).unwrap();
        assert_eq!(again.note.answer(b"queries/private/a"), Some(Open));
    }
}
