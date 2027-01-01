//! The AI settings page's model: the workspace it edits, the one writer of `ai_policy.json`,
//! and the plain text the page shows for ceilings, production connections and the change log.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use dbento_core::{
    AiTuningPolicy, EditPolicyError, Limit, LogOutcome, PolicyEdit, ReadPolicyError,
    TuningLogEntry, Workspace, WorkspacePolicy, edit_ai_policy,
};
use gpui_kit::{App, Global};

use crate::app::AppPaths;
use crate::file_lock::{Locked, Locker, WriteHeld, lock_path};
use crate::quit_save::{Job, report};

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

/// An edit of the policy failed; the file is unchanged. Its text is the whole sentence the user
/// reads, one plain line.
#[derive(Debug)]
pub enum AiEditError {
    /// The file could not be read or written, or it changed and the edit would loosen it.
    Edit(EditPolicyError),
    /// Another process was still writing the policy when the wait ended.
    Busy,
    /// The policy cannot be locked here, so no edit of it is safe.
    LockUnavailable {
        /// The policy file.
        path: PathBuf,
        /// Why there is no lock.
        why: String,
    },
}

impl AiEditError {
    /// Whether the edit was refused because the file is not what the user saw.
    pub fn is_changed(&self) -> bool {
        matches!(self, Self::Edit(EditPolicyError::Changed))
    }
}

impl std::fmt::Display for AiEditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Edit(EditPolicyError::Changed) => f.write_str(
                "Another Dbento window changed the AI settings, so this was not saved. \
                 The AI settings page shows the current values.",
            ),
            Self::Edit(e) => write!(
                f,
                "The AI settings were not saved: {}",
                clip_error(&e.to_string())
            ),
            Self::Busy => f.write_str("Another window is saving; try again."),
            Self::LockUnavailable { path, why } => write!(
                f,
                "The AI settings were not saved, because the file cannot be locked: {}. \
                 Edit {} by hand instead.",
                clip_error(why),
                clip_error(&path.display().to_string())
            ),
        }
    }
}

impl std::error::Error for AiEditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Edit(e) => Some(e),
            Self::Busy | Self::LockUnavailable { .. } => None,
        }
    }
}

// Serializes edits and reads within the app. It holds the count of both, so a stamp taken under
// it is the order they touched the disk.
static EDIT_LOCK: Mutex<u64> = Mutex::new(0);

// How long an edit waits for another process that writes the policy.
const LOCK_WAIT: Duration = Duration::from_secs(3);

// One for the whole app, so a disk that does not answer hangs at most one thread.
static LOCKER: LazyLock<Locker> = LazyLock::new(Locker::default);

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

/// Makes `edit` to `dir`'s entry and returns the entry as saved, with its place in disk order.
/// `seen` is the entry the user was looking at; [`edit_ai_policy`] says when that refuses the
/// edit. Without the lock that keeps other processes out, nothing is written. Blocking: run it
/// on the background executor.
pub fn edit_stamped(
    paths: &AppPaths,
    dir: &Path,
    seen: &WorkspacePolicy,
    edit: PolicyEdit,
) -> Stamped<Result<WorkspacePolicy, AiEditError>> {
    let mut count = EDIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    edit_in_turn(&mut count, paths, dir, seen, edit)
}

// `count` is what `EDIT_LOCK` holds, which shows that the caller has it.
fn edit_in_turn(
    count: &mut u64,
    paths: &AppPaths,
    dir: &Path,
    seen: &WorkspacePolicy,
    edit: PolicyEdit,
) -> Stamped<Result<WorkspacePolicy, AiEditError>> {
    *count += 1;
    let policy = &paths.ai_policy;
    let result = keep_others_out(&LOCKER, policy)
        .and_then(|_held| edit_ai_policy(policy, dir, seen, edit).map_err(AiEditError::Edit));
    Stamped {
        stamp: *count,
        result,
    }
}

// Unlike other state files this one is never written without the lock: that could erase a limit
// another window has just tightened.
fn keep_others_out(locker: &Locker, policy: &Path) -> Result<WriteHeld, AiEditError> {
    let unavailable = |why: String| AiEditError::LockUnavailable {
        path: policy.to_path_buf(),
        why,
    };
    match locker.lock_within(&lock_path(policy), LOCK_WAIT, LOCK_WAIT) {
        Locked::Held(file) => Ok(WriteHeld(file)),
        Locked::Busy => Err(AiEditError::Busy),
        Locked::Unavailable(e) => Err(unavailable(e.to_string())),
        Locked::NoAnswer => Err(unavailable("the disk did not answer".to_owned())),
    }
}

/// One page's edits in the order they were made. Each background job runs whichever is first,
/// so jobs that start out of order still write in click order.
#[derive(Debug, Default)]
pub struct EditQueue(Mutex<VecDeque<QueuedEdit>>);

/// An edit that waits for its turn.
#[derive(Debug, Clone)]
pub struct QueuedEdit {
    /// What the page knows this edit by.
    pub id: u64,
    /// The entry the user was looking at.
    pub seen: WorkspacePolicy,
    /// The change to make.
    pub edit: PolicyEdit,
}

impl EditQueue {
    /// Adds `edit` behind the others.
    pub fn push(&self, edit: QueuedEdit) {
        let mut queued = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        queued.push_back(edit);
    }

    /// Runs the first edit as [`edit_stamped`] does and gives it back with its result; `None`
    /// when none waits.
    pub fn run_next(
        &self,
        paths: &AppPaths,
        dir: &Path,
    ) -> Option<(QueuedEdit, Stamped<Result<WorkspacePolicy, AiEditError>>)> {
        // Taken before the edit is, so no later one can overtake it.
        let mut count = EDIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let next = (self.0.lock().unwrap_or_else(PoisonError::into_inner)).pop_front()?;
        let done = edit_in_turn(&mut count, paths, dir, &next.seen, next.edit);
        Some((next, done))
    }
}

// Every page's queue with the paths and the folder it edits. A closed page's queue lives on in
// the background jobs that still have to run it.
#[derive(Default)]
struct Queues(Vec<(Weak<EditQueue>, AppPaths, PathBuf)>);
impl Global for Queues {}

/// Has a quit finish the edits of `queue`, a page's over `context`, that are still on their way.
pub(crate) fn finish_at_quit(queue: &Arc<EditQueue>, context: &AiPageContext, cx: &mut App) {
    let Some(dir) = context.dir() else {
        return;
    };
    let queues = &mut cx.default_global::<Queues>().0;
    queues.retain(|(queue, ..)| queue.strong_count() > 0);
    queues.push((
        Arc::downgrade(queue),
        context.paths().clone(),
        dir.to_path_buf(),
    ));
}

/// What a quit still owes the AI policy: each page's edits, in order and under the same lock and
/// rules as ever. One already running is waited for, since it holds the turn.
pub(crate) fn quit_jobs(cx: &App) -> Vec<Job> {
    let Some(queues) = cx.try_global::<Queues>() else {
        return Vec::new();
    };
    let live = (queues.0.iter())
        .filter_map(|(queue, paths, dir)| Some((queue.upgrade()?, paths.clone(), dir.clone())));
    live.map(|(queue, paths, dir)| -> Job {
        Box::new(move || {
            while let Some((_, done)) = queue.run_next(&paths, &dir) {
                if let Err(e) = done.result {
                    report(&e.to_string());
                }
            }
        })
    })
    .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_outwaits_another_window_that_saves() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let locker = Locker::with_try(move |path| {
            if start.elapsed() < Duration::from_millis(1500) {
                return Ok(None);
            }
            crate::file_lock::try_take(path)
        });
        let got = keep_others_out(&locker, &dir.path().join("ai_policy.json"));
        assert!(got.is_ok(), "{:?}", got.err());
    }

    #[test]
    fn a_quit_outlasts_one_wait_for_the_lock() {
        assert!(LOCK_WAIT < crate::quit_save::CLOSED_LIMIT);
    }

    #[test]
    fn a_disk_that_does_not_answer_about_the_lock_refuses_the_edit() {
        let silent = Locker::with_try(|_| {
            std::thread::sleep(LOCK_WAIT + Duration::from_secs(1));
            Ok(None)
        });
        let got = keep_others_out(&silent, Path::new("/s/ai_policy.json"));
        let e = got.err().expect("no lock, no edit");
        assert!(matches!(e, AiEditError::LockUnavailable { .. }), "{e:?}");
        let says = e.to_string();
        assert!(says.contains("/s/ai_policy.json by hand"), "{says}");
    }
}
