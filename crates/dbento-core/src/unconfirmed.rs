//! Whether a session owes the user a warning that its last write may or may not have been saved.

use crate::{
    ExecuteError, TxnError, TxnState,
    classify::{
        leading_keyword, mssql::mssql_executes, mysql_may_commit, mysql_only_commits,
        mysql_only_dml,
    },
    comments::leading_words,
    session::{
        Classification, KEPT_WITHOUT_TRANSACTIONS, LOST_BLOCK_UNKNOWN, READ_ONLY_STOPPED, Writes,
        earlier_failed,
    },
    sqlite::lead,
};
use dbento_workspace::Engine;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

/// What the open MySQL block may hold of writes: a table without transactions keeps its rows
/// whatever becomes of the block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockWrites {
    No,
    /// Sent with no block open. Only a first write under `autocommit = 0` leaves one behind it;
    /// until that shows, the statement's own error tells of it.
    Sent,
    Yes,
}

/// One session's flag: a statement that could save changes was handed to the driver and the
/// database has not confirmed its end.
#[derive(Debug)]
pub(crate) struct Unconfirmed {
    engine: Engine,
    /// The database itself refuses the session's writes.
    enforced: bool,
    /// Shared with the Postgres driver, which clears it once a dropped statement's fate is read
    /// where no caller of the session sees it.
    open: Arc<AtomicBool>,
    /// What `open` was before the statement sent last, for one that turns out never to have left.
    was_open: bool,
    /// A `Session::commit` sent its COMMIT and nobody has told how it ended. Apart from `open`, so
    /// a refused commit leaves an earlier statement's flag alone.
    commit_sent: Arc<AtomicBool>,
    in_block: BlockWrites,
    /// The statement sent last commits the block of `in_block` if it succeeds.
    commits_block: bool,
    /// A statement that may have committed ran in that block, such as a CALL, so nobody can say
    /// that a loss rolls it back.
    may_have_committed: bool,
    /// A SurrealDB unit, its class's `writes` and whether it could save changes. Each of its
    /// results asks again, and a long text takes long to read.
    unit: OnceLock<(String, Writes, bool)>,
    /// The caller has heard what the lost block, or a write nobody confirmed, left behind.
    loss_told: bool,
}

impl Unconfirmed {
    /// `enforced` is whether the database itself keeps the session read-only.
    pub(crate) fn new(engine: Engine, enforced: bool) -> Self {
        Unconfirmed {
            engine,
            enforced,
            open: Arc::default(),
            was_open: false,
            commit_sent: Arc::default(),
            in_block: BlockWrites::No,
            commits_block: false,
            may_have_committed: false,
            unit: OnceLock::new(),
            loss_told: false,
        }
    }

    /// This flag with `open` as its unconfirmed statement, which the driver clears as well.
    pub(crate) fn sharing(self, open: Arc<AtomicBool>) -> Self {
        Unconfirmed { open, ..self }
    }

    /// What a driver's `commit` sets in the poll that sends its COMMIT, so a commit dropped before
    /// its answer still warns.
    pub(crate) fn commit_sent(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.commit_sent)
    }

    /// `Session::commit` has answered, which told how its COMMIT ended or that none was sent.
    pub(crate) fn commit_answered(&self) {
        self.commit_sent.store(false, Ordering::SeqCst);
    }

    /// Whether a statement or a COMMIT was still unconfirmed, which the caller now tells.
    fn take_open(&mut self) -> bool {
        let commit = self.take_commit();
        self.open.swap(false, Ordering::SeqCst) || commit
    }

    /// Whether a dropped COMMIT's end was still unknown, which the caller now tells.
    fn take_commit(&mut self) -> bool {
        self.commit_sent.swap(false, Ordering::SeqCst)
    }

    /// Notes `sql`, about to run in transaction `state`. Called before `execute` awaits, so a
    /// dropped future leaves the flag set; one that cannot persist leaves an earlier flag alone.
    /// Returns whether `sql` could persist.
    pub(crate) fn sending(&mut self, sql: &str, c: &Classification, state: TxnState) -> bool {
        let persists = self.persists(sql, c, state);
        self.was_open = self.open.fetch_or(persists, Ordering::SeqCst);
        self.at_rest(state);
        let tracked = self.engine == Engine::Mysql && !self.enforced;
        let commits = tracked && c.may_commit(self.engine, sql);
        self.commits_block = commits && mysql_only_commits(sql);
        self.may_have_committed |= commits;
        let writes = tracked && c.writes != Writes::No && !c.session_only;
        if writes {
            self.in_block = if state == TxnState::Idle {
                BlockWrites::Sent
            } else {
                BlockWrites::Yes
            };
        }
        persists
    }

    /// Notes the transaction `state` of a session that runs nothing: with no block open, none of
    /// its writes hangs on one, and an open one holds what was sent before it.
    pub(crate) fn at_rest(&mut self, state: TxnState) {
        match state {
            TxnState::Idle => self.forget_block(),
            TxnState::Open | TxnState::Failed => self.sent_in_block(),
            TxnState::Unknown => {}
        }
    }

    fn forget_block(&mut self) {
        self.in_block = BlockWrites::No;
        self.may_have_committed = false;
    }

    fn sent_in_block(&mut self) {
        if self.in_block == BlockWrites::Sent {
            self.in_block = BlockWrites::Yes;
        }
    }

    /// `at_rest` for a statement that failed with `e`, unless it may still run on or never ran.
    pub(crate) fn failed(&mut self, e: &ExecuteError, state: TxnState) {
        if !may_run_on(e) && !e.is_stop_pending() {
            self.at_rest(state);
        }
    }

    /// What to say of the open MySQL block, or the one the session was lost with, if it may have
    /// left writes behind that no rollback undoes.
    pub(crate) fn lost_block(&self) -> Option<&'static str> {
        (self.in_block != BlockWrites::No).then_some(if self.may_have_committed {
            LOST_BLOCK_UNKNOWN
        } else {
            KEPT_WITHOUT_TRANSACTIONS
        })
    }

    /// Whether a stop or a loss of `sql`, run in transaction `state`, could leave changes behind.
    /// Wider than `sending`: a MySQL table without transactions keeps a write that the open
    /// transaction cannot undo.
    pub(crate) fn can_persist(&self, sql: &str, c: &Classification, state: TxnState) -> bool {
        let kept = !self.enforced
            && self.engine == Engine::Mysql
            && state == TxnState::Open
            && c.writes != Writes::No
            && !c.session_only;
        kept || self.persists(sql, c, state)
    }

    fn persists(&self, sql: &str, c: &Classification, state: TxnState) -> bool {
        let ask = || may_persist(self.engine, self.enforced, sql, c, state);
        // Dbento tracks no transaction there, so only the text decides.
        if self.engine != Engine::Surrealdb {
            return ask();
        }
        let (unit, writes, persists) = self.unit.get_or_init(|| (sql.to_owned(), c.writes, ask()));
        // A later result's class may be raised. Only `Writes::No` needs the text read, so asking
        // again for a raised one costs nothing.
        if *writes == c.writes && unit == sql {
            *persists
        } else {
            ask()
        }
    }

    /// `seen` for the `execute` of a statement that `sending` called `persists`.
    pub(crate) fn ran<T>(
        &mut self,
        r: Result<T, ExecuteError>,
        persists: bool,
    ) -> Result<T, ExecuteError> {
        // It never left, so only what an earlier statement left in doubt stays.
        if matches!(&r, Err(e) if e.is_stop_pending()) && !self.was_open {
            self.open.store(false, Ordering::SeqCst);
        }
        // MongoDB waits for an earlier write before it runs the next statement. A loss here may be
        // of either, so one that hits only the later read still warns.
        if r.is_ok() && !persists && self.engine == Engine::Mongodb {
            self.ended();
        }
        self.seen(r)
    }

    /// Passes a driver's answer on, turning the first `SessionClosed` or end for an earlier stop
    /// after an unconfirmed statement into `WriteUnconfirmed`. `StoppedAtDrainCap` says that the writes were rolled back,
    /// so it becomes that too while a COMMIT is unconfirmed. What else a lost MySQL block or a
    /// stopped read-only statement left behind is told as `with_fate` says. An `Ok` changes
    /// nothing; see `done` and `next`. Nor does a `StopPending`, which tells of no earlier
    /// statement.
    pub(crate) fn seen<T>(&mut self, r: Result<T, ExecuteError>) -> Result<T, ExecuteError> {
        r.map_err(|e| {
            // A stopped statement may run on, and so may one whose value could not be read or the
            // rest of a batch past an error; only their end or a closed session settles them.
            if may_run_on(&e)
                || e.is_stop_pending()
                || (self.answers_in_parts() && !e.closes_session())
            {
                return e;
            }
            let commit = self.take_commit();
            let open = self.take_open() || commit;
            let closed = matches!(e, ExecuteError::SessionClosed) || e.is_ended_for_stop();
            let lost = (open && closed) || (commit && matches!(e, ExecuteError::StoppedAtDrainCap));
            self.with_fate(if lost {
                ExecuteError::WriteUnconfirmed
            } else {
                e
            })
        })
    }

    /// `e` with what MySQL makes of it: the first `SessionClosed` of a block that wrote says that
    /// tables without transactions keep their rows, unless a wider doubt was told, and a cap on a
    /// session that cannot write says that nothing was written.
    fn with_fate(&mut self, e: ExecuteError) -> ExecuteError {
        let capped = matches!(e, ExecuteError::StoppedAtDrainCap);
        let closed = matches!(e, ExecuteError::SessionClosed);
        let reason = if capped && self.enforced && self.engine == Engine::Mysql {
            READ_ONLY_STOPPED
        } else if closed
            && self.in_block == BlockWrites::Yes
            && !self.loss_told
            && let Some(text) = self.lost_block()
        {
            self.loss_told = true;
            text
        } else {
            self.loss_told |= e.closes_session() && e.write_unconfirmed();
            return e;
        };
        ExecuteError::SessionEnded {
            reason: reason.to_owned(),
        }
    }

    /// Passes a driver's answer on, before `seen`: a reply that broke off under an unconfirmed
    /// statement becomes `WriteUnconfirmed` if the session `ended` with it.
    pub(crate) fn broke_off<T>(
        &mut self,
        r: Result<T, ExecuteError>,
        ended: bool,
    ) -> Result<T, ExecuteError> {
        r.map_err(|e| {
            // One that kept the session saved nothing, such as a COMMIT with no transaction open.
            let lost = ended && matches!(e, ExecuteError::IncompleteResult { .. });
            if lost && self.take_open() {
                ExecuteError::WriteUnconfirmed
            } else {
                e
            }
        })
    }

    /// Passes a settle's or close's answer on, before `settled` or `seen`: a stop whose
    /// statement's end was `unseen` becomes `WriteUnconfirmed` under an unconfirmed statement.
    pub(crate) fn unheard<T>(
        &mut self,
        r: Result<T, ExecuteError>,
        unseen: bool,
    ) -> Result<T, ExecuteError> {
        r.map_err(|e| {
            let stopped = matches!(e, ExecuteError::Cancelled | ExecuteError::Timeout);
            if unseen && stopped && self.take_open() {
                ExecuteError::WriteUnconfirmed
            } else {
                e
            }
        })
    }

    /// Passes a close's answer on, before `unheard` and `seen`: the driver returns an earlier
    /// statement's error, and `later_lost` says that a later one's answer was lost behind it. If
    /// that one could have saved changes, both are told in one error.
    pub(crate) fn after_earlier<T>(
        &mut self,
        r: Result<T, ExecuteError>,
        later_lost: bool,
    ) -> Result<T, ExecuteError> {
        r.map_err(|e| {
            let doubted = matches!(
                e,
                ExecuteError::AnswerLost {
                    doubt_told: true,
                    ..
                }
            );
            // One that ended the session or was never sent tells of no failure to add to.
            let silent = (e.closes_session() && !doubted) || e.is_stop_pending();
            if !later_lost || silent || !self.take_open() {
                return e;
            }
            // One that names the earlier write in doubt lacks only the doubt about the later one.
            let reason = if let ExecuteError::AnswerLost {
                reason,
                doubt_told: true,
                ..
            } = e
            {
                reason
            } else {
                earlier_failed(&e.to_string())
            };
            ExecuteError::answer_lost(reason, false)
        })
    }

    /// Passes a settle's or close's answer on, before `seen`: a driver that returns an earlier
    /// error while a COMMIT is still unconfirmed has lost that one's answer, so both are told.
    pub(crate) fn before_commit<T>(
        &mut self,
        r: Result<T, ExecuteError>,
    ) -> Result<T, ExecuteError> {
        let lost = self.commit_sent.load(Ordering::SeqCst);
        self.after_earlier(r, lost)
    }

    /// A result was read to its end. Where one batch gives several results, that proves nothing
    /// about the statements after it.
    pub(crate) fn done(&mut self) {
        if !self.answers_in_parts() {
            self.ended();
        }
        if std::mem::take(&mut self.commits_block) {
            self.forget_block();
        }
    }

    /// `seen` for a script's next statement, which may prove the end of the one before.
    /// `continues` is whether it is a later result of the batch already running.
    pub(crate) fn next<T>(
        &mut self,
        r: Option<Result<T, ExecuteError>>,
        continues: bool,
    ) -> Option<Result<T, ExecuteError>> {
        if !continues {
            self.unit = OnceLock::new();
        }
        let ended = match &r {
            Some(Err(_)) => false,
            Some(Ok(_)) => !continues && self.next_settles(),
            // libSQL finds its script empty before it looks at what is still running.
            None => self.next_settles() && self.engine != Engine::Libsql,
        };
        if ended {
            self.ended();
        }
        r.map(|r| self.seen(r))
    }

    /// `seen` for `Session::settle`. Its drain is over whenever the session stays open, so an
    /// error then tells the end of everything sent as well as `Ok` does. Not on SQL Server, where
    /// a statement's owed error is answered first even when the client is already lost.
    pub(crate) fn settled(&mut self, r: Result<(), ExecuteError>) -> Result<(), ExecuteError> {
        let r = self.before_commit(r);
        let ended = match &r {
            Ok(()) => true,
            Err(e) => self.engine != Engine::Mssql && !e.closes_session() && !e.is_stop_pending(),
        };
        if ended {
            self.ended();
        }
        self.seen(r)
    }

    /// `seen` for a transaction command, whose `Ok` means everything sent has ended;
    /// `CommitUnknown` already tells its own story.
    pub(crate) fn settled_txn(&mut self, r: Result<(), TxnError>) -> Result<(), TxnError> {
        match r {
            Ok(()) => {
                self.ended();
                self.forget_block();
                Ok(())
            }
            Err(TxnError::Session(e)) => self.seen(Err(e)).map_err(TxnError::Session),
            Err(e) => {
                // Refused by the state a full settle left, so an earlier dropped COMMIT has ended.
                if matches!(
                    e,
                    TxnError::NotOpen | TxnError::AlreadyOpen | TxnError::Failed
                ) {
                    self.commit_answered();
                }
                self.loss_told |= matches!(e, TxnError::CommitUnknown(_));
                Err(e)
            }
        }
    }

    /// `settled_txn` for `Session::commit`, whose answer tells how its COMMIT ended or that none was
    /// sent. A `StopPending` came before anything was looked at, so an earlier dropped COMMIT stays
    /// untold.
    pub(crate) fn committed(&mut self, r: Result<(), TxnError>) -> Result<(), TxnError> {
        let held = matches!(&r, Err(TxnError::Session(e)) if e.is_stop_pending());
        // The driver's settle may have met the loss of an earlier, dropped commit, so that one is
        // told before the flag goes.
        let told = self.settled_txn(r);
        if !held {
            self.commit_answered();
        }
        told
    }

    /// The database confirmed the end of everything sent. No error will tell of it any more, so a
    /// block it may have opened counts until the state at rest says that there is none.
    fn ended(&mut self) {
        self.open.store(false, Ordering::SeqCst);
        self.commit_answered();
        self.sent_in_block();
    }

    /// Whether one batch of this engine answers with several results.
    fn answers_in_parts(&self) -> bool {
        matches!(self.engine, Engine::Mssql | Engine::Surrealdb)
    }

    /// Whether the driver settles the previous statement before it prepares the next. The others
    /// only take the next statement off their queue.
    fn next_settles(&self) -> bool {
        !matches!(
            self.engine,
            Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3
        )
    }
}

/// Whether a statement that answered `e` may still be running.
fn may_run_on(e: &ExecuteError) -> bool {
    matches!(
        e,
        ExecuteError::Timeout | ExecuteError::Cancelled | ExecuteError::Unreadable { .. }
    )
}

impl Classification {
    /// Whether `sql`, so classed on `engine`, may commit the open transaction, even if it then
    /// fails or is cut.
    pub fn may_commit(&self, engine: Engine, sql: &str) -> bool {
        self.writes == Writes::Unknown || self.implicit_commit || may_commit(engine, sql, self)
    }

    /// Whether an open transaction that is gone after `sql` failed was surely rolled back.
    pub fn failure_undid_block(&self, engine: Engine, sql: &str) -> bool {
        match engine {
            // A failure undoes the whole block here, a failed COMMIT included.
            Engine::Postgres | Engine::Duckdb => true,
            // A trigger may have committed it before the statement failed.
            Engine::Mssql => false,
            Engine::Sqlite
            | Engine::Mysql
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => !self.may_commit(engine, sql),
        }
    }
}

/// Whether `sql`, sent in transaction `state`, could leave changes behind if the connection
/// closed before its answer.
pub(crate) fn may_persist(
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
        TxnState::Unknown => {
            c.writes != Writes::No || leads_with_sqlite_end(sql) || joined_commit(engine, sql, c)
        }
        // With no transaction open, steering one or setting a session option saves nothing.
        // COMMIT stays in, since a form such as COMMIT PREPARED saves without one.
        TxnState::Idle => {
            c.writes != Writes::No && (!c.session_only || may_lead_with(engine, sql, &["COMMIT"]))
        }
        // A failed block can only roll back, except on SQL Server, where it may be half open.
        TxnState::Failed if engine != Engine::Mssql => false,
        // The open transaction undoes an ordinary write, so only what may end it counts.
        TxnState::Failed | TxnState::Open => c.may_commit(engine, sql),
    }
}

/// Whether `sql` may commit the transaction it runs in, by the engine's own commands.
fn may_commit(engine: Engine, sql: &str, c: &Classification) -> bool {
    match engine {
        // The parser says it steers the transaction and the first word rules the harmless forms
        // out, if every reading finds one, so a word hidden by a nested comment counts.
        Engine::Postgres | Engine::Duckdb => {
            let words = leading_words(engine, sql, true);
            c.transaction_control && !words.iter().all(|word| is_any(word, &KEEPS_OPEN))
        }
        Engine::Sqlite | Engine::Libsql => leads_with_sqlite_end(sql),
        // Too many statements commit, or hide one that does, to list, so only plain DML is cleared.
        Engine::Mysql => {
            let writes = c.writes != Writes::No && !c.session_only;
            mysql_may_commit(sql) || (writes && !mysql_only_dml(sql))
        }
        Engine::Mssql => c.transaction_control || mssql_executes(sql),
        Engine::Redis => runs_exec(sql),
        Engine::Surrealdb => {
            may_lead_with(engine, sql, &["COMMIT"]) || joined_commit(engine, sql, c)
        }
        // Dbento runs no transaction on these.
        Engine::Mongodb | Engine::Dynamodb | Engine::S3 => false,
    }
}

/// Transaction control that cannot commit the open transaction.
const KEEPS_OPEN: [&str; 7] = [
    "BEGIN",
    "START",
    "ROLLBACK",
    "ABORT",
    "SAVEPOINT",
    "RELEASE",
    "SET",
];

/// COMMIT, END, or the RELEASE of an outermost savepoint, which commits as well, past what
/// SQLite skips at a statement's head.
fn leads_with_sqlite_end(sql: &str) -> bool {
    let word = leading_keyword(Engine::Sqlite, lead(sql));
    is_any(word, &["COMMIT", "END", "RELEASE"])
}

/// Whether some reading of `sql` leads with one of `words`, past any empty `;` pieces the
/// splitter left before it.
fn may_lead_with(engine: Engine, sql: &str, words: &[&str]) -> bool {
    let read = leading_words(engine, sql, true);
    read.iter().any(|word| is_any(word, words))
}

/// Whether `sql` is a SurrealDB text in which a comment that not all versions end alike may have
/// joined a COMMIT to other statements. In one that writes it may also be a statement that nobody
/// could read, which alone counts as one that may commit.
fn joined_commit(engine: Engine, sql: &str, c: &Classification) -> bool {
    engine == Engine::Surrealdb
        && match c.writes {
            Writes::No => crate::surreal::units::disputed_commit(sql),
            Writes::Yes | Writes::Unknown => crate::surreal::lex::dispute(sql).is_some(),
        }
}

/// Whether a command line of `sql` is Redis's EXEC, quoted or not.
fn runs_exec(sql: &str) -> bool {
    crate::redis::lex::parse_script(sql).iter().any(|line| {
        let name = line.as_ref().ok().and_then(|s| s.args.first());
        name.is_some_and(|name| name.eq_ignore_ascii_case(b"EXEC"))
    })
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

    const NESTED_COMMIT: &str = "/* a /* b */ c */ COMMIT";
    const CLOSED: Result<(), ExecuteError> = Err(ExecuteError::SessionClosed);

    /// The classification the engine's own classifier gives `sql`; engines that ask their
    /// database whether a statement reads are answered from its first word.
    fn classified(engine: Engine, sql: &str) -> Classification {
        if matches!(engine, Engine::Postgres | Engine::Duckdb) {
            pg_classification(sql).classification
        } else if engine == Engine::Mysql {
            mysql_classification(sql)
        } else if engine == Engine::Mssql {
            mssql_classification(sql)
        } else {
            let writes = ["INSERT", "CREATE"].contains(&leading_keyword(engine, sql));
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
            ("marked commit", Sqlite, Open, "\u{feff}COMMIT", true),
            ("marked end", Sqlite, Open, "/* c */ \x0b\u{feff}END", true),
            ("marked insert", Sqlite, Open, "\u{feff}INSERT", false),
            ("untracked marked end", Libsql, Unknown, "\u{feff}END", true),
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
            ("nested comment", Postgres, Open, NESTED_COMMIT, true),
            ("nested comment", Duckdb, Open, NESTED_COMMIT, true),
            ("open begin", Postgres, Open, "BEGIN", false),
            ("open rollback", Duckdb, Open, "ROLLBACK", false),
            (
                "open set",
                Postgres,
                Open,
                "SET TRANSACTION READ ONLY",
                false,
            ),
            ("open rollback", Postgres, Open, "ROLLBACK", false),
            ("open exec", Mssql, Open, "EXEC p", true),
            (
                "open execute later",
                Mssql,
                Open,
                "SELECT 1; execute p",
                true,
            ),
            ("open bare call", Mssql, Open, "dbo.p 1", true),
            ("open exec in text", Mssql, Open, "SELECT 'EXEC p'", false),
            ("idle set", Postgres, Idle, "SET a.b = 'c'", false),
            ("idle begin", Postgres, Idle, "BEGIN", false),
            ("idle rollback", Postgres, Idle, "ROLLBACK", false),
            ("idle commit", Postgres, Idle, "COMMIT", true),
            ("prepared", Postgres, Idle, "COMMIT PREPARED 'x'", true),
            ("server", Postgres, Idle, "ALTER SYSTEM SET a = 1", true),
            ("idle set", Mysql, Idle, "SET autocommit = 0", false),
            ("idle begin", Mysql, Idle, "BEGIN", false),
            ("idle commit", Mysql, Idle, "COMMIT", true),
            ("server", Mysql, Idle, "SET GLOBAL a = 1", true),
            ("server", Mysql, Idle, "SET @@persist.a = 1", true),
            ("server", Mysql, Idle, "SET PASSWORD = 'x'", true),
            ("server", Mysql, Idle, "SET DEFAULT ROLE ALL TO u", true),
            ("idle set", Mssql, Idle, "SET NOCOUNT ON", false),
            ("idle rollback", Mssql, Idle, "ROLLBACK", false),
            ("idle commit", Mssql, Idle, "COMMIT", true),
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

    /// What a parser says of a statement that only steers the transaction.
    fn steering() -> Classification {
        Classification {
            writes: Writes::Yes,
            session_only: true,
            transaction_control: true,
            ..classified(Engine::Postgres, "SELECT 1")
        }
    }

    #[test]
    fn a_commit_counts_wherever_its_engine_may_end_the_comment_before_it() {
        use Engine::{Duckdb, Mysql, Postgres, Redis, Surrealdb};
        let class = steering();
        for (engine, sql, want) in [
            (Postgres, "-- c\rCOMMIT PREPARED 'x'", true),
            (Postgres, "; -- c\r; COMMIT PREPARED 'x'", true),
            (Postgres, "-- c\u{85}COMMIT PREPARED 'x'", false),
            (Postgres, "-- c\rROLLBACK", false),
            (Duckdb, "-- c\rCOMMIT", true),
            (Mysql, "# c\nCOMMIT", true),
            (Mysql, "-- c\rCOMMIT", false),
        ] {
            let persists = may_persist(engine, false, sql, &class, TxnState::Idle);
            assert_eq!(persists, want, "{engine:?} {sql:?}");
        }
        for (engine, sql, want) in [
            (Surrealdb, "# c\nCOMMIT", true),
            (Surrealdb, "// c\nCOMMIT", true),
            (Surrealdb, "-- c\u{2028}COMMIT", true),
            // Some versions end the comment at the carriage return only, others at the line feed.
            (Surrealdb, "-- c\rfoo\nCOMMIT", true),
            (Surrealdb, "-- c\rCOMMIT\nfoo", true),
            (Surrealdb, "-- COMMIT\nBEGIN", false),
            // Sent as one text, since the versions cut it in different places.
            (Surrealdb, "SELECT 1 -- c\r; COMMIT", true),
            (Surrealdb, "SELECT 1 -- c\r/*\n; COMMIT -- */", true),
            (Redis, "\"EXEC\"", true),
            (Redis, "# c\nexec", true),
            (Redis, "# EXEC", false),
            (Redis, "GET EXEC", false),
        ] {
            assert_eq!(may_commit(engine, sql, &class), want, "{engine:?} {sql:?}");
        }
    }

    #[test]
    fn a_surrealdb_unit_is_read_once_for_all_its_results() {
        use crate::surreal::lex::SCANS;
        let read = Classification {
            writes: Writes::No,
            ..steering()
        };
        let mut flag = Unconfirmed::new(Engine::Surrealdb, false);
        let asked = |flag: &mut Unconfirmed, sql: &str, continues| {
            flag.next(Some(Ok(())), continues);
            let before = SCANS.get();
            let can = flag.can_persist(sql, &read, TxnState::Unknown);
            assert_eq!(flag.sending(sql, &read, TxnState::Unknown), can);
            (can, SCANS.get() - before)
        };
        let unit = "SELECT 1 -- c\r; COMMIT";
        let (can, scans) = asked(&mut flag, unit, false);
        assert!(can && scans > 0);
        assert_eq!(asked(&mut flag, unit, true), (true, 0));
        // The next unit has an answer of its own.
        let (can, _) = asked(&mut flag, "SELECT 1 -- commit\r, 2", false);
        assert!(!can);
    }

    /// The server may count more statements than the lexer saw, which raises the later results.
    #[test]
    fn a_later_surrealdb_result_is_judged_by_its_own_class() {
        let class = |writes| Classification {
            writes,
            ..steering()
        };
        let unit = "LET $x = 1; RETURN true || 1.. / 2; SELECT * FROM bare; RETURN 7 / 2";
        let mut flag = Unconfirmed::new(Engine::Surrealdb, false);
        for (writes, want) in [
            (Writes::No, false),
            (Writes::Unknown, true),
            (Writes::Unknown, true),
            (Writes::No, false),
        ] {
            let c = class(writes);
            assert_eq!(flag.can_persist(unit, &c, TxnState::Unknown), want);
            assert_eq!(flag.sending(unit, &c, TxnState::Unknown), want);
            flag.next(Some(Ok(())), true);
        }
    }

    /// The COMMIT was a text of its own before the disputed comment joined it to what is ahead.
    #[test]
    fn a_commit_behind_a_disputed_comment_may_persist() {
        let engine = Engine::Surrealdb;
        for (sql, writes, want) in [
            ("SELECT 1 -- c\r; COMMIT", Writes::No, true),
            ("SELECT 1 -- c\r, commit", Writes::No, false),
            // One of the joined statements may be one that could not be read.
            ("RETURN fn::a() -- c\r; CREATE a", Writes::Yes, true),
        ] {
            let class = Classification {
                writes,
                ..steering()
            };
            let persists = may_persist(engine, false, sql, &class, TxnState::Unknown);
            assert_eq!(persists, want, "{sql:?}");
            assert_eq!(may_commit(engine, sql, &class), want, "{sql:?}");
        }
        assert!(!may_commit(engine, "CREATE a -- c\r\n", &steering()));
    }

    /// Postgres nests comments, so the harmless word this scan finds stands in one.
    #[test]
    fn a_harmless_word_behind_a_carriage_return_clears_no_commit() {
        for engine in [Engine::Postgres, Engine::Duckdb] {
            let sql = "-- x\r/* /* */ ROLLBACK */ COMMIT";
            assert!(may_commit(engine, sql, &steering()), "{engine:?}");
        }
    }

    #[test]
    fn a_stop_can_leave_a_mysql_write_behind_in_an_open_transaction() {
        use Engine::{Duckdb, Mssql, Mysql, Postgres, Sqlite};
        use TxnState::{Idle, Open};
        let can = |engine, enforced, sql, state| {
            let flag = Unconfirmed::new(engine, enforced);
            flag.can_persist(sql, &classified(engine, sql), state)
        };
        for engine in [Postgres, Sqlite, Duckdb, Mssql, Mysql] {
            let kept = engine == Mysql;
            assert_eq!(can(engine, false, WRITE, Open), kept, "{engine:?}");
            assert!(can(engine, false, WRITE, Idle), "{engine:?}");
            assert!(can(engine, false, "COMMIT", Open), "{engine:?}");
            for state in [Idle, Open] {
                assert!(!can(engine, false, "SELECT 1", state), "{engine:?}");
                assert!(!can(engine, true, WRITE, state), "{engine:?}");
            }
        }
        assert!(!can(Mysql, false, "SET autocommit = 0", Open));
    }

    /// Each case: whether the statement may commit the open transaction, and whether a block that
    /// is gone after its failure was surely undone.
    #[test]
    fn a_statement_may_commit_and_a_failure_undoes_by_the_engine() {
        use Engine::{
            Duckdb, Dynamodb, Libsql, Mongodb, Mssql, Mysql, Postgres, Redis, S3, Sqlite, Surrealdb,
        };
        let cases = [
            (Postgres, WRITE, false, true),
            (Postgres, "COMMIT", true, true),
            (Postgres, "END", true, true),
            (Postgres, "ROLLBACK", false, true),
            (Duckdb, WRITE, false, true),
            (Duckdb, "COMMIT", true, true),
            (Sqlite, WRITE, false, true),
            (Sqlite, "COMMIT", true, false),
            (Sqlite, "; END", true, false),
            (Sqlite, "RELEASE s", true, false),
            (Sqlite, "ROLLBACK", false, true),
            (Mysql, WRITE, false, true),
            (Mysql, "CALL p()", true, false),
            (Mysql, "CREATE TABLE n (a int)", true, false),
            (Mysql, "EXECUTE s", true, false),
            (Mysql, "LOAD DATA INFILE 'f' INTO TABLE t", true, false),
            (Mysql, "SET autocommit = 0", false, true),
            (Mysql, "SET NAMES utf8mb4", false, true),
            (Mysql, "USE d", false, true),
            (Mssql, WRITE, false, false),
            (Mssql, "COMMIT", true, false),
            (Mssql, "EXEC p", true, false),
            (Libsql, WRITE, false, true),
            (Libsql, "-- done\n commit", true, false),
            (Libsql, "END", true, false),
            (Libsql, "RELEASE s", true, false),
            (Redis, "exec", true, false),
            (Redis, "MULTI", false, true),
            (Surrealdb, "COMMIT TRANSACTION", true, false),
            (Surrealdb, "BEGIN", false, true),
            (Mongodb, WRITE, false, true),
            (Dynamodb, WRITE, false, true),
            (S3, "COMMIT", false, true),
        ];
        for (engine, sql, commits, undid) in cases {
            let class = classified(engine, sql);
            let label = format!("{engine:?} {sql:?}");
            assert_eq!(class.may_commit(engine, sql), commits, "{label}");
            assert_eq!(class.failure_undid_block(engine, sql), undid, "{label}");
        }
        let mut unread = classified(Sqlite, "SELECT 1");
        unread.writes = Writes::Unknown;
        assert!(unread.may_commit(Sqlite, "odd"), "an unread statement");
        assert!(!unread.failure_undid_block(Sqlite, "odd"), "nor its end");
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

    /// The engines whose one batch gives several results.
    const IN_PARTS: [Engine; 2] = [Engine::Mssql, Engine::Surrealdb];
    /// The engines whose driver settles the last statement before it prepares the next.
    const SETTLING: [Engine; 4] = [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Duckdb,
    ];
    /// The engines whose driver only takes the next statement off its queue.
    const QUEUED: [Engine; 4] = [Engine::Mongodb, Engine::Redis, Engine::Dynamodb, Engine::S3];

    /// A flag on `engine` with a write still open.
    fn open(engine: Engine) -> Unconfirmed {
        Unconfirmed::new(engine, false).sharing(Arc::new(AtomicBool::new(true)))
    }

    fn is_open(flag: &Unconfirmed) -> bool {
        flag.open.load(Ordering::SeqCst)
    }

    #[test]
    fn a_driver_that_read_the_end_of_a_write_clears_its_warning() {
        let shared = Arc::<AtomicBool>::default();
        let mut flag = Unconfirmed::new(Engine::Postgres, false).sharing(Arc::clone(&shared));
        flag.sending(WRITE, &classified(Engine::Postgres, WRITE), TxnState::Idle);
        assert!(shared.swap(false, Ordering::SeqCst), "the write is open");
        let r = flag.seen(CLOSED);
        assert!(plain(&r), "{r:?}");
    }

    /// Whether an open write on `engine` still warns after `step`.
    fn warns_after(engine: Engine, step: impl FnOnce(&mut Unconfirmed)) -> bool {
        let mut flag = open(engine);
        step(&mut flag);
        unconfirmed(&flag.seen(CLOSED))
    }

    const NEXT: Option<Result<(), ExecuteError>> = Some(Ok(()));

    #[test]
    fn a_result_that_ends_confirms_its_write_only_where_it_ends_the_batch() {
        for engine in IN_PARTS {
            assert!(warns_after(engine, Unconfirmed::done), "{engine:?}");
        }
        for engine in SETTLING.into_iter().chain(QUEUED).chain([Engine::Libsql]) {
            assert!(!warns_after(engine, Unconfirmed::done), "{engine:?}");
        }
    }

    #[test]
    fn a_later_result_of_the_same_batch_confirms_nothing() {
        for engine in IN_PARTS {
            let warns = |continues| warns_after(engine, |f| drop(f.next(NEXT, continues)));
            assert!(warns(true), "{engine:?}");
            assert!(!warns(false), "{engine:?}");
        }
    }

    #[test]
    fn the_next_statement_confirms_the_last_where_the_driver_settles_first() {
        let more = |engine| warns_after(engine, |f| drop(f.next(NEXT, false)));
        let none = |engine| warns_after(engine, |f| drop(f.next::<()>(None, false)));
        for engine in SETTLING.into_iter().chain(IN_PARTS) {
            assert!(!more(engine) && !none(engine), "{engine:?}");
        }
        for engine in QUEUED {
            assert!(more(engine) && none(engine), "{engine:?}");
        }
        assert!(!more(Engine::Libsql) && none(Engine::Libsql));
    }

    #[test]
    fn a_session_closed_at_the_next_statement_is_upgraded_once() {
        for engine in IN_PARTS.into_iter().chain(SETTLING).chain(QUEUED) {
            let mut flag = open(engine);
            let first = flag.next(Some(CLOSED), false).unwrap();
            assert!(unconfirmed(&first), "{engine:?}: {first:?}");
            let second = flag.next(Some(CLOSED), false).unwrap();
            assert!(plain(&second), "{engine:?}: {second:?}");
        }
    }

    #[test]
    fn a_statement_error_ends_the_write_only_where_the_batch_cannot_run_on() {
        let fail = |f: &mut Unconfirmed| {
            drop(f.seen::<()>(Err(ExecuteError::database("547", "refused"))));
        };
        for engine in IN_PARTS {
            assert!(warns_after(engine, fail), "{engine:?}");
        }
        for engine in SETTLING {
            assert!(!warns_after(engine, fail), "{engine:?}");
        }
    }

    #[test]
    fn a_settle_that_keeps_the_session_confirms_everything_sent() {
        for engine in IN_PARTS.into_iter().chain(SETTLING).chain(QUEUED) {
            let answers = [
                Ok(()),
                Err(ExecuteError::Cancelled),
                Err(ExecuteError::Timeout),
                Err(ExecuteError::database("547", "refused")),
            ];
            for answer in answers {
                let label = format!("{engine:?}: {answer:?}");
                // SQL Server may answer an owed error once its client is gone.
                let keeps = engine == Engine::Mssql && answer.is_err();
                let warns = warns_after(engine, |f| drop(f.settled(answer)));
                assert_eq!(warns, keeps, "{label}");
            }
            assert!(!warns_after(engine, |f| drop(f.settled_txn(Ok(())))));
        }
    }

    /// A MongoDB write that was cancelled, then a read prepared after it.
    fn cancelled_write_then_a_read() -> (Unconfirmed, bool) {
        let mut flag = open(Engine::Mongodb);
        drop(flag.seen::<()>(Err(ExecuteError::Cancelled)));
        drop(flag.next(NEXT, false));
        let read = classified(Engine::Postgres, "SELECT 1");
        let persists = flag.sending("db.t.find()", &read, TxnState::Unknown);
        (flag, persists)
    }

    #[test]
    fn a_mongodb_read_that_ran_confirms_the_write_before_it() {
        let (mut flag, persists) = cancelled_write_then_a_read();
        flag.ran(Ok(()), persists).unwrap();
        let r = flag.seen(CLOSED);
        assert!(plain(&r), "{r:?}");
        assert!(warns_after(Engine::Mongodb, |f| drop(f.ran(Ok(()), true))));
        assert!(warns_after(Engine::Postgres, |f| drop(
            f.ran(Ok(()), false)
        )));
    }

    #[test]
    fn a_mongodb_read_that_met_the_loss_still_warns_of_the_write_before_it() {
        let (mut flag, persists) = cancelled_write_then_a_read();
        let r = flag.ran(CLOSED, persists);
        assert!(unconfirmed(&r), "{r:?}");
    }

    // DuckDB nests block comments as Postgres does, so both can hide the first word.
    #[cfg(feature = "duckdb")]
    #[test]
    fn duckdb_nests_block_comments() {
        let db = ::duckdb::Connection::open_in_memory().unwrap();
        db.execute_batch("BEGIN").unwrap();
        db.execute_batch(NESTED_COMMIT).unwrap();
        assert!(db.is_autocommit());
    }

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
    fn an_unreadable_value_leaves_the_write_open_and_an_unsupported_statement_does_not() {
        let unsupported = || -> Result<(), ExecuteError> {
            Err(ExecuteError::Unsupported {
                reason: "COPY".to_owned(),
            })
        };
        let mut flag = after(&[WRITE]);
        let passed = flag.seen::<()>(Err(ExecuteError::unreadable("not UTF-8", false)));
        assert!(matches!(passed, Err(ExecuteError::Unreadable { .. })));
        let [first, second] = [flag.seen(CLOSED), flag.seen(CLOSED)];
        assert!(
            unconfirmed(&first) && plain(&second),
            "{first:?}, {second:?}"
        );

        let mut flag = after(&[WRITE]);
        assert!(flag.seen(unsupported()).is_err());
        let r = flag.seen(CLOSED);
        assert!(plain(&r), "{r:?}");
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

    /// What a session with `sent` running says when its reply breaks off, and then once closed.
    fn broken(sent: &[&str], ended: bool) -> [Result<(), ExecuteError>; 2] {
        let mut flag = after(sent);
        let cut = Err(ExecuteError::IncompleteResult {
            rows_delivered: 0,
            began: false,
        });
        let cut = flag.broke_off(cut, ended);
        [flag.seen(cut), flag.seen(CLOSED)]
    }

    #[test]
    fn a_reply_that_breaks_off_is_unconfirmed_only_for_a_write_that_ended_the_session() {
        let [cut, later] = broken(&[WRITE], true);
        assert!(unconfirmed(&cut) && plain(&later), "{cut:?}, {later:?}");
        for (sent, ended) in [(WRITE, false), ("SELECT 1", true), ("SELECT 1", false)] {
            let [cut, later] = broken(&[sent], ended);
            assert!(
                matches!(cut, Err(ExecuteError::IncompleteResult { .. })) && plain(&later),
                "{sent}, ended {ended}: {cut:?}, {later:?}"
            );
        }
    }

    #[test]
    fn a_stop_whose_end_was_not_seen_is_unconfirmed_once() {
        for stop in [|| ExecuteError::Cancelled, || ExecuteError::Timeout] {
            let mut flag = after(&[WRITE]);
            let first = flag.unheard::<()>(Err(stop()), true);
            assert!(unconfirmed(&first), "{first:?}");
            let second = flag.unheard::<()>(Err(stop()), true);
            assert_eq!(second.unwrap_err().to_string(), stop().to_string());
            let later = flag.seen(CLOSED);
            assert!(plain(&later), "{later:?}");
        }
    }

    #[test]
    fn only_an_unseen_stop_of_an_unconfirmed_write_is_upgraded() {
        let error = || ExecuteError::database("23505", "duplicate key");
        let cases = [
            ("seen", WRITE, ExecuteError::Cancelled, false),
            ("a read", "SELECT 1", ExecuteError::Cancelled, true),
            ("another error", WRITE, error(), true),
            ("closed", WRITE, ExecuteError::SessionClosed, true),
        ];
        for (label, sent, e, unseen) in cases {
            let told = e.to_string();
            let mut flag = after(&[sent]);
            let passed = flag.unheard::<()>(Err(e), unseen).unwrap_err();
            assert_eq!(passed.to_string(), told, "{label}");
            assert_eq!(is_open(&flag), sent == WRITE, "{label}");
        }
        let mut flag = after(&[WRITE]);
        assert!(flag.unheard(Ok(()), true).is_ok() && is_open(&flag));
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

    /// A flag whose COMMIT was sent by a commit that was then dropped.
    fn dropped_commit(sent: &[&str]) -> Unconfirmed {
        let flag = after(sent);
        flag.commit_sent().store(true, Ordering::SeqCst);
        flag
    }

    /// One way a session passes on the answer it is given.
    type Teller = fn(&mut Unconfirmed, Result<(), ExecuteError>) -> Result<(), ExecuteError>;

    #[test]
    fn a_dropped_commit_is_unconfirmed_once_wherever_a_write_is() {
        let stop = || Err(ExecuteError::Timeout);
        let cut = || {
            Err(ExecuteError::IncompleteResult {
                rows_delivered: 0,
                began: false,
            })
        };
        let tellers: [Teller; 5] = [
            |f, _| f.seen(CLOSED),
            |f, _| f.settled(CLOSED),
            |f, r| f.unheard(r, true),
            |f, r| f.broke_off(r, true),
            // The opening settle of a second commit.
            |f, r| match f.settled_txn(r.map_err(TxnError::Session)) {
                Err(TxnError::Session(e)) => Err(e),
                other => panic!("{other:?}"),
            },
        ];
        for (step, (tell, r)) in tellers
            .into_iter()
            .zip([CLOSED, CLOSED, stop(), cut(), CLOSED])
            .enumerate()
        {
            let mut flag = dropped_commit(&[]);
            let first = tell(&mut flag, r);
            assert!(unconfirmed(&first), "{step}: {first:?}");
            let second = flag.seen(CLOSED);
            assert!(plain(&second), "{step}: {second:?}");
        }
    }

    #[test]
    fn a_dropped_commit_that_ended_gives_no_warning() {
        let ends: [fn(&mut Unconfirmed); 4] = [
            |f| f.settled(Ok(())).unwrap(),
            |f| drop(f.next(NEXT, false)),
            |f| drop(f.settled_txn(Err(TxnError::NotOpen))),
            |f| f.commit_answered(),
        ];
        for (step, end) in ends.into_iter().enumerate() {
            let mut flag = dropped_commit(&[]);
            end(&mut flag);
            let r = flag.seen(CLOSED);
            assert!(plain(&r), "{step}: {r:?}");
        }
    }

    #[test]
    fn a_refused_commit_leaves_an_earlier_write_open() {
        for refusal in [TxnError::NotOpen, TxnError::Failed, TxnError::Unsupported] {
            let label = refusal.to_string();
            let mut flag = after(&[WRITE]);
            assert!(flag.settled_txn(Err(refusal)).is_err());
            flag.commit_answered();
            let r = flag.seen(CLOSED);
            assert!(unconfirmed(&r), "{label}: {r:?}");
        }
    }

    #[test]
    fn an_earlier_error_tells_of_a_later_lost_write_once() {
        for mut flag in [after(&[WRITE]), dropped_commit(&[])] {
            let earlier = Err::<(), _>(ExecuteError::Cancelled);
            let told = flag.after_earlier(earlier, true).unwrap_err();
            assert!(told.closes_session() && told.write_unconfirmed(), "{told}");
            let both = format!("an earlier statement failed: {}", ExecuteError::Cancelled);
            assert!(told.to_string().contains(&both), "{told}");
            let later = flag.seen(CLOSED);
            assert!(plain(&later), "{later:?}");
        }
    }

    #[test]
    fn an_earlier_error_stands_alone_unless_a_later_write_was_lost() {
        let error = || ExecuteError::database("23505", "duplicate key");
        let cases = [
            ("nothing lost", WRITE, error(), false),
            ("a lost read", "SELECT 1", error(), true),
            ("a closed session", WRITE, ExecuteError::SessionClosed, true),
        ];
        for (label, sent, e, later_lost) in cases {
            let told = e.to_string();
            let mut flag = after(&[sent]);
            let passed = flag.after_earlier::<()>(Err(e), later_lost).unwrap_err();
            assert_eq!(passed.to_string(), told, "{label}");
            assert_eq!(is_open(&flag), sent == WRITE, "{label}");
        }
        let mut flag = after(&[WRITE]);
        assert!(flag.after_earlier(Ok(()), true).is_ok() && is_open(&flag));
    }

    #[test]
    fn a_dropped_commit_past_the_drain_cap_is_unconfirmed_and_a_write_there_is_not() {
        let cap = || Err::<(), _>(ExecuteError::StoppedAtDrainCap);
        for tell in [Unconfirmed::seen::<()>, Unconfirmed::settled] {
            let mut flag = dropped_commit(&[]);
            let first = tell(&mut flag, cap());
            assert!(unconfirmed(&first), "{first:?}");
            let second = tell(&mut flag, CLOSED);
            assert!(plain(&second), "{second:?}");
            let write = tell(&mut after(&[WRITE]), cap());
            assert!(
                matches!(write, Err(ExecuteError::StoppedAtDrainCap)),
                "{write:?}"
            );
        }
    }

    /// The session error a transaction command failed with.
    fn told_by_txn(r: Result<(), TxnError>) -> Result<(), ExecuteError> {
        let Err(TxnError::Session(e)) = r else {
            panic!("not a session error: {r:?}");
        };
        Err(e)
    }

    fn held_back<T>() -> Result<T, ExecuteError> {
        Err(ExecuteError::StopPending { stranded: false })
    }

    #[test]
    fn a_statement_held_back_for_a_stop_leaves_an_earlier_doubt_as_it_is() {
        type Tell = fn(&mut Unconfirmed) -> Result<(), ExecuteError>;
        let tells: [(&str, Tell); 7] = [
            ("seen", |f| f.seen(held_back())),
            ("next", |f| f.next(Some(held_back()), false).unwrap()),
            ("settled", |f| f.settled(held_back())),
            ("ran", |f| {
                let persists =
                    f.sending(WRITE, &classified(Engine::Postgres, WRITE), TxnState::Idle);
                f.ran(held_back(), persists)
            }),
            ("begin", |f| {
                told_by_txn(f.settled_txn(held_back().map_err(TxnError::Session)))
            }),
            ("commit", |f| {
                told_by_txn(f.committed(held_back().map_err(TxnError::Session)))
            }),
            ("close", |f| f.after_earlier(held_back(), true)),
        ];
        for (label, tell) in tells {
            for (what, mut flag) in [
                ("a write", after(&[WRITE])),
                ("a commit", dropped_commit(&[])),
            ] {
                let r = tell(&mut flag);
                assert!(
                    matches!(r, Err(ExecuteError::StopPending { stranded: false })),
                    "{label}: {r:?}"
                );
                let lost = flag.seen(CLOSED);
                assert!(unconfirmed(&lost), "{label} after {what}: {lost:?}");
            }
        }
    }

    #[test]
    fn a_session_ended_for_a_stop_still_tells_an_earlier_doubt_once() {
        type Tell = fn(&mut Unconfirmed) -> Result<(), ExecuteError>;
        let ended = || Err::<(), _>(ExecuteError::ended_for_stop());
        let tells: [Tell; 3] = [
            |f| {
                f.next(Some(Err(ExecuteError::ended_for_stop())), false)
                    .unwrap()
            },
            |f| f.settled(Err(ExecuteError::ended_for_stop())),
            |f| told_by_txn(f.settled_txn(Err(ExecuteError::ended_for_stop().into()))),
        ];
        for tell in tells {
            for mut flag in [after(&[WRITE]), dropped_commit(&[])] {
                let first = tell(&mut flag);
                assert!(unconfirmed(&first), "{first:?}");
                let second = tell(&mut flag);
                assert!(
                    matches!(&second, Err(e) if e.is_ended_for_stop()),
                    "{second:?}"
                );
            }
        }
        let told = crate::txn::settled_for_txn(ended()).unwrap_err();
        assert!(
            matches!(&told, TxnError::Session(e) if e.is_ended_for_stop()),
            "{told:?}"
        );
    }

    #[test]
    fn a_joined_earlier_error_says_once_that_it_failed() {
        let joined = ExecuteError::database("1205", "lock wait")
            .behind(&ExecuteError::database("1644", "too late"));
        let told = after(&[WRITE]).after_earlier(Err::<(), _>(joined), true);
        let said = told.unwrap_err().to_string();
        assert_eq!(
            said.matches("an earlier statement failed").count(),
            1,
            "{said}"
        );
    }

    #[test]
    fn a_write_held_back_for_a_stop_is_in_no_doubt_itself() {
        let mut flag = Unconfirmed::new(Engine::Postgres, false);
        let persists = flag.sending(WRITE, &classified(Engine::Postgres, WRITE), TxnState::Idle);
        assert!(persists && is_open(&flag));
        let r = flag.ran(held_back::<()>(), persists);
        assert!(r.is_err() && !is_open(&flag));
        let lost = flag.seen(CLOSED);
        assert!(plain(&lost), "{lost:?}");
    }

    #[test]
    fn a_settle_with_an_earlier_error_tells_of_the_dropped_commit_too() {
        let earlier = || Err(ExecuteError::database("1644", "too late"));
        for engine in SETTLING.into_iter().chain([Engine::Mssql]) {
            let mut flag = Unconfirmed::new(engine, false);
            flag.commit_sent().store(true, Ordering::SeqCst);
            let told = flag.settled(earlier()).unwrap_err();
            let ExecuteError::AnswerLost {
                reason,
                session_open: false,
                ..
            } = &told
            else {
                panic!("{engine:?}: {told:?}");
            };
            assert_eq!(
                reason, "an earlier statement failed: too late (1644)",
                "{engine:?}"
            );
            let later = flag.settled(CLOSED);
            assert!(plain(&later), "{engine:?}: {later:?}");
            // With the COMMIT answered the earlier error stands alone.
            let alone = flag.settled(earlier()).unwrap_err();
            assert!(!alone.write_unconfirmed(), "{engine:?}: {alone}");
        }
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

    #[test]
    fn a_lost_mysql_block_that_wrote_says_what_tables_without_transactions_keep() {
        use TxnState::{Idle, Open};
        let ended = |r: &Result<(), ExecuteError>| matches!(r, Err(e @ ExecuteError::SessionEnded { .. }) if e.may_keep_writes());
        let send = |flag: &mut Unconfirmed, sql: &str, state| {
            let c = classified(flag.engine, sql);
            flag.sending(sql, &c, state);
            flag.done();
        };
        let insert = "INSERT INTO my VALUES (1)";
        // A first write under autocommit = 0 starts from an idle session.
        for first in [Open, Idle] {
            let mut flag = Unconfirmed::new(Engine::Mysql, false);
            send(&mut flag, insert, first);
            send(&mut flag, "SELECT 1", Open);
            flag.at_rest(Open);
            let told = flag.seen(CLOSED);
            assert!(ended(&told), "{first:?}: {told:?}");
            let later = flag.seen(CLOSED);
            assert!(plain(&later), "told twice: {later:?}");
        }
        // Nothing of an open block is left once the state at rest is idle again.
        let mut flag = Unconfirmed::new(Engine::Mysql, false);
        send(&mut flag, insert, Open);
        flag.at_rest(Idle);
        assert!(plain(&flag.seen(CLOSED)));
        send(&mut flag, insert, Open);
        flag.settled_txn(Ok(())).unwrap();
        assert!(plain(&flag.seen(CLOSED)));
        send(&mut flag, insert, Open);
        send(&mut flag, "SELECT 1", Idle);
        assert!(plain(&flag.seen(CLOSED)));
        // A block that only read, a session that cannot write, and another engine say nothing.
        for (engine, enforced, sql) in [
            (Engine::Mysql, false, "SELECT 1"),
            (Engine::Mysql, false, "SET @a = 1"),
            (Engine::Mysql, true, insert),
            (Engine::Postgres, false, insert),
            (Engine::Mssql, false, insert),
        ] {
            let mut flag = Unconfirmed::new(engine, enforced);
            send(&mut flag, sql, Open);
            assert!(plain(&flag.seen(CLOSED)), "{engine:?} {sql}");
        }
        // The COMMIT's own doubt says more.
        let mut flag = Unconfirmed::new(Engine::Mysql, false);
        send(&mut flag, insert, Open);
        flag.commit_sent().store(true, Ordering::SeqCst);
        assert!(unconfirmed(&flag.seen(CLOSED)));
    }

    #[test]
    fn a_read_only_mysql_statement_stopped_at_the_cap_wrote_nothing() {
        for (engine, enforced, changed) in [
            (Engine::Mysql, true, true),
            (Engine::Mysql, false, false),
            (Engine::Postgres, true, false),
        ] {
            let mut flag = Unconfirmed::new(engine, enforced);
            let e = flag
                .settled(Err(ExecuteError::StoppedAtDrainCap))
                .unwrap_err();
            let ended = matches!(&e, ExecuteError::SessionEnded { reason }
                if reason == crate::session::READ_ONLY_STOPPED);
            assert_eq!(ended, changed, "{engine:?} {enforced}: {e:?}");
            assert!(e.closes_session() && !e.may_keep_writes());
        }
    }

    /// A MySQL flag whose open block holds one finished write.
    fn wrote_in_block() -> Unconfirmed {
        let mut flag = Unconfirmed::new(Engine::Mysql, false);
        flag.sending(WRITE, &classified(Engine::Mysql, WRITE), TxnState::Open);
        flag.done();
        flag
    }

    #[test]
    fn a_lost_block_still_says_that_it_may_keep_writes_once_that_was_told() {
        let mut flag = wrote_in_block();
        assert!(flag.seen(CLOSED).unwrap_err().may_keep_writes());
        assert!(flag.lost_block().is_some(), "a later notice needs it too");
    }

    #[test]
    fn a_wider_doubt_is_not_followed_by_a_claim_that_the_block_was_rolled_back() {
        let mut flag = wrote_in_block();
        let lost = TxnError::CommitUnknown(ExecuteError::SessionClosed);
        assert!(flag.settled_txn(Err(lost)).is_err());
        assert!(plain(&flag.seen(CLOSED)));

        let mut flag = wrote_in_block();
        flag.commit_sent().store(true, Ordering::SeqCst);
        assert!(unconfirmed(&flag.seen(CLOSED)));
        assert!(plain(&flag.seen(CLOSED)));
    }

    #[test]
    fn a_failed_write_leaves_a_block_only_where_one_is_still_open() {
        let refused = ExecuteError::database("1062", "duplicate key");
        for (e, state, keeps) in [
            (&refused, TxnState::Idle, false),
            (&refused, TxnState::Open, true),
            (&refused, TxnState::Unknown, true),
            // The state is stale while the statement may run on.
            (&ExecuteError::Cancelled, TxnState::Idle, true),
        ] {
            let mut flag = wrote_in_block();
            flag.failed(e, state);
            assert_eq!(flag.lost_block().is_some(), keeps, "{e} {state:?}");
        }
    }

    /// Sends each of `sql` as MySQL's own classifier reads it, in `state`, and reads its end.
    fn ran_in(flag: &mut Unconfirmed, sql: &str, state: TxnState) {
        flag.sending(sql, &classified(Engine::Mysql, sql), state);
        flag.done();
    }

    #[test]
    fn a_first_write_that_told_its_own_doubt_is_not_followed_by_a_claim_of_a_rollback() {
        // The session is lost with each of these, so no state at rest says whether a block was open.
        let ends = [
            ExecuteError::StoppedAtDrainCap,
            ExecuteError::database("1053", "server shutdown in progress"),
            ExecuteError::SessionClosed,
        ];
        for e in ends {
            let label = e.to_string();
            let mut flag = Unconfirmed::new(Engine::Mysql, false);
            flag.sending(
                "CALL p()",
                &classified(Engine::Mysql, "CALL p()"),
                TxnState::Idle,
            );
            assert!(flag.seen::<()>(Err(e)).is_err());
            flag.at_rest(TxnState::Unknown);
            let later = flag.seen(CLOSED);
            assert!(plain(&later), "{label}: {later:?}");
        }
        for stop in [|| ExecuteError::Cancelled, || ExecuteError::Timeout] {
            let mut flag = Unconfirmed::new(Engine::Mysql, false);
            flag.sending(WRITE, &classified(Engine::Mysql, WRITE), TxnState::Idle);
            assert!(flag.seen::<()>(Err(stop())).is_err());
            let severed = flag.unheard::<()>(Err(stop()), true);
            assert!(unconfirmed(&flag.settled(severed)), "{}", stop());
            let later = flag.seen(CLOSED);
            assert!(plain(&later), "{}: {later:?}", stop());
        }
    }

    #[test]
    fn a_first_write_counts_once_its_block_is_seen_open_or_nobody_can_tell() {
        use TxnState::{Idle, Open, Unknown};
        let kept = |flag: &mut Unconfirmed| flag.seen(CLOSED).unwrap_err().may_keep_writes();
        for (rest, keeps) in [(Open, true), (Unknown, true), (Idle, false)] {
            let mut flag = Unconfirmed::new(Engine::Mysql, false);
            ran_in(&mut flag, WRITE, Idle);
            flag.at_rest(rest);
            assert_eq!(kept(&mut flag), keeps, "{rest:?}");
        }
        // Stopped, then seen to have opened the block.
        let mut flag = Unconfirmed::new(Engine::Mysql, false);
        flag.sending(WRITE, &classified(Engine::Mysql, WRITE), Idle);
        assert!(flag.settled(Err(ExecuteError::Cancelled)).is_err());
        flag.at_rest(Open);
        assert!(kept(&mut flag));
        // The cap tells of its own statement only, not of the block before it.
        let mut flag = Unconfirmed::new(Engine::Mysql, false);
        ran_in(&mut flag, WRITE, Idle);
        flag.at_rest(Open);
        flag.sending("CALL p()", &classified(Engine::Mysql, "CALL p()"), Open);
        assert!(
            flag.seen::<()>(Err(ExecuteError::StoppedAtDrainCap))
                .is_err()
        );
        assert!(kept(&mut flag));
    }

    #[test]
    fn a_commit_that_leaves_a_block_open_ends_the_memory_of_the_one_before() {
        let (kept, unknown) = (Some(KEPT_WITHOUT_TRANSACTIONS), Some(LOST_BLOCK_UNKNOWN));
        for (sql, left) in [
            ("BEGIN", None),
            ("begin work;", None),
            ("START TRANSACTION", None),
            ("START TRANSACTION READ WRITE", None),
            (
                "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY",
                None,
            ),
            ("COMMIT", None),
            ("COMMIT AND CHAIN", None),
            ("-- next\n commit work and chain no release", None),
            // None of these surely commits, whatever else it does.
            ("ROLLBACK AND CHAIN", kept),
            ("SAVEPOINT a", kept),
            ("BEGIN NOT ATOMIC SELECT 1; END", unknown),
            ("BEGIN /*!99999 NOT ATOMIC SELECT 1; END */", unknown),
            ("SET STATEMENT max_statement_time=5 FOR BEGIN", unknown),
            ("IF @a THEN COMMIT AND CHAIN; END IF", unknown),
            ("CALL p()", unknown),
            ("SELECT 1", kept),
        ] {
            let mut flag = wrote_in_block();
            ran_in(&mut flag, sql, TxnState::Open);
            flag.at_rest(TxnState::Open);
            assert_eq!(flag.lost_block(), left, "{sql}");
        }
    }

    #[test]
    fn a_commit_that_may_have_failed_ends_no_memory() {
        let begin = classified(Engine::Mysql, "BEGIN");
        // Refused, stopped, and dropped before its answer.
        let refused = ExecuteError::database("1180", "got an error during COMMIT");
        for e in [Some(refused), Some(ExecuteError::Cancelled), None] {
            let mut flag = wrote_in_block();
            flag.sending("BEGIN", &begin, TxnState::Open);
            if let Some(e) = e {
                assert!(flag.seen::<()>(Err(e)).is_err());
            }
            assert!(flag.settled(Ok(())).is_ok());
            flag.at_rest(TxnState::Open);
            ran_in(&mut flag, "SELECT 1", TxnState::Open);
            flag.at_rest(TxnState::Open);
            // It may have gone through as well, so no rollback is claimed either.
            assert_eq!(flag.lost_block(), Some(LOST_BLOCK_UNKNOWN));
        }
    }

    #[test]
    fn a_block_with_a_statement_that_may_have_committed_is_not_called_rolled_back() {
        use TxnState::{Idle, Open};
        let told = |steps: &[(&str, TxnState)]| {
            let mut flag = Unconfirmed::new(Engine::Mysql, false);
            for &(sql, state) in steps {
                ran_in(&mut flag, sql, state);
                flag.at_rest(Open);
            }
            flag.seen(CLOSED).unwrap_err().lost_block()
        };
        let (kept, unknown) = (Some(KEPT_WITHOUT_TRANSACTIONS), Some(LOST_BLOCK_UNKNOWN));
        for (steps, want) in [
            (&[("BEGIN", Idle), (WRITE, Open)][..], kept),
            (&[("BEGIN", Idle), ("CALL p()", Open)], unknown),
            (
                &[(WRITE, Open), ("CALL p()", Open), ("SELECT 1", Open)],
                unknown,
            ),
            // One that opened the block itself, and one that a later commit left behind.
            (&[("CALL p()", Idle)], unknown),
            (&[("CALL p()", Open), ("BEGIN", Open), (WRITE, Open)], kept),
            (&[("CALL p()", Open), ("COMMIT AND CHAIN", Open)], None),
        ] {
            assert_eq!(told(steps), want, "{steps:?}");
        }
    }

    #[test]
    fn only_plain_mysql_writes_let_a_lost_block_be_called_rolled_back() {
        let (kept, unknown) = (Some(KEPT_WITHOUT_TRANSACTIONS), Some(LOST_BLOCK_UNKNOWN));
        for (sql, want) in [
            ("INSERT INTO t VALUES ('a;b\\'c')", kept),
            ("insert /*!50000 IGNORE */ into t values (1);", kept),
            ("REPLACE INTO t VALUES (1)", kept),
            ("UPDATE t SET a = 1 WHERE a = 2 -- one; row", kept),
            ("DELETE FROM t WHERE a = 1", kept),
            (
                "WITH c AS (SELECT 1 AS a) DELETE FROM t WHERE a IN (SELECT a FROM c)",
                kept,
            ),
            (
                "SET STATEMENT max_statement_time=5 FOR INSERT INTO t VALUES (1)",
                kept,
            ),
            ("EXECUTE s", unknown),
            ("EXECUTE IMMEDIATE 'COMMIT'", unknown),
            ("ANALYZE TABLE t", unknown),
            ("OPTIMIZE TABLE t", unknown),
            ("FLUSH TABLES", unknown),
            ("SET PASSWORD = 'x'", unknown),
            ("LOAD DATA INFILE 'f' INTO TABLE t", unknown),
            ("IF 1 THEN CALL p(); END IF", unknown),
            ("IF 1 THEN COMMIT; END IF", unknown),
            ("BEGIN NOT ATOMIC CALL p(); END", unknown),
            ("SET STATEMENT max_statement_time=5 FOR EXECUTE s", unknown),
            ("INSERT INTO t VALUES (1) /*!50000 ; CALL p() */", unknown),
            ("INSERT INTO t VALUES (1); EXECUTE s", unknown),
            ("CREATE TABLE n (a INT)", unknown),
            ("no such statement", unknown),
            ("SELECT 1", None),
            ("USE d", None),
            ("SET NAMES utf8mb4", None),
            ("SET autocommit = 0", None),
        ] {
            let mut flag = Unconfirmed::new(Engine::Mysql, false);
            ran_in(&mut flag, sql, TxnState::Open);
            flag.at_rest(TxnState::Open);
            assert_eq!(flag.lost_block(), want, "{sql}");
            assert_eq!(flag.seen(CLOSED).unwrap_err().lost_block(), want, "{sql}");
        }
    }

    #[test]
    fn a_snapshot_alone_is_no_write() {
        let snapshot = "START TRANSACTION WITH CONSISTENT SNAPSHOT";
        assert!(!persists(Engine::Mysql, TxnState::Idle, snapshot));
        let mut flag = Unconfirmed::new(Engine::Mysql, false);
        ran_in(&mut flag, snapshot, TxnState::Idle);
        flag.at_rest(TxnState::Open);
        ran_in(&mut flag, "SELECT 1", TxnState::Open);
        assert!(!flag.lost_block().is_some());
        assert!(plain(&flag.seen(CLOSED)));
    }
}
