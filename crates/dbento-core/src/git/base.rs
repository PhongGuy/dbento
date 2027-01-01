//! What both sides of a pull last had in common, told as one commit even when they merged the same
//! branches by hand and so share several.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Seek as _, Write as _};
use std::path::Path;

use super::commit::{failed, local, unexpected, with_identity};
use super::scratch::private_folder;
use super::shape::{on_disk, paths};
use super::way::Spots;
use super::{GitError, GitOptions, SyncError, run};
use crate::team::Binding;

/// Stands in the base for a file its branches disagree on. No side holds this text, so both count
/// as having changed the file; nor does it open as a workspace.
const DISPUTED: &str = "dbento: the branches both sides merged disagree on this file\n";

/// How many paths one git call is given.
const AT_ONCE: usize = 200;

/// The commit both sides' changes are measured from: their last common one, or a new commit on no
/// branch that merges all of them, and whether it is such a new one. `Unrelated` when `mine` and
/// `theirs` share no commit.
pub(super) fn base(
    binding: &Binding,
    mine: &str,
    theirs: &str,
    opts: &GitOptions,
) -> Result<(String, bool), SyncError> {
    let dir = binding.dir.as_path();
    let args = ["merge-base", "--all", mine, theirs];
    let out = run::git(&args, dir, run::Reach::Local, opts)?;
    match out.status.code() {
        Some(0) => {}
        Some(1) => return Err(SyncError::Unrelated),
        _ => return Err(failed(&args, out.stderr)),
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut bases = text.lines();
    let first = bases.next().ok_or_else(|| unexpected("no merge base"))?;
    let mut all = first.to_owned();
    for next in bases {
        let tree = merged(dir, &all, next, opts)?;
        let commit = ["commit-tree", &tree, "-p", &all, "-p", next, "-m", "base"];
        let made = local(&commit, dir, &with_identity(binding, opts)?)?;
        all = String::from_utf8_lossy(&made).trim().to_owned();
    }
    let made = all != first;
    Ok((all, made))
}

/// The tree that merges two commits, with [`DISPUTED`] wherever they conflict.
fn merged(dir: &Path, one: &str, two: &str, opts: &GitOptions) -> Result<String, SyncError> {
    // Where a file goes is not in question here, only what the two of them brought.
    let args = [
        "-c",
        "merge.directoryRenames=false",
        "merge-tree",
        "--write-tree",
        "--allow-unrelated-histories",
        "--name-only",
        "--no-messages",
        "-z",
        one,
        two,
    ];
    let out = run::git(&args, dir, run::Reach::Local, opts)?;
    let mut parts = paths(&out.stdout);
    let tree = parts.next().unwrap_or_default();
    let tree = String::from_utf8_lossy(tree).trim().to_owned();
    match out.status.code() {
        Some(0) => Ok(tree),
        Some(1) => disputed(dir, &tree, parts, opts),
        _ => Err(failed(&args, out.stderr)),
    }
}

/// `tree` with [`DISPUTED`] at each path that is, or lies above or below, one of `conflicts`.
fn disputed<'a>(
    dir: &Path,
    tree: &str,
    conflicts: impl Iterator<Item = &'a [u8]>,
    opts: &GitOptions,
) -> Result<String, SyncError> {
    // Where a file met a folder or a link, git lists the one it moved aside as `<path>~<commit>`.
    let moved = |path: &'a [u8]| {
        let at = path.iter().rposition(|&b| b == b'~')?;
        let (from, commit) = path.split_at(at);
        (!commit.contains(&b'/')).then_some(from)
    };
    let spots = Spots::new(
        conflicts
            .flat_map(|path| [Some(path), moved(path)])
            .flatten(),
    );
    let held = local(&["ls-tree", "-r", "-z", "--name-only", tree], dir, opts)?;
    let held: Vec<&[u8]> = paths(&held).filter(|path| spots.meet(path)).collect();

    let scratch = private_folder()?;
    let aside = &opts.aside(&scratch);
    local(&["read-tree", tree], dir, aside)?;
    let id = store_text(dir, scratch.path(), DISPUTED, opts)?;
    for some in held.chunks(AT_ONCE) {
        let mut args: Vec<OsString> = vec!["update-index".into()];
        for path in some {
            let path = std::str::from_utf8(path).map_err(|_| {
                let path = String::from_utf8_lossy(path);
                unexpected(&format!("path is not UTF-8: {path}"))
            })?;
            args.extend(["--cacheinfo".into(), format!("100644,{id},{path}").into()]);
        }
        local(&args, dir, aside)?;
    }
    let tree = local(&["write-tree"], dir, aside)?;
    Ok(String::from_utf8_lossy(&tree).trim().to_owned())
}

/// Stores `text` as a blob by way of a file in `scratch`, and returns its id.
pub(super) fn store_text(
    dir: &Path,
    scratch: &Path,
    text: &str,
    opts: &GitOptions,
) -> Result<String, SyncError> {
    let mut file = tempfile::NamedTempFile::new_in(scratch)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    let mut write: Vec<OsString> = ["hash-object", "-w", "--no-filters", "--"]
        .map(OsString::from)
        .to_vec();
    write.push(file.path().into());
    let id = local(&write, dir, opts)?;
    Ok(String::from_utf8_lossy(&id).trim().to_owned())
}

/// Whether each file of `files` holds the content of the git id beside it, in one call; a file
/// that git cannot read does not. A second call looks at those that differ once line ends and other
/// filters are applied, as git leaves line ends alone that it finds in its own copy.
pub(crate) fn hold_on_disk(
    dir: &Path,
    files: &[(&[u8], &str)],
    opts: &GitOptions,
) -> Result<Vec<bool>, SyncError> {
    let mut hold = vec![false; files.len()];
    for filters in [true, false] {
        let left: Vec<usize> = (0..files.len()).filter(|&at| !hold[at]).collect();
        let paths: Vec<&[u8]> = left.iter().map(|&at| files[at].0).collect();
        let ids = ids_on_disk(dir, &paths, filters, opts)?;
        for (at, id) in left.into_iter().zip(ids) {
            hold[at] = id.as_deref() == Some(files[at].1);
        }
    }
    Ok(hold)
}

/// A file to compare with what a commit has under another name.
pub(super) struct Renamed<'a> {
    /// Where it is now.
    pub(super) at: &'a [u8],
    /// The name it would be saved under.
    pub(super) to: &'a [u8],
    /// The git id it has to have there.
    pub(super) id: &'a str,
}

/// Whether git would save each of `files` under its other name with the id told. Line ends and other
/// filters go by that name. A file that git cannot read has no id.
pub(super) fn hold_renamed(
    dir: &Path,
    files: &[Renamed],
    opts: &GitOptions,
) -> Result<Vec<bool>, SyncError> {
    // The very bytes of the commit are its text under any name.
    let at: Vec<&[u8]> = files.iter().map(|file| file.at).collect();
    let ids = ids_on_disk(dir, &at, false, opts)?;
    let is = |file: &Renamed, id: Option<String>| id.as_deref() == Some(file.id);
    let mut hold: Vec<bool> = files.iter().zip(ids).map(|(f, id)| is(f, id)).collect();

    // One call hashes all files whose two names have the same filters, and each other needs its own.
    let left: Vec<usize> = (0..files.len()).filter(|&i| !hold[i]).collect();
    let names = left.iter().flat_map(|&i| [files[i].at, files[i].to]);
    let rules = attributes(dir, names, opts)?;
    let (same, apart): (Vec<usize>, Vec<usize>) = left
        .into_iter()
        .partition(|&i| rules.get(files[i].at) == rules.get(files[i].to));
    let at: Vec<&[u8]> = same.iter().map(|&i| files[i].at).collect();
    for (i, id) in same.into_iter().zip(ids_on_disk(dir, &at, true, opts)?) {
        hold[i] = is(&files[i], id);
    }
    for i in apart {
        let mut name = OsString::from("--path=");
        name.push(on_disk(Path::new(""), files[i].to));
        let at = on_disk(Path::new(""), files[i].at).into();
        let hash = ["hash-object".into(), name, "--".into(), at];
        let out = run::git(&hash, dir, run::Reach::Local, opts)?;
        let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        hold[i] = is(&files[i], out.status.success().then_some(id));
    }
    Ok(hold)
}

/// Git attributes with their values.
type Attributes = BTreeMap<Vec<u8>, Vec<u8>>;

/// The git attributes of each of `paths` that has any.
fn attributes<'a>(
    dir: &Path,
    paths: impl Iterator<Item = &'a [u8]>,
    opts: &GitOptions,
) -> Result<BTreeMap<Vec<u8>, Attributes>, SyncError> {
    let mut all: BTreeMap<Vec<u8>, Attributes> = BTreeMap::new();
    let mut input = tempfile::tempfile()?;
    let mut list = Vec::new();
    for path in paths {
        list.extend([path, b"\0"].concat());
    }
    if list.is_empty() {
        return Ok(all);
    }
    input.write_all(&list)?;
    input.rewind()?;
    let out = run::git_fed(&["check-attr", "-z", "--all", "--stdin"], dir, input, opts)?;
    // Each is a path, an attribute and its value, which may be empty.
    let fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    for [path, name, value] in fields.as_chunks().0 {
        let of = all.entry(path.to_vec()).or_default();
        of.insert(name.to_vec(), value.to_vec());
    }
    Ok(all)
}

/// What a commit holds at one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InBranch {
    /// A repository, by its commit id.
    Repository(String),
    /// A file or a link, by its git id.
    File(String),
    Folder,
}

/// What the branch holds at `path` now; `None` for nothing.
pub(crate) fn in_branch(
    dir: &Path,
    path: &[u8],
    opts: &GitOptions,
) -> Result<Option<InBranch>, SyncError> {
    let mut list: Vec<OsString> = ["ls-tree", "-z", "HEAD", "--"].map(OsString::from).into();
    list.push(on_disk(Path::new(""), path).into());
    let out = local(&list, dir, opts)?;
    // The entry is the mode, the kind, the id, a tab and the path.
    Ok(paths(&out).find_map(|entry| {
        let tab = entry.iter().position(|&b| b == b'\t')?;
        let about = String::from_utf8_lossy(&entry[..tab]);
        let mut fields = about.split(' ').skip(1);
        let (kind, id) = (fields.next()?, fields.next()?.to_owned());
        (entry[tab + 1..] == *path).then_some(match kind {
            "commit" => InBranch::Repository(id),
            "tree" => InBranch::Folder,
            _ => InBranch::File(id),
        })
    }))
}

/// The git ids that the files `paths` have as they are in the workspace now, with or without
/// `filters`, in one call; `None` for one that git cannot read. No call without paths.
fn ids_on_disk(
    dir: &Path,
    paths: &[&[u8]],
    filters: bool,
    opts: &GitOptions,
) -> Result<Vec<Option<String>>, SyncError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = tempfile::tempfile()?;
    for path in paths {
        input.write_all(&quoted(path))?;
    }
    input.rewind()?;
    let hash = ["hash-object", "--stdin-paths", "--no-filters"];
    let hash = if filters { &hash[..2] } else { &hash };
    match run::git_fed(hash, dir, input, opts) {
        Ok(out) => {
            let ids: Vec<Option<String>> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|id| Some(id.trim().to_owned()))
                .collect();
            if ids.len() == paths.len() {
                Ok(ids)
            } else {
                Err(unexpected("hash-object left a file out"))
            }
        }
        // One file that git cannot read ends the whole call. Halves find it in few calls.
        Err(GitError::Failed { .. }) if paths.len() == 1 => Ok(vec![None]),
        Err(GitError::Failed { .. }) => {
            let (one, other) = paths.split_at(paths.len() / 2);
            let mut ids = ids_on_disk(dir, one, filters, opts)?;
            ids.extend(ids_on_disk(dir, other, filters, opts)?);
            Ok(ids)
        }
        Err(e) => Err(e.into()),
    }
}

/// `path` as a quoted line, which git reads back to the same bytes.
fn quoted(path: &[u8]) -> Vec<u8> {
    let mut line = vec![b'"'];
    for &b in path {
        match b {
            b'"' | b'\\' => line.extend([b'\\', b]),
            0..32 => line.extend(format!("\\{b:03o}").into_bytes()),
            _ => line.push(b),
        }
    }
    line.extend(b"\"\n");
    line
}
