//! Files of the user's own that stand where the team has some, looked for once git refused.

use std::path::Path;

use super::commit::local;
use super::shape::paths;
use super::{GitError, GitOptions, SyncError};

/// How many paths a message names before it counts the rest.
const NAMED: usize = 3;

/// `e` as `InTheWay` when git refused to go from `from` to `to` and files of the user's own
/// stand where `to` has some; any other error as it is.
pub(crate) fn explained(
    e: SyncError,
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> SyncError {
    if !matches!(e, SyncError::Git(GitError::Failed { .. })) {
        return e;
    }
    match in_the_way(dir, from, to, opts) {
        Ok(paths) if !paths.is_empty() => SyncError::InTheWay { paths },
        _ => e,
    }
}

/// The files git does not hold, ignored ones too, that stand where going from commit `from` to
/// `to` writes one, sorted.
fn in_the_way(
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<Vec<String>, SyncError> {
    let text = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    let incoming = [
        "diff",
        "--name-only",
        "--no-renames",
        "--diff-filter=d",
        "-z",
        from,
        to,
    ];
    let incoming = local(&incoming, dir, opts)?;
    let incoming: Vec<String> = paths(&incoming).map(text).collect();
    let own = local(&["ls-files", "-z", "--others"], dir, opts)?;
    let mut blocked: Vec<String> = paths(&own)
        // A repository inside the workspace is listed as a folder.
        .map(|p| text(p.strip_suffix(b"/").unwrap_or(p)))
        .filter(|mine| incoming.iter().any(|theirs| clashes(mine, theirs)))
        .collect();
    blocked.sort();
    Ok(blocked)
}

/// Whether two paths stand on the same spot: equal, or one is a directory holding the other,
/// as a local file `x` does against an incoming `x/y`.
pub(crate) fn clashes(a: &str, b: &str) -> bool {
    let under = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    a == b || under(a, b) || under(b, a)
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
