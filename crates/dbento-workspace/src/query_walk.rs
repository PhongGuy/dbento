//! The walk over `queries/` behind `Workspace::saved_queries`.

use std::fs::DirEntry;
use std::io;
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
pub(crate) fn walk(
    root: &Path,
    real: &Path,
    open: &mut dyn FnMut(&Path) -> io::Result<Entries>,
) -> io::Result<Walked> {
    let mut found = Walked::default();
    collect(root, real, open, &mut found)?;
    Ok(found)
}

fn collect(
    dir: &Path,
    real: &Path,
    open: &mut dyn FnMut(&Path) -> io::Result<Entries>,
    found: &mut Walked,
) -> io::Result<()> {
    for entry in open(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect(&path, real, open, found)?;
        } else if is_query(&path)
            && std::fs::canonicalize(&path).is_ok_and(|file| file.starts_with(real))
        {
            found.files.push(path);
        }
    }
    Ok(())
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
