//! The walk over `queries/` behind `Workspace::saved_queries`.

use std::fs::DirEntry;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::kinds::QueryLanguage;

/// The entries of one folder, as `std::fs::read_dir` gives them.
pub(crate) type Entries = Box<dyn Iterator<Item = io::Result<DirEntry>>>;

/// Opens a folder for real; tests put failures in its place.
pub(crate) fn read_dir(dir: &Path) -> io::Result<Entries> {
    Ok(Box::new(std::fs::read_dir(dir)?))
}

/// What a walk found, in no order, as paths below the root it was given.
#[derive(Debug, Default)]
pub(crate) struct Walked {
    pub(crate) files: Vec<PathBuf>,
    /// The folders that could not be read in full, each once, with the reason.
    pub(crate) unread: Vec<(PathBuf, String)>,
}

/// Gathers the saved query files below `root`, whose canonical path is `real`, skipping any
/// whose real path leaves `real` and dangling links. Linked folders are not entered.
///
/// Only a `root` that cannot be opened is an error. A folder below it that is gone by the time
/// it is read is skipped; one that fails otherwise is in `unread`, and the walk goes on.
pub(crate) fn walk(
    root: &Path,
    real: &Path,
    open: &mut dyn FnMut(&Path) -> io::Result<Entries>,
) -> io::Result<Walked> {
    let entries = open(root)?;
    let mut walk = Walk {
        real,
        open,
        found: Walked::default(),
    };
    walk.folder(root, entries);
    Ok(walk.found)
}

struct Walk<'a> {
    real: &'a Path,
    open: &'a mut dyn FnMut(&Path) -> io::Result<Entries>,
    found: Walked,
}

impl Walk<'_> {
    fn folder(&mut self, dir: &Path, entries: Entries) {
        // The first reason stands for the folder, so it is told once.
        let mut failed = None;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    failed.get_or_insert(e);
                    break;
                }
            };
            match self.entry(&entry) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    failed.get_or_insert(e);
                }
                Ok(()) | Err(_) => {}
            }
        }
        if let Some(e) = failed {
            self.unread(dir, &e);
        }
    }

    /// Takes one entry in. An error is about the folder that holds it, not one below.
    fn entry(&mut self, entry: &DirEntry) -> io::Result<()> {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            match (self.open)(&path) {
                Ok(entries) => self.folder(&path, entries),
                Err(e) => self.unread(&path, &e),
            }
        } else if is_query(&path) {
            match std::fs::canonicalize(&path) {
                Ok(file) if file.starts_with(self.real) => self.found.files.push(path),
                // A link that fails says nothing about the folder it is in, since what it leads
                // to may be missing or closed, unless the link itself cannot be looked at.
                Err(e) if !kind.is_symlink() || is_closed(&path) => return Err(e),
                Ok(_) | Err(_) => {}
            }
        }
        Ok(())
    }

    fn unread(&mut self, dir: &Path, why: &io::Error) {
        // A folder swapped for a link meanwhile may lead outside, and no name there is told. One
        // that does not resolve is judged by the nearest folder above it that does.
        let mut resolved = dir
            .ancestors()
            .filter_map(|d| std::fs::canonicalize(d).ok());
        let inside = resolved.next().is_some_and(|to| to.starts_with(self.real));
        if why.kind() != ErrorKind::NotFound && inside {
            self.found.unread.push((dir.to_path_buf(), reason(why)));
        }
    }
}

/// Whether the entry `path` itself, link or not, may not be looked at.
fn is_closed(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied)
}

/// The system's words for `why`, without the error number and full stop it may end in.
fn reason(why: &io::Error) -> String {
    let text = why.to_string();
    let words = text.rfind(" (os error ").map_or(&*text, |at| &text[..at]);
    words.trim_end().trim_end_matches('.').to_owned()
}

/// Whether the extension, in any case, is one a saved query has.
fn is_query(path: &Path) -> bool {
    path.extension().is_some_and(|e| {
        [
            QueryLanguage::Sql,
            QueryLanguage::MongoShell,
            QueryLanguage::SurrealQl,
            QueryLanguage::RedisCommands,
            QueryLanguage::PartiQl,
            QueryLanguage::S3Cmd,
        ]
        .iter()
        .any(|l| e.eq_ignore_ascii_case(l.file_extension()))
    })
}

#[cfg(test)]
mod tests {
    use super::{Entries, read_dir, walk};
    use std::io::{Error, ErrorKind};
    use std::path::{Path, PathBuf};

    fn tree(files: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "SELECT 1").unwrap();
        }
        (dir, root)
    }

    // The files and the unread folders below `root`, sorted, with `/` between their parts.
    fn walked(
        root: &Path,
        mut open: impl FnMut(&Path) -> std::io::Result<Entries>,
    ) -> (Vec<String>, Vec<(String, String)>) {
        let found = walk(root, root, &mut open).unwrap();
        let text = |p: &Path| {
            let below = p.strip_prefix(root).unwrap();
            below.to_str().unwrap().replace('\\', "/")
        };
        let mut files: Vec<_> = found.files.iter().map(|p| text(p)).collect();
        files.sort();
        let unread = found.unread.into_iter().map(|(p, m)| (text(&p), m));
        let mut unread: Vec<_> = unread.collect();
        unread.sort();
        (files, unread)
    }

    #[test]
    fn a_folder_gone_before_it_is_opened_is_skipped_and_the_walk_goes_on() {
        let (_dir, root) = tree(&["a/x.sql", "b/x.sql", "c/x.sql"]);
        let found = walked(&root, |dir| {
            if dir.ends_with("b") {
                return Err(ErrorKind::NotFound.into());
            }
            read_dir(dir)
        });
        let files = ["a/x.sql", "c/x.sql"].map(str::to_owned);
        assert_eq!(found, (files.to_vec(), vec![]));
    }

    #[test]
    fn a_folder_that_fails_midway_keeps_what_was_found_and_is_unread() {
        let (_dir, root) = tree(&["a/x.sql", "b/x.sql", "c/x.sql"]);
        let found = walked(&root, |dir| {
            let entries = read_dir(dir)?;
            if dir.ends_with("b") {
                let broken = Error::other("the disk went away");
                return Ok(Box::new(entries.chain([Err(broken)])));
            }
            Ok(entries)
        });
        let files = ["a/x.sql", "b/x.sql", "c/x.sql"].map(str::to_owned);
        let unread = ("b".to_owned(), "the disk went away".to_owned());
        assert_eq!(found, (files.to_vec(), vec![unread]));
    }

    #[test]
    fn the_root_failing_midway_is_unread_and_not_an_error() {
        let (_dir, root) = tree(&["x.sql"]);
        let found = walked(&root, |dir| {
            let broken = Error::other("the disk went away");
            Ok(Box::new(read_dir(dir)?.chain([Err(broken)])))
        });
        let unread = (String::new(), "the disk went away".to_owned());
        assert_eq!(found, (vec!["x.sql".to_owned()], vec![unread]));
    }

    #[test]
    fn a_reason_carries_no_error_number_and_no_full_stop() {
        let (_dir, root) = tree(&["a/x.sql"]);
        let (_, unread) = walked(&root, |dir| {
            if dir.ends_with("a") {
                return Err(Error::other("Access is denied. (os error 5)"));
            }
            read_dir(dir)
        });
        assert_eq!(unread, [("a".to_owned(), "Access is denied".to_owned())]);
    }

    // A folder swapped for a link while the walk runs must not bring in names from outside.
    #[cfg(unix)]
    #[test]
    fn a_folder_reached_through_a_swapped_in_link_is_never_named() {
        let (_dir, root) = tree(&["sub/x.sql"]);
        let (_outside, away) = tree(&["private/x.sql"]);
        let found = walked(&root, |dir| {
            if dir.ends_with("sub") {
                std::fs::remove_dir_all(dir)?;
                std::os::unix::fs::symlink(&away, dir)?;
            }
            if dir.ends_with("private") {
                return Err(ErrorKind::PermissionDenied.into());
            }
            read_dir(dir)
        });
        assert_eq!(found, (vec![], vec![]));
    }

    // The link leads to a folder that gives its names but opens nothing, so no path below it
    // resolves either.
    #[cfg(unix)]
    #[test]
    fn a_closed_folder_behind_a_swapped_in_link_is_never_named() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let (_dir, root) = tree(&["sub/x.sql"]);
        let (_outside, away) = tree(&["deep/x.sql"]);
        mode(&away, 0o444);
        let found = walked(&root, |dir| {
            if dir.ends_with("sub") {
                std::fs::remove_dir_all(dir)?;
                std::os::unix::fs::symlink(&away, dir)?;
            }
            read_dir(dir)
        });
        mode(&away, 0o755);
        assert_eq!(found, (vec![], vec![]));
    }

    // A file that turns into a link to itself after it was listed fails to resolve, and not
    // because it is missing or closed.
    #[cfg(unix)]
    #[test]
    fn a_file_that_does_not_resolve_makes_its_folder_unread_once() {
        let (_dir, root) = tree(&["a/x.sql", "a/y.sql", "b/x.sql"]);
        let (files, unread) = walked(&root, |dir| {
            let entries: Vec<_> = read_dir(dir)?.collect();
            if dir.ends_with("a") {
                for file in ["x.sql", "y.sql"] {
                    std::fs::remove_file(dir.join(file))?;
                    std::os::unix::fs::symlink(file, dir.join(file))?;
                }
            }
            Ok(Box::new(entries.into_iter()))
        });
        assert_eq!(files, ["b/x.sql"]);
        let folders: Vec<_> = unread.iter().map(|(folder, _)| folder.as_str()).collect();
        assert_eq!(folders, ["a"]);
    }
}
