//! Whether a session owes the user a warning that its last write may or may not have been saved.

use crate::{
    ExecuteError, TxnError, TxnState,
    classify::{after_word, leading_keyword, mssql::mssql_executes, mysql_may_commit},
    session::{Classification, Writes},
    sqlite::skip_filler,
};
use dbento_workspace::Engine;

/// One session's flag: a statement that could save changes was handed to the driver and the
/// database has not confirmed its end.
#[derive(Debug)]
pub(crate) struct Unconfirmed {
    engine: Engine,
    /// The database itself refuses the session's writes.
    enforced: bool,
    open: bool,
}

impl Unconfirmed {
    /// `enforced` is whether the database itself keeps the session read-only.
    pub(crate) fn new(engine: Engine, enforced: bool) -> Self {
        Unconfirmed {
            engine,
            enforced,
            open: false,
        }
    }

    /// Notes `sql`, about to run in transaction `state`. Called before `execute` awaits, so a
    /// dropped future leaves the flag set; one that cannot persist leaves an earlier flag alone.
    pub(crate) fn sending(&mut self, sql: &str, c: &Classification, state: TxnState) {
        self.open |= may_persist(self.engine, self.enforced, sql, c, state);
    }

    /// Passes a driver's answer on, turning the first `SessionClosed` after an unconfirmed
    /// statement into `WriteUnconfirmed`. An `Ok` changes nothing; see `ended`.
    pub(crate) fn seen<T>(&mut self, r: Result<T, ExecuteError>) -> Result<T, ExecuteError> {
        r.map_err(|e| {
            // A stopped statement may run on, so only its end or a closed session settles it.
            if matches!(e, ExecuteError::Timeout | ExecuteError::Cancelled) {
                return e;
            }
            let open = std::mem::take(&mut self.open);
            if open && matches!(e, ExecuteError::SessionClosed) {
                ExecuteError::WriteUnconfirmed
            } else {
                e
            }
        })
    }

    /// `seen` for a call whose `Ok` means everything sent before it has ended.
    pub(crate) fn settled<T>(&mut self, r: Result<T, ExecuteError>) -> Result<T, ExecuteError> {
        if r.is_ok() {
            self.ended();
        }
        self.seen(r)
    }

    /// `settled` for a transaction command; `CommitUnknown` already tells its own story.
    pub(crate) fn settled_txn(&mut self, r: Result<(), TxnError>) -> Result<(), TxnError> {
        match r {
            Ok(()) => {
                self.ended();
                Ok(())
            }
            Err(TxnError::Session(e)) => self.seen(Err(e)).map_err(TxnError::Session),
            Err(e) => Err(e),
        }
    }

    /// The database confirmed the end of everything sent.
    pub(crate) fn ended(&mut self) {
        self.open = false;
    }
}

/// Whether `sql`, sent in transaction `state`, could leave changes behind if the connection
/// closed before its answer.
fn may_persist(
    engine: Engine,
    enforced: bool,
    sql: &str,
    c: &Classification,
    state: TxnState,
) -> bool {
    if enforced {
        return false;
    }
    let tracked = engine.capabilities().manual_transactions;
    match state {
        // A tracked state reads unknown only once the session is gone, so nothing is sent.
        TxnState::Unknown if tracked => false,
        TxnState::Unknown => c.writes != Writes::No || leads_with_sqlite_end(sql),
        TxnState::Idle => c.writes != Writes::No,
        // A failed block can only roll back, except on SQL Server, where it may be half open.
        TxnState::Failed if engine != Engine::Mssql => false,
        // The open transaction undoes an ordinary write, so only what may end it counts.
        TxnState::Failed | TxnState::Open => {
            c.writes == Writes::Unknown || c.implicit_commit || may_commit(engine, sql, c)
        }
    }
}

/// Whether `sql` may commit the transaction it runs in, by the engine's own commands.
fn may_commit(engine: Engine, sql: &str, c: &Classification) -> bool {
    match engine {
        Engine::Postgres => {
            let first = first_word(sql);
            is_any(first, &["COMMIT", "END"])
                || (is_any(first, &["PREPARE"])
                    && is_any(leading_keyword(after_word(sql, first)), &["TRANSACTION"]))
        }
        Engine::Duckdb => is_any(first_word(sql), &["COMMIT", "END"]),
        Engine::Sqlite => leads_with_sqlite_end(sql),
        Engine::Mysql => mysql_may_commit(sql),
        Engine::Mssql => c.transaction_control || mssql_executes(sql),
        // These report no open transaction, so they never get here.
        Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => false,
    }
}

/// COMMIT, END, or the RELEASE of an outermost savepoint, which commits as well.
fn leads_with_sqlite_end(sql: &str) -> bool {
    is_any(first_word(sql), &["COMMIT", "END", "RELEASE"])
}

/// The leading keyword past any empty `;` pieces the splitter left before it.
fn first_word(sql: &str) -> &str {
    leading_keyword(&sql[skip_filler(sql.as_bytes())..])
}

fn is_any(word: &str, words: &[&str]) -> bool {
    words.iter().any(|w| w.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{
        leading_keyword, mssql::mssql_classification, mysql_classification, pg_classification,
        sqlite_classification,
    };

    const CLOSED: Result<(), ExecuteError> = Err(ExecuteError::SessionClosed);

    /// The classification the engine's own classifier gives `sql`; engines that ask their
    /// database whether a statement reads are answered from its first word.
    fn classified(engine: Engine, sql: &str) -> Classification {
        if engine == Engine::Postgres {
            pg_classification(sql).classification
        } else if engine == Engine::Mysql {
            mysql_classification(sql)
        } else if engine == Engine::Mssql {
            mssql_classification(sql)
        } else {
            let writes = ["INSERT", "CREATE"].contains(&leading_keyword(sql));
            sqlite_classification(sql, !writes)
        }
    }

    fn persists(engine: Engine, state: TxnState, sql: &str) -> bool {
        may_persist(engine, false, sql, &classified(engine, sql), state)
    }

    #[test]
    fn a_statement_may_persist_by_the_engine_and_its_transaction() {
        use Engine::{Duckdb, Libsql, Mongodb, Mssql, Mysql, Postgres, Sqlite};
        use TxnState::{Failed, Idle, Open, Unknown};
        const INSERT: &str = "INSERT INTO t VALUES (1)";
        let cases = [
            ("idle write", Postgres, Idle, INSERT, true),
            ("idle read", Postgres, Idle, "SELECT 1", false),
            ("gone session", Postgres, Unknown, INSERT, false),
            ("untracked write", Mongodb, Unknown, INSERT, true),
            ("untracked write", Libsql, Unknown, INSERT, true),
            ("untracked read", Libsql, Unknown, "SELECT 1", false),
            ("untracked commit", Libsql, Unknown, "COMMIT", true),
            ("untracked end", Libsql, Unknown, "end", true),
            ("untracked release", Libsql, Unknown, "RELEASE s", true),
            ("untracked rollback", Libsql, Unknown, "ROLLBACK", false),
            ("untracked empty piece", Libsql, Unknown, "; COMMIT", true),
            ("open write", Postgres, Open, INSERT, false),
            ("open write", Sqlite, Open, INSERT, false),
            ("open write", Mysql, Open, INSERT, false),
            ("open write", Duckdb, Open, INSERT, false),
            ("open write", Mssql, Open, INSERT, false),
            ("open commit", Postgres, Open, "COMMIT", true),
            ("open commit", Sqlite, Open, "COMMIT", true),
            ("open commit", Mysql, Open, "COMMIT", true),
            ("open commit", Duckdb, Open, "COMMIT", true),
            ("open commit", Mssql, Open, "COMMIT", true),
            (
                "commented commit",
                Postgres,
                Open,
                "  -- note\n commit",
                true,
            ),
            ("commented commit", Mysql, Open, "# note\n commit", true),
            ("versioned commit", Mysql, Open, "/*!50000 COMMIT */", true),
            ("open end", Postgres, Open, "END", true),
            ("open end", Sqlite, Open, "END", true),
            ("open end", Duckdb, Open, "END", true),
            ("open release", Sqlite, Open, "RELEASE s", true),
            ("open release", Postgres, Open, "RELEASE s", false),
            ("open release", Duckdb, Open, "RELEASE s", false),
            (
                "two-phase prepare",
                Postgres,
                Open,
                "PREPARE TRANSACTION 'x'",
                true,
            ),
            (
                "commented two-phase prepare",
                Postgres,
                Open,
                "PREPARE /* c */ TRANSACTION 'x'",
                true,
            ),
            (
                "statement prepare",
                Postgres,
                Open,
                "PREPARE p AS SELECT 1",
                false,
            ),
            (
                "implicit commit",
                Mysql,
                Open,
                "CREATE TABLE n (a int)",
                true,
            ),
            ("open call", Mysql, Open, "CALL p()", true),
            ("open call", Postgres, Open, "CALL p()", false),
            ("open rollback", Postgres, Open, "ROLLBACK", false),
            ("open exec", Mssql, Open, "EXEC p", true),
            (
                "open execute later",
                Mssql,
                Open,
                "SELECT 1; execute p",
                true,
            ),
            ("open exec in text", Mssql, Open, "SELECT 'EXEC p'", false),
            ("failed commit", Postgres, Failed, "COMMIT", false),
            ("failed commit", Mssql, Failed, "COMMIT", true),
            ("failed write", Mssql, Failed, INSERT, false),
        ];
        for (label, engine, state, sql, want) in cases {
            assert_eq!(
                persists(engine, state, sql),
                want,
                "{label}: {engine:?} {state:?} {sql:?}"
            );
        }
    }

    #[test]
    fn an_unparsed_statement_may_end_the_open_transaction() {
        let mut class = classified(Engine::Postgres, "SELECT 1");
        class.writes = Writes::Unknown;
        for state in [TxnState::Open, TxnState::Idle] {
            assert!(
                may_persist(Engine::Postgres, false, "odd", &class, state),
                "{state:?}"
            );
        }
        assert!(!may_persist(
            Engine::Postgres,
            false,
            "odd",
            &class,
            TxnState::Failed
        ));
    }

    #[test]
    fn a_database_enforced_read_only_session_persists_nothing() {
        let sql = "INSERT INTO t VALUES (1)";
        let class = classified(Engine::Postgres, sql);
        assert!(!may_persist(
            Engine::Postgres,
            true,
            sql,
            &class,
            TxnState::Idle
        ));
    }

    /// A flag on an idle Postgres session that has sent each of `sent`.
    fn after(sent: &[&str]) -> Unconfirmed {
        let mut flag = Unconfirmed::new(Engine::Postgres, false);
        for sql in sent {
            flag.sending(sql, &classified(Engine::Postgres, sql), TxnState::Idle);
        }
        flag
    }

    fn unconfirmed(r: &Result<(), ExecuteError>) -> bool {
        matches!(r, Err(ExecuteError::WriteUnconfirmed))
    }

    fn plain(r: &Result<(), ExecuteError>) -> bool {
        matches!(r, Err(ExecuteError::SessionClosed))
    }

    const WRITE: &str = "INSERT INTO t VALUES (1)";

    #[test]
    fn a_write_cut_by_a_closed_session_is_reported_once() {
        let mut flag = after(&[WRITE]);
        let first = flag.seen(CLOSED);
        assert!(unconfirmed(&first), "{first:?}");
        let second = flag.seen(CLOSED);
        assert!(plain(&second), "{second:?}");
    }

    #[test]
    fn a_read_or_nothing_sent_stays_a_closed_session() {
        for sent in [&["SELECT 1"][..], &[]] {
            let r = after(sent).seen(CLOSED);
            assert!(plain(&r), "{sent:?}: {r:?}");
        }
    }

    #[test]
    fn a_write_that_ended_stays_a_closed_session() {
        let mut flag = after(&[WRITE]);
        flag.ended();
        let r = flag.seen(CLOSED);
        assert!(plain(&r), "{r:?}");
    }

    #[test]
    fn a_settled_success_confirms_everything_sent() {
        let mut flag = after(&[WRITE]);
        flag.settled(Ok(())).unwrap();
        let r = flag.settled(CLOSED);
        assert!(plain(&r), "{r:?}");
        let r = after(&[WRITE]).settled(CLOSED);
        assert!(unconfirmed(&r), "{r:?}");
    }

    #[test]
    fn a_success_alone_does_not_confirm_the_write() {
        let mut flag = after(&[WRITE]);
        flag.seen(Ok(())).unwrap();
        let r = flag.seen(CLOSED);
        assert!(unconfirmed(&r), "{r:?}");
    }

    #[test]
    fn a_stopped_write_may_still_run_on() {
        for stop in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            let label = stop.to_string();
            let mut flag = after(&[WRITE]);
            assert!(flag.seen::<()>(Err(stop)).is_err(), "{label}");
            let r = flag.seen(CLOSED);
            assert!(unconfirmed(&r), "{label}: {r:?}");
        }
    }

    #[test]
    fn an_error_that_tells_the_writes_fate_passes_through_and_clears() {
        let told = [
            ExecuteError::database("23505", "duplicate key"),
            ExecuteError::StoppedAtDrainCap,
            ExecuteError::SessionEnded {
                reason: "gone".to_owned(),
            },
        ];
        for e in told {
            let label = e.to_string();
            let mut flag = after(&[WRITE]);
            let passed = flag.seen::<()>(Err(e)).unwrap_err();
            assert_eq!(passed.to_string(), label);
            let r = flag.seen(CLOSED);
            assert!(plain(&r), "{label}: {r:?}");
        }
    }

    #[test]
    fn a_later_read_does_not_hide_the_write() {
        let r = after(&[WRITE, "SELECT 1"]).seen(CLOSED);
        assert!(unconfirmed(&r), "{r:?}");
    }

    #[test]
    fn a_transaction_command_goes_through_the_flag() {
        let mut flag = after(&[WRITE]);
        let r = flag.settled_txn(Err(TxnError::Session(ExecuteError::SessionClosed)));
        assert!(
            matches!(r, Err(TxnError::Session(ExecuteError::WriteUnconfirmed))),
            "{r:?}"
        );
        let mut flag = after(&[WRITE]);
        flag.settled_txn(Ok(())).unwrap();
        let r = flag.seen(CLOSED);
        assert!(plain(&r), "{r:?}");
        let lost = TxnError::CommitUnknown(ExecuteError::SessionClosed);
        let r = after(&[]).settled_txn(Err(lost));
        assert!(
            matches!(r, Err(TxnError::CommitUnknown(ExecuteError::SessionClosed))),
            "{r:?}"
        );
    }

    #[test]
    fn an_unconfirmed_write_closes_the_session_and_says_to_check() {
        let e = ExecuteError::WriteUnconfirmed;
        assert!(e.closes_session());
        assert_eq!(
            e.message_for(Engine::Postgres),
            "the connection closed before the database confirmed the last write, so it may or \
             may not have been saved; check the data before running it again"
        );
    }
}
