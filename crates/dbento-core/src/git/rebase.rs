//! Pull by building the outcome from git objects alone: a commit on both the unpushed commits
//! and the server's tip. Then the folder moves to it in one step, and the unpushed commits
//! become one on the server's tip. The local side of every conflicted path goes to the conflict
//! store before that step.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use super::base::{base, store_text};
use super::commit::{commit_pending, ensure_on_branch, failed, local, rev, unexpected};
use super::commit::{with_identity, with_paths};
use super::land::{Entry, changes, land};
use super::push::{Tips, remote_tip, squash, undoes_nothing};
use super::shape::{paths, pathspec_file};
use super::way::{Spots, refusal};
use super::{GitError, GitOptions, SAVE_MESSAGE, SyncError, run};
use crate::team::{Binding, ConflictStore, drop_kept, merge_workspace_text};
use crate::workspace::Workspace;

/// The workspace file merged per entry instead of by line.
const TOML: &str = "dbento.toml";

/// What a pull does with dbento.toml, decided before anything is built.
enum TomlPlan {
    /// Not changed on both sides, changed identically, or deleted on one: git's result stands.
    Untouched,
    /// The merged text, already accepted by `Workspace::from_text`.
    Merged(String),
    /// The merge or its validation failed: theirs wins and mine goes to the store.
    Failed,
}

/// What [`pull_rebase`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pulled {
    /// The server's branch had nothing the local branch lacks.
    UpToDate,
    /// Nothing was unpushed; the branch now sits at the server's tip.
    FastForwarded,
    /// The unpushed changes are now one commit on the server's tip, with dbento.toml merged per
    /// entry; none when the server already had them.
    Rebased,
    /// These paths changed differently on both sides; their local side is in the store, and
    /// the branch is the server's tip plus at most one commit of the other local changes.
    Conflicted(Vec<ConflictFile>),
}

/// One path the local and remote sides changed differently.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConflictFile {
    /// The path relative to the workspace, `/`-separated.
    pub path: String,
    /// How the two sides differ.
    pub kind: ConflictKind,
}

/// How the two sides of a conflicted path differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConflictKind {
    /// Both sides changed the file; the local bytes are kept as a copy.
    BothChanged,
    /// The local side deleted a file the remote changed; the remote file stays and a mark
    /// records the delete.
    DeletedLocally,
    /// The remote deleted a file the local side changed; the local bytes are kept as a copy.
    DeletedRemotely,
}

/// Save pending workspace changes, fetch the bound branch from `origin` and bring the local
/// branch onto it: a fast-forward when nothing is unpushed, otherwise the unpushed changes as one
/// commit on the server's tip. Where both sides changed a path differently the server's wins and
/// the local side goes to `store`. `Unsaved`, `NotSynced`, `HeldInGit`, `InUse` and `InTheWay` name
/// what of the user's own stops the pull, `SettleFirst` an earlier conflict that does, and
/// `Unrelated` is a replaced history. An error leaves the folder on its branch with every save, or
/// a stopped step that the next call undoes first.
pub fn pull_rebase(
    binding: &Binding,
    store: &ConflictStore,
    opts: &GitOptions,
) -> Result<Pulled, SyncError> {
    let (pulled, tips) = pull(binding, store, opts)?;
    match &pulled {
        Pulled::UpToDate | Pulled::FastForwarded => {}
        Pulled::Rebased => drop(squash(binding, &tips, opts)?),
        // The conflicts have happened, so they are told even if the next sync has to squash.
        Pulled::Conflicted(files) => {
            if let Err(e @ SyncError::PutBack { .. }) = squash(binding, &tips, opts) {
                return Err(e.after(files));
            }
        }
    }
    Ok(pulled)
}

/// [`pull_rebase`] up to the landing: a merged branch still has all of its commits, to be squashed
/// next. Everything after the fetch goes by the commits returned.
pub(crate) fn pull(
    binding: &Binding,
    store: &ConflictStore,
    opts: &GitOptions,
) -> Result<(Pulled, Tips), SyncError> {
    let dir = binding.dir.as_path();
    ensure_on_branch(binding, opts)?;
    match commit_pending(binding, SAVE_MESSAGE, opts) {
        Err(SyncError::Unconfirmed { .. }) => {
            // The team may have changed or deleted some of those files since, so the question goes
            // by what they have now. Offline, that is what has to be told instead.
            fetch(binding, opts)?;
            commit_pending(binding, SAVE_MESSAGE, opts)?;
        }
        saved => drop(saved?),
    }
    let fetched = fetch_tips(binding, opts)?;
    let Fetched { mine, theirs, .. } = fetched;
    let tips = |base: &str, tip: &str| Tips {
        base: base.to_owned(),
        mine: mine.clone(),
        onto: theirs.clone(),
        tip: tip.to_owned(),
    };
    if fetched.behind == 0 {
        return Ok((Pulled::UpToDate, tips(&theirs, &mine)));
    }
    if fetched.ahead == 0 {
        land(binding, &mine, &theirs, opts)?;
        return Ok((Pulled::FastForwarded, tips(&mine, &theirs)));
    }
    let (base, made) = base(binding, &mine, &theirs, opts)?;
    let sides = Sides {
        base,
        made,
        mine: mine.clone(),
        theirs: theirs.clone(),
    };
    let (built, conflicts) = build(binding, &sides, opts)?;
    let tips = tips(&sides.base, &built);
    // Once it is on the branch, a wrong merge would pass for the user's own work.
    undoes_nothing(dir, &tips, &built, &built, opts)?;
    if !conflicts.is_empty() {
        // A pull that is refused must not leave copies of conflicts that never happened.
        refusal(binding, &sides.mine, &built, opts)?;
        settled_before(store, &conflicts)?;
        for (file, copy) in &conflicts {
            match copy {
                Some(id) => keep_local(dir, id, store, &file.path, opts)?,
                None => mark_deleted(&store.mark_path(&file.path))?,
            }
        }
    }
    land(binding, &sides.mine, &built, opts)?;
    if conflicts.is_empty() {
        return Ok((Pulled::Rebased, tips));
    }
    let files = conflicts.into_iter().map(|(file, _)| file).collect();
    Ok((Pulled::Conflicted(files), tips))
}

/// Both sides right after a fetch, each tip read once.
pub(crate) struct Fetched {
    pub(crate) mine: String,
    pub(crate) theirs: String,
    /// How many commits only `mine` has.
    pub(crate) ahead: u32,
    /// How many only `theirs` has.
    pub(crate) behind: u32,
}

/// Fetches the bound branch and reads both of its tips.
pub(crate) fn fetch_tips(binding: &Binding, opts: &GitOptions) -> Result<Fetched, SyncError> {
    fetch(binding, opts)?;
    let (dir, branch) = (binding.dir.as_path(), &binding.branch);
    let mine = rev(dir, &format!("refs/heads/{branch}"), opts)?;
    let mine = mine.ok_or_else(|| unexpected("no local branch"))?;
    let theirs = rev(dir, &format!("refs/remotes/origin/{branch}"), opts)?;
    let theirs = theirs.ok_or_else(|| unexpected("no remote branch"))?;
    let (ahead, behind) = counts(dir, &mine, &theirs, opts)?;
    Ok(Fetched {
        mine,
        theirs,
        ahead,
        behind,
    })
}

/// The commits a pull brings together, by id.
struct Sides {
    /// What both had, as [`base()`] tells it.
    base: String,
    /// Whether `base` was made for this pull, as the sides share several commits.
    made: bool,
    mine: String,
    theirs: String,
}

/// A conflicted path and the blob of its local side, `None` when that side deleted it.
type Conflict = (ConflictFile, Option<String>);

/// Makes the commit that holds both sides, with both as its parents, and lists the paths where
/// the server's side won. Writes objects only: no file, index or branch of the workspace changes.
fn build(
    binding: &Binding,
    sides: &Sides,
    opts: &GitOptions,
) -> Result<(String, Vec<Conflict>), SyncError> {
    let dir = binding.dir.as_path();
    let Sides {
        base,
        made,
        mine,
        theirs,
    } = sides;
    let plan = plan_toml(dir, base, mine, theirs, opts)?;
    // Git puts a lock beside an index, so the throwaway one gets a folder of its own.
    let scratch = tempfile::tempdir()?;
    let aside = &opts.aside(scratch.path().join("index"));
    // A file the team adds stays where they put it, though I renamed the folder.
    let merge = [
        "-c",
        "merge.directoryRenames=conflict",
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        mine,
        theirs,
    ];
    // Git makes a base of its own when there are several, and may take a new file in a folder that
    // was once renamed for one in the new folder, so its answer counts with a single base only.
    let clean = if *made {
        None
    } else {
        let out = run::git(&merge, dir, run::Reach::Local, opts)?;
        match out.status.code() {
            Some(0) => {
                let tree = paths(&out.stdout).next().unwrap_or_default();
                Some(String::from_utf8_lossy(tree).into_owned())
            }
            Some(1) => None,
            _ => return Err(failed(&merge, out.stderr)),
        }
    };
    let conflicts = match clean {
        Some(tree) => {
            local(&["read-tree", tree.trim()], dir, aside)?;
            match plan {
                TomlPlan::Failed => vec![theirs_toml(dir, sides, aside)?],
                TomlPlan::Untouched | TomlPlan::Merged(_) => Vec::new(),
            }
        }
        None => by_path(dir, sides, matches!(plan, TomlPlan::Merged(_)), aside)?,
    };
    if let TomlPlan::Merged(text) = plan {
        let id = store_text(dir, scratch.path(), &text, opts)?;
        // A plain file, even when the team holds a link there.
        let entry = format!("100644,{id},{TOML}");
        local(
            &["update-index", "--add", "--cacheinfo", &entry],
            dir,
            aside,
        )?;
    }
    let tree = local(&["write-tree"], dir, aside)?;
    let commit = [
        "commit-tree",
        String::from_utf8_lossy(&tree).trim(),
        "-p",
        mine,
        "-p",
        theirs,
        "-m",
        SAVE_MESSAGE,
    ]
    .map(str::to_owned);
    let made = local(&commit, dir, &with_identity(binding, opts)?)?;
    let made = String::from_utf8_lossy(&made).trim().to_owned();
    Ok((made, conflicts))
}

/// Takes the server's dbento.toml into the index of `aside`, as a conflict.
fn theirs_toml(dir: &Path, sides: &Sides, aside: &GitOptions) -> Result<Conflict, SyncError> {
    let mine = blob(dir, &sides.mine, TOML, aside)?;
    let mine = mine.ok_or_else(|| unexpected("no local dbento.toml"))?;
    local(&["reset", "-q", &sides.theirs, "--", TOML], dir, aside)?;
    let file = ConflictFile {
        path: TOML.to_owned(),
        kind: ConflictKind::BothChanged,
    };
    Ok((file, Some(mine)))
}

/// Decide dbento.toml from objects alone: merge it per entry when both sides changed it
/// differently, and keep the result only when it opens as a workspace.
fn plan_toml(
    dir: &Path,
    base: &str,
    mine: &str,
    theirs: &str,
    opts: &GitOptions,
) -> Result<TomlPlan, SyncError> {
    let base_id = blob(dir, base, TOML, opts)?;
    let (Some(mine_id), Some(their_id)) =
        (blob(dir, mine, TOML, opts)?, blob(dir, theirs, TOML, opts)?)
    else {
        return Ok(TomlPlan::Untouched);
    };
    let unchanged = |id: &String| base_id.as_ref() == Some(id);
    if unchanged(&mine_id) || unchanged(&their_id) || mine_id == their_id {
        return Ok(TomlPlan::Untouched);
    }
    // A blob that is not UTF-8 text cannot be merged, only chosen between. One git fails to read
    // is an error, not a conflict.
    let text = |id: Option<&str>| -> Result<Option<String>, SyncError> {
        let Some(id) = id else {
            return Ok(Some(String::new()));
        };
        let bytes = local(&["cat-file", "blob", id], dir, opts)?;
        Ok(String::from_utf8(bytes).ok())
    };
    let (Some(b), Some(m), Some(t)) = (
        text(base_id.as_deref())?,
        text(Some(&mine_id))?,
        text(Some(&their_id))?,
    ) else {
        return Ok(TomlPlan::Failed);
    };
    Ok(match merge_workspace_text(&b, &m, &t) {
        Ok(merged) if Workspace::from_text(dir.to_path_buf(), &dir.join(TOML), &merged).is_ok() => {
            TomlPlan::Merged(merged)
        }
        _ => TomlPlan::Failed,
    })
}

/// Keep blob `id` as the local side of `path` in `store`. The newest conflict on a path wins,
/// so the copy replaces an older delete's mark.
fn keep_local(
    dir: &Path,
    id: &str,
    store: &ConflictStore,
    path: &str,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    keep_copy(dir, id, &store.copy_path(path), opts)?;
    Ok(drop_kept(&store.mark_path(path))?)
}

/// Refuses with `SettleFirst` when an earlier conflict in `store` stands where one of `new`
/// needs a folder, or the other way round. Copies and marks have a tree each, so they never meet.
fn settled_before(store: &ConflictStore, new: &[Conflict]) -> Result<(), SyncError> {
    let spots = |copied: bool| {
        let new = new.iter().filter(move |(_, copy)| copy.is_some() == copied);
        Spots::new(new.map(|(file, _)| file.path.as_bytes()))
    };
    for (kept, copied) in [(store.copies()?, true), (store.deleted()?, false)] {
        let new = spots(copied);
        if let Some(path) = kept.into_iter().find(|path| new.cross(path.as_bytes())) {
            return Err(SyncError::SettleFirst {
                copy: copied.then(|| store.copy_path(&path)),
                path,
            });
        }
    }
    Ok(())
}

/// Fetch the bound branch from `origin` into its remote-tracking ref. A fetch that fails
/// because the server has no such branch is `BranchGone`, so no caller goes on to push it.
fn fetch(binding: &Binding, opts: &GitOptions) -> Result<(), SyncError> {
    let spec = format!("+refs/heads/{0}:refs/remotes/origin/{0}", binding.branch);
    let args = ["fetch", "-q", "--no-tags", "origin", spec.as_str()];
    match run::git_ok(&args, &binding.dir, run::Reach::Network, opts) {
        Ok(_) => Ok(()),
        // Ask the server rather than read stderr; only a definite "no such branch" changes
        // the error.
        Err(e @ GitError::Failed { .. }) => match remote_tip(binding, opts) {
            Ok(None) => Err(SyncError::BranchGone {
                branch: binding.branch.clone(),
            }),
            _ => Err(e.into()),
        },
        Err(e) => Err(e.into()),
    }
}

/// Settles a merge path by path, where git could not finish it or is not asked, in the index of
/// `aside`: the server's tree with every local change the server's side does not contradict.
/// `merged` leaves dbento.toml out.
fn by_path(
    dir: &Path,
    sides: &Sides,
    merged: bool,
    aside: &GitOptions,
) -> Result<Vec<Conflict>, SyncError> {
    let my_changes = changes(dir, &sides.base, &sides.mine, aside)?;
    let their_changes = changes(dir, &sides.base, &sides.theirs, aside)?;
    let id = |entry: &Option<Entry>| entry.as_ref().map(|e| e.id.clone());
    let theirs: HashMap<&[u8], Option<String>> = their_changes
        .iter()
        .map(|c| (c.path.as_slice(), id(&c.new)))
        .collect();
    let there = their_changes.iter().filter(|c| c.new.is_some());
    let there = Spots::new(there.map(|c| c.path.as_slice()));
    let (mut restore, mut conflicts) = (Vec::new(), Vec::new());
    for change in &my_changes {
        let path = change.path.as_slice();
        if merged && path == TOML.as_bytes() {
            continue;
        }
        let mine = id(&change.new);
        let kind = match theirs.get(path) {
            Some(theirs) if *theirs == mine => continue,
            _ if mine.is_some() && there.cross(path) => ConflictKind::BothChanged,
            None => {
                restore.push(path);
                continue;
            }
            Some(_) if mine.is_none() => ConflictKind::DeletedLocally,
            Some(None) => ConflictKind::DeletedRemotely,
            Some(Some(_)) => ConflictKind::BothChanged,
        };
        // An error rather than a lossy name, under which the copy would never be found.
        let path = String::from_utf8(path.to_vec()).map_err(|_| {
            let path = String::from_utf8_lossy(path);
            unexpected(&format!("path is not UTF-8: {path}"))
        })?;
        conflicts.push((ConflictFile { path, kind }, mine));
    }
    local(&["read-tree", &sides.theirs], dir, aside)?;
    // An empty list would mean every path.
    if !restore.is_empty() {
        let list = pathspec_file(restore)?;
        local(
            &with_paths(&["reset", "-q", &sides.mine], &list),
            dir,
            aside,
        )?;
    }
    Ok(conflicts)
}

/// Commits only on `left` and only on `right`.
fn counts(dir: &Path, left: &str, right: &str, opts: &GitOptions) -> Result<(u32, u32), SyncError> {
    let range = format!("{left}...{right}");
    let out = local(&["rev-list", "--left-right", "--count", &range], dir, opts)?;
    let text = String::from_utf8_lossy(&out);
    let mut parts = text.split_whitespace().map(str::parse::<u32>);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(ahead)), Some(Ok(behind)), None) => Ok((ahead, behind)),
        _ => Err(unexpected(&format!("rev-list counts: {}", text.trim()))),
    }
}

/// The blob id of `path` in commit `tip`, `None` when the path is not there.
fn blob(dir: &Path, tip: &str, path: &str, opts: &GitOptions) -> Result<Option<String>, SyncError> {
    rev(dir, &format!("{tip}:{path}"), opts)
}

/// Write blob `id` to `dest` through a synced temporary file beside it, replacing an older copy.
fn keep_copy(dir: &Path, id: &str, dest: &Path, opts: &GitOptions) -> Result<(), SyncError> {
    let bytes = local(&["cat-file", "blob", id], dir, opts)?;
    let parent = dest
        .parent()
        .ok_or_else(|| io::Error::other("a copy needs a parent folder"))?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

/// Record one conflicted local delete; the mark is empty, its path is the whole message.
fn mark_deleted(mark: &Path) -> Result<(), SyncError> {
    let parent = mark
        .parent()
        .ok_or_else(|| io::Error::other("a mark needs a parent folder"))?;
    fs::create_dir_all(parent)?;
    fs::File::create(mark)?.sync_all()?;
    Ok(())
}
