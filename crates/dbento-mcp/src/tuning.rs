//! Values an AI tuned for its own session, and the limits they resolve to under the
//! workspace's policy.

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use dbento_core::ai_policy::{Limit, WorkspacePolicy};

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
