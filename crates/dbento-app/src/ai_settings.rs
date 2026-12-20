//! The AI settings page's model: the workspace it edits, the one writer of `ai_policy.json`,
//! and the plain text the page shows for ceilings, production connections and the change log.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use dbento_core::{
    AiTuningPolicy, Limit, LogOutcome, ReadPolicyError, SavePolicyError, TuningLogEntry, Workspace,
    WorkspacePolicy,
};

use crate::app::AppPaths;

/// What the AI page works on: the app's file locations and the open workspace, if any.
#[derive(Clone)]
pub struct AiPageContext {
    paths: AppPaths,
    workspace: Option<Arc<Workspace>>,
}

impl AiPageContext {
    /// A context over `paths`, editing `workspace`'s entry when one is open.
    pub fn new(paths: AppPaths, workspace: Option<Arc<Workspace>>) -> AiPageContext {
        AiPageContext { paths, workspace }
    }

    /// The app's file locations.
    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    /// The workspace's canonical folder, the key MCP reads its entry by.
    pub fn dir(&self) -> Option<&Path> {
        self.workspace.as_deref().map(Workspace::dir)
    }

    /// The declared connections marked production, in workspace order.
    pub fn production(&self) -> Vec<String> {
        self.workspace.as_deref().map_or_else(Vec::new, |w| {
            w.connections()
                .iter()
                .filter(|c| c.is_production())
                .map(|c| c.name().to_owned())
                .collect()
        })
    }

    /// How a logged connection name resolves in this workspace, as MCP would resolve it;
    /// a derived `parent/database` child carries its parent's colour.
    pub fn classify(&self, connection: Option<&str>) -> LogConnection {
        let Some(name) = connection else {
            return LogConnection::Session;
        };
        match self.workspace.as_deref().and_then(|w| w.connection(name)) {
            Some(c) if c.is_production() => LogConnection::Production,
            Some(_) => LogConnection::Known,
            None => LogConnection::Unknown,
        }
    }
}

/// Which connection a log entry targeted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogConnection {
    /// The whole MCP session, no connection named.
    Session,
    /// A name this workspace does not have.
    Unknown,
    /// A connection of this workspace.
    Known,
    /// A production connection of this workspace.
    Production,
}

/// An edit of the policy failed; the file is unchanged.
#[derive(Debug)]
pub enum AiEditError {
    /// The current file could not be read, so it was not written.
    Read(ReadPolicyError),
    /// Writing the edited policy failed.
    Save(SavePolicyError),
}

impl std::fmt::Display for AiEditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(e) => e.fmt(f),
            Self::Save(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for AiEditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(e) => Some(e),
            Self::Save(e) => Some(e),
        }
    }
}

// Serializes read-modify-write within the app, so two quick edits cannot both start from the
// same file and the later save drop the earlier change. It holds the count of policy reads and
// writes, so a stamp taken under it is the order they touched the disk.
static EDIT_LOCK: Mutex<u64> = Mutex::new(0);

/// A result with its place in the order this app read and wrote the policy: a higher stamp
/// saw the file later.
#[derive(Debug)]
#[non_exhaustive]
pub struct Stamped<T> {
    /// The place in disk order, from 1.
    pub stamp: u64,
    /// What the read or edit produced.
    pub result: T,
}

/// As [`edit`], with the result's place in disk order. `f` runs under the edit lock: it must
/// not call `edit` or `read_stamped`.
pub fn edit_stamped(
    paths: &AppPaths,
    dir: &Path,
    f: impl FnOnce(&mut WorkspacePolicy),
) -> Stamped<Result<WorkspacePolicy, AiEditError>> {
    let mut count = EDIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    *count += 1;
    let result = (|| {
        let mut policy = AiTuningPolicy::read(&paths.ai_policy).map_err(AiEditError::Read)?;
        let mut entry = policy.workspace(dir);
        f(&mut entry);
        policy.set_workspace(dir, entry);
        policy.save(&paths.ai_policy).map_err(AiEditError::Save)?;
        Ok(policy.workspace(dir))
    })();
    Stamped {
        stamp: *count,
        result,
    }
}

/// Reads `dir`'s entry strictly, stamped in the same order as edits. Blocking.
pub fn read_stamped(
    paths: &AppPaths,
    dir: &Path,
) -> Stamped<Result<WorkspacePolicy, ReadPolicyError>> {
    let mut count = EDIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    *count += 1;
    Stamped {
        stamp: *count,
        result: AiTuningPolicy::read(&paths.ai_policy).map(|p| p.workspace(dir)),
    }
}

/// Reads the policy strictly, applies `f` to `dir`'s entry, saves, and returns the saved entry.
/// One process-wide lock serializes every call. Blocking: run it on the background executor.
/// `f` runs under the edit lock: it must not call `edit` or `read_stamped`.
pub fn edit(
    paths: &AppPaths,
    dir: &Path,
    f: impl FnOnce(&mut WorkspacePolicy),
) -> Result<WorkspacePolicy, AiEditError> {
    edit_stamped(paths, dir, f).result
}

/// The most characters of an error the page shows.
const ERROR_SHOWN: usize = 200;

/// `text` as one plain line: hidden characters (controls, format, line separators) become
/// spaces and anything past 200 characters is cut to 199 and an ellipsis, since a parse error
/// can quote the whole file.
pub fn clip_error(text: &str) -> String {
    let plain = text.chars().map(|c| {
        if dbento_core::is_hidden_char(c) {
            ' '
        } else {
            c
        }
    });
    if text.chars().count() <= ERROR_SHOWN {
        return plain.collect();
    }
    plain.take(ERROR_SHOWN - 1).chain(['…']).collect()
}

/// Whether `limit` is a size, shown and typed in KiB.
fn in_kib(limit: Limit) -> bool {
    matches!(limit, Limit::ByteBudget | Limit::CellCut)
}

/// The ceiling typed for `limit`: whole rows, or KiB with an optional decimal, as bytes.
/// `None` for unusable text and for the timeout, which has no ceiling.
pub fn parse_ceiling(limit: Limit, text: &str) -> Option<u64> {
    let text = text.trim();
    if limit == Limit::Timeout {
        return None;
    }
    if !in_kib(limit) {
        return text.parse().ok();
    }
    let bytes = (text.parse::<f64>().ok()? * 1024.0).round();
    (bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64).then_some(bytes as u64)
}

/// `value` as the page shows it: rows as a whole number, sizes in KiB (one decimal when not
/// whole), the timeout in milliseconds.
pub fn show_ceiling(limit: Limit, value: u64) -> String {
    if !in_kib(limit) {
        return value.to_string();
    }
    if value.is_multiple_of(1024) {
        (value / 1024).to_string()
    } else {
        format!("{:.1}", value as f64 / 1024.0)
    }
}

/// The range a ceiling may take, such as `1000 to 5000 rows`; empty for the timeout.
pub fn ceiling_hint(limit: Limit) -> String {
    let (Some(low), Some(high)) = (limit.default_value(), limit.hard_max()) else {
        return String::new();
    };
    let unit = if in_kib(limit) { "KiB" } else { "rows" };
    format!(
        "{} to {} {unit}",
        show_ceiling(limit, low),
        show_ceiling(limit, high)
    )
}

/// The most production connection names the page lists before counting the rest.
const PRODUCTION_SHOWN: usize = 8;

/// The production connections as one line, the first eight by name and the rest counted.
pub fn production_text(names: &[String]) -> String {
    if names.is_empty() {
        return "No production connections".to_owned();
    }
    let shown = names
        .iter()
        .take(PRODUCTION_SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match names.len().saturating_sub(PRODUCTION_SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// One change-log line as the page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRowView {
    /// `{time} · {who} · {changes} · {outcome}`, plain text.
    pub text: String,
    /// The entry predates the last reset, so it no longer counts.
    pub dimmed: bool,
}

/// `entry` as a log line, dimmed when it came before `reset_at`, its time read in `tz`.
pub fn log_row(
    ctx: &AiPageContext,
    entry: &TuningLogEntry,
    reset_at: u64,
    tz: &jiff::tz::TimeZone,
) -> LogRowView {
    let name = entry.connection.as_deref().unwrap_or_default();
    let who = match ctx.classify(entry.connection.as_deref()) {
        LogConnection::Session => "session".to_owned(),
        LogConnection::Known => name.to_owned(),
        LogConnection::Unknown => format!("{name} (unknown)"),
        LogConnection::Production => format!("{name} (production)"),
    };
    let changes = if entry.changes.is_empty() {
        "no changes".to_owned()
    } else {
        entry
            .changes
            .iter()
            .map(|&(limit, value)| {
                let unit = if in_kib(limit) {
                    " KiB"
                } else if limit == Limit::Timeout {
                    " ms"
                } else {
                    ""
                };
                format!(
                    "{} {}{unit}",
                    limit.policy_key(),
                    show_ceiling(limit, value)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let outcome = match &entry.outcome {
        LogOutcome::Applied => "applied".to_owned(),
        LogOutcome::Refused { code } => format!("refused: {code}"),
        _ => "unknown".to_owned(),
    };
    LogRowView {
        text: format!(
            "{} · {who} · {changes} · {outcome}",
            log_time_in(entry.at_ms, tz)
        ),
        dimmed: entry.at_ms < reset_at,
    }
}

/// Unix milliseconds `at_ms` as `YYYY-MM-DD HH:MM` in `tz`.
pub fn log_time_in(at_ms: u64, tz: &jiff::tz::TimeZone) -> String {
    i64::try_from(at_ms)
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .map_or_else(
            || "----------".to_owned(),
            |ts| {
                ts.to_zoned_datetime(tz.clone())
                    .strftime("%Y-%m-%d %H:%M")
                    .to_string()
            },
        )
}
