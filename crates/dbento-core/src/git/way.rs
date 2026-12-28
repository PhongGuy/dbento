//! What of the user's own stands where a pull is about to write.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use super::commit::local;
use super::land::{Change, changes};
use super::shape::{Spot, folders_of, paths, spot};
use super::{GitOptions, SyncError};

/// How many paths a message names before it counts the rest.
const NAMED: usize = 3;

/// Paths to look others up against: two meet when they are equal or one is a folder holding the
/// other, as a local file `x` does against an incoming `x/y`.
pub(crate) struct Spots<'a> {
    paths: HashSet<&'a [u8]>,
    folders: HashSet<&'a [u8]>,
}

impl<'a> Spots<'a> {
    pub(crate) fn new(paths: impl IntoIterator<Item = &'a [u8]>) -> Spots<'a> {
        let paths: HashSet<&[u8]> = paths.into_iter().collect();
        let folders = paths.iter().flat_map(|p| folders_of(p)).map(|(_, f)| f);
        Spots {
            folders: folders.collect(),
            paths,
        }
    }

    pub(crate) fn meet(&self, path: &[u8]) -> bool {
        self.paths.contains(path) || self.cross(path)
    }

    /// Whether `path` is a folder above one of these, or one of these a folder above it.
    pub(super) fn cross(&self, path: &[u8]) -> bool {
        self.folders.contains(path) || folders_of(path).any(|(_, f)| self.paths.contains(f))
    }
}

/// Fails with `InTheWay` or `Unsaved` when going from commit `from`, the branch's tip, to `to`
/// would touch a file git does not hold, ignored ones too, or a change not yet committed.
pub(super) fn refusal(
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let changes = changes(dir, from, to, opts)?;
    let paths = in_the_way(dir, &changes, opts)?;
    if !paths.is_empty() {
        return Err(SyncError::InTheWay { paths });
    }
    let changed = Spots::new(changes.iter().map(|c| c.path.as_slice()));
    let mut unsaved = BTreeSet::new();
    // On disk and in the index apart: a staged change can be undone on disk again.
    for at in [&["diff"][..], &["diff", "--cached"]] {
        let list = [at, &["--name-only", "--no-renames", "-z", "HEAD"]].concat();
        let list = local(&list, dir, opts)?;
        unsaved.extend(paths_in(&list, &changed));
    }
    if !unsaved.is_empty() {
        return Err(SyncError::Unsaved {
            paths: unsaved.into_iter().collect(),
        });
    }
    Ok(())
}

/// The files git does not hold that stand where `changes` write one, sorted.
fn in_the_way(dir: &Path, changes: &[Change], opts: &GitOptions) -> Result<Vec<String>, SyncError> {
    let incoming = changes.iter().filter(|c| c.new.is_some());
    let incoming = Spots::new(incoming.map(|c| c.path.as_slice()));
    let own = local(&["ls-files", "-z", "--others"], dir, opts)?;
    let own: BTreeSet<String> = paths_in(&own, &incoming).collect();
    if !own.is_empty() {
        return Ok(own.into_iter().collect());
    }
    // Git does not list a pipe, nor see that a disk takes two spellings for one file. Where the
    // branch itself has a file that goes, or is only respelled, nothing is in the way.
    let folded = |path: &[u8]| String::from_utf8_lossy(path).to_lowercase();
    let (added, rest): (Vec<&Change>, Vec<&Change>) = changes.iter().partition(|c| c.old.is_none());
    let mine: HashSet<String> = rest.iter().map(|c| folded(&c.path)).collect();
    let mut taken = Vec::new();
    for c in added {
        if matches!(spot(dir, &c.path)?, Spot::File | Spot::Other)
            && !mine.contains(&folded(&c.path))
            && !folders_of(&c.path).any(|(_, folder)| mine.contains(&folded(folder)))
        {
            taken.push(String::from_utf8_lossy(&c.path).into_owned());
        }
    }
    Ok(taken)
}

/// Those of the NUL-ended paths in `list` that meet `spots`.
fn paths_in<'a>(list: &'a [u8], spots: &'a Spots<'_>) -> impl Iterator<Item = String> + 'a {
    paths(list)
        // A repository inside the workspace is listed as a folder.
        .map(|p| p.strip_suffix(b"/").unwrap_or(p))
        .filter(|p| spots.meet(p))
        .map(|p| String::from_utf8_lossy(p).into_owned())
}

/// The first few of `paths` with hidden characters escaped, and how many more there are.
pub(crate) fn few(paths: &[String]) -> String {
    let named: Vec<String> = paths
        .iter()
        .take(NAMED)
        .map(|p| crate::display_key(p))
        .collect();
    match paths.len().saturating_sub(NAMED) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}
