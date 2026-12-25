//! What a SQLite session refuses through SQLite's own authorizer: a PRAGMA by what it sets, and
//! beside hidden columns every way to read one.
//!
//! SQLite applies many pragmas while it compiles them, so the refusal has to come before that,
//! and only the authorizer sees every spelling. rusqlite's wrapper around it refuses any
//! statement over a name that is not UTF-8, so a session installs it only around text that
//! names a pragma; an AI session with hidden columns needs it for life.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode};

use crate::ai_access::sqlite::{hides, holds_samples};
use crate::export::ARG_PRAGMAS;
use crate::session::ExecuteError;
use crate::workspace::HiddenColumn;

/// Settings SQLite keeps once for the process, so one session would change every other.
const PROCESS_WIDE: &[&str] = &[
    "hard_heap_limit",
    "soft_heap_limit",
    "temp_store_directory",
    "data_store_directory",
];

/// Pragmas whose value only writes to the file, as they run. Left to the read-only open to
/// refuse, an AI's `execute` can still classify one as a write and ask for approval.
/// `default_cache_size` is no such one: it sets the live cache size while compiling.
const FILE_WRITERS: &[&str] = &[
    "user_version",
    "application_id",
    "schema_version",
    "auto_vacuum",
    "incremental_vacuum",
    "wal_checkpoint",
    "optimize",
];

/// What the session is, as far as a pragma's refusal goes.
#[derive(Clone, Copy)]
struct Rules {
    read_only: bool,
    untrusted_file: bool,
    hides: bool,
}

/// The values SQLite reads as off that Dbento takes for it; any other counts as on.
fn turns_off(value: &str) -> bool {
    ["0", "off", "false", "no"]
        .iter()
        .any(|off| value.eq_ignore_ascii_case(off))
}

/// Whether the pragma's value only says what to read, so it sets nothing.
fn reads_by_argument(name: &str) -> bool {
    ARG_PRAGMAS
        .iter()
        .chain(&["table_list"])
        .any(|reads| name.eq_ignore_ascii_case(reads))
}

/// Why a session refuses `PRAGMA name = value`, or `None` when it may run. Without a value a
/// pragma only reads. A read-only session admits by name, so a setting SQLite adds later is
/// refused until it is listed.
fn refusal(rules: Rules, name: &str, value: Option<&str>) -> Option<String> {
    let value = value?;
    let name = name.to_ascii_lowercase();
    let listed = |names: &[&str]| names.contains(&name.as_str());
    if listed(PROCESS_WIDE) {
        return Some(format!(
            "PRAGMA {name} = ... changes SQLite for the whole app, so Dbento does not run it"
        ));
    }
    if rules.untrusted_file && name == "trusted_schema" && !turns_off(value) {
        return Some(
            "PRAGMA trusted_schema = ... would let the views and triggers of this file call \
             functions with side effects, and Dbento does not trust the file"
                .to_owned(),
        );
    }
    // VACUUM runs the text of the schema table again, so whoever rewrites that text could have
    // it copy a hidden column, or rename the column.
    if rules.hides && name == "writable_schema" && !rules.read_only && !turns_off(value) {
        return Some(
            "PRAGMA writable_schema = ... could open a hidden column, so a session with hidden \
             columns does not run it"
                .to_owned(),
        );
    }
    if !rules.read_only || reads_by_argument(&name) || listed(FILE_WRITERS) {
        return None;
    }
    // WAL and DELETE are kept in the file, so the open refuses them; SQLite takes any other
    // mode, abbreviations included, for the session alone.
    let mut unless = "";
    if name == "journal_mode" {
        if ["wal", "delete"]
            .iter()
            .any(|m| value.eq_ignore_ascii_case(m))
        {
            return None;
        }
        unless = " unless the value is WAL or DELETE";
    }
    Some(format!(
        "PRAGMA {name} = ... changes a session setting, which a read-only session \
         refuses{unless}; without a value it reads the setting"
    ))
}

/// What the worker is at while the authorizer is asked.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Phase {
    /// Compiling a statement on its turn, or nothing.
    #[default]
    Compile,
    /// Compiling the statement after the current one, only to learn whether one follows.
    LookAhead,
    /// Running a statement, which may compile more behind it.
    Step(Kind),
}

/// What a running statement needs of the hidden columns, by its leading keyword.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// ANALYZE, which reads back the samples it wrote.
    Analyze,
    /// VACUUM, which attaches a nameless temporary database and copies every table through it.
    Vacuum,
    Other,
}

/// What the worker and the authorizer tell each other: the phase one way, and what the last
/// statement asked for the other.
#[derive(Clone, Default)]
pub(super) struct Watch(Arc<Mutex<Seen>>);

#[derive(Default)]
struct Seen {
    phase: Phase,
    /// Whether the running VACUUM has attached its temporary database.
    attached: bool,
    /// Whether the last call was a Delete on a table of samples.
    deletes_samples: bool,
    /// What was last denied, until the error it caused is mapped.
    denied: Option<Denial>,
    /// Whether a statement compiled since the last `clear` runs `PRAGMA optimize`, as a pragma
    /// or through its table-valued function.
    optimizes: bool,
}

/// Something Dbento denied.
enum Denial {
    /// For this reason, in place of SQLite's words.
    Because(String),
    /// In SQLite's own words.
    Plainly,
}

impl Seen {
    /// Whether SQLite itself needs `action`, which the hidden columns deny, for the statement
    /// at hand. ANALYZE and VACUUM compile text of their own and the file's definitions, never
    /// the script's. The DELETE behind `ANALYZE t` looks like a script's, so there one read of
    /// a table or index name is let through and nothing of a sample.
    fn needs(&mut self, action: &AuthAction<'_>, after_delete: bool) -> bool {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "AuthAction is non_exhaustive; nothing else is excused"
        )]
        match (self.phase, *action) {
            (Phase::Step(Kind::Vacuum), AuthAction::Attach { filename: "" }) => {
                !std::mem::replace(&mut self.attached, true)
            }
            (Phase::Step(Kind::Vacuum), AuthAction::Read { .. }) => self.attached,
            (Phase::Step(Kind::Analyze), AuthAction::Read { table_name, .. })
                if holds_samples(table_name) =>
            {
                true
            }
            (
                _,
                AuthAction::Read {
                    table_name,
                    column_name: "tbl" | "idx",
                },
            ) => after_delete && holds_samples(table_name),
            _ => false,
        }
    }
}

impl Watch {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets the last statement, so a refusal whose error nobody reported cannot name a
    /// later one.
    pub(super) fn clear(&self) {
        *self.seen() = Seen::default();
    }

    /// Puts the authorizer in `phase` until the returned value is dropped.
    pub(super) fn enter(&self, phase: Phase) -> Entered<'_> {
        *self.seen() = Seen {
            phase,
            ..Seen::default()
        };
        Entered(self)
    }

    /// Whether the statement just compiled may run ANALYZE behind an answer of SQLite that it
    /// only reads.
    pub(super) fn optimizes(&self) -> bool {
        self.seen().optimizes
    }

    /// Why the authorizer denied what failed with `e`, unless SQLite's own words are right; the
    /// slot is empty afterwards. A denial nobody recorded is the wrapper's, which cannot pass on
    /// a name that is not UTF-8.
    pub(super) fn behind(&self, e: &rusqlite::Error) -> Option<ExecuteError> {
        let denied = self.seen().denied.take();
        if e.sqlite_error_code() != Some(ErrorCode::AuthorizationForStatementDenied) {
            return None;
        }
        let reason = match denied {
            Some(Denial::Because(reason)) => reason,
            Some(Denial::Plainly) => return None,
            None => {
                "a name in this file is not UTF-8, so Dbento cannot check this statement".to_owned()
            }
        };
        Some(ExecuteError::Unsupported { reason })
    }
}

/// A phase the worker is in; dropping it, on whatever path, is back to `Phase::Compile`.
pub(super) struct Entered<'a>(&'a Watch);

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        self.0.seen().phase = Phase::Compile;
    }
}

/// A connection's pragma guard: on for life beside hidden columns, else only around text that
/// names a pragma.
pub(super) struct PragmaGuard {
    rules: Rules,
    for_life: bool,
    watch: Watch,
}

impl PragmaGuard {
    /// The guard of the just opened `conn`. With `hidden`, an authorizer holding both the pragma
    /// rule and the hidden-column rule is installed at once and stays.
    pub(super) fn install(
        conn: &mut Connection,
        read_only: bool,
        untrusted_file: bool,
        hidden: Option<&[HiddenColumn]>,
        watch: Watch,
    ) -> rusqlite::Result<Self> {
        let rules = Rules {
            read_only,
            untrusted_file,
            hides: hidden.is_some(),
        };
        if let Some(hidden) = hidden {
            arm(conn, rules, watch.clone(), hides(hidden))?;
        }
        Ok(PragmaGuard {
            rules,
            for_life: hidden.is_some(),
            watch,
        })
    }

    /// Runs `job` on the connection, guarded when `text` names a pragma. A guard that cannot be
    /// switched on or off again closes the connection: `conn` is then `None`, and so is what a
    /// job that could not be guarded gets.
    pub(super) fn around<T>(
        &self,
        conn: &mut Option<Connection>,
        text: &str,
        job: impl FnOnce(Option<&Connection>) -> T,
    ) -> T {
        let arms = !self.for_life && names_pragma(text);
        if arms
            && let Some(c) = conn.as_mut()
            && arm(c, self.rules, self.watch.clone(), |_| false).is_err()
        {
            *conn = None;
        }
        self.watch.clear();
        let done = job(conn.as_ref());
        if arms
            && let Some(c) = conn.as_mut()
            && c.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
                .is_err()
        {
            *conn = None;
        }
        done
    }
}

/// Installs an authorizer that denies the pragmas `refusal` names and what `hidden` denies, and
/// tells `watch` what it saw.
fn arm(
    conn: &mut Connection,
    rules: Rules,
    watch: Watch,
    hidden: impl Fn(&AuthAction<'_>) -> bool + Send + 'static,
) -> rusqlite::Result<()> {
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        let mut seen = watch.seen();
        seen.optimizes |= optimizes(&ctx.action);
        let reason = if let AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } = ctx.action
        {
            refusal(rules, pragma_name, pragma_value)
        } else {
            None
        };
        // SQLite applies most settings while compiling, so one met by looking ahead is denied,
        // which still tells that a statement follows.
        let early = seen.phase == Phase::LookAhead
            && matches!(ctx.action, AuthAction::Pragma { pragma_name, pragma_value: Some(_) }
                if !reads_by_argument(pragma_name));
        let after_delete = std::mem::replace(
            &mut seen.deletes_samples,
            matches!(ctx.action, AuthAction::Delete { table_name } if holds_samples(table_name)),
        );
        let hides = hidden(&ctx.action) && !seen.needs(&ctx.action, after_delete);
        if reason.is_none() && !early && !hides {
            return Authorization::Allow;
        }
        seen.denied = Some(reason.map_or(Denial::Plainly, Denial::Because));
        Authorization::Deny
    }))
}

/// Whether `action` is one of a statement that runs `PRAGMA optimize`. The function form is a
/// table to SQLite, so each use reads it, under its own name whatever its alias.
fn optimizes(action: &AuthAction<'_>) -> bool {
    matches!(*action, AuthAction::Pragma { pragma_name, .. }
        if pragma_name.eq_ignore_ascii_case("optimize"))
        || matches!(*action, AuthAction::Read { table_name, .. }
            if table_name.eq_ignore_ascii_case("pragma_optimize"))
}

/// Whether `text` holds the letters of PRAGMA, in any case and anywhere. No statement sets a
/// pragma without them, and a match only means that SQLite is asked.
fn names_pragma(text: &str) -> bool {
    text.as_bytes()
        .windows(6)
        .any(|w| w.eq_ignore_ascii_case(b"pragma"))
}

#[cfg(test)]
mod tests {
    use super::{Rules, refusal};
    use crate::{ExecuteError, SessionOptions, Workspace, connect};

    #[test]
    fn a_value_decides_and_a_read_only_session_admits_by_name() {
        for (name, value, writable, read_only) in [
            ("hard_heap_limit", None, true, true),
            ("Hard_Heap_Limit", Some(""), false, false),
            ("temp_store_directory", Some("/tmp"), false, false),
            ("cache_size", None, true, true),
            ("cache_size", Some("7"), true, false),
            ("a_later_setting", Some("1"), true, false),
            ("Table_Info", Some("t"), true, true),
            ("table_list", Some("t"), true, true),
            ("user_version", Some("5"), true, true),
        ] {
            let admits = |read_only| {
                let rules = Rules {
                    read_only,
                    untrusted_file: false,
                    hides: false,
                };
                refusal(rules, name, value).is_none()
            };
            assert_eq!(
                (admits(false), admits(true)),
                (writable, read_only),
                "{name} {value:?}"
            );
        }
    }

    /// Bound statements and exports compile outside a script, so they need the guard as well.
    #[tokio::test]
    async fn a_bound_statement_is_guarded_like_a_script() {
        let dir = tempfile::tempdir().unwrap();
        rusqlite::Connection::open(dir.path().join("a.db"))
            .unwrap()
            .execute_batch("CREATE TABLE t(a)")
            .unwrap();
        let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"a.db\"\n\
                    read_only = true\n";
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let conn = ws.declared("lite").unwrap();
        let mut s = connect(&ws, conn, None, SessionOptions::default())
            .await
            .unwrap();
        let before = s.query_bound("PRAGMA cache_size", &[]).await.unwrap();
        for sql in ["PRAGMA cache_size = 7", "EXPLAIN PRAGMA cache_size = 7"] {
            let ends = [
                s.run_bound(sql, &[]).await.map(|_| ()),
                s.query_bound(sql, &[]).await.map(|_| ()),
                s.query_bound_classed(sql, &[]).await.map(|_| ()),
            ];
            for end in ends {
                assert!(
                    matches!(end, Err(ExecuteError::Unsupported { .. })),
                    "{sql}: {end:?}"
                );
            }
        }
        let after = s.query_bound("PRAGMA cache_size", &[]).await.unwrap();
        assert_eq!(after, before);
    }
}
