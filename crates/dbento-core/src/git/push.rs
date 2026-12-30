//! Sending the bound branch to `origin`, folding unpushed saves into one commit first, and the
//! counters a sync reads to decide whether a push is due.

use std::collections::BTreeSet;
use std::path::Path;

use super::commit::{ensure_on_branch, failed, local, with_identity};
use super::land::undo_landing;
use super::private::moved;
use super::shape::paths;
use super::{GitError, GitOptions, Refusal, SAVE_MESSAGE, SyncError, parse_refusal, run};
use crate::team::Binding;

/// How the server answered a push.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushOutcome {
    /// The server's branch now holds the local branch.
    Pushed,
    /// The server's branch has commits the local branch lacks; pull and try again.
    NonFastForward,
    /// The server's hook refused the push.
    Refused(Refusal),
}

/// Push the bound branch to the same branch on `origin`, never forced. A rejected update is an
/// outcome, not an error; anything else git fails on is `Git`.
pub fn push(binding: &Binding, opts: &GitOptions) -> Result<PushOutcome, SyncError> {
    ensure_on_branch(binding, opts)?;
    let branch = format!("refs/heads/{}", binding.branch);
    send(binding, &rev(&binding.dir, &branch, opts)?, opts)
}

/// Push commit `id` to the bound branch on `origin`, wherever the local branch is by now.
pub(crate) fn send(
    binding: &Binding,
    id: &str,
    opts: &GitOptions,
) -> Result<PushOutcome, SyncError> {
    let refspec = format!("{id}:refs/heads/{}", binding.branch);
    // Nobody is there to sign it, and the server need not know the user's push options.
    let args = [
        "-c",
        "push.pushOption=",
        "push",
        "--porcelain",
        "--no-signed",
        "--no-recurse-submodules",
        "--no-follow-tags",
        "--",
        "origin",
        refspec.as_str(),
    ];
    let out = run::git(&args, &binding.dir, run::Reach::Network, opts)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match porcelain_ref(&stdout) {
        Some((' ' | '*' | '=', _)) if out.status.success() => Ok(PushOutcome::Pushed),
        Some(('!', summary)) if summary.starts_with("[rejected]") => {
            Ok(PushOutcome::NonFastForward)
        }
        // A hook that printed no Potluck lines still refused; git's reason stands in for them.
        Some(('!', summary)) if summary.starts_with("[remote rejected]") => {
            let refusal = parse_refusal(&out.stderr).unwrap_or_else(|| Refusal {
                findings: Vec::new(),
                more: 0,
                other: vec![rejection_reason(summary).to_owned()],
            });
            Ok(PushOutcome::Refused(refusal))
        }
        _ => Err(failed(&args, out.stderr)),
    }
}

/// How often a squash starts over because another program moved a branch meanwhile.
const SQUASH_TRIES: u32 = 4;

/// The commits a pull went by, each by id: another program may move any ref at any time, so the
/// steps after the pull take them from here.
pub(crate) struct Tips {
    /// What both sides had, as one commit.
    pub(super) base: String,
    /// The branch's tip before the pull.
    pub(super) mine: String,
    /// The server's tip.
    pub(super) onto: String,
    /// The branch's tip after the pull.
    pub(super) tip: String,
}

/// With more than one unpushed commit, replace them with one `SAVE_MESSAGE` commit of the same
/// tree on `origin/<branch>`, so blobs only the dropped commits held are never pushed. The index
/// is left alone. Returns whether the branch moved; commits that cancel out leave it at
/// `origin/<branch>`. Whatever another program commits or fetches meanwhile is kept, and after an
/// error the branch holds everything it did.
pub fn squash_unpushed(binding: &Binding, opts: &GitOptions) -> Result<bool, SyncError> {
    let dir = binding.dir.as_path();
    for _ in 0..SQUASH_TRIES {
        let tip = rev(dir, &format!("refs/heads/{}", binding.branch), opts)?;
        let onto = rev(
            dir,
            &format!("refs/remotes/origin/{}", binding.branch),
            opts,
        )?;
        let tips = Tips {
            base: onto.clone(),
            mine: tip.clone(),
            onto,
            tip,
        };
        match squash(binding, &tips, opts) {
            Err(SyncError::Moving) => {}
            done => return Ok(done?.moved),
        }
    }
    Err(SyncError::Moving)
}

/// What [`squash`] did.
pub(crate) struct Squashed {
    /// The one commit to push, `None` when there is nothing to.
    pub(crate) send: Option<String>,
    moved: bool,
}

/// Makes all commits the branch has beyond `tips.onto` one commit on it, as [`squash_unpushed`]
/// says. The branch is left alone after `WouldUndo`, when that commit would take something of the
/// team's away, and after `Moving` or `Diverged`, when another program moved a branch: pull again.
pub(crate) fn squash(
    binding: &Binding,
    tips: &Tips,
    opts: &GitOptions,
) -> Result<Squashed, SyncError> {
    let dir = binding.dir.as_path();
    ensure_on_branch(binding, opts)?;
    // A landing is told from its commit, which this may take off the branch.
    undo_landing(dir, opts)?;
    let branch = format!("refs/heads/{}", binding.branch);
    let remote = format!("refs/remotes/origin/{}", binding.branch);
    let old = rev(dir, &branch, opts)?;
    let Some(new) = squashed(binding, &old, &tips.onto, opts)? else {
        return Ok(Squashed {
            send: None,
            moved: false,
        });
    };
    let send = (new != tips.onto).then(|| new.clone());
    if send.is_some() {
        undoes_nothing(dir, tips, &old, &new, opts)?;
    }
    if new == old {
        return Ok(Squashed { send, moved: false });
    }
    // Commits pushed by hand meanwhile must not be joined into a second copy of themselves, and a
    // rebase begun by hand holds the branch.
    ensure_on_branch(binding, opts)?;
    if rev(dir, &remote, opts)? != tips.onto {
        return Err(SyncError::Moving);
    }
    // Git moves the branch only while it is still at `old`.
    let why = "dbento: join unsent saves";
    match local(&["update-ref", "-m", why, &branch, &new, &old], dir, opts) {
        Ok(_) => {
            // The commit judged last may be one of those that leave the branch, and git clears such
            // a commit away in time.
            moved(dir, &old, &new, opts);
            Ok(Squashed { send, moved: true })
        }
        Err(e @ SyncError::Git(GitError::Failed { .. })) => {
            if [old, new].contains(&rev(dir, &branch, opts)?) {
                Err(e)
            } else {
                Err(SyncError::Moving)
            }
        }
        Err(e) => Err(e),
    }
}

/// The commit that stands for all commits of `old` that `onto` lacks: the only one itself, and
/// `onto` when they cancel out; `None` when there is none. Moves nothing.
fn squashed(
    binding: &Binding,
    old: &str,
    onto: &str,
    opts: &GitOptions,
) -> Result<Option<String>, SyncError> {
    let dir = binding.dir.as_path();
    match count(dir, &format!("{onto}..{old}"), opts)? {
        0 => return Ok(None),
        1 => return Ok(Some(old.to_owned())),
        _ => {}
    }
    let ancestor = ["merge-base", "--is-ancestor", onto, old];
    let out = run::git(&ancestor, dir, run::Reach::Local, opts)?;
    match out.status.code() {
        Some(0) => {}
        Some(1) => {
            return Err(SyncError::Diverged {
                branch: binding.branch.clone(),
            });
        }
        _ => return Err(failed(&ancestor, out.stderr)),
    }
    // Build the squash from the saved tree rather than the index, so anything staged by hand
    // stays staged and out of the commit.
    let tree = rev(dir, &format!("{old}^{{tree}}"), opts)?;
    if tree == rev(dir, &format!("{onto}^{{tree}}"), opts)? {
        return Ok(Some(onto.to_owned()));
    }
    let commit = ["commit-tree", &tree, "-p", onto, "-m", SAVE_MESSAGE];
    let made = local(&commit, dir, &with_identity(binding, opts)?)?;
    Ok(Some(String::from_utf8_lossy(&made).trim().to_owned()))
}

/// Fails with `WouldUndo` unless commit `new`, made from the branch at `old`, stands on the
/// server's tip and lacks no file of that but those I deleted myself: before the pull, or on the
/// branch since. The last look before the team gets it, for deletes only: a file that is there but
/// lost an edit of the team's passes.
pub(super) fn undoes_nothing(
    dir: &Path,
    tips: &Tips,
    old: &str,
    new: &str,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let parents = local(&["rev-parse", &format!("{new}^@")], dir, opts)?;
    let on_top = String::from_utf8_lossy(&parents)
        .lines()
        .any(|parent| parent == tips.onto);
    let mut gone = deleted(dir, &tips.onto, new, opts)?;
    if !gone.is_empty() {
        for (from, to) in [(&*tips.base, &*tips.mine), (&*tips.tip, old)] {
            for path in deleted(dir, from, to, opts)? {
                gone.remove(&path);
            }
        }
    }
    if on_top && gone.is_empty() {
        return Ok(());
    }
    let paths = gone.iter().map(|p| String::from_utf8_lossy(p).into_owned());
    Err(SyncError::WouldUndo {
        paths: paths.collect(),
    })
}

/// The paths commit `from` has and commit `to` does not.
fn deleted(
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<BTreeSet<Vec<u8>>, SyncError> {
    let diff = [
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "--diff-filter=D",
        from,
        to,
    ];
    let out = local(&diff, dir, opts)?;
    Ok(paths(&out).map(<[u8]>::to_vec).collect())
}

/// The full id `spec` names; it must name something.
fn rev(dir: &Path, spec: &str, opts: &GitOptions) -> Result<String, SyncError> {
    let out = local(&["rev-parse", "--verify", "-q", spec], dir, opts)?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// How many commits of the bound branch `origin/<branch>` lacks, as the last fetch left it.
pub fn unpushed(binding: &Binding, opts: &GitOptions) -> Result<u32, SyncError> {
    let range = format!("refs/remotes/origin/{0}..refs/heads/{0}", binding.branch);
    count(&binding.dir, &range, opts)
}

/// How many commits `range` holds.
fn count(dir: &Path, range: &str, opts: &GitOptions) -> Result<u32, SyncError> {
    let out = local(&["rev-list", "--count", range], dir, opts)?;
    let text = String::from_utf8_lossy(&out);
    text.trim()
        .parse()
        .map_err(|_| GitError::Unexpected(format!("rev-list count: {}", text.trim())).into())
}

/// The server's tip of the bound branch, read with `ls-remote`; `None` when it has none.
pub fn remote_tip(binding: &Binding, opts: &GitOptions) -> Result<Option<String>, SyncError> {
    let full = format!("refs/heads/{}", binding.branch);
    let args = ["ls-remote", "--heads", "--", "origin", full.as_str()];
    let out = run::git_ok(&args, &binding.dir, run::Reach::Network, opts)?;
    // The pattern matches by suffix, so only the line naming exactly the bound ref counts.
    Ok(String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
        let (oid, name) = l.split_once('\t')?;
        (name == full).then(|| oid.to_owned())
    }))
}

/// The flag and summary of the one ref line in `push --porcelain` output: the line whose second
/// byte is a tab. The `To` and `Done` lines are skipped.
fn porcelain_ref(stdout: &str) -> Option<(char, &str)> {
    let line = stdout
        .lines()
        .find(|l| l.as_bytes().get(1) == Some(&b'\t'))?;
    let flag = line.chars().next()?;
    let summary = line.splitn(3, '\t').nth(2)?;
    Some((flag, summary.trim()))
}

/// The parenthesized reason after a rejection's status, such as `pre-receive hook declined` in
/// `[remote rejected] (pre-receive hook declined)`; the whole summary when there is none.
fn rejection_reason(summary: &str) -> &str {
    // The reason may hold parentheses itself, so read from the first `(` after the bracketed
    // status to the final `)`.
    let after = summary.find(']').map_or(0, |close| close + 1);
    let Some(open) = summary[after..].find('(') else {
        return summary;
    };
    let inner = &summary[after + open + 1..];
    inner.strip_suffix(')').unwrap_or(inner)
}
