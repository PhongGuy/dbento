//! Which statement of a run a late error belongs to: a cut result is drained after it was
//! reported, so its failure can surface statements later, or only when the session closes.

use crate::{Engine, ExecuteError};

/// Which statements of one run were executed and cut, to name the one a late error belongs to.
/// Statements are numbered as the caller numbers them.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct RunTrail {
    last: Option<usize>,
    /// The statement cut most recently.
    cut: Option<usize>,
    /// More than one statement was cut.
    several: bool,
    /// The statements that could save changes, of those cut and the last one executed.
    writes: Vec<Write>,
}

/// A statement of a [`RunTrail`] that could save changes.
#[derive(Debug, Clone)]
struct Write {
    stmt: usize,
    sql: String,
    cut: bool,
}

impl RunTrail {
    /// Records that `stmt` is being executed.
    pub fn executed(&mut self, stmt: usize) {
        self.last = Some(stmt);
        // A late error is never about an earlier statement that ran to its end.
        self.writes.retain(|w| w.cut);
    }

    /// Records that `stmt`, just [`executed`](Self::executed) with the text `sql`, could save
    /// changes; see [`Pending::can_persist`](crate::Pending::can_persist).
    pub fn wrote(&mut self, stmt: usize, sql: &str) {
        self.writes.push(Write {
            stmt,
            sql: sql.to_owned(),
            cut: false,
        });
    }

    /// Records that `stmt`'s result was cut short; the same statement twice counts once.
    pub fn cut(&mut self, stmt: usize) {
        self.several |= self.cut.is_some_and(|before| before != stmt);
        self.cut = Some(stmt);
        for w in self.writes.iter_mut().filter(|w| w.stmt == stmt) {
            w.cut = true;
        }
    }

    /// The statement executed most recently.
    pub fn last(&self) -> Option<usize> {
        self.last
    }

    /// The statement a settle or close error belongs to: the last one executed when the error
    /// closed the session, else the one cut. `None` when several were cut, or none executed.
    pub fn blamed(&self, e: &ExecuteError) -> Option<usize> {
        // The session was still open when the last statement started.
        if e.closes_session() {
            self.last
        } else if self.several {
            None
        } else {
            self.cut.or(self.last)
        }
    }

    /// The text of a settle or close error `e` that leaves a write in doubt, from
    /// [`ExecuteError::unsure_write`]: the write of the statement [`blamed`](Self::blamed), or
    /// when none can be named any write that was cut, and with `last` also the last one executed.
    pub fn unsure(&self, engine: Engine, e: &ExecuteError, last: bool) -> Option<String> {
        if let Some(stmt) = self.blamed(e) {
            return self.unsure_of(stmt, engine, e);
        }
        let mut owed = self.writes.iter().filter(|w| w.cut || last);
        owed.find_map(|w| e.unsure_write(engine, &w.sql))
    }

    /// As [`unsure`](Self::unsure), for an error `e` known to be `stmt`'s.
    pub fn unsure_of(&self, stmt: usize, engine: Engine, e: &ExecuteError) -> Option<String> {
        let write = self.writes.iter().find(|w| w.stmt == stmt)?;
        e.unsure_write(engine, &write.sql)
    }

    /// The text of a settle or close error `e` without the doubt [`unsure`](Self::unsure) adds,
    /// worded for the write of the statement [`blamed`](Self::blamed), if it is one.
    pub fn message(&self, engine: Engine, e: &ExecuteError) -> String {
        let stmt = self.blamed(e);
        let write = self.writes.iter().find(|w| Some(w.stmt) == stmt);
        write.map_or_else(
            || e.message_for(engine),
            |w| e.message_for_statement(engine, &w.sql),
        )
    }

    /// The text of `stmt`'s own error `e` when it surely undid the statement's write, from
    /// [`ExecuteError::undone_write`].
    pub fn undone_of(&self, stmt: usize, engine: Engine, e: &ExecuteError) -> Option<String> {
        let write = self.writes.iter().find(|w| w.stmt == stmt)?;
        e.undone_write(engine, &write.sql)
    }

    /// Whose an error met while asking for the next statement is: `None` when it is that next
    /// statement's own, else `Some` with the last statement executed, so `Some(None)` means
    /// that nothing was executed, never that several statements were cut. `settling` is
    /// [`Script::failed_settling`](crate::Script::failed_settling), which settles it.
    pub fn owns(&self, engine: Engine, e: &ExecuteError, settling: bool) -> Option<Option<usize>> {
        // SQL Server answers a stop of a cut batch's unread rest to the next request. Other
        // engines can really stop the next statement's own prepare.
        let stopped = engine == Engine::Mssql
            && matches!(e, ExecuteError::Cancelled | ExecuteError::Timeout)
            && self.last.is_some()
            && self.cut == self.last;
        let ran = e.write_unconfirmed() || matches!(e, ExecuteError::StoppedAtDrainCap);
        (settling || stopped || ran).then_some(self.last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trail of `ran` executed statements, of which `cuts` were cut, in that order.
    fn trail(ran: usize, cuts: &[usize]) -> RunTrail {
        let mut trail = RunTrail::default();
        for stmt in 0..ran {
            trail.executed(stmt);
            for _ in cuts.iter().filter(|&&c| c == stmt) {
                trail.cut(stmt);
            }
        }
        trail
    }

    fn failed() -> ExecuteError {
        ExecuteError::database("22012", "division by zero")
    }

    #[test]
    fn a_late_error_is_blamed_on_the_one_statement_that_can_have_raised_it() {
        for (ran, cuts, want) in [
            (0, &[][..], None),
            (3, &[], Some(2)),
            (3, &[0], Some(0)),
            (3, &[1], Some(1)),
            (3, &[1, 1], Some(1)),
            (3, &[2], Some(2)),
            (3, &[0, 1], None),
            (3, &[0, 1, 2], None),
        ] {
            let trail = trail(ran, cuts);
            for e in [failed(), ExecuteError::Cancelled, ExecuteError::Timeout] {
                assert_eq!(trail.blamed(&e), want, "{ran} {cuts:?} {e}");
            }
            // The session was still open for every statement before the last.
            for e in [
                ExecuteError::WriteUnconfirmed,
                ExecuteError::StoppedAtDrainCap,
                ExecuteError::SessionClosed,
                ExecuteError::SessionEnded {
                    reason: "the server went away".to_owned(),
                },
            ] {
                assert_eq!(trail.blamed(&e), ran.checked_sub(1), "{ran} {cuts:?} {e}");
            }
        }
    }

    #[test]
    fn a_late_stop_tells_the_doubt_of_the_write_it_can_belong_to() {
        let insert = "INSERT INTO t VALUES (1)";
        let said =
            |trail: &RunTrail, engine, last| trail.unsure(engine, &ExecuteError::Timeout, last);
        let doubt = |engine| ExecuteError::Timeout.unsure_write(engine, insert);
        assert!(doubt(Engine::Mysql).is_some());

        // Statement 0 is a cut write and 1 a read, so a stop is the write's.
        let mut one = RunTrail::default();
        one.executed(0);
        one.wrote(0, insert);
        one.cut(0);
        one.executed(1);
        assert_eq!(said(&one, Engine::Mysql, false), doubt(Engine::Mysql));
        assert_eq!(said(&one, Engine::Postgres, false), None, "surely undone");
        assert_eq!(
            one.unsure_of(1, Engine::Mysql, &ExecuteError::Timeout),
            None
        );
        // A plain error is one of them where a table can keep what came before it.
        let kept = failed().unsure_write(Engine::Mysql, insert);
        assert!(kept.is_some());
        assert_eq!(one.unsure(Engine::Mysql, &failed(), true), kept);
        assert_eq!(one.unsure(Engine::Duckdb, &failed(), true), None);

        // With a second cut nobody can be named, but the write among them keeps its doubt.
        one.cut(1);
        assert_eq!(said(&one, Engine::Mysql, false), doubt(Engine::Mysql));

        // Two cut reads, then a write that was only answered.
        let mut reads = trail(2, &[0, 1]);
        reads.executed(2);
        reads.wrote(2, insert);
        assert_eq!(said(&reads, Engine::Mysql, false), None);
        assert_eq!(said(&reads, Engine::Mysql, true), doubt(Engine::Mysql));
        // Once it ran to its end no late error is about it.
        reads.executed(3);
        assert_eq!(said(&reads, Engine::Mysql, true), None);
    }

    #[test]
    fn a_late_stop_is_worded_for_the_statement_it_belongs_to() {
        let (cap, my) = (ExecuteError::StoppedAtDrainCap, Engine::Mysql);
        let mut trail = RunTrail::default();
        assert_eq!(trail.message(my, &cap), cap.message_for(my));
        trail.executed(0);
        trail.wrote(0, "CALL p()");
        assert!(!trail.message(my, &cap).contains("rolled back"));
        trail.executed(1);
        assert_eq!(trail.message(my, &cap), cap.message_for(my), "a read");
    }

    /// A closed session gives this text as its reason, so it must promise no more than the
    /// statement's own report.
    #[test]
    fn a_capped_postgres_procedure_is_not_called_rolled_back() {
        let (cap, pg) = (ExecuteError::StoppedAtDrainCap, Engine::Postgres);
        let mut trail = RunTrail::default();
        trail.executed(0);
        trail.wrote(0, "CALL p()");
        let said = trail.message(pg, &cap);
        assert_eq!(
            said,
            "the statement was still running when the row limit was hit, so it was stopped; part \
             of its changes may have been saved"
        );
        let unsure = trail.unsure(pg, &cap, false);
        assert_eq!(
            unsure,
            Some(format!("{said}; check before running it again"))
        );
        trail.executed(1);
        trail.wrote(1, "INSERT INTO t VALUES (1)");
        assert_eq!(trail.message(pg, &cap), cap.message_for(pg));
        assert_eq!(trail.unsure(pg, &cap, false), None);
    }

    #[test]
    fn an_unconfirmed_write_or_a_drain_cap_stop_never_belongs_to_the_next_statement() {
        for engine in [Engine::Postgres, Engine::Mysql, Engine::Mssql] {
            for e in [
                ExecuteError::WriteUnconfirmed,
                ExecuteError::answer_lost("the connection was lost", false),
                ExecuteError::answer_lost("dispatch failure", true),
                ExecuteError::StoppedAtDrainCap,
                ExecuteError::read_only("no").doubting("it may stand"),
            ] {
                assert_eq!(trail(3, &[]).owns(engine, &e, false), Some(Some(2)));
                assert_eq!(trail(3, &[0, 1]).owns(engine, &e, false), Some(Some(2)));
                assert_eq!(trail(0, &[]).owns(engine, &e, false), Some(None));
            }
        }
    }

    #[test]
    fn a_stop_belongs_to_the_statement_before_only_on_sql_server_after_a_cut() {
        for e in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            let owns = |engine, ran, cuts: &[usize]| trail(ran, cuts).owns(engine, &e, false);
            assert_eq!(owns(Engine::Mssql, 3, &[2]), Some(Some(2)));
            assert_eq!(owns(Engine::Mssql, 3, &[0, 2]), Some(Some(2)));
            assert_eq!(owns(Engine::Mssql, 3, &[0]), None);
            assert_eq!(owns(Engine::Mssql, 3, &[]), None);
            assert_eq!(owns(Engine::Mssql, 0, &[]), None);
            assert_eq!(owns(Engine::Postgres, 3, &[2]), None);
        }
    }

    #[test]
    fn any_other_error_is_the_next_statements_own() {
        for engine in [Engine::Postgres, Engine::Mssql] {
            for e in [failed(), ExecuteError::SessionClosed] {
                assert_eq!(trail(3, &[2]).owns(engine, &e, false), None);
            }
        }
    }

    #[test]
    fn an_error_met_while_settling_belongs_to_the_statement_that_ran() {
        let ended = ExecuteError::SessionEnded {
            reason: "stopped".to_owned(),
        };
        for e in [
            ExecuteError::Cancelled,
            ExecuteError::Timeout,
            failed(),
            ended,
        ] {
            for engine in [Engine::Mysql, Engine::Postgres] {
                assert_eq!(trail(3, &[]).owns(engine, &e, true), Some(Some(2)), "{e}");
                assert_eq!(trail(0, &[]).owns(engine, &e, true), Some(None), "{e}");
                assert_eq!(trail(3, &[]).owns(engine, &e, false), None, "{e}");
            }
        }
    }
}
