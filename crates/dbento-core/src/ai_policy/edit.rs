//! The one writer of `ai_policy.json`: a single typed change, refused when it would loosen
//! something past what the user was looking at.

use super::{Limit, ReadPolicyError, VERSION, WorkspacePolicy, malformed, parse, read_bytes};
use serde_json::{Map, Value, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// One change to a workspace's AI tuning settings.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyEdit {
    /// Turns tuning on or off.
    Enabled(bool),
    /// Sets a limit's ceiling, clamped as [`WorkspacePolicy::set_ceiling`] does.
    Ceiling(Limit, u64),
    /// Locks or unlocks a limit.
    Locked(Limit, bool),
    /// Voids every value tuned before this Unix millisecond; an earlier one than the file's
    /// changes nothing.
    ResetAt(u64),
}

/// An edit of the policy failed or was refused; the file is unchanged.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum EditPolicyError {
    /// The file on disk is not a policy this build can edit.
    #[error(transparent)]
    Read(#[from] ReadPolicyError),
    /// The edit loosens the policy, and the file is no longer what the user saw.
    #[error("the AI policy changed since it was shown")]
    Changed,
    /// The folder, the temporary file or the rename failed.
    #[error("cannot save the AI policy {}: {source}", path.display())]
    Save {
        /// The policy file being written.
        path: PathBuf,
        /// What went wrong.
        source: std::io::Error,
    },
}

impl PolicyEdit {
    /// Whether the field this edit sets is the same in `a` and `b`.
    fn same_field(self, a: &WorkspacePolicy, b: &WorkspacePolicy) -> bool {
        match self {
            PolicyEdit::Enabled(_) => a.enabled() == b.enabled(),
            PolicyEdit::Ceiling(limit, _) => a.ceiling(limit) == b.ceiling(limit),
            PolicyEdit::Locked(limit, _) => a.locked(limit) == b.locked(limit),
            PolicyEdit::ResetAt(_) => a.reset_at() == b.reset_at(),
        }
    }

    /// Puts this edit's value, as `wanted` holds it, into `file`'s entry for `workspace`, adding
    /// the objects on the way that are missing. `None` when something else stands in their place.
    fn write_leaf(self, file: &mut Value, workspace: &str, wanted: &WorkspacePolicy) -> Option<()> {
        let entry = child(child(file, "workspaces")?, workspace)?;
        let limits = |entry| child(entry, "limits");
        let (parent, leaf, value) = match self {
            PolicyEdit::Enabled(_) => (entry, "enabled", json!(wanted.enabled())),
            PolicyEdit::Ceiling(limit, _) => (
                child(limits(entry)?, limit.policy_key())?,
                "ceiling",
                json!(wanted.ceiling(limit)),
            ),
            PolicyEdit::Locked(limit, _) => (
                child(limits(entry)?, limit.policy_key())?,
                "locked",
                json!(wanted.locked(limit)),
            ),
            PolicyEdit::ResetAt(_) => (entry, "reset_at", json!(wanted.reset_at())),
        };
        parent.as_object_mut()?.insert(leaf.to_owned(), value);
        Some(())
    }
}

// The object at `key` in `parent`, made when missing or null, which read the same.
fn child<'a>(parent: &'a mut Value, key: &str) -> Option<&'a mut Value> {
    let slot = parent.as_object_mut()?.entry(key).or_insert(Value::Null);
    if slot.is_null() {
        *slot = Value::Object(Map::new());
    }
    slot.is_object().then_some(slot)
}

impl WorkspacePolicy {
    /// This entry with `edit` made to it. A reset never moves back.
    pub fn with(&self, edit: PolicyEdit) -> WorkspacePolicy {
        let mut next = self.clone();
        match edit {
            PolicyEdit::Enabled(on) => next.set_enabled(on),
            PolicyEdit::Ceiling(limit, value) => next.set_ceiling(limit, value),
            PolicyEdit::Locked(limit, on) => next.set_locked(limit, on),
            PolicyEdit::ResetAt(at) => next.set_reset_at(at.max(self.reset_at())),
        }
        next
    }

    /// Whether any tuning setting here gives the AI more room than `other` does.
    fn looser_than(&self, other: &WorkspacePolicy) -> bool {
        (self.enabled && !other.enabled)
            || self.reset_at < other.reset_at
            || Limit::ALL.into_iter().any(|limit| {
                self.ceiling(limit) > other.ceiling(limit)
                    || (!self.locked(limit) && other.locked(limit))
            })
    }
}

/// Makes `edit` to the entry for `workspace` in the policy at `path` and returns the entry as
/// saved. Everything else in the file stays as it is, fields this build does not know included.
///
/// `seen` is the entry the user was looking at. An edit that tightens always lands. One that
/// loosens lands only when its field still is what `seen` holds and no other field is looser
/// than in `seen`, or it is [`EditPolicyError::Changed`]. An edit to what the file already says
/// writes nothing.
///
/// The caller holds the lock that keeps other writers out from before this call until after it.
/// Only the user's own action in the app may lead here, never an AI's request.
pub fn edit_ai_policy(
    path: &Path,
    workspace: &Path,
    seen: &WorkspacePolicy,
    edit: PolicyEdit,
) -> Result<WorkspacePolicy, EditPolicyError> {
    let bytes = read_bytes(path)?;
    let now = match &bytes {
        Some(bytes) => parse(path, bytes)?.workspace(workspace),
        None => WorkspacePolicy::default(),
    };
    let wanted = now.with(edit);
    if wanted == now {
        return Ok(now);
    }
    if wanted.looser_than(&now) && (!edit.same_field(&now, seen) || now.looser_than(seen)) {
        return Err(EditPolicyError::Changed);
    }
    let mut file = match &bytes {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|e| malformed(path, &e))?,
        None => json!({"v": VERSION}),
    };
    edit.write_leaf(&mut file, &workspace.to_string_lossy(), &wanted)
        .ok_or_else(|| malformed(path, &"a list stands where an object belongs"))?;
    let save = |source: std::io::Error| EditPolicyError::Save {
        path: path.to_path_buf(),
        source,
    };
    let text = serde_json::to_vec_pretty(&file).map_err(|e| save(e.into()))?;
    // A file the reader refuses would turn every workspace off, so it is never written.
    let saved = parse(path, &text)?.workspace(workspace);
    replace(path, &text).map_err(save)?;
    Ok(saved)
}

// Writes `text` over the file at `path` through a synced temporary file in its folder, which is
// made when missing.
fn replace(path: &Path, text: &[u8]) -> std::io::Result<()> {
    let folder = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(folder)?;
    let mut tmp = tempfile::NamedTempFile::new_in(folder)?;
    tmp.write_all(text)?;
    tmp.as_file().sync_all()?;
    // Not `persist`: on Windows that cannot replace a file an MCP server has open, and std's
    // rename can.
    let (file, made) = tmp.keep().map_err(|e| e.error)?;
    drop(file);
    std::fs::rename(&made, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&made);
    })
}
