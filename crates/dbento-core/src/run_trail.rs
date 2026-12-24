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
}

impl RunTrail {
    /// Records that `stmt` is being executed.
    pub fn executed(&mut self, stmt: usize) {
        self.last = Some(stmt);
    }

    /// Records that `stmt`'s result was cut short; the same statement twice counts once.
    pub fn cut(&mut self, stmt: usize) {
        self.several |= self.cut.is_some_and(|before| before != stmt);
        self.cut = Some(stmt);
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

    /// Whose an error met while asking for the next statement is: `None` when it is that next
    /// statement's own, else `Some` with the last statement executed, so `Some(None)` means
    /// that nothing was executed, never that several statements were cut.
    pub fn owns(&self, engine: Engine, e: &ExecuteError) -> Option<Option<usize>> {
        // SQL Server answers a stop of a cut batch's unread rest to the next request. Other
        // engines can really stop the next statement's own prepare.
        let stopped = engine == Engine::Mssql
            && matches!(e, ExecuteError::Cancelled | ExecuteError::Timeout)
            && self.last.is_some()
            && self.cut == self.last;
        let ran = e.write_unconfirmed() || matches!(e, ExecuteError::StoppedAtDrainCap);
        (stopped || ran).then_some(self.last)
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
    fn an_unconfirmed_write_or_a_drain_cap_stop_never_belongs_to_the_next_statement() {
        for engine in [Engine::Postgres, Engine::Mysql, Engine::Mssql] {
            for e in [
                ExecuteError::WriteUnconfirmed,
                ExecuteError::answer_lost("the connection was lost", false),
                ExecuteError::answer_lost("dispatch failure", true),
                ExecuteError::StoppedAtDrainCap,
            ] {
                assert_eq!(trail(3, &[]).owns(engine, &e), Some(Some(2)));
                assert_eq!(trail(3, &[0, 1]).owns(engine, &e), Some(Some(2)));
                assert_eq!(trail(0, &[]).owns(engine, &e), Some(None));
            }
        }
    }

    #[test]
    fn a_stop_belongs_to_the_statement_before_only_on_sql_server_after_a_cut() {
        for e in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            let owns = |engine, ran, cuts: &[usize]| trail(ran, cuts).owns(engine, &e);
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
                assert_eq!(trail(3, &[2]).owns(engine, &e), None);
            }
        }
    }
}
