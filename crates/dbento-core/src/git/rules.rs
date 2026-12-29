//! The rules of every `.gitignore` that is gone or empty in the folder: until the user has said yes
//! to losing them, what they hid must neither be sent nor stored.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use super::commit::{WORKSPACE_PATHS, local};
use super::shape::{Left, folders_of, is_empty_id, is_plain_file, left, on_disk, paths};
use super::{GitOptions, SyncError};

/// The file whose rules keep others on this machine.
pub(super) const GITIGNORE: &str = ".gitignore";

/// Whether git reads rules from a file at `path`, at the top or further down.
pub(super) fn is_rules(path: &[u8]) -> bool {
    path.rsplit(|&b| b == b'/').next() == Some(GITIGNORE.as_bytes())
}

/// Whether the folder has a `.gitignore` at `path` that git reads and that is not empty.
pub(super) fn has_rules(dir: &Path, path: &[u8]) -> bool {
    is_plain_file(dir, path) && left(dir, path) != Left::Empty
}

/// A `.gitignore` that is gone or empty.
pub(super) struct Lost {
    pub(super) path: Vec<u8>,
    /// Whether it is empty rather than gone.
    pub(super) empty: bool,
    /// Whether the branch has lost it as well.
    pub(super) committed: bool,
    text: Vec<u8>,
    /// The team's text, where that is not `text`.
    shared: Option<Vec<u8>>,
}

/// Every `.gitignore` that was lost, one at least.
pub(super) struct OldRules {
    pub(super) lost: Vec<Lost>,
}

impl OldRules {
    /// The rules the folder lacks: those of commit `head`, the branch's tip, or, where that has none
    /// either, of `base`. `None` when it lacks none.
    pub(super) fn lost(
        dir: &Path,
        head: &str,
        base: &str,
        opts: &GitOptions,
    ) -> Result<Option<OldRules>, SyncError> {
        let ours = listed(dir, head, opts)?;
        let theirs = if base == head {
            ours.clone()
        } else {
            listed(dir, base, opts)?
        };
        let all: BTreeMap<&Vec<u8>, &String> = theirs.iter().chain(&ours).collect();
        let mut lost = Vec::new();
        for (path, id) in all {
            if has_rules(dir, path) {
                continue;
            }
            let shared = theirs.get(path).filter(|theirs| *theirs != id);
            lost.push(Lost {
                path: path.clone(),
                empty: left(dir, path) == Left::Empty,
                committed: !ours.contains_key(path),
                text: text(dir, id, opts)?,
                shared: shared.map(|id| text(dir, id, opts)).transpose()?,
            });
        }
        Ok(Some(OldRules { lost }).filter(|rules| !rules.lost.is_empty()))
    }

    /// The rules in the blobs `files`, each with its path and whether that is empty now. The branch
    /// has lost them.
    pub(super) fn of<'a>(
        dir: &Path,
        files: impl IntoIterator<Item = (&'a [u8], &'a str, bool)>,
        opts: &GitOptions,
    ) -> Result<OldRules, SyncError> {
        let lost = files.into_iter().map(|(path, id, empty)| {
            Ok(Lost {
                path: path.to_vec(),
                empty,
                committed: true,
                text: text(dir, id, opts)?,
                shared: None,
            })
        });
        let lost = lost.collect::<Result<_, SyncError>>()?;
        Ok(OldRules { lost })
    }

    /// Those of `files` that only the lost rules hid, in order.
    pub(super) fn kept(
        &self,
        dir: &Path,
        files: &[&[u8]],
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        self.differ(dir, files, |lost| Some(&lost.text), |_| None, opts)
    }

    /// Those of `files` that are hidden no more because the branch has lost rules.
    pub(super) fn kept_till_committed(
        &self,
        dir: &Path,
        files: &[&[u8]],
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        if !self.lost.iter().any(|lost| lost.committed) {
            return Ok(Vec::new());
        }
        let unsaved = |lost: &'_ Lost| !lost.committed;
        self.differ(
            dir,
            files,
            |lost| Some(&lost.text),
            |lost| unsaved(lost).then_some(&lost.text),
            opts,
        )
    }

    /// Those of `files` that the team's version of the lost rules hides and the branch's does not.
    pub(super) fn let_go(
        &self,
        dir: &Path,
        files: &[&[u8]],
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        if self.lost.iter().all(|lost| lost.shared.is_none()) {
            return Ok(Vec::new());
        }
        let theirs = |lost: &'_ Lost| lost.shared.is_some();
        self.differ(
            dir,
            files,
            |lost| {
                if theirs(lost) {
                    lost.shared.as_ref()
                } else {
                    Some(&lost.text)
                }
            },
            |lost| Some(&lost.text),
            opts,
        )
    }

    /// Those of `files` that are hidden with the texts `with` and not with `without`.
    fn differ(
        &self,
        dir: &Path,
        files: &[&[u8]],
        with: impl Fn(&Lost) -> Option<&Vec<u8>>,
        without: impl Fn(&Lost) -> Option<&Vec<u8>>,
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        let mut kept = self.hidden(dir, files, with, opts)?;
        let still: Vec<&[u8]> = kept.iter().map(Vec::as_slice).collect();
        let still: HashSet<Vec<u8>> = self
            .hidden(dir, &still, without, opts)?
            .into_iter()
            .collect();
        kept.retain(|path| !still.contains(path));
        Ok(kept)
    }

    /// Those of `files` that git hides where each lost `.gitignore` has the text that `text` gives.
    /// Git itself tells, in a folder of empty files beside the rules, so that every file of rules
    /// counts as much as it did.
    fn hidden(
        &self,
        dir: &Path,
        files: &[&[u8]],
        text: impl Fn(&Lost) -> Option<&Vec<u8>>,
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let scratch = tempfile::tempdir()?;
        let tree = scratch.path().join("tree");
        let mut seen = HashSet::new();
        for path in files {
            let folders = folders_of(path).map(|(_, folder)| folder);
            for folder in [&b""[..]].into_iter().chain(folders) {
                if !seen.insert(folder) {
                    continue;
                }
                fs::create_dir_all(on_disk(&tree, folder))?;
                let mut rules = folder.to_vec();
                if !folder.is_empty() {
                    rules.push(b'/');
                }
                rules.extend(GITIGNORE.as_bytes());
                let to = on_disk(&tree, &rules);
                match self.lost.iter().find(|lost| lost.path == rules) {
                    Some(lost) => fs::write(to, text(lost).map_or(&[][..], Vec::as_slice))?,
                    None if has_rules(dir, &rules) => {
                        fs::write(to, fs::read(on_disk(dir, &rules))?)?;
                    }
                    None => {}
                }
            }
            match fs::File::create_new(on_disk(&tree, path)) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
        }
        // By an index that holds nothing, every file is a new one.
        let aside = &opts.aside(scratch.path().join("index"));
        let mut at = std::ffi::OsString::from("--work-tree=");
        at.push(&tree);
        let mut list = vec![at];
        let hidden = [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ];
        list.extend(hidden.map(Into::into));
        let out = local(&list, dir, aside)?;
        let files: HashSet<&[u8]> = files.iter().copied().collect();
        Ok(paths(&out)
            .filter(|path| files.contains(path))
            .map(<[u8]>::to_vec)
            .collect())
    }
}

/// Every `.gitignore` with rules that `commit` has where a sync looks, and the id of its text.
fn listed(
    dir: &Path,
    commit: &str,
    opts: &GitOptions,
) -> Result<BTreeMap<Vec<u8>, String>, SyncError> {
    let list = [&["ls-tree", "-r", "-z", commit, "--"], &WORKSPACE_PATHS[..]].concat();
    let out = local(&list, dir, opts)?;
    // Each entry is `<mode> <type> <id>`, a tab and the path. Git reads no rules through a link.
    let rules = paths(&out).filter_map(|entry| {
        let tab = entry.iter().position(|&b| b == b'\t')?;
        let (about, path) = (std::str::from_utf8(&entry[..tab]).ok()?, &entry[tab + 1..]);
        let id = about.rsplit(' ').next()?;
        let file = about.starts_with("100") && is_rules(path) && !is_empty_id(id);
        file.then(|| (path.to_vec(), id.to_owned()))
    });
    Ok(rules.collect())
}

/// The text in blob `id`.
fn text(dir: &Path, id: &str, opts: &GitOptions) -> Result<Vec<u8>, SyncError> {
    local(&["cat-file", "blob", id], dir, opts)
}
