//! The AI tuning policy: per workspace, whether an AI may tune its own MCP query limits, how far
//! it may loosen each one and which are locked. The app writes `ai_policy.json`; the MCP server
//! reads it fresh per call and treats any file it cannot trust as "tuning off".

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod edit;
pub use edit::{EditPolicyError, PolicyEdit, edit_ai_policy};
#[cfg(test)]
mod edit_tests;
mod export;
pub use export::*;
#[cfg(test)]
mod export_tests;
#[cfg(test)]
mod read_tests;
mod tuning_log;
pub use tuning_log::*;
#[cfg(test)]
mod tuning_log_tests;

/// Rows a query returns when the AI names no row limit.
pub const DEFAULT_ROWS: u64 = 100;
/// The most rows one query may return untuned.
pub const MAX_ROWS: u64 = 1000;
/// The result size, in bytes, past which collection stops untuned.
pub const BYTE_BUDGET: u64 = 64 << 10;
/// The bytes of one cell shown untuned before it is cut.
pub const CELL_CUT: u64 = 4 << 10;
/// The most rows any ceiling allows, for both row limits. The hard maxima keep a worst-case
/// result within about ten times a typical MCP client's default output cap.
pub const HARD_MAX_ROWS: u64 = 5000;
/// The largest byte budget any ceiling allows.
pub const HARD_MAX_BYTE_BUDGET: u64 = 128 << 10;
/// The largest cell cut any ceiling allows.
pub const HARD_MAX_CELL_CUT: u64 = 64 << 10;
/// The fewest rows an AI may ask for.
pub const MIN_ROWS: u64 = 1;
/// The smallest byte budget an AI may set.
pub const MIN_BYTE_BUDGET: u64 = 1 << 10;
/// The smallest cell cut an AI may set.
pub const MIN_CELL_CUT: u64 = 256;
/// The shortest statement timeout an AI may set.
pub const MIN_TIMEOUT: Duration = Duration::from_millis(100);

/// The only file version this build reads and writes.
const VERSION: u64 = 1;
/// A policy file larger than this is not read at all.
const MAX_FILE_BYTES: u64 = 1 << 20;

/// A limit an AI may tune.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Limit {
    /// Rows returned when a query names no row limit.
    DefaultRows,
    /// The most rows a query may return.
    MaxRows,
    /// The result size past which collection stops.
    ByteBudget,
    /// The bytes of one cell shown before it is cut.
    CellCut,
    /// The statement timeout; it may only be tightened, so it has no ceiling.
    Timeout,
}

impl Limit {
    /// Every limit, in declaration order.
    pub const ALL: [Limit; 5] = [
        Limit::DefaultRows,
        Limit::MaxRows,
        Limit::ByteBudget,
        Limit::CellCut,
        Limit::Timeout,
    ];

    /// The limit's key in `ai_policy.json`.
    pub fn policy_key(self) -> &'static str {
        match self {
            Limit::DefaultRows => "default_rows",
            Limit::MaxRows => "max_rows",
            Limit::ByteBudget => "byte_budget",
            Limit::CellCut => "cell_cut",
            Limit::Timeout => "timeout",
        }
    }

    /// The limit's field name in an MCP request, which carries the timeout in milliseconds.
    pub fn request_key(self) -> &'static str {
        match self {
            Limit::Timeout => "timeout_ms",
            Limit::DefaultRows | Limit::MaxRows | Limit::ByteBudget | Limit::CellCut => {
                self.policy_key()
            }
        }
    }

    /// The untuned value; `None` for the timeout, which comes from the connection.
    pub fn default_value(self) -> Option<u64> {
        match self {
            Limit::DefaultRows => Some(DEFAULT_ROWS),
            Limit::MaxRows => Some(MAX_ROWS),
            Limit::ByteBudget => Some(BYTE_BUDGET),
            Limit::CellCut => Some(CELL_CUT),
            Limit::Timeout => None,
        }
    }

    /// The value no ceiling may exceed; `None` for the timeout.
    pub fn hard_max(self) -> Option<u64> {
        match self {
            Limit::DefaultRows | Limit::MaxRows => Some(HARD_MAX_ROWS),
            Limit::ByteBudget => Some(HARD_MAX_BYTE_BUDGET),
            Limit::CellCut => Some(HARD_MAX_CELL_CUT),
            Limit::Timeout => None,
        }
    }

    /// The smallest value an AI may set; the timeout's is in milliseconds.
    pub fn floor(self) -> u64 {
        match self {
            Limit::DefaultRows | Limit::MaxRows => MIN_ROWS,
            Limit::ByteBudget => MIN_BYTE_BUDGET,
            Limit::CellCut => MIN_CELL_CUT,
            Limit::Timeout => u64::try_from(MIN_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
        }
    }

    /// The limit's position in [`Limit::ALL`]; the four with a ceiling come first.
    fn slot(self) -> usize {
        match self {
            Limit::DefaultRows => 0,
            Limit::MaxRows => 1,
            Limit::ByteBudget => 2,
            Limit::CellCut => 3,
            Limit::Timeout => 4,
        }
    }

    /// `value` moved into [today's value, hard maximum]; `None` for the timeout.
    fn clamp_ceiling(self, value: u64) -> Option<u64> {
        Some(value.clamp(self.default_value()?, self.hard_max()?))
    }
}

/// One workspace's AI tuning settings. The default is off, with today's values as ceilings
/// and nothing locked.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePolicy {
    enabled: bool,
    reset_at: u64,
    /// Indexed by [`Limit::slot`]; the timeout has no entry.
    ceilings: [u64; 4],
    locked: [bool; 5],
    /// The `export` section exactly as the file held it, written back unchanged on save.
    export_raw: Option<serde_json::Value>,
    export: ExportPolicy,
}

impl Default for WorkspacePolicy {
    fn default() -> WorkspacePolicy {
        WorkspacePolicy {
            enabled: false,
            reset_at: 0,
            ceilings: [DEFAULT_ROWS, MAX_ROWS, BYTE_BUDGET, CELL_CUT],
            locked: [false; 5],
            export_raw: None,
            export: ExportPolicy::default(),
        }
    }
}

impl WorkspacePolicy {
    /// Whether the user lets the AI tune limits in this workspace.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Turns tuning on or off.
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
    }

    /// Unix milliseconds before which every tuned value is void.
    pub fn reset_at(&self) -> u64 {
        self.reset_at
    }

    /// Voids every value tuned before `unix_ms`.
    pub fn set_reset_at(&mut self, unix_ms: u64) {
        self.reset_at = unix_ms;
    }

    /// How far the AI may loosen `limit`; `None` for the timeout.
    pub fn ceiling(&self, limit: Limit) -> Option<u64> {
        self.ceilings.get(limit.slot()).copied()
    }

    /// Sets `limit`'s ceiling, clamped into [today's value, hard maximum]; the timeout has none.
    pub fn set_ceiling(&mut self, limit: Limit, value: u64) {
        if let (Some(value), Some(slot)) = (
            limit.clamp_ceiling(value),
            self.ceilings.get_mut(limit.slot()),
        ) {
            *slot = value;
        }
    }

    /// Whether the AI may not change `limit` at all.
    pub fn locked(&self, limit: Limit) -> bool {
        self.locked.get(limit.slot()).copied().unwrap_or(false)
    }

    /// Locks or unlocks `limit`.
    pub fn set_locked(&mut self, limit: Limit, locked: bool) {
        if let Some(slot) = self.locked.get_mut(limit.slot()) {
            *slot = locked;
        }
    }

    /// The workspace's export settings; nothing here changes them, only the user's file does.
    pub fn export(&self) -> &ExportPolicy {
        &self.export
    }
}

/// Every workspace's AI tuning settings, as `ai_policy.json` holds them.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AiTuningPolicy {
    /// Keyed by the canonical workspace folder, as text.
    workspaces: BTreeMap<String, WorkspacePolicy>,
}

/// Saving the policy failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum SavePolicyError {
    /// The folder, the temporary file or the rename failed.
    #[error("cannot save the AI policy {}: {source}", path.display())]
    Io {
        /// The policy file being written.
        path: PathBuf,
        /// What went wrong.
        source: std::io::Error,
    },
}

/// Reading the policy strictly failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ReadPolicyError {
    /// Opening or reading the file failed for a reason other than its absence.
    #[error("cannot read the AI policy {}: {source}", path.display())]
    Io {
        /// The policy file being read.
        path: PathBuf,
        /// What went wrong.
        source: std::io::Error,
    },
    /// The path names something other than a regular file, such as a folder or a FIFO.
    #[error("the AI policy {} is not a regular file", path.display())]
    NotAFile {
        /// The policy file being read.
        path: PathBuf,
    },
    /// The file is larger than any policy this build writes.
    #[error("the AI policy {} is too large to read", path.display())]
    TooLarge {
        /// The policy file being read.
        path: PathBuf,
    },
    /// The file is not JSON, lacks its version, or holds a field of the wrong type.
    #[error("the AI policy {} is malformed: {message}", path.display())]
    Malformed {
        /// The policy file being read.
        path: PathBuf,
        /// The parser's description of the problem.
        message: String,
    },
    /// The file is a version this build does not read.
    #[error("the AI policy {} is version {found}, not {VERSION}", path.display())]
    Version {
        /// The policy file being read.
        path: PathBuf,
        /// The version the file declares.
        found: u64,
    },
}

impl AiTuningPolicy {
    /// Reads the policy at `path`, following a symlink. A missing file is the empty policy;
    /// any other file that is not a usable version 1 policy is an error. Unknown fields are
    /// ignored.
    pub fn read(path: &Path) -> Result<AiTuningPolicy, ReadPolicyError> {
        match read_bytes(path)? {
            Some(bytes) => parse(path, &bytes),
            None => Ok(AiTuningPolicy::default()),
        }
    }

    /// Reads the policy at `path`. A missing, unreadable, oversized, malformed or other-version
    /// file is the empty policy, so every workspace is off; unknown fields are ignored.
    pub fn load(path: &Path) -> AiTuningPolicy {
        AiTuningPolicy::read(path).unwrap_or_default()
    }

    /// The settings for the workspace at `dir` (callers pass the canonical path).
    pub fn workspace(&self, dir: &Path) -> WorkspacePolicy {
        self.workspaces
            .get(dir.to_string_lossy().as_ref())
            .cloned()
            .unwrap_or_default()
    }

    /// Replaces the settings for the workspace at `dir`.
    pub fn set_workspace(&mut self, dir: &Path, policy: WorkspacePolicy) {
        self.workspaces
            .insert(dir.to_string_lossy().into_owned(), policy);
    }

    /// Writes the policy to `path` through a synced temporary file in its folder, renamed over
    /// it, creating the folder first when needed.
    pub fn save(&self, path: &Path) -> Result<(), SavePolicyError> {
        let io = |source: std::io::Error| SavePolicyError::Io {
            path: path.to_path_buf(),
            source,
        };
        let folder = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(folder).map_err(io)?;
        let text = serde_json::to_vec_pretty(&self.to_raw()).map_err(|e| io(e.into()))?;
        let mut tmp = tempfile::NamedTempFile::new_in(folder).map_err(io)?;
        tmp.write_all(&text).map_err(io)?;
        tmp.as_file().sync_all().map_err(io)?;
        tmp.persist(path).map_err(|e| io(e.error))?;
        Ok(())
    }

    fn to_raw(&self) -> RawFile {
        let workspaces = self
            .workspaces
            .iter()
            .map(|(dir, w)| (dir.clone(), RawWorkspace::from(w)))
            .collect();
        RawFile {
            v: VERSION,
            workspaces,
        }
    }
}

/// The bytes of the policy at `path`, cut just past the most a policy may hold; `None` when
/// there is no file.
fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, ReadPolicyError> {
    let io = |source: std::io::Error| ReadPolicyError::Io {
        path: path.to_path_buf(),
        source,
    };
    let file = match open_no_block(path, true) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            return Err(ReadPolicyError::NotAFile {
                path: path.to_path_buf(),
            });
        }
        Err(e) => return Err(io(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    Ok(Some(bytes))
}

/// The policy `bytes` hold; `path` only names the file in an error.
fn parse(path: &Path, bytes: &[u8]) -> Result<AiTuningPolicy, ReadPolicyError> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ReadPolicyError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    let raw: RawFile = serde_json::from_slice(bytes).map_err(|e| malformed(path, &e))?;
    if raw.v != VERSION {
        return Err(ReadPolicyError::Version {
            path: path.to_path_buf(),
            found: raw.v,
        });
    }
    Ok(AiTuningPolicy {
        workspaces: raw
            .workspaces
            .into_iter()
            .map(|(dir, w)| (dir, WorkspacePolicy::from(w)))
            .collect(),
    })
}

fn malformed(path: &Path, why: &dyn std::fmt::Display) -> ReadPolicyError {
    ReadPolicyError::Malformed {
        path: path.to_path_buf(),
        message: why.to_string(),
    }
}

/// Opens `path` read-only, `None` when it does not exist. A handle that is not a regular file
/// is an `InvalidInput` error. O_NONBLOCK keeps a FIFO from stalling the open before that check
/// rejects it; `follow: false` also refuses a symlink.
pub(crate) fn open_no_block(path: &Path, follow: bool) -> std::io::Result<Option<std::fs::File>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
        options.custom_flags(libc::O_NONBLOCK | nofollow);
    }
    let not_a_file = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // Windows refuses to open a folder at all, so classify it before reporting the error.
        #[cfg(not(unix))]
        Err(_) if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) => {
            let _ = follow;
            return Err(not_a_file());
        }
        Err(e) => return Err(e),
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(not_a_file());
    }
    Ok(Some(file))
}

// The file's shape. Every field but `v` may be missing, and unknown fields are ignored, so a
// newer app's additions never switch an older reader off.

#[derive(Serialize, Deserialize)]
struct RawFile {
    v: u64,
    #[serde(default)]
    workspaces: BTreeMap<String, RawWorkspace>,
}

#[derive(Serialize, Deserialize)]
struct RawWorkspace {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    reset_at: u64,
    #[serde(default)]
    limits: RawLimits,
    // Kept raw so a malformed section only turns export off, never the whole workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    export: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Default)]
struct RawLimits {
    default_rows: Option<RawLimit>,
    max_rows: Option<RawLimit>,
    byte_budget: Option<RawLimit>,
    cell_cut: Option<RawLimit>,
    timeout: Option<RawLimit>,
}

impl RawLimits {
    fn entry(&mut self, limit: Limit) -> &mut Option<RawLimit> {
        match limit {
            Limit::DefaultRows => &mut self.default_rows,
            Limit::MaxRows => &mut self.max_rows,
            Limit::ByteBudget => &mut self.byte_budget,
            Limit::CellCut => &mut self.cell_cut,
            Limit::Timeout => &mut self.timeout,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RawLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ceiling: Option<u64>,
    #[serde(default)]
    locked: bool,
}

impl From<RawWorkspace> for WorkspacePolicy {
    fn from(mut raw: RawWorkspace) -> WorkspacePolicy {
        let mut w = WorkspacePolicy {
            enabled: raw.enabled,
            reset_at: raw.reset_at,
            export: raw
                .export
                .as_ref()
                .map(ExportPolicy::parse)
                .unwrap_or_default(),
            export_raw: raw.export.take(),
            ..WorkspacePolicy::default()
        };
        for limit in Limit::ALL {
            if let Some(entry) = raw.limits.entry(limit).take() {
                if let Some(ceiling) = entry.ceiling {
                    w.set_ceiling(limit, ceiling);
                }
                w.set_locked(limit, entry.locked);
            }
        }
        w
    }
}

impl From<&WorkspacePolicy> for RawWorkspace {
    fn from(w: &WorkspacePolicy) -> RawWorkspace {
        let mut limits = RawLimits::default();
        for limit in Limit::ALL {
            *limits.entry(limit) = Some(RawLimit {
                ceiling: w.ceiling(limit),
                locked: w.locked(limit),
            });
        }
        RawWorkspace {
            enabled: w.enabled,
            reset_at: w.reset_at,
            limits,
            export: w.export_raw.clone(),
        }
    }
}

/// How a tuning attempt ended.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditOutcome {
    /// The change took effect.
    Applied,
    /// The change was refused with this error code.
    Refused {
        /// The refusal's error code, as the AI saw it.
        code: String,
    },
}

/// One tuning attempt, as `ai_tuning.jsonl` records it.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct TuningAudit {
    /// Unix milliseconds of the attempt.
    pub at_ms: u64,
    /// The workspace the attempt was made in.
    pub workspace: PathBuf,
    /// The connection it targeted; `None` for a session-wide change.
    pub connection: Option<String>,
    /// The limits and values asked for; the timeout in milliseconds.
    pub requested: Vec<(Limit, u64)>,
    /// Whether it took effect.
    pub outcome: AuditOutcome,
}

impl TuningAudit {
    /// An entry for one attempt.
    pub fn new(
        at_ms: u64,
        workspace: &Path,
        connection: Option<&str>,
        requested: Vec<(Limit, u64)>,
        outcome: AuditOutcome,
    ) -> TuningAudit {
        TuningAudit {
            at_ms,
            workspace: workspace.to_path_buf(),
            connection: connection.map(str::to_owned),
            requested,
            outcome,
        }
    }

    /// The entry as one JSON line, newline included.
    fn to_line(&self) -> String {
        let requested: serde_json::Map<String, serde_json::Value> = self
            .requested
            .iter()
            .map(|(limit, value)| (limit.request_key().to_owned(), (*value).into()))
            .collect();
        let (outcome, code) = match &self.outcome {
            AuditOutcome::Applied => ("applied", None),
            AuditOutcome::Refused { code } => ("refused", Some(code.as_str())),
        };
        let mut line = serde_json::json!({
            "at": self.at_ms,
            "workspace": self.workspace.to_string_lossy(),
            "connection": self.connection,
            "requested": requested,
            "outcome": outcome,
            "code": code,
        })
        .to_string();
        line.push('\n');
        line
    }
}

/// Appending to the tuning audit failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum AppendAuditError {
    /// The folder or the file could not be made, opened or written.
    #[error("cannot write the AI tuning audit {}: {source}", path.display())]
    Io {
        /// The audit log being written.
        path: PathBuf,
        /// What went wrong.
        source: std::io::Error,
    },
}

/// Appends one line to the audit log at `path`, creating its folder first when needed.
pub fn append_tuning_audit(path: &Path, entry: &TuningAudit) -> Result<(), AppendAuditError> {
    let io = |source: std::io::Error| AppendAuditError::Io {
        path: path.to_path_buf(),
        source,
    };
    if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(folder).map_err(io)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    // One write of the whole line in append mode keeps lines whole when two servers interleave.
    options
        .open(path)
        .and_then(|mut file| file.write_all(entry.to_line().as_bytes()))
        .map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StatePaths;
    use serde_json::json;
    use std::path::Path;

    const WS: &str = "/work/shop";

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("write policy");
        path
    }

    #[test]
    fn the_state_paths_name_the_policy_and_the_audit_log() {
        let p = StatePaths::in_dir(Path::new("/s"));
        assert_eq!(p.ai_policy, Path::new("/s/ai_policy.json"));
        assert_eq!(p.ai_tuning, Path::new("/s/ai_tuning.jsonl"));
    }

    #[test]
    fn each_limit_has_its_keys_default_floor_and_hard_maximum() {
        assert_eq!(
            Limit::ALL.map(Limit::policy_key),
            [
                "default_rows",
                "max_rows",
                "byte_budget",
                "cell_cut",
                "timeout"
            ]
        );
        assert_eq!(Limit::Timeout.request_key(), "timeout_ms");
        assert_eq!(Limit::MaxRows.request_key(), "max_rows");
        assert_eq!(Limit::ALL.map(Limit::floor), [1, 1, 1024, 256, 100]);
        assert_eq!(
            Limit::ALL.map(Limit::default_value),
            [Some(100), Some(1000), Some(65_536), Some(4096), None]
        );
        for limit in [
            Limit::DefaultRows,
            Limit::MaxRows,
            Limit::ByteBudget,
            Limit::CellCut,
        ] {
            let (default, max) = (limit.default_value().unwrap(), limit.hard_max().unwrap());
            assert!(
                max >= 2 * default,
                "{limit:?}: {max} is under twice {default}"
            );
        }
        assert_eq!(Limit::Timeout.hard_max(), None);
        assert_eq!(MIN_TIMEOUT, Duration::from_millis(100));
    }

    #[test]
    fn an_absent_workspace_is_off_with_todays_ceilings_and_nothing_locked() {
        let w = AiTuningPolicy::default().workspace(Path::new(WS));
        assert!(!w.enabled());
        assert_eq!(w.reset_at(), 0);
        assert_eq!(
            Limit::ALL.map(|l| w.ceiling(l)),
            [
                Some(DEFAULT_ROWS),
                Some(MAX_ROWS),
                Some(BYTE_BUDGET),
                Some(CELL_CUT),
                None
            ]
        );
        for limit in Limit::ALL {
            assert!(!w.locked(limit), "{limit:?}");
        }
        assert_eq!(w, WorkspacePolicy::default());
    }

    #[test]
    fn a_v1_file_reads_its_workspace_and_ignores_unknown_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = json!({"v": 1, "future": true, "workspaces": {WS: {
            "enabled": true, "reset_at": 1_700_000_000_000_u64, "note": "x",
            "limits": {
                "max_rows": {"ceiling": 1500, "locked": false, "why": "y"},
                "cell_cut": {"locked": true},
                "timeout": {"locked": true}}}}})
        .to_string();
        let path = write(dir.path(), "ai_policy.json", &text);
        let policy = AiTuningPolicy::load(&path);
        let w = policy.workspace(Path::new(WS));
        assert!(w.enabled());
        assert_eq!(w.reset_at(), 1_700_000_000_000);
        assert_eq!(w.ceiling(Limit::MaxRows), Some(1500));
        assert_eq!(
            w.ceiling(Limit::DefaultRows),
            Some(DEFAULT_ROWS),
            "a missing entry"
        );
        assert_eq!(
            w.ceiling(Limit::CellCut),
            Some(CELL_CUT),
            "a missing ceiling"
        );
        assert!(w.locked(Limit::CellCut) && w.locked(Limit::Timeout));
        assert!(!w.locked(Limit::MaxRows));
        assert!(
            !policy.workspace(Path::new("/elsewhere")).enabled(),
            "another workspace is off"
        );
    }

    #[test]
    fn ceilings_clamp_into_todays_value_and_the_hard_maximum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = json!({"v": 1, "workspaces": {WS: {"enabled": true, "limits": {
            "max_rows": {"ceiling": 10},
            "byte_budget": {"ceiling": u64::MAX},
            "cell_cut": {"ceiling": HARD_MAX_CELL_CUT + 1}}}}})
        .to_string();
        let w = AiTuningPolicy::load(&write(dir.path(), "p.json", &text)).workspace(Path::new(WS));
        assert_eq!(
            w.ceiling(Limit::MaxRows),
            Some(MAX_ROWS),
            "raised to today's value"
        );
        assert_eq!(w.ceiling(Limit::ByteBudget), Some(HARD_MAX_BYTE_BUDGET));
        assert_eq!(w.ceiling(Limit::CellCut), Some(HARD_MAX_CELL_CUT));
        let mut w = WorkspacePolicy::default();
        w.set_ceiling(Limit::DefaultRows, 0);
        w.set_ceiling(Limit::MaxRows, u64::MAX);
        w.set_ceiling(Limit::Timeout, 5);
        assert_eq!(w.ceiling(Limit::DefaultRows), Some(DEFAULT_ROWS));
        assert_eq!(w.ceiling(Limit::MaxRows), Some(HARD_MAX_ROWS));
        assert_eq!(
            w.ceiling(Limit::Timeout),
            None,
            "the timeout has no ceiling"
        );
        w.set_ceiling(Limit::DefaultRows, HARD_MAX_ROWS);
        assert_eq!(
            w.ceiling(Limit::DefaultRows),
            Some(HARD_MAX_ROWS),
            "may pass max_rows's ceiling"
        );
    }

    #[test]
    fn an_unusable_file_is_the_empty_policy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let on = |v: u64| json!({"v": v, "workspaces": {WS: {"enabled": true}}}).to_string();
        let good = write(dir.path(), "good.json", &on(1));
        assert!(
            AiTuningPolicy::load(&good)
                .workspace(Path::new(WS))
                .enabled(),
            "control"
        );
        let cases = [
            ("missing", None),
            ("malformed", Some("{\"v\":1,".to_owned())),
            ("v2", Some(on(2))),
            (
                "unversioned",
                Some(json!({"workspaces": {WS: {"enabled": true}}}).to_string()),
            ),
            (
                "mistyped",
                Some(json!({"v": 1, "workspaces": {WS: {"enabled": "yes"}}}).to_string()),
            ),
            (
                "oversize",
                Some(format!("{}{}", on(1), " ".repeat(1 << 20))),
            ),
        ];
        for (name, text) in cases {
            let path = dir.path().join(format!("{name}.json"));
            if let Some(text) = text {
                std::fs::write(&path, text).expect("write");
            }
            assert_eq!(
                AiTuningPolicy::load(&path),
                AiTuningPolicy::default(),
                "{name}"
            );
        }
        assert_eq!(
            AiTuningPolicy::load(dir.path()),
            AiTuningPolicy::default(),
            "a folder"
        );
    }

    #[test]
    fn save_round_trips_through_a_temp_file_in_a_new_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config/dbento/ai_policy.json");
        let mut w = WorkspacePolicy::default();
        w.set_enabled(true);
        w.set_reset_at(42);
        w.set_ceiling(Limit::MaxRows, MAX_ROWS + 500);
        w.set_locked(Limit::CellCut, true);
        w.set_locked(Limit::Timeout, true);
        let mut policy = AiTuningPolicy::default();
        policy.set_workspace(Path::new(WS), w.clone());
        policy.save(&path).expect("save");
        let back = AiTuningPolicy::load(&path);
        assert_eq!(back, policy);
        assert_eq!(back.workspace(Path::new(WS)), w);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("ai_policy.json")],
            "no temp file left"
        );
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["v"], 1);
        assert_eq!(
            raw["workspaces"][WS]["limits"]["max_rows"]["ceiling"],
            MAX_ROWS + 500
        );
        assert_eq!(
            raw["workspaces"][WS]["limits"]["timeout"],
            json!({"locked": true})
        );
    }

    #[test]
    fn save_names_the_target_when_its_folder_cannot_be_made() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("file"), "").unwrap();
        let path = dir.path().join("file/ai_policy.json");
        let e = AiTuningPolicy::default()
            .save(&path)
            .expect_err("a file is in the way");
        assert!(
            matches!(&e, SavePolicyError::Io { path: p, .. } if p == &path),
            "{e:?}"
        );
    }

    #[test]
    fn each_audit_entry_is_one_json_line_appended_in_a_new_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("data/dbento/ai_tuning.jsonl");
        let applied = TuningAudit::new(
            5,
            Path::new(WS),
            Some("lite"),
            vec![(Limit::MaxRows, 1500), (Limit::Timeout, 2000)],
            AuditOutcome::Applied,
        );
        let refused = TuningAudit::new(
            6,
            Path::new(WS),
            None,
            vec![(Limit::CellCut, 9)],
            AuditOutcome::Refused {
                code: "locked".to_owned(),
            },
        );
        append_tuning_audit(&path, &applied).expect("append");
        append_tuning_audit(&path, &refused).expect("append");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.ends_with('\n'), "{text}");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("a JSON line"))
            .collect();
        assert_eq!(
            lines,
            vec![
                json!({"at": 5, "workspace": WS, "connection": "lite",
                       "requested": {"max_rows": 1500, "timeout_ms": 2000},
                       "outcome": "applied", "code": null}),
                json!({"at": 6, "workspace": WS, "connection": null,
                       "requested": {"cell_cut": 9}, "outcome": "refused", "code": "locked"}),
            ]
        );
    }

    #[test]
    fn an_audit_log_that_cannot_be_opened_names_its_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("log");
        std::fs::create_dir(&path).unwrap();
        let entry = TuningAudit::new(1, Path::new(WS), None, vec![], AuditOutcome::Applied);
        let e = append_tuning_audit(&path, &entry).expect_err("a folder is in the way");
        assert!(
            matches!(&e, AppendAuditError::Io { path: p, .. } if p == &path),
            "{e:?}"
        );
    }
}
