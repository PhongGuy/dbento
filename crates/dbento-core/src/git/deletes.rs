//! Whether a sync may delete files for the whole team without a word, and bringing them back. A
//! folder that was moved, unmounted or emptied by accident looks the same as one deleted on purpose.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::commit::{
    WORKSPACE_PATHS, ensure_on_branch, failed, is_synced, local, rev, tree_on_disk, with_identity,
    with_paths,
};
use super::land::{Change, Entry, begin, changes, forget, nobody, recorded, steady, undo_landing};
use super::lock::repo_lock;
use super::push::Tips;
use super::shape::{
    Held, Spot, check_shapes, folders_of, held, is_committable, is_plain_file, pathspec_file, spot,
    under,
};
use super::way::{LOGS, Spots, few};
use super::{GitError, GitOptions, SAVE_MESSAGE, SyncError, run};
use crate::team::Binding;

/// The folders whose files are counted, `dbento.toml` besides.
const FOLDERS: [&str; 2] = ["queries", "snippets"];
const TOML: &[u8] = b"dbento.toml";

/// This many files ask, however many the folders hold.
const ALWAYS: usize = 5;
/// This many ask when they are at least half of a folder.
const FEW: usize = 2;

/// The question a sync asks before it deletes many of the team's files. Handing it back with
/// [`GitOptions::delete_for_everyone`] says yes to deleting exactly these files as the team has
/// them now. Its text is the question.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TeamDeletes {
    /// What the sync would delete for the team, sorted, each with the id of its content.
    deletes: Vec<(Vec<u8>, String)>,
    /// The files that are missing here too but that the team changed or deleted since, sorted.
    others: Vec<Vec<u8>>,
}

impl TeamDeletes {
    /// The files the sync would delete for the team, relative to the workspace, `/`-separated and
    /// sorted; empty when the team changed or deleted all that are missing here.
    pub fn paths(&self) -> Vec<String> {
        self.deletes.iter().map(|(path, _)| lossy(path)).collect()
    }

    /// How many files are missing here in all, those the team changed or deleted since included.
    pub fn missing(&self) -> usize {
        self.deletes.len() + self.others.len()
    }

    /// Eight hex digits that stand for this very question, to answer it with later.
    pub fn code(&self) -> String {
        let mut all = Sha256::new();
        for (path, id) in &self.deletes {
            all.update(path);
            all.update(b"\0");
            all.update(id);
            all.update(b"\0");
        }
        // No path is empty, so this ends the first list.
        all.update(b"\0");
        for path in &self.others {
            all.update(path);
            all.update(b"\0");
        }
        hex::encode(&all.finalize()[..4])
    }

    /// A question about `deletes`, with `others` missing besides.
    #[cfg(test)]
    pub(crate) fn for_tests(deletes: &[&str], others: &[&str]) -> TeamDeletes {
        let id = |path: &&str| (path.as_bytes().to_vec(), "1".to_owned());
        TeamDeletes {
            deletes: deletes.iter().map(id).collect(),
            others: others.iter().map(|p| p.as_bytes().to_vec()).collect(),
        }
    }
}

impl fmt::Display for TeamDeletes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (deletes, others) = (self.paths(), self.others.len());
        let them = if deletes.len() == 1 { "it" } else { "them" };
        if others > 0 {
            match (deletes.len() + others, &self.others[..]) {
                (1, [only]) => write!(f, "{} is missing here. ", few(&[lossy(only)]))?,
                (all, _) => write!(f, "{all} files are missing here. ")?,
            }
        }
        if deletes.is_empty() {
            let (them, versions, files) = if others == 1 {
                ("it", "version", "file")
            } else {
                ("them", "versions", "files")
            };
            return write!(
                f,
                "The team changed or deleted {them} since, so syncing deletes nothing and keeps \
                 the team's {versions}. Nothing was sent. Sync anyway, or bring the {files} back?"
            );
        }
        match deletes.len() {
            1 => write!(f, "Syncing would delete {}", few(&deletes))?,
            n => write!(f, "Syncing would delete {n} files")?,
        }
        f.write_str(" for the whole team")?;
        if deletes.len() > 1 {
            write!(f, ": {}", few(&deletes))?;
        }
        f.write_str(". ")?;
        if self.deletes.iter().any(|(path, _)| path == TOML) {
            f.write_str("Without dbento.toml the team cannot open this workspace. ")?;
        }
        match others {
            0 => {}
            1 => f.write_str(
                "The other one was changed or deleted by the team and stays as the team has it. ",
            )?,
            n => write!(
                f,
                "The other {n} were changed or deleted by the team and stay as the team has them. "
            )?,
        }
        let back = if others > 0 { "the files" } else { them };
        write!(
            f,
            "Nothing was sent. Delete {them} for everyone, or bring {back} back?"
        )
    }
}

/// How many of `files` each of [`FOLDERS`] holds.
fn per_folder<'a>(files: impl IntoIterator<Item = &'a [u8]>) -> [usize; 2] {
    let mut count = [0; 2];
    for path in files {
        for (n, root) in count.iter_mut().zip(FOLDERS) {
            *n += usize::from(under(path, root.as_bytes()));
        }
    }
    count
}

/// Whether deleting the files `gone` needs a yes, where the team's folders hold `holds` files.
fn is_much(gone: &[&[u8]], holds: [usize; 2]) -> bool {
    let count = per_folder(gone.iter().copied());
    gone.contains(&TOML)
        || count.iter().sum::<usize>() >= ALWAYS
        || count
            .iter()
            .zip(holds)
            .any(|(&n, all)| n >= FEW && 2 * n >= all)
}

fn is_file(entry: Option<&Entry>) -> bool {
    entry.is_some_and(|e| !e.repository)
}

/// The files `all` adds at synced paths, as far as `goes` says that a sync sends them, in order.
fn added(all: &[Change], goes: impl Fn(&[u8]) -> bool) -> Vec<&Change> {
    all.iter()
        .filter(|c| {
            c.old.is_none() && is_file(c.new.as_ref()) && is_synced(&c.path) && goes(&c.path)
        })
        .collect()
}

/// Whether `c` takes away what was there: nothing is left, or a repository in place of a file.
fn is_gone(c: &Change) -> bool {
    let file = is_file(c.old.as_ref());
    c.old.is_some() && (c.new.is_none() || (file && !is_file(c.new.as_ref())))
}

/// Those of `gone`, sorted by path, that did not just move. Each file of `added` stands for one
/// with its content, which goes by git's own rule for renames, or a pull could take it for another:
/// one of the same name, else the first. Those that stand for none are left in `added`. Nothing
/// stands in for `dbento.toml`, which works under that name only.
fn unmoved<'a>(mut gone: Vec<&'a Change>, added: &mut Vec<&Change>) -> Vec<&'a Change> {
    gone.sort_unstable_by_key(|c| c.path.as_slice());
    let mut same: HashMap<&str, Vec<&Change>> = HashMap::new();
    for c in gone.iter().copied().filter(|c| c.path != TOML) {
        if let Some(old) = &c.old {
            same.entry(&old.id).or_default().push(c);
        }
    }
    let mut moved: HashSet<&[u8]> = HashSet::new();
    added.retain(|to| {
        let id = to.new.as_ref().map_or("", |new| &new.id);
        let Some(from) = same.get_mut(id).filter(|from| !from.is_empty()) else {
            return true;
        };
        let named = from.iter().position(|c| name(&c.path) == name(&to.path));
        moved.insert(&from.remove(named.unwrap_or(0)).path);
        false
    });
    gone.retain(|c| !moved.contains(c.path.as_slice()));
    gone
}

/// The last part of `path`.
fn name(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').next().unwrap_or(path)
}

/// The files among `gone` that count, as paths.
fn counted<'a>(gone: impl IntoIterator<Item = &'a Change>) -> Vec<&'a [u8]> {
    gone.into_iter()
        .filter(|c| is_file(c.old.as_ref()))
        .map(|c| c.path.as_slice())
        .collect()
}

/// What happened since the branch and the team's, as last fetched, had the same files.
struct Since {
    /// The commit both hold.
    base: String,
    /// The team's tip.
    tip: String,
    /// What the unsent commits changed.
    unsent: Vec<Change>,
}

impl Since {
    /// `None` when nothing was fetched yet, or the two share no commit, which a pull tells.
    fn new(binding: &Binding, head: &str, opts: &GitOptions) -> Result<Option<Since>, SyncError> {
        let dir = binding.dir.as_path();
        let remote = format!("refs/remotes/origin/{}", binding.branch);
        let Some(tip) = rev(dir, &remote, opts)? else {
            return Ok(None);
        };
        let base = if tip == head {
            tip.clone()
        } else {
            let args = ["merge-base", head, &tip];
            let out = run::git(&args, dir, run::Reach::Local, opts)?;
            match out.status.code() {
                Some(0) => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
                Some(1) => return Ok(None),
                _ => return Err(failed(&args, out.stderr)),
            }
        };
        let unsent = if base == head {
            Vec::new()
        } else {
            changes(dir, &base, head, opts)?
        };
        Ok(Some(Since { base, tip, unsent }))
    }

    /// What the team changed: whether each path is still there.
    fn theirs(&self, dir: &Path, opts: &GitOptions) -> Result<HashMap<Vec<u8>, bool>, SyncError> {
        if self.base == self.tip {
            return Ok(HashMap::new());
        }
        let theirs = changes(dir, &self.base, &self.tip, opts)?;
        let theirs = theirs.into_iter().map(|c| (c.path, c.new.is_some()));
        Ok(theirs.collect())
    }
}

/// The files the folder lacks against `since.base`, sorted. `now` is how it differs from that, and
/// `theirs` what the team changed. Also what of the added files stands for none of them. The
/// question and bringing back both go by this, or the one would not settle the other.
fn missing<'a>(
    dir: &Path,
    since: &'a Since,
    now: &'a [Change],
    theirs: &HashMap<Vec<u8>, bool>,
) -> (Vec<&'a Change>, Vec<&'a Change>) {
    let sent: HashSet<&[u8]> = since.unsent.iter().map(|c| c.path.as_slice()).collect();
    // A file the team has at that path as well is none the push would add.
    let mut added = added(now, |path| {
        theirs.get(path) != Some(&true) && (sent.contains(path) || is_plain_file(dir, path))
    });
    // What is staged outside the synced paths is not saved, but what is committed there is sent.
    let synced = now.iter().filter(|c| is_synced(&c.path));
    let by_hand = since.unsent.iter().filter(|c| !is_synced(&c.path));
    let gone = synced.chain(by_hand).filter(|c| is_gone(c)).collect();
    (unmoved(gone, &mut added), added)
}

/// Fails with `Unconfirmed` when a save, together with the unsent commits, would leave many of the
/// team's files deleted, unless the options carry the yes. `head` is the branch's tip and holds
/// `held`. Touches neither the index nor the folder.
pub(super) fn before_save(
    binding: &Binding,
    head: &str,
    held: &[Held],
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let dir = binding.dir.as_path();
    let Some(since) = Since::new(binding, head, opts)? else {
        return Ok(());
    };
    // Counting a file too many is fine here: an ordinary sync has to get by without more calls.
    let files = || held.iter().filter(|h| !h.is_repository());
    let mut holds = per_folder(files().map(|h| h.path.as_slice()));
    let mut away: HashSet<&[u8]> = files()
        .map(|h| h.path.as_slice())
        .filter(|path| !is_committable(dir, path))
        .collect();
    for c in &since.unsent {
        let count = per_folder([c.path.as_slice()]);
        for (all, n) in holds.iter_mut().zip(count) {
            match (is_file(c.old.as_ref()), is_file(c.new.as_ref())) {
                (true, false) => *all += n,
                (false, true) => *all = all.saturating_sub(n),
                _ => {}
            }
        }
        if is_file(c.old.as_ref()) && is_gone(c) {
            away.insert(&c.path);
        }
    }
    let away: Vec<&[u8]> = away.into_iter().collect();
    if !is_much(&away, holds) {
        return Ok(());
    }

    let tree = tree_on_disk(dir, opts)?;
    let now = changes(dir, &since.base, &tree, opts)?;
    let theirs = since.theirs(dir, opts)?;
    let (gone, _) = missing(dir, &since, &now, &theirs);
    if !is_much(&counted(gone.iter().copied()), holds) {
        return Ok(());
    }
    if gone.iter().all(|c| theirs.get(&c.path) == Some(&false)) {
        return Ok(());
    }
    let (others, deletes): (Vec<&Change>, Vec<&Change>) =
        gone.into_iter().partition(|c| theirs.contains_key(&c.path));
    confirm(&deletes, &others, opts)
}

/// The question the next save would ask, without the repository lock: `None` when it would ask
/// nothing. Adds at most loose objects to git's folder. Fails with `UnderWay` when a sync has the
/// folder in its hands, and as a save would where that refuses before it asks.
pub(crate) fn open_question(
    binding: &Binding,
    opts: &GitOptions,
) -> Result<Option<TeamDeletes>, SyncError> {
    let dir = binding.dir.as_path();
    let at_rest = || match recorded(dir, opts)? {
        Some(_) => Err(SyncError::UnderWay),
        None => rev(dir, "HEAD", opts),
    };
    let Some(head) = at_rest()? else {
        return Ok(None);
    };
    let asked = ensure_on_branch(binding, opts)
        .and_then(|()| held(dir, &head, &WORKSPACE_PATHS, opts))
        .and_then(|held| {
            check_shapes(dir, &held)?;
            before_save(binding, &head, &held, opts)
        });
    // Whatever was found in a folder that changed meanwhile says nothing.
    if at_rest()?.as_ref() != Some(&head) {
        return Err(SyncError::UnderWay);
    }
    match asked {
        Ok(()) => Ok(None),
        Err(SyncError::Unconfirmed { deletes, .. }) => Ok(Some(deletes)),
        Err(e) => Err(e),
    }
}

/// The same question right before commit `commit` is sent to the team, whose tip is `tips.onto`:
/// files may have vanished while the save ran, or the team may have changed some of those confirmed.
pub(crate) fn before_push(
    binding: &Binding,
    tips: &Tips,
    commit: &str,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let (dir, onto) = (binding.dir.as_path(), tips.onto.as_str());
    let all = changes(dir, onto, commit, opts)?;
    let gone = all.iter().filter(|c| is_gone(c)).collect();
    let gone = unmoved(gone, &mut added(&all, |_| true));
    let files = counted(gone.iter().copied());
    // An empty folder is the easiest to delete much of.
    if !is_much(&files, [0; 2]) {
        return Ok(());
    }
    let held = held(dir, onto, &FOLDERS, opts)?;
    let held = held.iter().filter(|h| !h.is_repository());
    if !is_much(&files, per_folder(held.map(|h| h.path.as_slice()))) {
        return Ok(());
    }
    confirm(&gone, &[], opts)
}

/// Fails with the question unless the options answer it with yes.
fn confirm(deletes: &[&Change], others: &[&Change], opts: &GitOptions) -> Result<(), SyncError> {
    let id = |c: &Change| {
        c.old
            .as_ref()
            .map_or_else(String::new, |old| old.id.clone())
    };
    let deletes = TeamDeletes {
        deletes: deletes.iter().map(|c| (c.path.clone(), id(c))).collect(),
        others: others.iter().map(|c| c.path.clone()).collect(),
    };
    let yes = opts.delete.as_ref();
    if yes.is_some_and(|yes| yes.deletes == deletes.deletes) {
        return Ok(());
    }
    Err(SyncError::Unconfirmed {
        deletes,
        conflicts: Vec::new(),
    })
}

/// Puts every missing file back, under the repository lock: as the branch holds it, or, when an
/// unsent commit deleted it, as it and the team last both had it, so that a pull still merges what
/// the team did since. Such a file stays gone when the team, as last fetched, deleted it too.
/// Returns their paths, sorted.
///
/// With anything in the way it refuses with `BackBlocked` and changes nothing, but for one case:
/// where the branch has a folder in place of a missing file, or the other way round, and that is
/// missing too, everything else comes back first and is then in the way itself. Edits elsewhere stay
/// unsaved. Stopped halfway, it is as if never begun, or the next sync finishes it.
pub(crate) fn bring_back(binding: &Binding, opts: &GitOptions) -> Result<Vec<String>, SyncError> {
    let dir = binding.dir.as_path();
    let _lock = repo_lock(dir, opts)?;
    ensure_on_branch(binding, opts)?;
    undo_landing(dir, opts)?;
    let Some(head) = rev(dir, "HEAD", opts)? else {
        return Ok(Vec::new());
    };
    let since = Since::new(binding, &head, opts)?.unwrap_or_else(|| Since {
        base: head.clone(),
        tip: head.clone(),
        unsent: Vec::new(),
    });
    let tree = tree_on_disk(dir, opts)?;
    let now = changes(dir, &since.base, &tree, opts)?;
    let theirs = since.theirs(dir, opts)?;
    let (gone, added) = missing(dir, &since, &now, &theirs);
    // Those the branch lacks as well come from the base.
    let lacks = since.unsent.iter().filter(|c| is_gone(c));
    let lacks: HashSet<&[u8]> = lacks.map(|c| c.path.as_slice()).collect();
    let (mut team, mut mine): (Vec<&[u8]>, Vec<&[u8]>) = gone
        .iter()
        .map(|c| c.path.as_slice())
        .partition(|path| lacks.contains(path));
    team.retain(|path| theirs.get(*path) != Some(&false));
    let unsaved = if since.base == head {
        Vec::new()
    } else {
        changes(dir, &head, &tree, opts)?
    };
    mine.extend(only_mine(&unsaved, &now, &gone, added));
    let mut back = [mine.as_slice(), team.as_slice()].concat();
    if back.is_empty() {
        return Ok(Vec::new());
    }
    back.sort_unstable();
    blocked(dir, &back)?;
    let held = Spots::new(mine.iter().copied());
    let (crossed, team): (Vec<&[u8]>, Vec<&[u8]>) =
        team.into_iter().partition(|path| held.cross(path));
    back.retain(|path| !crossed.contains(path));

    // From here on this goes as a landing that was cut off while it deleted the files: undoing one
    // of those writes what is missing, never over anything, and can be taken up again.
    let opts = &steady(opts);
    let scratch = tempfile::tempdir()?;
    let aside = &opts.aside(scratch.path().join("index"));
    let commit = |parent: &str, opts: &GitOptions| -> Result<String, SyncError> {
        let tree = local(&["write-tree"], dir, aside)?;
        let tree = String::from_utf8_lossy(&tree);
        let commit = ["commit-tree", tree.trim(), "-p", parent, "-m", SAVE_MESSAGE];
        let made = local(&commit, dir, opts)?;
        Ok(String::from_utf8_lossy(&made).trim().to_owned())
    };
    let take = |from: &str, paths: &[&[u8]]| -> Result<(), SyncError> {
        let list = pathspec_file(paths.iter().copied())?;
        local(&with_paths(&["reset", "-q", from], &list), dir, aside).map(drop)
    };
    local(&["read-tree", &head], dir, aside)?;
    let whole = if team.is_empty() {
        head.clone()
    } else {
        take(&since.base, &team)?;
        commit(&head, &with_identity(binding, opts)?)?
    };
    // What is on disk now has none of them.
    take(&tree, &back)?;
    let without = commit(&whole, &nobody(opts))?;
    let record = begin(binding, &whole, &without, opts)?;
    if whole != head {
        let branch = format!("refs/heads/{}", binding.branch);
        let why = "dbento: bring files back";
        let step = ["update-ref", "-m", why, &branch, &whole, &head];
        if let Err(e) = local(&step, dir, opts) {
            let _ = forget(dir, &record, opts);
            let refused = matches!(e, SyncError::Git(GitError::Failed { .. }));
            let moved = refused && rev(dir, &branch, opts)?.as_ref() != Some(&head);
            return Err(if moved { SyncError::Moving } else { e });
        }
    }
    undo_landing(dir, opts)?;
    blocked(dir, &crossed)?;
    Ok(back.into_iter().map(lossy).collect())
}

/// The missing files of which only the branch has this version. `unsaved` is how the folder differs
/// from the branch and `now` how from the base, against which it lacks `gone`; `added` is what stands
/// for none of those.
fn only_mine<'a>(
    unsaved: &'a [Change],
    now: &[Change],
    gone: &[&Change],
    mut added: Vec<&Change>,
) -> Vec<&'a [u8]> {
    let gone: HashSet<&[u8]> = gone.iter().map(|c| c.path.as_slice()).collect();
    let now: HashMap<&[u8], &Change> = now.iter().map(|c| (c.path.as_slice(), c)).collect();
    let mine = unsaved.iter().filter(|c| {
        let path = c.path.as_slice();
        // One that moved as the base has it is there under its new name.
        let moved = now.get(path).is_some_and(|b| b.old == c.old);
        is_synced(path) && is_gone(c) && !gone.contains(path) && !moved
    });
    let mine = unmoved(mine.collect(), &mut added);
    mine.into_iter().map(|c| c.path.as_slice()).collect()
}

/// Fails with `BackBlocked` when anything stands where the files `back` are to be written.
fn blocked(dir: &Path, back: &[&[u8]]) -> Result<(), SyncError> {
    let mut paths = Vec::new();
    for path in back {
        paths.extend(in_the_way(dir, path)?);
    }
    if paths.is_empty() {
        return Ok(());
    }
    paths.sort_unstable();
    paths.dedup();
    Err(SyncError::BackBlocked { paths })
}

/// What stands where a file is to be written at `path`: something there, something other than a
/// folder above it, or a log that would be taken for that of a database there.
fn in_the_way(dir: &Path, path: &[u8]) -> io::Result<Vec<String>> {
    for (_, folder) in folders_of(path) {
        match spot(dir, folder)? {
            Spot::Folder => {}
            Spot::Missing => return Ok(Vec::new()),
            Spot::File | Spot::Other => return Ok(vec![lossy(folder)]),
        }
    }
    let mut found = Vec::new();
    let logs = LOGS.map(|ending| [path, ending].concat());
    for path in [path].into_iter().chain(logs.iter().map(Vec::as_slice)) {
        if spot(dir, path)? != Spot::Missing {
            found.push(lossy(path));
        }
    }
    Ok(found)
}

fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_many_files_ask_depends_on_how_many_the_folder_holds() {
        for (holds, silent) in [
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 2),
            (7, 3),
            (8, 3),
            (9, 4),
            (10, 4),
            (100, 4),
        ] {
            for root in FOLDERS {
                let all: Vec<String> = (0..holds).map(|n| format!("{root}/{n}.sql")).collect();
                let all: Vec<&[u8]> = all.iter().map(String::as_bytes).collect();
                let count = per_folder(all.iter().copied());
                assert!(!is_much(&all[..silent], count), "{silent} of {holds}");
                if let Some(more) = all.get(..=silent) {
                    assert!(is_much(more, count), "{} of {holds}", silent + 1);
                }
            }
        }
        assert!(is_much(&[TOML], [100, 100]));
        let both: [&[u8]; 5] = [
            b"queries/1",
            b"queries/2",
            b"queries/3",
            b"snippets/1",
            b"snippets/2",
        ];
        assert!(!is_much(&both[..4], [100, 100]));
        assert!(is_much(&both, [100, 100]), "both folders add up");
        assert!(!is_much(&[b"notes/1", b"notes/2", b".gitignore"], [0, 0]));
    }
}
