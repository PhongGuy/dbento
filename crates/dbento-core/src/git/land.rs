//! The one step of a pull that changes the folder: from the branch's tip to a finished commit.
//! A ref names both ends while git works, so a landing that stopped halfway can be undone.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead as _, BufReader};
use std::path::Path;

use super::commit::{ensure_on_branch, failed, local, rev, unexpected, with_paths};
use super::lock::git_dir;
use super::scratch::{PrivateFolder, private_folder};
use super::shape::{Spot, folders_of, is_empty_id, on_disk, paths, pathspec_file, spot, under};
use super::way::{Spots, flags, refusal};
use super::{GitError, GitOptions, SyncError, run};
use crate::file_look::Look;
use crate::team::Binding;

/// Names the record of a landing, gone once that is over: a commit whose parents are the
/// landing's start and its target, in this order. Git keeps one for each linked worktree.
const JOURNAL: &str = "refs/worktree/dbento-landing";
/// The folder in the git dir for what an undo replaced.
const KEPT: &str = "dbento-kept";
/// How the name of each folder in it starts.
const KEPT_ONE: &str = "pull-";

/// What a commit holds at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) repository: bool,
    pub(super) id: String,
}

/// One path two commits hold differently; `None` where one does not have it.
#[derive(Debug, Clone)]
pub(super) struct Change {
    /// The path relative to the workspace, `/`-separated, as git's bytes.
    pub(super) path: Vec<u8>,
    pub(super) old: Option<Entry>,
    pub(super) new: Option<Entry>,
}

impl Change {
    /// Whether this leaves a file that had something in it with 0 bytes.
    pub(super) fn is_emptied(&self) -> bool {
        let empty = |entry: &Option<Entry>| {
            let file = entry.as_ref().filter(|e| !e.repository);
            file.map(|e| is_empty_id(&e.id))
        };
        empty(&self.old) == Some(false) && empty(&self.new) == Some(true)
    }
}

/// The paths that differ between commits `from` and `to`, sorted, a rename as a delete and an
/// add.
pub(super) fn changes(
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<Vec<Change>, SyncError> {
    let diff = [
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        from,
        to,
    ];
    let out = local(&diff, dir, opts)?;
    let mut parts = paths(&out);
    let mut all = Vec::new();
    // Each is `:<old mode> <new mode> <old id> <new id> <letter>`, then the path.
    while let (Some(about), Some(path)) = (parts.next(), parts.next()) {
        let about = String::from_utf8_lossy(about);
        let fields: Vec<&str> = about.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old_id, new_id, _] = fields[..] else {
            return Err(unexpected(&format!("diff-tree: {about}")));
        };
        let entry = |mode: &str, id: &str| {
            (mode != "000000").then(|| Entry {
                repository: mode == "160000",
                id: id.to_owned(),
            })
        };
        all.push(Change {
            path: path.to_vec(),
            old: entry(old_mode, old_id),
            new: entry(new_mode, new_id),
        });
    }
    Ok(all)
}

/// Moves the branch and the folder from commit `from`, its tip, to `to`, which descends from it.
/// Refuses, with nothing touched, over what of the user's own stands where the two commits differ,
/// as [`refusal`] tells it. After any other error the folder is back at `from`,
/// with `PutBack` when that replaced something, or [`undo_landing`] still has to put it there. A
/// cancel does not stop it. Returns whether it changed a `.gitignore`.
pub(crate) fn land(
    binding: &Binding,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    let dir = binding.dir.as_path();
    // Looked at before the journal exists: an undo could not tell an empty file of the user's
    // from one git had only begun to write.
    let rules = refusal(binding, from, to, opts)?;
    let steady = &steady(opts);
    begin(binding, from, to, steady)?;
    // The user's options for merges of this branch are for merges of their own.
    let options = format!("branch.{}.mergeOptions=", binding.branch);
    let merge = [
        "-c",
        &options,
        "merge",
        "-q",
        "--ff-only",
        "--no-squash",
        "--no-autostash",
        "--no-verify-signatures",
        "--no-overwrite-ignore",
        to,
    ];
    let merged = local(&merge, dir, steady);
    // Only the branch tells whether it landed: git can be stopped just after it moved it.
    match (merged, undo_landing(dir, opts)) {
        (_, Err(e @ SyncError::PutBack { .. })) => Err(e),
        (_, Ok(true)) | (Ok(_), Err(_)) => Ok(rules),
        (Ok(_), Ok(false)) => Err(unexpected("merge left the branch where it was")),
        (Err(e @ SyncError::Git(GitError::Failed { .. })), Ok(false)) => {
            // Something of the user's may have come in the way since the first look.
            Err(match refusal(binding, from, to, opts) {
                Err(SyncError::Git(_) | SyncError::Io(_)) | Ok(_) => e,
                Err(why) => why,
            })
        }
        (Err(e), _) => Err(e),
    }
}

/// Records a landing from `from` to `to`, which [`undo_landing`] settles from then on, and returns
/// the record. After an error there is none. The options must be [`steady`].
pub(super) fn begin(
    binding: &Binding,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<String, SyncError> {
    let dir = binding.dir.as_path();
    let record = record(dir, from, to, opts)?;
    let ready = local(&["update-ref", JOURNAL, &record], dir, opts)
        .and_then(|_| ensure_on_branch(binding, opts));
    if let Err(e) = ready {
        // Git may have failed after it wrote the ref, and nothing has begun yet.
        let _ = forget(dir, &record, opts);
        return Err(e);
    }
    Ok(record)
}

/// Settles a landing that did not finish: every path git had begun to change gets the version
/// of the landing's start back, and any other content is the user's and stays, as does a path
/// committed since. Returns whether the last landing had in fact reached the branch; without one,
/// or on a branch that no longer holds its start, it touches no file. `PutBack` means it is done
/// but replaced files that may have been the user's, now kept aside, and `BrokenRecord` that
/// nobody can tell what to undo. Any other error leaves it to be called again, and nothing may be
/// saved before it succeeds. A cancel does not stop it.
pub(crate) fn undo_landing(dir: &Path, opts: &GitOptions) -> Result<bool, SyncError> {
    settle(dir, true, opts).map(|settled| settled.landed)
}

/// [`undo_landing`] right after [`begin`], before git wrote any file for it: what is not whole as
/// the landing's target has it is the user's and stays. Returns the paths that so did not get the
/// version of the landing's start.
pub(super) fn take_back(dir: &Path, opts: &GitOptions) -> Result<Vec<Vec<u8>>, SyncError> {
    settle(dir, false, opts).map(|settled| settled.stayed)
}

/// How the last landing was settled.
#[derive(Default)]
struct Settled {
    /// Whether it had reached the branch.
    landed: bool,
    /// The paths where something of the user's stands in place of the version of its start.
    stayed: Vec<Vec<u8>>,
}

/// Settles the recorded landing as [`undo_landing`] says. `begun` tells whether git may have written
/// some of its files.
fn settle(dir: &Path, begun: bool, opts: &GitOptions) -> Result<Settled, SyncError> {
    let opts = &steady(opts);
    let Some(Recorded { record, from, to }) = recorded(dir, opts)? else {
        return Ok(Settled::default());
    };
    let head = rev(dir, "HEAD", opts)?.ok_or_else(|| unexpected("HEAD names no commit"))?;
    let landed = holds(dir, &head, &to, opts)?;
    let (mut told, mut stayed) = (None, Vec::new());
    if !landed && holds(dir, &head, &from, opts)? {
        (told, stayed) = put_back(dir, [&from, &to, &head], begun, opts)?;
    }
    let forgotten = forget(dir, &record, opts);
    match told {
        Some(told) => Err(told),
        None => forgotten.map(|()| Settled { landed, stayed }),
    }
}

/// Whether commit `tip` is `commit` or descends from it.
fn holds(dir: &Path, tip: &str, commit: &str, opts: &GitOptions) -> Result<bool, SyncError> {
    let ancestor = ["merge-base", "--is-ancestor", commit, tip];
    let out = run::git(&ancestor, dir, run::Reach::Local, opts)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failed(&ancestor, out.stderr)),
    }
}

/// `opts` for a commit that is never pushed, so its author is nobody in particular.
pub(super) fn nobody(opts: &GitOptions) -> GitOptions {
    ["AUTHOR", "COMMITTER"]
        .into_iter()
        .fold(opts.clone(), |opts, role| {
            opts.env(format!("GIT_{role}_NAME"), "dbento")
                .env(format!("GIT_{role}_EMAIL"), "dbento@potluck.invalid")
        })
}

/// Makes the record of a landing.
fn record(dir: &Path, from: &str, to: &str, opts: &GitOptions) -> Result<String, SyncError> {
    let tree = format!("{to}^{{tree}}");
    let commit = ["commit-tree", &tree, "-p", from, "-p", to, "-m", "landing"];
    let made = local(&commit, dir, &nobody(opts))?;
    Ok(String::from_utf8_lossy(&made).trim().to_owned())
}

/// A landing as its record tells it.
pub(super) struct Recorded {
    /// The commit that is the record.
    record: String,
    from: String,
    to: String,
}

/// The recorded landing, `None` without a record.
pub(super) fn recorded(dir: &Path, opts: &GitOptions) -> Result<Option<Recorded>, SyncError> {
    let path = || {
        let out = local(&["rev-parse", "--git-path", JOURNAL], dir, opts)?;
        Ok::<_, SyncError>(on_disk(dir, out.trim_ascii_end()))
    };
    let Some(record) = rev(dir, JOURNAL, opts)? else {
        // Git finds nothing in a damaged file either.
        let path = path()?;
        return match path.symlink_metadata() {
            Ok(meta) if !meta.is_dir() => Err(SyncError::BrokenRecord { path }),
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(None),
        };
    };
    let parents = format!("{record}^@");
    let args = ["rev-parse", &parents];
    let out = run::git(&args, dir, run::Reach::Local, opts)?;
    let text = String::from_utf8_lossy(&out.stdout);
    let ends: Vec<&str> = text.lines().collect();
    match (out.status.code(), &ends[..]) {
        (Some(0), [from, to]) => Ok(Some(Recorded {
            from: (*from).to_owned(),
            to: (*to).to_owned(),
            record,
        })),
        (Some(0 | 128), _) => Err(SyncError::BrokenRecord { path: path()? }),
        _ => Err(failed(&args, out.stderr)),
    }
}

/// Drops `record`, but not one that took its place.
pub(super) fn forget(dir: &Path, record: &str, opts: &GitOptions) -> Result<(), SyncError> {
    local(&["update-ref", "-d", JOURNAL, record], dir, opts).map(drop)
}

/// `opts` for a step that has to finish: no cancel, and the longer time limit.
pub(super) fn steady(opts: &GitOptions) -> GitOptions {
    GitOptions {
        cancel: None,
        timeout: opts.network_timeout,
        ..opts.clone()
    }
}

/// Undoes what a stopped landing from `from` to `to` did to the index and the files, but for
/// paths changed between `from` and `head`. Returns `PutBack` when it is done and replaced what
/// may be the user's, and the paths where something of theirs stayed. `PutBack` as an error means
/// that the files are not all back yet; on any other error either nothing was touched or nothing
/// was replaced that needs telling.
fn put_back(
    dir: &Path,
    [from, to, head]: [&str; 3],
    begun: bool,
    opts: &GitOptions,
) -> Result<(Option<SyncError>, Vec<Vec<u8>>), SyncError> {
    let mut changes = changes(dir, from, to, opts)?;
    if head != from {
        let since = self::changes(dir, from, head, opts)?;
        let since = Spots::new(since.iter().map(|c| c.path.as_slice()));
        changes.retain(|c| !since.meet(&c.path));
    }
    if changes.is_empty() {
        return Ok((None, Vec::new()));
    }
    // Everything is judged before anything changes, attribute files included.
    let judged = judge(dir, from, to, &changes, begun, opts)?;
    let kept = if judged.unsure.is_empty() {
        None
    } else {
        Some(keep_aside(dir, &judged.unsure, opts)?)
    };
    // This fails while a landing that outlived its Dbento still holds the index. The copies then
    // go again, as nothing they stand for was replaced.
    let list = pathspec_file(changes.iter().map(|c| c.path.as_slice()))?;
    let mut sparse = flags(dir, opts)?.sparse;
    local(&with_paths(&["reset", "-q", "HEAD"], &list), dir, opts)?;
    // The reset flags what the landing had taken out of the index.
    sparse.extend(flags(dir, opts)?.sparse);
    if rev(dir, "HEAD", opts)?.as_deref() != Some(head) {
        return Err(unexpected("the branch moved while a pull was undone"));
    }
    let way = WayBack {
        judged: &judged,
        kept: kept.as_ref().map(PrivateFolder::path),
        sparse: &sparse,
    };
    let (Restored { edited, stayed }, stopped) = match restore(dir, from, &changes, &way, opts) {
        Ok(restored) => (restored, None),
        Err(e) => (Restored::default(), Some(e)),
    };
    let replaced: Vec<String> = judged
        .unsure
        .iter()
        .filter(|path| !edited.contains(path))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    let told = kept
        .filter(|_| !replaced.is_empty())
        .map(|kept| SyncError::PutBack {
            paths: replaced,
            kept: kept.keep(),
            conflicts: Vec::new(),
        });
    match (stopped, told) {
        (None, told) => Ok((told, stayed.into_iter().map(<[u8]>::to_vec).collect())),
        (Some(_), Some(told)) => Err(told),
        (Some(e), None) => Err(e),
    }
}

/// The files on disk that a stopped landing may have written.
struct Judged<'a> {
    git_wrote: HashSet<&'a [u8]>,
    /// The files that are whole as the landing's start has them.
    back: HashSet<&'a [u8]>,
    /// The files as the landing's target has them, each at its own path in this folder.
    theirs: PrivateFolder,
    /// Those of `git_wrote` that are only the start of either side's: git was stopped in the
    /// middle, or the user shortened the file.
    unsure: Vec<&'a [u8]>,
}

/// Tells the files of `changes` that a landing from `from` to `to` wrote from the user's own. One
/// that has not `begun` left no file half written, so there the start of a file is the user's.
fn judge<'a>(
    dir: &Path,
    from: &str,
    to: &str,
    changes: &'a [Change],
    begun: bool,
    opts: &GitOptions,
) -> Result<Judged<'a>, SyncError> {
    let mut files = Vec::new();
    for c in changes {
        if spot(dir, &c.path)? == Spot::File {
            files.push(c);
        }
    }
    let is_file = |entry: &Option<Entry>| entry.as_ref().is_some_and(|e| !e.repository);
    let theirs = files.iter().filter(|c| is_file(&c.new));
    let theirs = written(dir, to, theirs.map(|c| c.path.as_slice()).collect(), opts)?;
    let mine = files.iter().filter(|c| is_file(&c.old));
    let mine = written(dir, from, mine.map(|c| c.path.as_slice()).collect(), opts)?;
    let (mut git_wrote, mut back, mut unsure) = (HashSet::new(), HashSet::new(), Vec::new());
    for c in files {
        let path = c.path.as_slice();
        let like =
            |side: &PrivateFolder| likeness(&on_disk(dir, path), &on_disk(side.path(), path));
        let as_theirs = like(&theirs)?;
        if as_theirs != Likeness::Whole {
            let as_mine = like(&mine)?;
            if as_mine == Likeness::Whole {
                back.insert(path);
                continue;
            }
            if !begun || ![as_theirs, as_mine].contains(&Likeness::Start) {
                continue;
            }
            unsure.push(path);
        }
        git_wrote.insert(path);
    }
    Ok(Judged {
        git_wrote,
        back,
        theirs,
        unsure,
    })
}

/// The files `paths` of `commit` as git writes them to disk, in a folder of their own. There git
/// goes by the commit's own attributes, whatever the workspace holds by now.
fn written(
    dir: &Path,
    commit: &str,
    paths: Vec<&[u8]>,
    opts: &GitOptions,
) -> Result<PrivateFolder, SyncError> {
    let files = private_folder()?;
    // An empty list would mean every path.
    if paths.is_empty() {
        return Ok(files);
    }
    let scratch = private_folder()?;
    let aside = &opts.aside(&scratch);
    local(&["read-tree", commit], dir, aside)?;
    let mut there = OsString::from("--work-tree=");
    there.push(files.path());
    let list = pathspec_file(paths)?;
    let mut checkout = vec![there];
    checkout.extend(with_paths(&["checkout", "-q", commit], &list));
    local(&checkout, dir, aside)?;
    Ok(files)
}

/// How a file compares with another.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Likeness {
    Whole,
    /// Shorter, and the same as far as it goes.
    Start,
    Other,
}

/// How the file at `path` compares with the one at `whole`, which may not be there.
fn likeness(path: &Path, whole: &Path) -> io::Result<Likeness> {
    let mut whole = match Look::regular(whole) {
        Ok(whole) => BufReader::new(whole),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Likeness::Other),
        Err(e) => return Err(e),
    };
    let mut found = BufReader::new(Look::regular(path)?);
    loop {
        let (a, b) = (found.fill_buf()?, whole.fill_buf()?);
        let n = a.len().min(b.len());
        if n == 0 {
            return Ok(match (a.is_empty(), b.is_empty()) {
                (true, true) => Likeness::Whole,
                (true, false) => Likeness::Start,
                (false, _) => Likeness::Other,
            });
        }
        if a[..n] != b[..n] {
            return Ok(Likeness::Other);
        }
        found.consume(n);
        whole.consume(n);
    }
}

/// Copies the files `paths` into a new folder in the git dir, each at its own path there. The
/// folder goes again unless the caller keeps it. Both are the owner's alone: a file may hold what
/// others were never to read.
fn keep_aside(dir: &Path, paths: &[&[u8]], opts: &GitOptions) -> Result<PrivateFolder, SyncError> {
    let all = git_dir(dir, opts)?.join(KEPT);
    fs::create_dir_all(&all)?;
    let kept = PrivateFolder::within(&all, KEPT_ONE)?;
    for path in paths {
        let to = on_disk(kept.path(), path);
        if let Some(folder) = to.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut copy = fs::File::options();
        copy.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut copy, 0o600);
        let mut copy = copy.open(to)?;
        io::copy(&mut Look::regular(&on_disk(dir, path))?, &mut copy)?;
        copy.sync_all()?;
    }
    Ok(kept)
}

/// Closes the folders in `git_dir` that an older Dbento's [`keep_aside`] left open to others. They
/// stay, as one may hold the only copy of a text. What cannot be closed stops nobody.
pub(super) fn close_kept(git_dir: &Path) {
    #[cfg(unix)]
    let _ = close_open_ones(&git_dir.join(KEPT));
    #[cfg(not(unix))]
    let _ = git_dir;
}

/// Each folder in `all` is looked at and closed through one handle, and no link is followed, not
/// even one that takes a folder's place meanwhile.
#[cfg(unix)]
fn close_open_ones(all: &Path) -> io::Result<()> {
    use rustix::fs::{Dir, Mode, OFlags, openat};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let mut folder = fs::File::options();
    folder.read(true);
    folder.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let all = folder.open(all)?;
    let me = rustix::process::geteuid().as_raw();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for entry in Dir::read_from(&all)? {
        let entry = entry?;
        if !is_kept(entry.file_name().to_bytes()) {
            continue;
        }
        let Ok(one) = openat(&all, entry.file_name(), flags, Mode::empty()) else {
            continue;
        };
        let one = fs::File::from(one);
        let meta = one.metadata()?;
        if meta.uid() == me && meta.mode() & 0o077 != 0 {
            let _ = one.set_permissions(fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Whether [`keep_aside`] gives its folders names like `name`: six letters or digits at the end.
#[cfg(unix)]
fn is_kept(name: &[u8]) -> bool {
    name.strip_prefix(KEPT_ONE.as_bytes())
        .is_some_and(|end| end.len() == 6 && end.iter().all(u8::is_ascii_alphanumeric))
}

/// What [`restore`] goes by besides the changes.
struct WayBack<'a> {
    judged: &'a Judged<'a>,
    /// Where [`keep_aside`] put the copies of the unsure files.
    kept: Option<&'a Path>,
    /// The paths a sparse checkout leaves out.
    sparse: &'a HashSet<Vec<u8>>,
}

impl WayBack<'_> {
    /// Whether the file at `path` still holds what git wrote there, as it did when judged.
    fn untouched(&self, dir: &Path, path: &[u8]) -> io::Result<bool> {
        let judged = if self.judged.unsure.contains(&path) {
            self.kept
        } else {
            Some(self.judged.theirs.path())
        };
        let Some(judged) = judged else {
            return Ok(false);
        };
        Ok(likeness(&on_disk(dir, path), &on_disk(judged, path))? == Likeness::Whole)
    }
}

/// What [`restore`] left as it was.
#[derive(Default)]
struct Restored<'a> {
    /// The files git had written that the user has edited since they were judged.
    edited: Vec<&'a [u8]>,
    /// Every path that `from` has a version of and where something else of the user's stands,
    /// edited ones included.
    stayed: Vec<&'a [u8]>,
}

/// Gives every path of `changes` that is missing or that git wrote the version of `from` back.
fn restore<'a>(
    dir: &Path,
    from: &str,
    changes: &'a [Change],
    way: &WayBack<'_>,
    opts: &GitOptions,
) -> Result<Restored<'a>, SyncError> {
    let mut edited = Vec::new();
    // Several git calls passed since the files were judged, so each is looked at once more right
    // before it goes.
    let mut may_go = |path: &'a [u8]| -> Result<bool, SyncError> {
        if !way.judged.git_wrote.contains(path) {
            return Ok(false);
        }
        let untouched = way.untouched(dir, path)?;
        if !untouched {
            edited.push(path);
        }
        Ok(untouched)
    };
    // What only the team has goes first, since it may stand where a file of mine belongs.
    for c in changes.iter().filter(|c| c.old.is_none()) {
        if spot(dir, &c.path)? == Spot::File && may_go(&c.path)? {
            fs::remove_file(on_disk(dir, &c.path))?;
        }
    }
    let (mut back, mut stayed) = (Vec::new(), Vec::new());
    for c in changes.iter().filter(|c| c.old.is_some()) {
        if spot(dir, &c.path)? == Spot::Folder {
            drop_empty_folders(dir, &c.path, changes)?;
        }
        let path = c.path.as_slice();
        match spot(dir, path)? {
            // Git would not put it back, since it is meant to be missing.
            Spot::Missing if way.sparse.contains(path) => {}
            Spot::Missing => back.push(path),
            Spot::File if may_go(path)? => back.push(path),
            Spot::File if way.judged.back.contains(path) => {}
            Spot::File | Spot::Folder | Spot::Other => stayed.push(path),
        }
    }
    if !back.is_empty() {
        let list = pathspec_file(back)?;
        local(&with_paths(&["checkout", "-q", from], &list), dir, opts)?;
    }
    Ok(Restored { edited, stayed })
}

/// Removes the folder at `path` and those the landing made in it, as far as they are empty.
fn drop_empty_folders(dir: &Path, path: &[u8], changes: &[Change]) -> Result<(), SyncError> {
    let mut made: Vec<&[u8]> = changes
        .iter()
        .filter(|c| c.new.is_some() && under(&c.path, path))
        .flat_map(|c| folders_of(&c.path).map(|(_, folder)| folder))
        .filter(|folder| under(folder, path))
        .collect();
    made.push(path);
    made.sort_unstable_by_key(|folder| std::cmp::Reverse(folder.len()));
    made.dedup();
    for folder in made {
        if spot(dir, folder)? == Spot::Folder {
            match fs::remove_dir(on_disk(dir, folder)) {
                Err(e) if e.kind() != io::ErrorKind::DirectoryNotEmpty => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_kept_folder_is_known_by_the_name_it_is_given() {
        let all = tempfile::tempdir().unwrap();
        for _ in 0..50 {
            let one = PrivateFolder::within(all.path(), KEPT_ONE).unwrap();
            let name = one.path().file_name().unwrap();
            assert!(is_kept(name.as_encoded_bytes()), "{name:?}");
        }
    }
}
