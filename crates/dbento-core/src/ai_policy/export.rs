//! The `export` section of a workspace's AI policy: whether an AI may export whole results to
//! files, on which connections, and how large and how long-lived those files may be.

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Rows one export may write when the policy names no cap.
pub const EXPORT_MAX_ROWS: u64 = 1_000_000;
/// The smallest row cap a policy may set.
pub const EXPORT_MIN_ROWS: u64 = 1;
/// The largest row cap a policy may set.
pub const EXPORT_HARD_MAX_ROWS: u64 = 10_000_000;
/// Bytes one export may write when the policy names no cap.
pub const EXPORT_MAX_BYTES: u64 = 256 << 20;
/// The smallest byte cap a policy may set.
pub const EXPORT_MIN_BYTES: u64 = 1 << 20;
/// The largest byte cap a policy may set.
pub const EXPORT_HARD_MAX_BYTES: u64 = 1 << 30;
/// Bytes the export folder may hold when the policy names no quota; never below the byte cap.
pub const EXPORT_QUOTA_BYTES: u64 = 1 << 30;
/// The largest folder quota a policy may set.
pub const EXPORT_HARD_MAX_QUOTA_BYTES: u64 = 10 << 30;
/// Hours an export file is kept when the policy names no age.
pub const EXPORT_KEEP_HOURS: u64 = 24;
/// The shortest keep a policy may set, in hours.
pub const EXPORT_MIN_KEEP_HOURS: u64 = 1;
/// The longest keep a policy may set, in hours.
pub const EXPORT_HARD_MAX_KEEP_HOURS: u64 = 168;

/// One workspace's export settings. The default is off, production connections excluded, with
/// the default caps and the default folder.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPolicy {
    enabled: bool,
    production: bool,
    max_rows: u64,
    max_bytes: u64,
    quota_bytes: u64,
    keep_hours: u64,
    dir: Option<PathBuf>,
    malformed: bool,
}

impl Default for ExportPolicy {
    fn default() -> ExportPolicy {
        ExportPolicy {
            enabled: false,
            production: false,
            max_rows: EXPORT_MAX_ROWS,
            max_bytes: EXPORT_MAX_BYTES,
            quota_bytes: EXPORT_QUOTA_BYTES,
            keep_hours: EXPORT_KEEP_HOURS,
            dir: None,
            malformed: false,
        }
    }
}

impl ExportPolicy {
    /// Whether the user lets the AI export results in this workspace.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Whether exports may also run on production connections.
    pub fn production(&self) -> bool {
        self.production
    }

    /// The most rows one export may write.
    pub fn max_rows(&self) -> u64 {
        self.max_rows
    }

    /// The most bytes one export may write.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// The most bytes the export folder may hold.
    pub fn quota_bytes(&self) -> u64 {
        self.quota_bytes
    }

    /// Hours an export file is kept before it is swept.
    pub fn keep_hours(&self) -> u64 {
        self.keep_hours
    }

    /// The folder the user chose for exports; `None` for the default.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Whether the file has a section that did not parse, so the values here are not the user's.
    pub fn is_malformed(&self) -> bool {
        self.malformed
    }

    /// Reads the section leniently: anything that does not parse is the default, so export is
    /// off. Each cap is clamped into its floor and hard maximum; the quota's floor is the byte cap.
    pub(super) fn parse(raw: &serde_json::Value) -> ExportPolicy {
        // Serde would also take a list, by position, which nobody means to write.
        let parsed = raw.is_object().then(|| RawExport::deserialize(raw));
        let Some(Ok(raw)) = parsed else {
            return ExportPolicy {
                malformed: true,
                ..ExportPolicy::default()
            };
        };
        let max_bytes = raw
            .max_bytes
            .unwrap_or(EXPORT_MAX_BYTES)
            .clamp(EXPORT_MIN_BYTES, EXPORT_HARD_MAX_BYTES);
        ExportPolicy {
            enabled: raw.enabled.unwrap_or(false),
            production: raw.production.unwrap_or(false),
            max_rows: raw
                .max_rows
                .unwrap_or(EXPORT_MAX_ROWS)
                .clamp(EXPORT_MIN_ROWS, EXPORT_HARD_MAX_ROWS),
            max_bytes,
            quota_bytes: raw
                .quota_bytes
                .unwrap_or(EXPORT_QUOTA_BYTES)
                .clamp(max_bytes, EXPORT_HARD_MAX_QUOTA_BYTES),
            keep_hours: raw
                .keep_hours
                .unwrap_or(EXPORT_KEEP_HOURS)
                .clamp(EXPORT_MIN_KEEP_HOURS, EXPORT_HARD_MAX_KEEP_HOURS),
            dir: raw.dir,
            malformed: false,
        }
    }
}

// The section's shape; every field may be missing and unknown ones are ignored.
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawExport {
    enabled: Option<bool>,
    production: Option<bool>,
    max_rows: Option<u64>,
    max_bytes: Option<u64>,
    quota_bytes: Option<u64>,
    keep_hours: Option<u64>,
    dir: Option<PathBuf>,
}
