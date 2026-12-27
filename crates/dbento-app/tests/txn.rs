//! The transaction bookkeeping shared by runner and tab: what is reported, what a lost
//! session refuses, the idle clock, and the words the tab shows.
use dbento_app::txn::{
    COMMIT_UNCONFIRMED, COMMIT_UNCONFIRMED_REFUSED, IDLE_ROLLBACK, IDLE_WARNING, IdleClock,
    IdleStep, MODE_BROWSE, MODE_READ_ONLY, MYSQL_DDL_HINT, MYSQL_LOCK_TABLES, Refusal, TabTxn,
    TxnOutcome, TxnReport, TxnTrack, WRITE_UNCONFIRMED, commits_text, elapsed_text, ended_text,
    indicator_text, kept_on, lost_text, mode_blocked, mode_tip, refused_text,
};
use dbento_core::{Engine, TransactionMode, TxnState};
use std::time::{Duration, SystemTime};

fn at(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
}
fn open(n: u64) -> TxnReport {
    TxnReport {
        state: TxnState::Open,
        statements: n,
        since: Some(at(0)),
    }
}

#[test]
fn an_idle_session_reports_nothing_and_unknown_is_never_reported() {
    let mut t = TxnTrack::default();
    assert_eq!(t.observe(TxnState::Idle, 3, at(0)), None);
    assert_eq!(t.observe(TxnState::Unknown, 1, at(1)), None);
    assert_eq!(t.last(), TxnReport::IDLE);
}

#[test]
fn an_open_transaction_counts_statements_and_keeps_its_start() {
    let mut t = TxnTrack::default();
    let first = TxnReport {
        state: TxnState::Open,
        statements: 2,
        since: Some(at(10)),
    };
    assert_eq!(t.observe(TxnState::Open, 2, at(10)), Some(first));
    let more = TxnReport {
        statements: 3,
        ..first
    };
    assert_eq!(t.observe(TxnState::Open, 1, at(70)), Some(more));
    assert_eq!(
        t.observe(TxnState::Open, 0, at(80)),
        None,
        "an unchanged report is not sent again"
    );
    let failed = TxnReport {
        state: TxnState::Failed,
        statements: 4,
        ..first
    };
    assert_eq!(t.observe(TxnState::Failed, 1, at(90)), Some(failed));
    assert_eq!(t.observe(TxnState::Idle, 0, at(95)), Some(TxnReport::IDLE));
}

#[test]
fn a_lost_session_with_dbentos_unreported_begin_refuses_one_run() {
    let mut t = TxnTrack::default();
    t.began();
    t.executing();
    assert_eq!(
        t.lost(None),
        Some(1),
        "the cut statement went with the session"
    );
    assert_eq!(
        t.take_refusal(),
        Some(Refusal::RolledBack {
            statements: 1,
            kept: None
        })
    );
    assert_eq!(t.lost(None), None, "a loss clears what Dbento began");
    t.began();
    t.observe(TxnState::Idle, 0, at(0));
    assert_eq!(
        t.lost(None),
        None,
        "an unused begin rolled back refuses nothing"
    );
    t.began();
    t.executing();
    t.observe(TxnState::Open, 1, at(1));
    t.executing();
    assert_eq!(
        t.lost(None),
        Some(2),
        "statements since the last report count too"
    );
}

#[test]
fn an_end_always_reports_even_when_nothing_changed() {
    let mut t = TxnTrack::default();
    assert_eq!(t.ended(TxnState::Idle, at(0)), TxnReport::IDLE);
    t.observe(TxnState::Failed, 1, at(1));
    let still = t.ended(TxnState::Failed, at(2));
    assert_eq!((still.state, still.statements), (TxnState::Failed, 1));
}

#[test]
fn a_lost_open_or_failed_session_refuses_exactly_one_run() {
    let mut t = TxnTrack::default();
    assert_eq!(t.lost(None), None, "losing an idle session refuses nothing");
    assert_eq!(t.take_refusal(), None);
    t.observe(TxnState::Open, 3, at(0));
    assert_eq!(t.lost(None), Some(3));
    assert_eq!(t.last(), TxnReport::IDLE);
    assert_eq!(
        t.take_refusal(),
        Some(Refusal::RolledBack {
            statements: 3,
            kept: None
        })
    );
    assert_eq!(t.take_refusal(), None);
    t.observe(TxnState::Failed, 1, at(5));
    assert_eq!(t.lost(None), Some(1));
}

#[test]
fn an_unconfirmed_commit_refuses_one_run_without_claiming_a_rollback() {
    let mut t = TxnTrack::default();
    assert!(!t.unconfirmed(), "nothing was open");
    assert_eq!(t.take_refusal(), None);
    t.observe(TxnState::Open, 3, at(0));
    assert!(t.unconfirmed());
    assert_eq!(t.last(), TxnReport::IDLE);
    assert_eq!(t.take_refusal(), Some(Refusal::Unconfirmed));
    assert_eq!(t.take_refusal(), None);
    t.began();
    t.executing();
    assert!(t.unconfirmed(), "Dbento's own unreported begin counts");
    assert_eq!(t.take_refusal(), Some(Refusal::Unconfirmed));
    t.observe(TxnState::Open, 2, at(5));
    assert_eq!(t.lost(None), Some(2));
    assert_eq!(
        t.take_refusal(),
        Some(Refusal::RolledBack {
            statements: 2,
            kept: None
        })
    );
}

#[test]
fn the_unconfirmed_notices_say_what_to_do_and_a_refusal_says_the_run_did_not_start() {
    assert_eq!(
        WRITE_UNCONFIRMED,
        "The connection closed, so the last write may or may not have been saved. \
         Check the data before running it again."
    );
    assert_eq!(
        COMMIT_UNCONFIRMED,
        "The connection closed while committing, so the changes may or may not have been saved. \
         Check the data before running it again."
    );
    assert_eq!(refused_text(false), COMMIT_UNCONFIRMED_REFUSED);
    assert_eq!(
        COMMIT_UNCONFIRMED_REFUSED,
        "This run did not start, because the last transaction may or may not have been saved. \
         Check the data, then run again."
    );
    let both = refused_text(true);
    assert!(
        both.starts_with(COMMIT_UNCONFIRMED_REFUSED) && both.contains("USE/SET"),
        "{both}"
    );
}

#[test]
fn the_idle_clock_warns_a_minute_ahead_and_rolls_back_at_fifteen_minutes() {
    assert_eq!(IDLE_ROLLBACK, Duration::from_secs(15 * 60));
    assert_eq!(IDLE_WARNING, Duration::from_secs(60));
    let c = IdleClock::new(at(0));
    assert_eq!(c.step(at(14 * 60 - 1)), IdleStep::Quiet);
    assert_eq!(
        c.step(at(14 * 60)),
        IdleStep::Warn {
            left: Duration::from_secs(60)
        }
    );
    assert_eq!(
        c.step(at(14 * 60 + 45)),
        IdleStep::Warn {
            left: Duration::from_secs(15)
        }
    );
    assert_eq!(c.step(at(15 * 60)), IdleStep::RollBack);
}

#[test]
fn a_wake_past_the_deadline_rolls_back_at_once_and_a_clock_going_back_is_quiet() {
    let c = IdleClock::new(at(100));
    assert_eq!(c.step(at(100 + 3 * 3600)), IdleStep::RollBack);
    assert_eq!(c.step(at(50)), IdleStep::Quiet);
}

#[test]
fn an_end_resolves_once_the_runner_reports_idle() {
    let mut t = TabTxn::new(TransactionMode::Manual);
    t.observe(open(1), at(0));
    assert!(t.open());
    let rx = t.begin_end(false);
    assert!(t.ending());
    t.observe(open(1), at(1));
    assert!(rx.is_empty(), "still open: nothing resolves yet");
    t.observe(TxnReport::IDLE, at(5));
    assert!(!t.open() && !t.ending());
    assert_eq!(rx.try_recv(), Ok(TxnOutcome::Ended));
}

#[test]
fn a_failed_end_resolves_with_its_message_and_keeps_the_transaction() {
    let mut t = TabTxn::new(TransactionMode::Auto);
    t.observe(open(2), at(0));
    let rx = t.begin_end(false);
    t.end_failed("deferred constraint violated".into());
    assert!(t.open() && !t.ending());
    assert_eq!(
        rx.try_recv(),
        Ok(TxnOutcome::Failed("deferred constraint violated".into()))
    );
}

#[test]
fn a_lost_session_fails_a_waiting_end() {
    let mut t = TabTxn::new(TransactionMode::Manual);
    t.observe(open(2), at(0));
    let rx = t.begin_end(false);
    t.lost(2, None);
    assert_eq!(rx.try_recv(), Ok(TxnOutcome::Failed(lost_text(2, None))));
    t.observe(TxnReport::IDLE, at(1));
    assert!(!t.open() && !t.ending());
}

#[test]
fn a_statement_or_keep_open_restarts_the_idle_clock() {
    let mut t = TabTxn::new(TransactionMode::Manual);
    t.observe(open(1), at(0));
    assert_eq!(
        t.tick(at(14 * 60)),
        IdleStep::Warn {
            left: Duration::from_secs(60)
        }
    );
    assert_eq!(t.warning(), Some(Duration::from_secs(60)));
    t.keep_open(at(14 * 60));
    assert_eq!(t.warning(), None);
    assert_eq!(
        t.tick(at(28 * 60)),
        IdleStep::Warn {
            left: Duration::from_secs(60)
        }
    );
    t.observe(open(2), at(28 * 60 + 30));
    assert_eq!(t.warning(), None);
    assert_eq!(t.tick(at(29 * 60 + 30)), IdleStep::Quiet);
    assert_eq!(t.tick(at(43 * 60 + 30)), IdleStep::RollBack);
}

#[test]
fn an_idle_or_ending_tab_never_ticks_toward_a_rollback() {
    let mut t = TabTxn::new(TransactionMode::Manual);
    assert_eq!(t.tick(at(3600)), IdleStep::Quiet);
    t.observe(open(1), at(0));
    let _rx = t.begin_end(false);
    assert_eq!(t.tick(at(3600)), IdleStep::Quiet);
}

#[test]
fn an_end_under_way_says_which_way_it_ends_until_it_resolves() {
    let mut t = TabTxn::new(TransactionMode::Manual);
    t.observe(open(1), at(0));
    assert_eq!(t.ending_commit(), None);
    let _commit = t.begin_end(true);
    assert_eq!(t.ending_commit(), Some(true));
    let _joined = t.begin_end(false);
    assert_eq!(
        t.ending_commit(),
        Some(true),
        "a joining waiter keeps the first way"
    );
    t.end_failed("refused".into());
    assert_eq!(t.ending_commit(), None);
    let _rollback = t.begin_end(false);
    assert_eq!(t.ending_commit(), Some(false));
    t.observe(TxnReport::IDLE, at(1));
    assert_eq!(t.ending_commit(), None);
}

#[test]
fn a_held_tab_never_rolls_back_and_its_clock_restarts_on_release() {
    let mut t = TabTxn::new(TransactionMode::Manual);
    t.observe(open(1), at(0));
    t.hold(true, at(60));
    assert_eq!(t.tick(at(3600)), IdleStep::Quiet);
    assert_eq!(t.warning(), None);
    t.hold(false, at(3600));
    assert_eq!(t.tick(at(3600 + 60)), IdleStep::Quiet);
    assert_eq!(t.tick(at(3600 + 15 * 60)), IdleStep::RollBack);
}

#[test]
fn the_switch_names_why_it_is_off() {
    assert_eq!(mode_blocked(Engine::Sqlite, false, false), None);
    assert_eq!(mode_blocked(Engine::Postgres, false, false), None);
    assert_eq!(
        mode_blocked(Engine::Sqlite, true, false).as_deref(),
        Some(MODE_READ_ONLY)
    );
    assert_eq!(
        mode_blocked(Engine::Sqlite, false, true).as_deref(),
        Some(MODE_BROWSE)
    );
    assert_eq!(
        mode_blocked(Engine::Libsql, false, false),
        Some(format!(
            "Manual transactions are not available on {} yet.",
            Engine::Libsql.name()
        ))
    );
}

#[test]
fn the_words_the_tab_shows() {
    assert_eq!(elapsed_text(Duration::from_secs(125)), "2:05");
    assert_eq!(elapsed_text(Duration::from_secs(3 * 3600 + 7)), "3:00:07");
    let r = TxnReport {
        statements: 3,
        ..open(0)
    };
    assert_eq!(
        indicator_text(r, at(125)),
        "Transaction open · 2:05 · 3 statements"
    );
    assert_eq!(
        indicator_text(open(1), at(5)),
        "Transaction open · 0:05 · 1 statement"
    );
    let failed = TxnReport {
        state: TxnState::Failed,
        ..r
    };
    assert_eq!(
        indicator_text(failed, at(60)),
        "Transaction failed · 1:00 · 3 statements"
    );
    assert_eq!(
        lost_text(2, None),
        "Transaction lost: the connection dropped, so its 2 statements were rolled back and the session's settings were reset. Run again to go on."
    );
    assert!(lost_text(1, None).contains("its 1 statement was rolled back"));
}

#[test]
fn the_ended_notice_names_the_ending_statement_and_the_first_not_run() {
    assert_eq!(
        ended_text(Engine::Sqlite, 2),
        "The transaction ended at statement 2; statements 3 onward did not run. Run them again to continue in a new transaction."
    );
    assert_eq!(
        ended_text(Engine::Postgres, 1),
        "The transaction ended at statement 1; statements 2 onward did not run. Run them again to continue in a new transaction."
    );
}

#[test]
fn open_statements_count_the_open_block_and_its_unreported_statements() {
    let mut t = TxnTrack::default();
    assert_eq!(t.open_statements(), 0);
    t.executing();
    assert_eq!(t.open_statements(), 0, "no block is open");
    t.observe(TxnState::Idle, 1, at(1));
    t.began();
    t.executing();
    assert_eq!(
        t.open_statements(),
        1,
        "Dbento's block before its first report"
    );
    t.observe(TxnState::Open, 1, at(2));
    assert_eq!(t.open_statements(), 1);
    t.executing();
    assert_eq!(t.open_statements(), 2);
    t.observe(TxnState::Idle, 1, at(3));
    assert_eq!(t.open_statements(), 0);
}

#[test]
fn the_commit_question_counts_the_open_statements() {
    assert_eq!(
        commits_text(1),
        "This statement commits the open transaction (1 statement) and cannot be rolled back. Run it?"
    );
    assert_eq!(
        commits_text(3),
        "This statement commits the open transaction (3 statements) and cannot be rolled back. Run it?"
    );
}

#[test]
fn the_ended_notice_adds_the_ddl_hint_on_mysql_only() {
    let base = ended_text(Engine::Sqlite, 2);
    assert_eq!(
        ended_text(Engine::Mysql, 2),
        format!("{base} {MYSQL_DDL_HINT}")
    );
    assert_eq!(ended_text(Engine::Postgres, 2), base);
}

#[test]
fn the_mode_tip_names_why_it_is_off_else_the_mysql_lock_tables_caveat() {
    assert_eq!(
        mode_tip(Engine::Mysql, None).as_deref(),
        Some(MYSQL_LOCK_TABLES)
    );
    assert_eq!(
        mode_tip(Engine::Mysql, Some(MODE_READ_ONLY.to_owned())).as_deref(),
        Some(MODE_READ_ONLY)
    );
    assert_eq!(mode_tip(Engine::Sqlite, None), None);
    assert_eq!(
        mode_tip(Engine::Postgres, Some(MODE_READ_ONLY.to_owned())).as_deref(),
        Some(MODE_READ_ONLY)
    );
}

#[test]
fn the_sql_server_notice_names_the_batch_not_a_statement() {
    assert_eq!(
        ended_text(Engine::Mssql, 2),
        "The transaction ended in the batch before statement 3; statements 3 onward did not run. Run them again to continue in a new transaction."
    );
    assert_eq!(
        ended_text(Engine::Mssql, 5),
        "The transaction ended in the batch before statement 6; statements 6 onward did not run. Run them again to continue in a new transaction."
    );
    assert_eq!(
        ended_text(Engine::Postgres, 2),
        "The transaction ended at statement 2; statements 3 onward did not run. Run them again to continue in a new transaction."
    );
}

#[test]
fn a_block_that_may_have_kept_writes_is_never_called_rolled_back() {
    const KEPT: &str = dbento_core::KEPT_WITHOUT_TRANSACTIONS;
    let mut t = TxnTrack::default();
    t.observe(TxnState::Open, 1, at(0));
    assert_eq!(t.lost(Some(KEPT)), Some(1));
    let kept = Refusal::RolledBack {
        statements: 1,
        kept: Some(KEPT),
    };
    assert_eq!(t.take_refusal(), Some(kept));
    assert!(kept_on(Some(Engine::Mysql)).is_some_and(|t| !t.contains("rolled back")));
    for engine in [
        None,
        Some(Engine::Postgres),
        Some(Engine::Sqlite),
        Some(Engine::Mssql),
    ] {
        assert!(kept_on(engine).is_none(), "{engine:?}");
    }

    let text = lost_text(2, Some(KEPT));
    assert!(text.contains(KEPT), "{text}");
    assert!(!text.contains("statements were rolled back"), "{text}");
}
