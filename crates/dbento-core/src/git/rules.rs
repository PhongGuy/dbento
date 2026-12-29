//! The rules of a `.gitignore` that is gone or empty in the folder: until the user has said yes to
//! losing them, what they hid must neither be sent nor stored.

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use tempfile::TempPath;

use super::commit::local;
use super::shape::{Left, is_empty_id, is_plain_file, left, paths};
use super::{GitOptions, SyncError};

/// The file whose rules keep others on this machine.
pub(super) const GITIGNORE: &str = ".gitignore";

/// Whether the folder has a `.gitignore` that git reads and that is not empty.
pub(super) fn has_rules(dir: &Path) -> bool {
    let path = GITIGNORE.as_bytes();
    is_plain_file(dir, path) && left(dir, path) != Left::Empty
}

/// The text of a lost `.gitignore`, in a file for git to go by.
pub(super) struct OldRules {
    file: TempPath,
    /// Whether the branch has lost it as well.
    pub(super) committed: bool,
}

impl OldRules {
    /// The rules the folder lacks: those of commit `head`, the branch's tip, or, when that has none
    /// either, of `base`. `None` when there are none or the folder has its own.
    pub(super) fn lost(
        dir: &Path,
        head: &str,
        base: &str,
        opts: &GitOptions,
    ) -> Result<Option<OldRules>, SyncError> {
        if has_rules(dir) {
            return Ok(None);
        }
        for (commit, committed) in [(head, false), (base, true)] {
            let entry = local(&["ls-tree", "-z", commit, "--", GITIGNORE], dir, opts)?;
            let entry = String::from_utf8_lossy(&entry);
            // `<mode> <type> <id>`, a tab and the path. Git reads no rules through a link.
            let about = entry.split('\t').next().unwrap_or_default();
            let id = match about.split(' ').collect::<Vec<_>>()[..] {
                [mode, "blob", id] if mode != "120000" => id,
                _ => continue,
            };
            if !is_empty_id(id) {
                let file = written(dir, id, opts)?;
                return Ok(Some(OldRules { file, committed }));
            }
        }
        Ok(None)
    }

    /// The rules in blob `id`, which the branch has lost.
    pub(super) fn of(dir: &Path, id: &str, opts: &GitOptions) -> Result<OldRules, SyncError> {
        let file = written(dir, id, opts)?;
        Ok(OldRules {
            file,
            committed: true,
        })
    }

    /// The files of the index that these rules match.
    pub(super) fn hidden(&self, dir: &Path, opts: &GitOptions) -> Result<Vec<Vec<u8>>, SyncError> {
        let list = ["ls-files", "-z", "--cached", "--ignored"];
        let mut list: Vec<OsString> = list.map(OsString::from).to_vec();
        list.push(self.arg());
        let out = local(&list, dir, opts)?;
        Ok(paths(&out).map(<[u8]>::to_vec).collect())
    }

    /// The option of `ls-files` that adds them.
    pub(super) fn arg(&self) -> OsString {
        let mut arg = OsString::from("--exclude-from=");
        arg.push(&self.file);
        arg
    }
}

/// Blob `id` in a temporary file.
fn written(dir: &Path, id: &str, opts: &GitOptions) -> Result<TempPath, SyncError> {
    let text = local(&["cat-file", "blob", id], dir, opts)?;
    let file = tempfile::NamedTempFile::new()?.into_temp_path();
    fs::write(&file, text)?;
    Ok(file)
}
