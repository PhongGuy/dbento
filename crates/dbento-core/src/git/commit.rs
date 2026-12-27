//! Saving a workspace's own files as one commit on the bound branch, as the right person.

use std::io::ErrorKind;
use std::path::Path;

use super::{GitError, GitOptions, SyncError, run};
use crate::team::Binding;

/// The paths a team workspace syncs beside [`SNIPPETS`]; everything else stays local.
const WORKSPACE_PATHS: [&str; 3] = ["dbento.toml", "queries", ".gitignore"];

/// The snippets folder, which syncs too but is judged and staged on its own.
const SNIPPETS: &str = "snippets";

/// Commit every change to the workspace paths with `message`, leaving other files, staged or
/// not, alone. Returns whether a commit was made. Refuses before any write: with `WrongBranch`
/// when the folder is not cleanly on the bound branch, and with `UnusableSnippets` when git holds
/// files below `snippets` but it is not a readable folder.
pub fn commit_pending(
    binding: &Binding,
    message: &str,
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    let dir = binding.dir.as_path();
    ensure_on_branch(binding, opts)?;
    let head = run::git(
        &["rev-parse", "-q", "--verify", "HEAD"],
        dir,
        run::Reach::Local,
        opts,
    )?;
    let has_head = head.status.success();
    // Whether HEAD or the index holds `path` or anything below it.
    let known = |path: &str| -> Result<bool, SyncError> {
        let tree = ["ls-tree", "-z", "--name-only", "HEAD", "--", path];
        Ok((has_head && listed(&tree, dir, opts)?)
            || listed(&["ls-files", "-z", "--", path], dir, opts)?)
    };
    // Git would commit what a link leads to, and take files it cannot see for deleted. A link or
    // file that git knows as such is left alone, so that a pull can bring the folder back.
    let snippets = missing_or_readable(&dir.join(SNIPPETS));
    if !snippets && known("snippets/")? {
        return Err(SyncError::UnusableSnippets);
    }
    // Stage what is on disk or in the index, so a deleted folder still stages as deletes.
    let mut staged = Vec::new();
    for path in WORKSPACE_PATHS {
        let on_disk = dir.join(path).symlink_metadata().is_ok();
        if on_disk || listed(&["ls-files", "-z", "--", path], dir, opts)? {
            staged.push(path);
        }
    }
    if !staged.is_empty() {
        local(
            &[&["add", "-A", "--"], staged.as_slice()].concat(),
            dir,
            opts,
        )?;
    }
    if snippets {
        stage_snippets(dir, opts)?;
    }
    // Commit only paths the index or HEAD knows: an empty folder matches neither and would
    // fail the pathspec, while a folder removed by hand with `git rm` is known to HEAD alone.
    let mut paths = Vec::new();
    let synced = WORKSPACE_PATHS
        .into_iter()
        .chain(snippets.then_some(SNIPPETS));
    for path in synced {
        if known(path)? {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Ok(false);
    }
    // Exit 1 from a quiet cached diff is the only sign that something is staged.
    let diff = [&["diff", "--cached", "--quiet", "--"], paths.as_slice()].concat();
    let out = run::git(&diff, dir, run::Reach::Local, opts)?;
    match out.status.code() {
        Some(0) => return Ok(false),
        Some(1) => {}
        _ => return Err(failed(&diff, out.stderr)),
    }
    // The pathspec limits the commit to these paths, so a file staged by hand stays staged.
    let commit = [&["commit", "-q", "-m", message, "--"], paths.as_slice()].concat();
    local(&commit, dir, &with_identity(binding, opts)?)?;
    Ok(true)
}

/// Whether nothing is at `path`, or a folder, not a link, whose files can be listed and seen.
fn missing_or_readable(path: &Path) -> bool {
    match path.symlink_metadata() {
        // Listing needs one permission and seeing the files another, which `.` needs too.
        Ok(meta) => {
            meta.is_dir() && path.read_dir().is_ok() && path.join(".").symlink_metadata().is_ok()
        }
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

/// Stages `snippets/`. Named plainly, a folder that `.gitignore` excludes would fail the whole
/// save, so new files are added only when git would take one, and else only tracked ones follow.
fn stage_snippets(dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
    let new = [
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
        "--",
        SNIPPETS,
    ];
    let how = if listed(&new, dir, opts)? {
        "-A"
    } else if listed(&["ls-files", "-z", "--", SNIPPETS], dir, opts)? {
        "-u"
    } else {
        return Ok(());
    };
    local(&["add", how, "--", SNIPPETS], dir, opts)?;
    Ok(())
}

/// Refuse unless `HEAD` is the bound branch and no rebase, merge or cherry-pick is under way.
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
    let states = [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
    ];
    let mut args = vec!["rev-parse"];
    for state in states {
        args.extend(["--git-path", state]);
    }
    let paths = String::from_utf8_lossy(&local(&args, dir, opts)?).into_owned();
    if paths
        .lines()
        .any(|p| dir.join(p).symlink_metadata().is_ok())
    {
        return Err(wrong(None));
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

/// Whether a local git call that must succeed printed anything.
fn listed(args: &[&str], dir: &Path, opts: &GitOptions) -> Result<bool, SyncError> {
    Ok(!local(args, dir, opts)?.is_empty())
}

/// Run a local git call that must succeed and return its stdout.
pub(super) fn local<S: AsRef<std::ffi::OsStr>>(
    args: &[S],
    dir: &Path,
    opts: &GitOptions,
) -> Result<Vec<u8>, SyncError> {
    Ok(run::git_ok(args, dir, run::Reach::Local, opts)?.stdout)
}
