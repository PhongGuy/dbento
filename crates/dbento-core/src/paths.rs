//! Where Dbento keeps its own files outside any workspace, shared by the app and the MCP
//! server so both write the same history and read the same approvals.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// The environment variable that moves every state file into one folder, as `make demo` does.
pub const STATE_DIR_VAR: &str = "DBENTO_STATE_DIR";

/// The locations of Dbento's state files.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatePaths {
    /// The app's window and workspace state, as JSON.
    pub state: PathBuf,
    /// The query history, one JSON object per line.
    pub history: PathBuf,
    /// The folder of unsaved query drafts.
    pub drafts: PathBuf,
    /// The folder of pending MCP approvals.
    pub approvals: PathBuf,
    /// The user's settings, as JSON.
    pub settings: PathBuf,
    /// The user's key binding overrides, as JSON.
    pub keymap: PathBuf,
    /// The team mode bindings and accounts, as JSON.
    pub team: PathBuf,
    /// The folder holding each team workspace's conflict copies.
    pub team_conflicts: PathBuf,
    /// The SSH host keys Dbento has been told to trust, in OpenSSH known_hosts format.
    pub ssh_known_hosts: PathBuf,
    /// Which target each pinned environment secret has been sent to, one `<VARIABLE> <hex32>` per line.
    pub env_secret_targets: PathBuf,
    /// The user's AI tuning policy per workspace, as JSON.
    pub ai_policy: PathBuf,
    /// The audit log of every AI tuning attempt, one JSON object per line.
    pub ai_tuning: PathBuf,
    /// The folder of crash reports and the locks of the runs that may write one.
    pub crashes: PathBuf,
    /// The folder of files the MCP `export` tool writes, one subfolder per workspace.
    pub mcp_exports: PathBuf,
    /// The records of temporary files made in the user's folders, for [`crate::TempRecords`].
    pub temp_records: PathBuf,
}

impl StatePaths {
    /// The platform locations: state, settings, keymap, team and AI policy under the config
    /// dir, history, drafts, approvals, team conflicts, SSH known hosts, environment secret
    /// targets, the AI tuning log, crash reports and temporary file records under the data dir, MCP
    /// exports under the cache dir, each in a `dbento` folder. `None` without a home directory.
    pub fn platform() -> Option<StatePaths> {
        let config = dirs::config_dir()?.join("dbento");
        let data = dirs::data_dir()?.join("dbento");
        let cache = dirs::cache_dir()?.join("dbento");
        Some(StatePaths {
            state: config.join("state.json"),
            history: data.join("history.jsonl"),
            drafts: data.join("drafts"),
            approvals: data.join("approvals"),
            settings: config.join("settings.json"),
            keymap: config.join("keymap.json"),
            team: config.join("team.json"),
            team_conflicts: data.join("team-conflicts"),
            ssh_known_hosts: data.join("ssh_known_hosts"),
            env_secret_targets: data.join("env_secret_targets"),
            ai_policy: config.join("ai_policy.json"),
            ai_tuning: data.join("ai_tuning.jsonl"),
            crashes: data.join("crashes"),
            mcp_exports: cache.join("mcp-exports"),
            temp_records: data.join("temp-files"),
        })
    }

    /// Every file directly under `dir`, for tests and portable setups.
    pub fn in_dir(dir: &Path) -> StatePaths {
        StatePaths {
            state: dir.join("state.json"),
            history: dir.join("history.jsonl"),
            drafts: dir.join("drafts"),
            approvals: dir.join("approvals"),
            settings: dir.join("settings.json"),
            keymap: dir.join("keymap.json"),
            team: dir.join("team.json"),
            team_conflicts: dir.join("team-conflicts"),
            ssh_known_hosts: dir.join("ssh_known_hosts"),
            env_secret_targets: dir.join("env_secret_targets"),
            ai_policy: dir.join("ai_policy.json"),
            ai_tuning: dir.join("ai_tuning.jsonl"),
            crashes: dir.join("crashes"),
            mcp_exports: dir.join("mcp-exports"),
            temp_records: dir.join("temp-files"),
        }
    }

    /// [`StatePaths::in_dir`] of `state_dir` when it is set and non-empty; otherwise
    /// [`StatePaths::platform`].
    pub fn for_state_dir(state_dir: Option<OsString>) -> Option<StatePaths> {
        match state_dir.filter(|d| !d.is_empty()) {
            Some(dir) => Some(StatePaths::in_dir(Path::new(&dir))),
            None => StatePaths::platform(),
        }
    }

    /// [`StatePaths::for_state_dir`] of the [`STATE_DIR_VAR`] environment variable.
    pub fn from_env() -> Option<StatePaths> {
        StatePaths::for_state_dir(std::env::var_os(STATE_DIR_VAR))
    }
}

/// The history file under [`StatePaths::from_env`].
pub fn history_file() -> Option<PathBuf> {
    StatePaths::from_env().map(|p| p.history)
}

/// The approvals folder under [`StatePaths::from_env`].
pub fn approvals_dir() -> Option<PathBuf> {
    StatePaths::from_env().map(|p| p.approvals)
}

/// The name of a workspace's MCP export subfolder: its folder name made safe (letters, digits,
/// `_` and `-`, at most 40 characters, `workspace` when empty) and 16 hex digits of the SHA-256
/// of the whole path, so two workspaces with one name never share a folder. Pass the canonical path.
pub fn mcp_export_key(dir: &Path) -> String {
    let mut slug: String = dir
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .take(40)
        .collect();
    if slug.is_empty() {
        slug.push_str("workspace");
    }
    let digest = Sha256::digest(dir.as_os_str().as_encoded_bytes());
    format!("{slug}-{}", hex::encode(&digest[..8]))
}

/// `at` as a UTC stamp `YYYYmmddTHHMMSSZ` for export file names; a time before 1970 reads as
/// the epoch.
pub fn mcp_export_stamp(at: SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX);
    let (year, month, day) = crate::numtext::civil(days);
    let rest = secs % 86_400;
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn mcp_exports_sit_in_the_state_folder_or_the_cache() {
        assert_eq!(
            StatePaths::in_dir(Path::new("/s")).mcp_exports,
            Path::new("/s/mcp-exports")
        );
        if let (Some(p), Some(cache)) = (StatePaths::platform(), dirs::cache_dir()) {
            assert_eq!(p.mcp_exports, cache.join("dbento").join("mcp-exports"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_key_is_its_folder_slug_and_a_path_hash() {
        assert_eq!(mcp_export_key(Path::new("/tmp/ws")), "ws-b011ea26cc731e1a");
        assert_eq!(
            mcp_export_key(Path::new("/tmp/my workspace.v2")),
            "my_workspace_v2-1faa7b5579904388"
        );
        assert_eq!(mcp_export_key(Path::new("/")), "workspace-8a5edab282632443");
        let long = format!("/tmp/{}", "a".repeat(60));
        let key = mcp_export_key(Path::new(&long));
        assert!(
            key.starts_with(&format!("{}-", "a".repeat(40))) && key.len() == 57,
            "{key}"
        );
    }

    #[test]
    fn the_stamp_is_utc_to_the_second() {
        let at = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
        assert_eq!(mcp_export_stamp(at(1_766_059_200)), "20251218T120000Z");
        assert_eq!(mcp_export_stamp(at(951_782_400)), "20000229T000000Z");
        assert_eq!(mcp_export_stamp(at(4_107_542_399)), "21000228T235959Z");
        assert_eq!(
            mcp_export_stamp(UNIX_EPOCH - Duration::from_secs(5)),
            "19700101T000000Z"
        );
    }
}
