//! The rules of every `.gitignore` that is gone or empty in the folder: until the user has said yes
//! to losing them, what they hid must neither be sent nor stored.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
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
}

/// Every `.gitignore` that was lost, one at least.
pub(super) struct OldRules {
    pub(super) lost: Vec<Lost>,
    /// Whether these are all the rules there are, whatever the folder has.
    alone: bool,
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
        let ours = in_commit(dir, head, opts)?;
        let theirs = if base == head {
            ours.clone()
        } else {
            in_commit(dir, base, opts)?
        };
        let all: BTreeMap<&Vec<u8>, &String> = theirs.iter().chain(&ours).collect();
        let mut lost = Vec::new();
        for (path, id) in all {
            if has_rules(dir, path) {
                continue;
            }
            lost.push(Lost {
                path: path.clone(),
                empty: left(dir, path) == Left::Empty,
                committed: !ours.contains_key(path),
                text: text(dir, id, opts)?,
            });
        }
        let rules = OldRules { lost, alone: false };
        Ok(Some(rules).filter(|rules| !rules.lost.is_empty()))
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
            })
        });
        let lost = lost.collect::<Result<_, SyncError>>()?;
        Ok(OldRules { lost, alone: false })
    }

    /// Those of `files` that the lost rules hid, with all others that count. When git does not tell,
    /// a file was hidden, so that it is asked about rather than sent.
    pub(super) fn hid(
        &self,
        dir: &Path,
        files: &[&[u8]],
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        let visible = self.listed(dir, files, |_| true, None, opts)?;
        let hid = files.iter().filter(|path| !visible.contains(**path));
        Ok(hid.map(|path| path.to_vec()).collect())
    }

    /// Those of `files` that nothing hides once the lost rules for which `counts` holds are gone.
    pub(super) fn kept(
        &self,
        dir: &Path,
        files: &[&[u8]],
        counts: impl Fn(&Lost) -> bool,
        opts: &GitOptions,
    ) -> Result<Vec<Vec<u8>>, SyncError> {
        if !self.lost.iter().any(&counts) {
            return Ok(Vec::new());
        }
        let mut kept = self.hid(dir, files, opts)?;
        let hid: Vec<&[u8]> = kept.iter().map(Vec::as_slice).collect();
        let still = self.listed(dir, &hid, |lost| !counts(lost), Some("--ignored"), opts)?;
        kept.retain(|path| !still.contains(path));
        Ok(kept)
    }

    /// What git lists of `files`, the visible ones or as `which` says, where each lost `.gitignore`
    /// for which `there` holds has its text again. It does so in a folder of empty files beside the
    /// rules, so that every file of rules counts as much as it did.
    fn listed(
        &self,
        dir: &Path,
        files: &[&[u8]],
        there: impl Fn(&Lost) -> bool,
        which: Option<&str>,
        opts: &GitOptions,
    ) -> Result<HashSet<Vec<u8>>, SyncError> {
        if files.is_empty() {
            return Ok(HashSet::new());
        }
        let scratch = private_folder()?;
        let tree = scratch.path().join("tree");
        plant(&tree, files, |path| {
            Ok(match self.lost.iter().find(|lost| lost.path == path) {
                Some(lost) if there(lost) => Some(lost.text.clone()),
                None if !self.alone && has_rules(dir, path) => Some(fs::read(on_disk(dir, path))?),
                _ => None,
            })
        })?;
        // By an index that holds nothing, every file is a new one.
        let aside = &opts.aside(scratch.path().join("index"));
        let mut at = OsString::from("--work-tree=");
        at.push(&tree);
        let list = ["ls-files", "-z", "--others", "--exclude-standard"];
        let list = list.into_iter().chain(which).map(OsString::from);
        let list: Vec<OsString> = [at].into_iter().chain(list).collect();
        let out = local(&list, dir, aside)?;
        Ok(paths(&out).map(<[u8]>::to_vec).collect())
    }
}

/// A new folder for rules or files of the workspace, which nobody but the user may read.
pub(super) fn private_folder() -> io::Result<tempfile::TempDir> {
    let mut folder = tempfile::Builder::new();
    #[cfg(unix)]
    folder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    folder.tempdir()
}

/// Makes an empty file in the folder `tree` for each of `files`, and on the way to them each
/// `.gitignore` for which `rules` has a text.
pub(super) fn plant(
    tree: &Path,
    files: &[&[u8]],
    rules: impl Fn(&[u8]) -> Result<Option<Vec<u8>>, SyncError>,
) -> Result<(), SyncError> {
    let mut seen = HashSet::new();
    for path in files {
        let folders = folders_of(path).map(|(_, folder)| folder);
        for folder in [&b""[..]].into_iter().chain(folders) {
            if !seen.insert(folder) {
                continue;
            }
            fs::create_dir_all(on_disk(tree, folder))?;
            let mut at = folder.to_vec();
            if !folder.is_empty() {
                at.push(b'/');
            }
            at.extend(GITIGNORE.as_bytes());
            if let Some(text) = rules(&at)? {
                fs::write(on_disk(tree, &at), text)?;
            }
        }
        match fs::File::create_new(on_disk(tree, path)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Those of `files` that the rules of any of `commits` hide, where each goes by all rules of that
/// commit and by none of the folder's.
pub(super) fn hid_by(
    dir: &Path,
    commits: &[String],
    files: &[&[u8]],
    opts: &GitOptions,
) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    let (mut seen, mut hid) = (HashSet::new(), BTreeSet::new());
    let mut rest = files.to_vec();
    for commit in commits {
        if rest.is_empty() {
            break;
        }
        // Most commits that change one file of rules have the others in common, or undo each other.
        let rules = in_commit(dir, commit, opts)?;
        if !seen.insert(rules.clone()) {
            continue;
        }
        let files = rules.iter().map(|(path, id)| (&path[..], &id[..], false));
        let all = OldRules {
            alone: true,
            ..OldRules::of(dir, files, opts)?
        };
        hid.extend(all.hid(dir, &rest, opts)?);
        rest.retain(|path| !hid.contains(*path));
    }
    Ok(hid)
}

/// Every `.gitignore` with rules that `commit` has where a sync looks, and the id of its text.
pub(super) fn in_commit(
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
pub(super) fn text(dir: &Path, id: &str, opts: &GitOptions) -> Result<Vec<u8>, SyncError> {
    local(&["cat-file", "blob", id], dir, opts)
}
