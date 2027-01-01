//! Saving a workspace's own files as one commit on the bound branch, as the right person.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::Path;

use super::ahead::{add_known, not_ahead, without_older};
use super::deletes::{Looked, before_save};
use super::land::undo_landing;
use super::private::{Answer, Notebook, Stuck, Those, files_of, hidden_since, look, read};
use super::rules::{GITIGNORE, OldRules, has_rules, is_rules};
use super::scratch::private_folder;
use super::shape::{
    Held, check_shapes, held, is_committable, is_plain_file, missing_or_readable, on_disk, paths,
    pathspec_file, refuse_swapped, to_name, under,
};
use super::{GitError, GitOptions, SyncError, run};
use crate::team::{Binding, Role};

/// The paths a team workspace syncs; everything else stays local.
pub(super) const WORKSPACE_PATHS: [&str; 4] = ["dbento.toml", "queries", "snippets", ".gitignore"];

/// Whether a save takes every change of a file git holds at `path`. A root folder the team holds as
/// a file is never saved.
pub(crate) fn is_synced(path: &[u8]) -> bool {
    WORKSPACE_PATHS.iter().any(|root| match *root {
        "queries" | "snippets" => under(path, root.as_bytes()),
        _ => path == root.as_bytes(),
    })
}

/// New files a save leaves out whatever `.gitignore` says: databases, their side files, keys and
/// the temporary files Dbento writes beside a file it replaces. A join writes these as its rules.
pub(super) const ALWAYS_LOCAL: [&str; 14] = [
    "*.db",
    "*.sqlite",
    "*.sqlite3",
    "*.duckdb",
    "*-wal",
    "*-shm",
    "*-journal",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    ".dbento-export-*",
    "*.wal",
    "*.db3",
];

/// Commit every change to the workspace paths with `message`, leaving other files, staged or
/// not, alone. Returns whether a commit was made. A pull that stopped halfway is undone first.
/// Refuses without a commit: with `Unconfirmed` when many of the team's files are missing or empty,
/// or its `.gitignore` is, or one moved with its connection to where a rule keeps it here, unless the
/// options carry the yes to just that, with `FlaggedRules` when git was told not to look at a
/// `.gitignore` that is, with `Unsaved` when `.gitignore` goes or a rule comes to hide a moved file
/// meanwhile, with `WrongBranch` when the folder is not cleanly on the bound branch, with
/// `UnusableFolder` when a folder of files git holds is not a readable
/// folder, and with `LinkedFile` when such a file is a link or the like. A folder of new files may
/// take a query's or snippet's place, but not a root file's. New files that are ignored, that are not
/// regular files or that match [`ALWAYS_LOCAL`] stay local, and a new link or repository staged
/// by hand stays staged. Those that a rule hid before, and saved queries that only the name of their
/// folder keeps here, stay local too, unless the options carry the yes to them: the note tells which.
/// `Unsaved` also tells that one of a yes was swapped meanwhile; the rest is in a commit then. A
/// repository the team holds goes only when its checkout descends from the commit they have. After an
/// error the new files are unstaged again, as far as git can, and the next save does it otherwise.
pub fn commit_pending(
    binding: &Binding,
    message: &str,
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    let dir = binding.dir.as_path();
    ensure_on_branch(binding, opts)?;
    // What a stopped pull left on disk is not the user's, so it must never be saved as theirs.
    undo_landing(dir, opts)?;
    let head = rev(dir, "HEAD", opts)?;
    let held = match &head {
        Some(head) => held(dir, head, &WORKSPACE_PATHS, opts)?,
        None => Vec::new(),
    };
    check_shapes(dir, &held)?;
    if !held.is_empty() {
        undo_deletes(dir, opts)?;
    }
    Notebook::open(dir, opts)?.unstage_unsaved(dir, opts)?;
    let rules = held.iter().map(|h| h.path.as_slice());
    let rules = rules.filter(|path| is_rules(path) && *path != GITIGNORE.as_bytes());
    let mut ruled: Vec<&[u8]> = rules.chain([GITIGNORE.as_bytes()]).collect();
    ruled.retain(|path| has_rules(dir, path));
    look(dir, opts)?;
    let Looked { agreed, stuck } = match &head {
        Some(head) => before_save(binding, head, &held, opts)?,
        None => Looked::default(),
    };
    // From here on no private file may move, or it would pass for a new one.
    let mut book = Notebook::open(dir, opts)?;
    book.landed(binding, opts)?;
    // After the check, a root of the wrong shape can only be one git holds nothing below. It is
    // left alone, so that a pull can bring the folder back.
    let usable = usable(dir);
    if usable.is_empty() {
        return Ok(false);
    }
    let (known, repositories) = known(dir, &usable, opts)?;
    if !known.is_empty() {
        let left_out = if repositories {
            not_ahead(dir, &known, opts)?
        } else {
            Vec::new()
        };
        // The next step marks files with a conflict as settled, so this is the last look at them.
        ensure_on_branch(binding, opts)?;
        add_known(dir, &known, &left_out, opts)?;
    }
    let mut new = new_files(dir, &usable, opts)?;
    // Without the rules the list has files of the user's that nobody was asked about. The next round
    // of the sync asks.
    ruled.retain(|path| !has_rules(dir, path));
    let mut unasked: Vec<Vec<u8>> = ruled.into_iter().map(<[u8]>::to_vec).collect();
    let follows = agreed.as_ref().map_or(&[][..], |agreed| &agreed.follows);
    let (mut stay, mut yes, mut exact) = (Vec::new(), follows.to_vec(), Vec::new());
    if unasked.is_empty() {
        let mut free = book.judge(dir, &new, follows, head.as_deref(), opts)?;
        book.save()?;
        if let Some(head) = &head {
            let arrived = book.arrived(dir, head, &new, Those::All, opts)?;
            // The copy may be gone by the next round, which has to know of the rule.
            book.save()?;
            exact = arrived.follow;
            // The team would lose one that a rule came to hide since the look, and nobody was asked.
            if let Some(known) = stuck {
                // By the old name alone, as the copy may have gone since.
                let is_known = |late: &Stuck| known.iter().any(|known| known.from == late.from);
                let late = arrived.stuck.into_iter().filter(|late| !is_known(late));
                unasked.extend(late.map(|stuck| stuck.from));
            }
        }
        let shared = book.shared(dir, &new, opts)?;
        yes.extend(shared.new.iter().chain(&shared.by_name).cloned());
        free.extend(shared.new);
        exact.extend(shared.by_name);
        stay = std::mem::replace(&mut new, free);
        stay.retain(|path| !new.contains(path));
        if let Some(agreed) = &agreed {
            let all: Vec<&[u8]> = new.iter().map(Vec::as_slice).collect();
            let mut hid = agreed.rules.hid(dir, &all, opts)?;
            hid.retain(|path| !yes.contains(path));
            unasked.extend(hid);
        }
    }
    if !unasked.is_empty() {
        return Err(unsaved(&unasked));
    }
    // Before any of them is staged, so that no stop leaves one there that nobody asks about.
    book.agree(&yes)?;
    let settle = |book: &mut Notebook| {
        // The commit is made, and a note that lags behind it only asks more.
        let Ok(Some((made, rules))) = made_on(dir, head.as_deref(), opts) else {
            return;
        };
        // The commit reads the rules from disk again, so one may have gone after the list was made. What
        // it hid until then is judged before that commit counts as judged.
        let judge = |book: &mut Notebook| {
            let new = new_files(dir, &usable, opts)?;
            book.judge(dir, &new, &[], Some(&made), opts)
        };
        if !rules || judge(book).is_ok() {
            let _ = book.saved(dir, made, &stay, opts);
        }
    };
    if new.is_empty() && exact.is_empty() {
        let saved = commit_staged(binding, message, &held, &usable, &mut book, opts)?;
        if saved {
            settle(&mut book);
        }
        return Ok(saved);
    }
    let list = pathspec_file(new.iter().map(Vec::as_slice))?;
    let add = || {
        if !new.is_empty() {
            local(&with_paths(&["add"], &list), dir, opts)?;
        }
        add_exactly(dir, &exact, opts)
    };
    let saved =
        add().and_then(|()| commit_staged(binding, message, &held, &usable, &mut book, opts));
    // Left staged, a file the user ignores from now on would still go to the team. A cancel must not
    // stop this, and the first error is the one to tell.
    let steady = &GitOptions {
        cancel: None,
        ..opts.clone()
    };
    let undo = match saved {
        Err(_) => [new, exact.clone()].concat(),
        Ok(_) if exact.is_empty() => Vec::new(),
        Ok(_) => {
            let made = files_of(dir, "HEAD", steady).unwrap_or_default();
            exact.retain(|path| !made.contains(path));
            exact.clone()
        }
    };
    if !undo.is_empty() && unstage(dir, undo.iter().map(Vec::as_slice), steady).is_ok() {
        let _ = book.unstage_unsaved(dir, steady);
    }
    if let Ok(true) = saved {
        settle(&mut book);
    }
    // One that became something else after it was staged is in no commit, so the yes to it is not done.
    if saved.is_ok() && !exact.is_empty() {
        return Err(unsaved(&exact));
    }
    saved
}

fn unsaved(files: &[Vec<u8>]) -> SyncError {
    let paths = files
        .iter()
        .map(|p| String::from_utf8_lossy(p).into_owned());
    SyncError::Unsaved {
        paths: paths.collect(),
    }
}

/// Stages exactly `files`, whatever the rules say, as `add` takes none that they hide. Refuses when
/// one is no regular file any more; one that is gone is left out.
fn add_exactly(dir: &Path, files: &[Vec<u8>], opts: &GitOptions) -> Result<(), SyncError> {
    refuse_swapped(dir, files.iter().map(Vec::as_slice))?;
    let there = files.iter().filter(|path| is_plain_file(dir, path));
    let there: Vec<&[u8]> = there.map(Vec::as_slice).collect();
    if !there.is_empty() {
        let args = ["update-index", "--add", "-z", "--stdin"];
        run::git_fed(&args, dir, File::open(pathspec_file(there)?)?, opts)?;
    }
    Ok(())
}

/// Puts `files` in the index back to what `HEAD` has, which may be nothing.
pub(super) fn unstage<'a>(
    dir: &Path,
    files: impl IntoIterator<Item = &'a [u8]>,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let list = pathspec_file(files)?;
    local(&with_paths(&["reset", "-q"], &list), dir, opts)?;
    Ok(())
}

/// The branch's tip if that is the one commit made on `parent`, and whether it changed a
/// `.gitignore`; `None` when another program has committed as well.
fn made_on(
    dir: &Path,
    parent: Option<&str>,
    opts: &GitOptions,
) -> Result<Option<(String, bool)>, SyncError> {
    // The commit and its parents, then the files it changed.
    let tell = [
        "diff-tree",
        "--root",
        "-r",
        "-z",
        "--no-renames",
        "--name-only",
        "--format=%H %P",
        "HEAD",
    ];
    let out = local(&tell, dir, opts)?;
    let mut records = paths(&out);
    let ids = String::from_utf8_lossy(records.next().unwrap_or_default()).into_owned();
    let mut ids = ids.split_whitespace();
    let made = ids.next().map(str::to_owned);
    let made = made.filter(|_| ids.eq(parent));
    let rules = records.any(|path| is_rules(path.trim_ascii_start()));
    Ok(made.map(|made| (made, rules)))
}

/// Every new file that a save would take from `dir` now if there were no rule that hid it before.
pub(super) fn sendable(dir: &Path, opts: &GitOptions) -> Result<Vec<Vec<u8>>, SyncError> {
    match usable(dir)[..] {
        [] => Ok(Vec::new()),
        ref usable => new_files(dir, usable, opts),
    }
}

/// The workspace paths a save may look into: the others are not what they should be on disk.
fn usable(dir: &Path) -> Vec<&'static str> {
    WORKSPACE_PATHS
        .into_iter()
        .filter(|root| match *root {
            "queries" | "snippets" => missing_or_readable(&dir.join(root)),
            _ => !dir.join(root).is_dir(),
        })
        .collect()
}

/// Those of `roots` that `add -u` can be given. Git fails on one the index holds nothing of, or
/// only files marked skip-worktree. With them comes whether any repository is below them.
fn known<'a>(
    dir: &Path,
    roots: &[&'a str],
    opts: &GitOptions,
) -> Result<(Vec<&'a str>, bool), SyncError> {
    let (mut known, mut repositories) = (Vec::new(), false);
    for root in roots {
        let held = local(&["ls-files", "-v", "-s", "-z", "--", root], dir, opts)?;
        let is_there = |entry: &&[u8]| !entry.starts_with(b"S ") && !entry.starts_with(b"s ");
        if paths(&held).any(|entry| is_there(&entry)) {
            known.push(*root);
        }
        // Each is a letter, the mode, the id, the stage and the path.
        repositories |= paths(&held).any(|entry| entry[1..].starts_with(b" 160000 "));
    }
    Ok((known, repositories))
}

/// What a save would commit from what is on disk now.
pub(super) struct OnDisk {
    /// The tree, with whatever is staged outside the workspace paths.
    pub(super) tree: String,
    /// The new files that only the lost rules kept here, but for those the user keeps here: a yes
    /// would send them, and the tree is without them.
    pub(super) freed: Vec<Vec<u8>>,
    /// The team's files that moved to where a rule keeps them here, gone from there by now or not. The
    /// tree lacks them.
    pub(super) stuck: Vec<Stuck>,
}

/// What a save would commit on `head`, told by way of a copy of the index. With the `rules` the
/// folder has lost, it stores nothing of a file they hide.
pub(super) fn on_disk_now(
    dir: &Path,
    head: &str,
    rules: Option<&OldRules>,
    opts: &GitOptions,
) -> Result<OnDisk, SyncError> {
    let scratch = private_folder()?;
    let copy = scratch.index();
    let copy = copy.path();
    let index = local(&["rev-parse", "--git-path", "index"], dir, opts)?;
    let index = on_disk(dir, index.trim_ascii_end());
    // Git looks again at a file no older than its index, or it would miss an edit made right after
    // a save, so the copy keeps the time it had.
    let copied = fs::metadata(&index)
        .and_then(|meta| meta.modified())
        .and_then(|time| {
            fs::copy(&index, copy)?;
            let file = File::options().write(true).open(copy)?;
            file.set_modified(time)
        });
    match copied {
        // A repository without an index holds no staged file.
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let aside = &opts.aside(&scratch);
    undo_deletes(dir, aside)?;
    let (known, repositories) = known(dir, &WORKSPACE_PATHS, aside)?;
    if !known.is_empty() {
        let left_out = if repositories {
            not_ahead(dir, &known, aside)?
        } else {
            Vec::new()
        };
        add_known(dir, &known, &left_out, aside)?;
    }
    let usable = usable(dir);
    let mut new = new_files(dir, &usable, aside)?;
    // The team's files that go along to where a rule hides them are none that are missing.
    let note = read(dir, opts)?;
    let arrived = note.arrived(dir, head, &new, Those::All, aside)?;
    add_exactly(dir, &arrived.follow, aside)?;
    let mut freed = Vec::new();
    if let Some(rules) = rules {
        let all: Vec<&[u8]> = new.iter().map(Vec::as_slice).collect();
        freed = rules.hid(dir, &all, opts)?;
        let kept: HashSet<&Vec<u8>> = freed.iter().collect();
        new.retain(|path| !kept.contains(path));
    }
    // What stays here all the same must not pass for a file of the team's that moved.
    freed.retain(|path| note.answer(path) != Some(Answer::Kept));
    new.retain(|path| note.answer(path).is_none());
    let all: Vec<&[u8]> = new.iter().map(Vec::as_slice).collect();
    let hidden = hidden_since(dir, note.head.as_deref(), head, &all, opts)?;
    new.retain(|path| !hidden.contains(path) || note.has_moved(path));
    if !new.is_empty() {
        let list = pathspec_file(new.iter().map(Vec::as_slice))?;
        local(&with_paths(&["add"], &list), dir, aside)?;
    }
    let tree = local(&["write-tree"], dir, aside)?;
    Ok(OnDisk {
        tree: String::from_utf8_lossy(&tree).trim().to_owned(),
        freed,
        stuck: arrived.stuck,
    })
}

/// Commits what is staged at or below `roots` with `message`, as far as it may be committed. The note
/// is told first which private files go along: those of the user's yes, and any staged by itself.
fn commit_staged(
    binding: &Binding,
    message: &str,
    held: &[Held],
    roots: &[&str],
    book: &mut Notebook,
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    let dir = binding.dir.as_path();
    let diff = [
        "diff",
        "--cached",
        "--name-only",
        "--no-renames",
        "-z",
        "--",
    ];
    let changed = local(&[&diff, roots].concat(), dir, opts)?;
    // The commit reads every path from disk once more, so the shapes must still hold.
    check_shapes(dir, held)?;
    let named = without_older(dir, held, to_name(dir, held, &changed)?, opts)?;
    if named.is_empty() {
        return Ok(false);
    }
    // Naming the paths keeps a file staged by hand out of the commit. Without links git would
    // keep an edited file a link when the team holds it as one, and with whole folders named it
    // would turn the untouched ones into files.
    let old: HashSet<&[u8]> = held.iter().map(|h| h.path.as_slice()).collect();
    let new = named.iter().copied();
    book.sends(new.filter(|path| !old.contains(path)))?;
    let list = pathspec_file(named)?;
    // Nobody is there to sign it.
    let commit = [
        "-c",
        "core.symlinks=true",
        "commit",
        "-q",
        "--no-gpg-sign",
        "-m",
        message,
    ];
    let opts = &with_identity(binding, opts)?;
    // The branch may have been switched since the save began.
    ensure_on_branch(binding, opts)?;
    local(&with_paths(&commit, &list), dir, opts)?;
    Ok(true)
}

/// Takes back a staged delete of a path that is still on disk, as an older version left behind
/// when a save failed halfway. Anything else staged stays: a query may be added by force.
fn undo_deletes(dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
    let deleted = [
        "diff",
        "--cached",
        "--name-only",
        "--no-renames",
        "--diff-filter=D",
        "-z",
        "--",
    ];
    let deleted = local(&[&deleted, WORKSPACE_PATHS.as_slice()].concat(), dir, opts)?;
    let there: Vec<&[u8]> = paths(&deleted)
        .filter(|path| is_committable(dir, path))
        .collect();
    if !there.is_empty() {
        unstage(dir, there, opts)?;
    }
    Ok(())
}

/// The regular files below `roots` that git neither holds nor ignores and that may leave this
/// machine.
fn new_files(dir: &Path, roots: &[&str], opts: &GitOptions) -> Result<Vec<Vec<u8>>, SyncError> {
    let mut list = vec!["ls-files", "-z", "--others", "--exclude-standard"];
    for pattern in ALWAYS_LOCAL {
        list.extend(["-x", pattern]);
    }
    list.push("--");
    list.extend(roots);
    let out = local(&list, dir, opts)?;
    Ok(paths(&out)
        .filter(|path| is_plain_file(dir, path))
        .map(<[u8]>::to_vec)
        .collect())
}

/// `args` limited to the paths in the file `list`.
pub(super) fn with_paths(args: &[&str], list: &Path) -> Vec<OsString> {
    let mut from = OsString::from("--pathspec-from-file=");
    from.push(list);
    let mut all: Vec<OsString> = args.iter().map(OsString::from).collect();
    all.extend([from, "--pathspec-file-nul".into()]);
    all
}

/// Refuse unless `HEAD` is the bound branch, no rebase, merge, cherry-pick or revert is under way
/// and no file waits in the index with a conflict.
pub(crate) fn ensure_on_branch(binding: &Binding, opts: &GitOptions) -> Result<(), SyncError> {
    let dir = binding.dir.as_path();
    let wrong = |found: Option<String>| SyncError::WrongBranch {
        expected: binding.branch.clone(),
        found,
    };
    let args = ["symbolic-ref", "-q", "HEAD"];
    let out = run::git(&args, dir, run::Reach::Local, opts)?;
    let head = match out.status.code() {
        Some(0) => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Some(1) => return Err(wrong(None)),
        _ => return Err(failed(&args, out.stderr)),
    };
    if head != format!("refs/heads/{}", binding.branch) {
        let name = head.strip_prefix("refs/heads/").unwrap_or(&head);
        return Err(wrong(Some(name.to_owned())));
    }
    // Mid-operation the folder holds a half-applied state, so no step may build on it.
    let under_way = |states: &[&str]| -> Result<bool, SyncError> {
        let mut args = vec!["rev-parse"];
        for state in states {
            args.extend(["--git-path", state]);
        }
        let paths = String::from_utf8_lossy(&local(&args, dir, opts)?).into_owned();
        Ok(paths
            .lines()
            .any(|p| dir.join(p).symlink_metadata().is_ok()))
    };
    if under_way(&[
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
    ])? {
        return Err(wrong(None));
    }
    // `sequencer` alone is what a cherry-pick without commits leaves.
    let started = under_way(&["REVERT_HEAD", "sequencer"])?;
    // Of a stash that did not apply cleanly, only the index tells.
    let unmerged = local(&["ls-files", "-u", "-z"], dir, opts)?;
    let mut files: Vec<String> = String::from_utf8_lossy(&unmerged)
        .split('\0')
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(_, path)| path.to_owned())
        .collect();
    files.dedup();
    if started || !files.is_empty() {
        return Err(SyncError::Unfinished {
            paths: files,
            started,
            reads: binding.role == Role::Read,
        });
    }
    Ok(())
}

/// `opts` with the account as author and committer when git has no full identity configured;
/// a configured `user.name` and `user.email` win.
pub(crate) fn with_identity(binding: &Binding, opts: &GitOptions) -> Result<GitOptions, SyncError> {
    let dir = binding.dir.as_path();
    for key in ["user.name", "user.email"] {
        let args = ["config", "--get", key];
        let out = run::git(&args, dir, run::Reach::Local, opts)?;
        match out.status.code() {
            Some(0) => {}
            Some(1) => return Ok(account_identity(binding, opts.clone())),
            _ => return Err(failed(&args, out.stderr)),
        }
    }
    Ok(opts.clone())
}

fn account_identity(binding: &Binding, opts: GitOptions) -> GitOptions {
    let name = binding.username.as_str();
    let email = format!("{name}@potluck.invalid");
    opts.env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", &email)
}

/// A non-zero exit of `args` as an error.
pub(super) fn failed<S: AsRef<std::ffi::OsStr>>(args: &[S], stderr: String) -> SyncError {
    GitError::Failed {
        command: run::command_line(args),
        stderr,
    }
    .into()
}

/// Run a local git call that must succeed and return its stdout.
pub(super) fn local<S: AsRef<std::ffi::OsStr>>(
    args: &[S],
    dir: &Path,
    opts: &GitOptions,
) -> Result<Vec<u8>, SyncError> {
    Ok(run::git_ok(args, dir, run::Reach::Local, opts)?.stdout)
}

/// The full id `spec` names, `None` when it names nothing.
pub(super) fn rev(dir: &Path, spec: &str, opts: &GitOptions) -> Result<Option<String>, SyncError> {
    let args = ["rev-parse", "-q", "--verify", spec];
    let out = run::git(&args, dir, run::Reach::Local, opts)?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err(failed(&args, out.stderr)),
    }
}

pub(super) fn unexpected(what: &str) -> SyncError {
    GitError::Unexpected(what.to_owned()).into()
}
