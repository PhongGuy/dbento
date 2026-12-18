//! Values an AI tuned for its own session, and the limits they resolve to under the
//! workspace's policy.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbento_core::ConnectionConfig;
use dbento_core::ai_policy::{
    AuditOutcome, ExportPolicy, Limit, TuningAudit, WorkspacePolicy, append_tuning_audit,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ToolError;
use crate::server::DbentoServer;

/// A tuned value and the Unix millisecond it was set at.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stamped {
    pub value: u64,
    pub at_ms: u64,
}

/// The tuned values of one scope: the whole session or one connection.
#[derive(Debug, Clone, Default)]
pub(crate) struct TunedSet {
    values: BTreeMap<Limit, Stamped>,
}

impl TunedSet {
    /// Records `value` for `limit`, replacing any earlier one.
    pub fn set(&mut self, limit: Limit, value: u64, at_ms: u64) {
        self.values.insert(limit, Stamped { value, at_ms });
    }

    /// The value last set for `limit`, if any.
    pub fn get(&self, limit: Limit) -> Option<Stamped> {
        self.values.get(&limit).copied()
    }
}

/// Every value the AI tuned in this session, session-wide and per connection.
#[derive(Debug, Default)]
pub(crate) struct Tuned {
    pub session: TunedSet,
    pub connections: HashMap<String, TunedSet>,
}

impl Tuned {
    /// The tuned values of connection `name`, created empty on first use.
    pub fn connection_mut(&mut self, name: &str) -> &mut TunedSet {
        self.connections.entry(name.to_owned()).or_default()
    }
}

/// The row, byte and cell limits one call runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub default_rows: u64,
    pub max_rows: u64,
    pub byte_budget: u64,
    pub cell_cut: u64,
}

impl Resolved {
    /// Rows to collect: the asked number, or the default, never above the maximum.
    pub fn rows(&self, asked: Option<u64>) -> u64 {
        asked.unwrap_or(self.default_rows).min(self.max_rows)
    }
}

/// The tuned value in force for `limit` (timeout in ms): tuning on, unlocked, set at or after
/// reset_at; the connection's value first, else the session-wide one. Unclamped.
pub(crate) fn in_force(
    p: &WorkspacePolicy,
    t: &Tuned,
    connection: Option<&str>,
    limit: Limit,
) -> Option<u64> {
    if !p.enabled() || p.locked(limit) {
        return None;
    }
    // A value stamped before the user's last reset is void, so it cannot shadow an older scope.
    let live = |set: &TunedSet| set.get(limit).filter(|s| s.at_ms >= p.reset_at());
    connection
        .and_then(|name| t.connections.get(name))
        .and_then(live)
        .or_else(|| live(&t.session))
        .map(|s| s.value)
}

/// The limits for one call. A tuned value is clamped to its ceiling, and on production also to
/// today's value, so production can only tighten.
pub(crate) fn resolve(
    p: &WorkspacePolicy,
    t: &Tuned,
    connection: Option<&str>,
    production: bool,
) -> Resolved {
    let one = |limit: Limit| {
        let today = limit.default_value().unwrap_or(0);
        match in_force(p, t, connection, limit) {
            None => today,
            Some(value) => {
                let capped = value.min(p.ceiling(limit).unwrap_or(today));
                if production {
                    capped.min(today)
                } else {
                    capped
                }
            }
        }
    };
    Resolved {
        default_rows: one(Limit::DefaultRows),
        max_rows: one(Limit::MaxRows),
        byte_budget: one(Limit::ByteBudget),
        cell_cut: one(Limit::CellCut),
    }
}

/// The statement timeout for one call: a tuned value may only shorten `base`.
pub(crate) fn resolve_timeout(
    p: &WorkspacePolicy,
    t: &Tuned,
    connection: Option<&str>,
    base: Duration,
) -> Duration {
    in_force(p, t, connection, Limit::Timeout)
        .map_or(base, |ms| Duration::from_millis(ms).min(base))
}

/// `get_limits` input: one connection, or none for the session-wide view.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct LimitsArgs {
    /// The connection's name, as `list_connections` gives it; omit it for the session-wide
    /// view, which a connection's production tag or its own statement timeout can tighten.
    connection: Option<String>,
}

/// `get_limits` output: the limits a `query` runs under now.
#[derive(Serialize)]
pub(crate) struct LimitsView {
    /// The user let the AI tune its limits in this workspace.
    enabled: bool,
    /// The connection is tagged production, where tuning can only tighten; only present
    /// when a connection was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    production: Option<bool>,
    /// Rows a `query` returns when it passes no `max_rows`.
    default_rows: LimitView,
    /// The most rows a `query` returns, whatever it asks for.
    max_rows: LimitView,
    /// About how many bytes of cells a result holds before it is cut.
    byte_budget: LimitView,
    /// The length a single cell is cut at.
    cell_cut: LimitView,
    /// The statement timeout in milliseconds.
    timeout_ms: TimeoutView,
    /// The user's export settings.
    export: ExportView,
}

/// One row, byte or cell limit.
#[derive(Serialize)]
struct LimitView {
    /// The value in force.
    value: u64,
    /// The value without tuning.
    default: u64,
    /// The highest value the user allows.
    ceiling: u64,
    /// The user fixed this limit at its default.
    locked: bool,
    /// A value the AI set is in force.
    tuned: bool,
}

/// The statement timeout, which tuning can only shorten.
#[derive(Serialize)]
struct TimeoutView {
    /// The timeout in force, in milliseconds.
    value: u64,
    /// The user fixed the timeout.
    locked: bool,
    /// A value the AI set is in force.
    tuned: bool,
}

/// The user's export settings; a folder the user chose shows only that it exists.
#[derive(Serialize)]
struct ExportView {
    /// The user lets the AI export results in this workspace.
    enabled: bool,
    /// Exports may also run on connections tagged production.
    production: bool,
    /// The most rows one export writes.
    max_rows: u64,
    /// The most bytes one export writes.
    max_bytes: u64,
    /// The most bytes the export folder holds.
    quota_bytes: u64,
    /// Hours an export file is kept before it is removed.
    keep_hours: u64,
    /// The user chose the folder, which is never cleaned.
    user_folder: bool,
    /// How the statement timeout bounds an export.
    note: &'static str,
}

impl ExportView {
    fn of(p: &ExportPolicy) -> ExportView {
        ExportView {
            enabled: p.enabled(),
            production: p.production(),
            max_rows: p.max_rows(),
            max_bytes: p.max_bytes(),
            quota_bytes: p.quota_bytes(),
            keep_hours: p.keep_hours(),
            user_folder: p.dir().is_some(),
            note: "The statement timeout bounds the whole export: one that cannot finish in it \
                   is discarded.",
        }
    }
}

/// The view for the named connection (`no_connection` when it is not exposed), else the
/// session-wide one.
pub(crate) async fn get(server: &DbentoServer, args: LimitsArgs) -> Result<LimitsView, ToolError> {
    let conn = match &args.connection {
        Some(name) => Some(server.find(name).await?.conn),
        None => None,
    };
    let policy = server.policy().await;
    let name = conn.as_ref().map(|c| c.name());
    let production = conn.as_ref().is_some_and(|c| c.is_production());
    let base = server.base_timeout(conn.as_ref());
    // Everything is computed under one short lock, dropped before the view is returned.
    let tuned = server.tuned();
    let resolved = resolve(&policy, &tuned, name, production);
    let timeout = resolve_timeout(&policy, &tuned, name, base);
    let view = |limit: Limit, value: u64| {
        let default = limit.default_value().unwrap_or(0);
        LimitView {
            value,
            default,
            ceiling: policy.ceiling(limit).unwrap_or(default),
            locked: policy.locked(limit),
            tuned: in_force(&policy, &tuned, name, limit).is_some(),
        }
    };
    let limits = LimitsView {
        enabled: policy.enabled(),
        production: conn.as_ref().map(|_| production),
        default_rows: view(Limit::DefaultRows, resolved.default_rows),
        max_rows: view(Limit::MaxRows, resolved.max_rows),
        byte_budget: view(Limit::ByteBudget, resolved.byte_budget),
        cell_cut: view(Limit::CellCut, resolved.cell_cut),
        timeout_ms: TimeoutView {
            value: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            locked: policy.locked(Limit::Timeout),
            tuned: in_force(&policy, &tuned, name, Limit::Timeout).is_some(),
        },
        export: ExportView::of(policy.export()),
    };
    drop(tuned);
    Ok(limits)
}

/// `set_limits` input: the limits to change and, optionally, the one connection they apply to.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetLimitsArgs {
    /// The connection's name, as `list_connections` gives it; omit it to change the limits
    /// for every connection that has no tuned value of its own.
    connection: Option<String>,
    /// Rows a `query` returns when it passes no `max_rows`.
    default_rows: Option<u64>,
    /// The most rows a `query` returns, whatever it asks for.
    max_rows: Option<u64>,
    /// About how many bytes of cells a result holds before it is cut.
    byte_budget: Option<u64>,
    /// The length a single cell is cut at.
    cell_cut: Option<u64>,
    /// The statement timeout in milliseconds; it can only be shortened.
    timeout_ms: Option<u64>,
}

impl SetLimitsArgs {
    /// The values asked for, in `Limit::ALL` order, so a refusal names the same limit first
    /// every time.
    fn requested(&self) -> Vec<(Limit, u64)> {
        Limit::ALL
            .into_iter()
            .filter_map(|limit| {
                let value = match limit {
                    Limit::DefaultRows => self.default_rows,
                    Limit::MaxRows => self.max_rows,
                    Limit::ByteBudget => self.byte_budget,
                    Limit::CellCut => self.cell_cut,
                    Limit::Timeout => self.timeout_ms,
                    _ => None,
                };
                value.map(|v| (limit, v))
            })
            .collect()
    }
}

/// A refusal only the user can lift, worded so the AI does not try again.
fn refusal(code: &'static str, reason: String) -> ToolError {
    ToolError::new(
        code,
        format!("{reason}; do not retry; ask the user to change it in Dbento's AI settings."),
    )
}

/// Checks every requested value against the policy, audits the attempt, and only when the
/// checks pass and the audit line is written stores the values in one step, answering with
/// the limits now in force. A refused or unaudited call changes nothing.
pub(crate) async fn set(
    server: &DbentoServer,
    args: SetLimitsArgs,
) -> Result<LimitsView, ToolError> {
    let requested = args.requested();
    let checked = check(server, &args, &requested).await;
    let at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let entry = |outcome| {
        TuningAudit::new(
            at_ms,
            server.root(),
            args.connection.as_deref(),
            requested.clone(),
            outcome,
        )
    };
    let conn = match checked {
        Ok(conn) => conn,
        Err(e) => {
            // A refusal is logged on a best-effort basis; the AI sees the refusal either way.
            let code = e.code().to_owned();
            audit(server, entry(AuditOutcome::Refused { code })).await;
            return Err(e);
        }
    };
    // The applied line goes first, so a change that cannot be recorded never takes effect.
    if !audit(server, entry(AuditOutcome::Applied)).await {
        return Err(refusal(
            "audit_unavailable",
            "the AI tuning audit log cannot be written, so no limit was changed".to_owned(),
        ));
    }
    {
        let mut tuned = server.tuned();
        let scope = match &conn {
            Some(c) => tuned.connection_mut(c.name()),
            None => &mut tuned.session,
        };
        for &(limit, value) in &requested {
            scope.set(limit, value, at_ms);
        }
    }
    get(
        server,
        LimitsArgs {
            connection: args.connection,
        },
    )
    .await
}

/// Appends `entry` to the audit log off the async runtime; false when no log is set or the
/// write failed.
async fn audit(server: &DbentoServer, entry: TuningAudit) -> bool {
    let Some(path) = server.ai_tuning_log().map(Path::to_path_buf) else {
        return false;
    };
    tokio::task::spawn_blocking(move || append_tuning_audit(&path, &entry))
        .await
        .is_ok_and(|written| written.is_ok())
}

/// Runs the checks in order and returns the named connection, or the first refusal.
async fn check(
    server: &DbentoServer,
    args: &SetLimitsArgs,
    requested: &[(Limit, u64)],
) -> Result<Option<ConnectionConfig>, ToolError> {
    let conn = match &args.connection {
        Some(name) => Some(server.find(name).await?.conn),
        None => None,
    };
    if requested.is_empty() {
        return Err(ToolError::new(
            "invalid_value",
            "name at least one of default_rows, max_rows, byte_budget, cell_cut or timeout_ms"
                .to_owned(),
        ));
    }
    if let Some(&(limit, _)) = requested.iter().find(|&&(l, v)| v < l.floor()) {
        return Err(ToolError::new(
            "invalid_value",
            format!("{} must be at least {}", limit.request_key(), limit.floor()),
        ));
    }
    let policy = server.policy().await;
    if !policy.enabled() {
        return Err(refusal(
            "tuning_off",
            "the user has not let the AI tune its query limits in this workspace".to_owned(),
        ));
    }
    if let Some(&(limit, _)) = requested.iter().find(|&&(l, _)| policy.locked(l)) {
        return Err(refusal(
            "locked",
            format!("the user locked {}", limit.request_key()),
        ));
    }
    for &(limit, value) in requested {
        if let Some(ceiling) = policy.ceiling(limit).filter(|&c| value > c) {
            return Err(refusal(
                "above_ceiling",
                format!(
                    "{} {value} is above the user's ceiling of {ceiling}",
                    limit.request_key()
                ),
            )
            .with_ceiling(ceiling));
        }
    }
    if let Some(c) = conn.as_ref().filter(|c| c.is_production()) {
        let loosened = requested.iter().find_map(|&(limit, value)| {
            limit
                .default_value()
                .filter(|&today| value > today)
                .map(|today| (limit, today))
        });
        if let Some((limit, today)) = loosened {
            return Err(refusal(
                "loosen_on_production",
                format!(
                    "connection {:?} is tagged production, where {} can only be tightened, \
                     to at most {today}",
                    c.name(),
                    limit.request_key()
                ),
            ));
        }
    }
    let base = u64::try_from(server.base_timeout(conn.as_ref()).as_millis()).unwrap_or(u64::MAX);
    if let Some(&(_, value)) = requested
        .iter()
        .find(|&&(l, v)| l == Limit::Timeout && v > base)
    {
        return Err(refusal(
            "timeout_tighten_only",
            format!(
                "timeout_ms {value} is above the statement timeout of {base} ms, which can only be shortened"
            ),
        ));
    }
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbento_core::ai_policy::{BYTE_BUDGET, CELL_CUT, DEFAULT_ROWS, MAX_ROWS};

    const TODAY: Resolved = Resolved {
        default_rows: DEFAULT_ROWS,
        max_rows: MAX_ROWS,
        byte_budget: BYTE_BUDGET,
        cell_cut: CELL_CUT,
    };

    fn on() -> WorkspacePolicy {
        let mut p = WorkspacePolicy::default();
        p.set_enabled(true);
        p.set_ceiling(Limit::DefaultRows, 2 * MAX_ROWS);
        p.set_ceiling(Limit::MaxRows, 2 * MAX_ROWS);
        p.set_ceiling(Limit::ByteBudget, 2 * BYTE_BUDGET);
        p.set_ceiling(Limit::CellCut, 2 * CELL_CUT);
        p
    }

    fn tuned(pairs: &[(Limit, u64)]) -> Tuned {
        let mut t = Tuned::default();
        for &(limit, value) in pairs {
            t.session.set(limit, value, 10);
        }
        t
    }

    #[test]
    fn off_means_todays_constants_whatever_was_tuned() {
        let t = tuned(&[
            (Limit::MaxRows, 1500),
            (Limit::CellCut, 256),
            (Limit::Timeout, 500),
        ]);
        let off = WorkspacePolicy::default();
        assert_eq!(resolve(&off, &t, None, false), TODAY);
        assert_eq!(
            resolve_timeout(&off, &t, None, Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(in_force(&off, &t, None, Limit::MaxRows), None);
        assert_eq!(
            resolve(&on(), &Tuned::default(), None, false),
            TODAY,
            "on, nothing tuned"
        );
    }

    #[test]
    fn a_tuned_value_is_clamped_to_the_current_ceiling() {
        let t = tuned(&[(Limit::MaxRows, 2 * MAX_ROWS)]);
        assert_eq!(resolve(&on(), &t, None, false).max_rows, 2 * MAX_ROWS);
        let mut lowered = on();
        lowered.set_ceiling(Limit::MaxRows, MAX_ROWS + 1);
        assert_eq!(resolve(&lowered, &t, None, false).max_rows, MAX_ROWS + 1);
    }

    #[test]
    fn a_locked_limit_ignores_its_tuned_value() {
        let t = tuned(&[(Limit::CellCut, 256), (Limit::Timeout, 500)]);
        let mut p = on();
        p.set_locked(Limit::CellCut, true);
        p.set_locked(Limit::Timeout, true);
        assert_eq!(resolve(&p, &t, None, false).cell_cut, CELL_CUT);
        assert_eq!(
            resolve_timeout(&p, &t, None, Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn production_only_tightens() {
        let t = tuned(&[
            (Limit::DefaultRows, 10),
            (Limit::MaxRows, 2 * MAX_ROWS),
            (Limit::ByteBudget, 2 * BYTE_BUDGET),
            (Limit::CellCut, 256),
        ]);
        assert_eq!(
            resolve(&on(), &t, Some("prod"), true),
            Resolved {
                default_rows: 10,
                max_rows: MAX_ROWS,
                byte_budget: BYTE_BUDGET,
                cell_cut: 256
            }
        );
    }

    #[test]
    fn the_timeout_only_tightens_below_the_base() {
        let base = Duration::from_secs(5);
        assert_eq!(
            resolve_timeout(&on(), &tuned(&[(Limit::Timeout, 60_000)]), None, base),
            base
        );
        assert_eq!(
            resolve_timeout(&on(), &tuned(&[(Limit::Timeout, 250)]), None, base),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn a_value_set_before_reset_at_is_dropped() {
        let mut t = Tuned::default();
        t.session.set(Limit::MaxRows, 1500, 100);
        t.connection_mut("lite").set(Limit::MaxRows, 1200, 300);
        let mut p = on();
        p.set_reset_at(200);
        assert_eq!(
            resolve(&p, &t, Some("lite"), false).max_rows,
            1200,
            "set after the reset"
        );
        assert_eq!(
            resolve(&p, &t, None, false).max_rows,
            MAX_ROWS,
            "set before the reset"
        );
        p.set_reset_at(301);
        assert_eq!(resolve(&p, &t, Some("lite"), false).max_rows, MAX_ROWS);
    }

    #[test]
    fn a_stale_connection_value_falls_back_to_the_live_session_value() {
        let mut t = Tuned::default();
        t.connection_mut("lite").set(Limit::MaxRows, 1200, 100);
        t.session.set(Limit::MaxRows, 1500, 300);
        let mut p = on();
        p.set_reset_at(200);
        assert_eq!(
            resolve(&p, &t, Some("lite"), false).max_rows,
            1500,
            "the void connection value does not shadow the session"
        );
    }

    #[test]
    fn a_connection_value_wins_over_the_session_value() {
        let mut t = tuned(&[(Limit::MaxRows, 1500), (Limit::CellCut, 512)]);
        t.connection_mut("lite").set(Limit::MaxRows, 1200, 10);
        let r = resolve(&on(), &t, Some("lite"), false);
        assert_eq!(
            (r.max_rows, r.cell_cut),
            (1200, 512),
            "the session fills the gaps"
        );
        assert_eq!(resolve(&on(), &t, Some("other"), false).max_rows, 1500);
    }

    #[test]
    fn rows_per_call_take_the_argument_or_the_default_under_the_cap() {
        let r = Resolved {
            default_rows: 50,
            max_rows: 70,
            ..TODAY
        };
        assert_eq!(r.rows(None), 50);
        assert_eq!(r.rows(Some(60)), 60);
        assert_eq!(r.rows(Some(500)), 70);
        assert_eq!(
            Resolved {
                default_rows: 500,
                ..r
            }
            .rows(None),
            70,
            "a default over the cap"
        );
    }
}
