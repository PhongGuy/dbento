//! A tab's transaction: its mode, Commit and Roll back, the fence, Save, a lost session and
//! the idle rollback.
use crate::support::{Fx, fixture, init_tokio, ready, spec, wait_prompt, wait_real};
use dbento_app::runner::Event;
use dbento_app::tab_model::{Fence, SaveState, TabModel};
use dbento_app::txn::{
    self, COMMIT_UNCONFIRMED, IDLE_ROLLED_BACK, SAVE_IN_TXN, TXN_TICK, TxnOutcome, lost_text,
};
use dbento_core::{Engine, TransactionMode, TxnState};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";
const MANUAL: &str = "transaction_mode = \"manual\"";

fn model(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    init_tokio(cx);
    cx.new(|_| TabModel::new(spec(fx, "lite")))
}
fn open_with(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
}
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>, commit: bool) {
    let done = m
        .update(cx, |m, cx| m.end_txn(commit, cx))
        .expect("the end is allowed");
    wait_real(cx, "the end", |_| !done.is_empty());
    assert_eq!(done.try_recv(), Ok(TxnOutcome::Ended), "the end resolves");
    assert!(
        !m.read_with(cx, |m, _| m.txn().open()),
        "no transaction stays open"
    );
}
fn rows(fx: &Fx) -> i64 {
    fx.count("SELECT count(*) FROM t")
}

#[gpui_kit::test]
fn the_mode_comes_from_the_connection_and_a_manual_run_opens_a_transaction(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    assert_eq!(
        m.read_with(cx, |m, _| m.txn().mode()),
        TransactionMode::Manual
    );
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let r = m.read_with(cx, |m, _| m.txn().report());
    assert_eq!((r.state, r.statements), (TxnState::Open, 1));
    assert!(m.read_with(cx, |m, _| m.can_commit() && m.can_roll_back()));
    assert_eq!(rows(&fx), 1, "nothing is visible before Commit");
    ended(cx, &m, false);
    assert_eq!(rows(&fx), 1);
}

#[gpui_kit::test]
fn commit_makes_the_rows_visible(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    ended(cx, &m, true);
    assert_eq!(rows(&fx), 2);
}

#[gpui_kit::test]
fn an_auto_tab_switches_to_manual_and_a_read_only_one_cannot(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    assert_eq!(
        m.read_with(cx, |m, _| m.txn().mode()),
        TransactionMode::Auto
    );
    assert!(m.update(cx, |m, cx| m.set_txn_mode(TransactionMode::Manual, cx)));
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let ro = fixture(T, "read_only = true");
    let m2 = cx.new(|_| TabModel::new(spec(&ro, "lite")));
    assert_eq!(
        m2.read_with(cx, |m, _| m.mode_blocked()).as_deref(),
        Some(txn::MODE_READ_ONLY)
    );
    assert!(!m2.update(cx, |m, cx| m.set_txn_mode(TransactionMode::Manual, cx)));
    assert_eq!(
        m2.read_with(cx, |m, _| m.txn().mode()),
        TransactionMode::Auto
    );
}

#[gpui_kit::test]
fn a_fenced_tab_commits_but_runs_nothing(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    m.update(cx, |m, cx| m.set_fence(Some(Fence::Gone), cx));
    m.update(cx, |m, cx| {
        m.run("INSERT INTO t VALUES (3, 'c')".into(), cx)
    });
    assert!(!m.read_with(cx, |m, _| m.running()), "Run stays fenced");
    assert!(m.read_with(cx, |m, _| m.can_commit()));
    ended(cx, &m, true);
    assert_eq!(rows(&fx), 2);
}

#[gpui_kit::test]
fn a_tab_fenced_read_only_may_only_roll_back(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let fence = Fence::Changed {
        now_read_only: true,
    };
    m.update(cx, |m, cx| m.set_fence(Some(fence), cx));
    assert!(!m.read_with(cx, |m, _| m.can_commit()));
    assert!(m.update(cx, |m, cx| m.end_txn(true, cx)).is_none());
    ended(cx, &m, false);
    assert_eq!(rows(&fx), 1);
}

#[gpui_kit::test]
fn save_is_refused_while_a_transaction_is_open_and_the_edits_stay(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        let since = Some(SystemTime::now());
        m.apply(Event::Transaction {
            state: TxnState::Open,
            statements: 1,
            since,
        });
        assert!(m.stage_cell(0, 1, "z", cx));
        assert!(!m.save(cx));
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.edit_banner(), Some(SAVE_IN_TXN));
        assert_eq!(m.edits().len(), 1);
    });
}

#[gpui_kit::test]
fn a_lost_transaction_says_so_and_fails_a_waiting_commit(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).unwrap();
        m.apply(Event::TransactionLost {
            statements: 1,
            may_keep: false,
        });
        done
    });
    assert_eq!(done.try_recv(), Ok(TxnOutcome::Failed(lost_text(1, false))));
    // The real Commit still lands; once drained, the injected loss is what the tab says.
    wait_real(cx, "the real commit to drain", |cx| {
        m.read_with(cx, |m, _| !m.txn().open())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.notice().map(str::to_owned)),
        Some(lost_text(1, false))
    );
}

#[gpui_kit::test]
fn an_unconfirmed_commit_says_so_fails_a_waiting_commit_and_leaves_none_open(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).unwrap();
        m.apply(Event::Disconnected {
            reason: COMMIT_UNCONFIRMED.into(),
        });
        m.apply(Event::TransactionFailed {
            message: COMMIT_UNCONFIRMED.into(),
            unknown: true,
        });
        assert_eq!(m.notice(), Some(COMMIT_UNCONFIRMED));
        assert!(m.txn().open(), "the report that follows closes it");
        m.apply(Event::Transaction {
            state: TxnState::Idle,
            statements: 0,
            since: None,
        });
        assert!(!m.txn().open());
        assert_eq!(m.txn().report(), txn::TxnReport::IDLE);
        done
    });
    assert_eq!(
        done.try_recv(),
        Ok(TxnOutcome::Failed(COMMIT_UNCONFIRMED.into()))
    );
}

#[gpui_kit::test]
fn a_failed_commit_keeps_the_transaction_and_says_why(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).unwrap();
        m.apply(Event::TransactionFailed {
            message: "boom".into(),
            unknown: false,
        });
        done
    });
    assert_eq!(done.try_recv(), Ok(TxnOutcome::Failed("boom".into())));
    m.read_with(cx, |m, _| {
        assert!(
            m.txn().open() && !m.txn().ending(),
            "a failed end keeps the transaction"
        );
        assert_eq!(m.notice(), Some("boom"));
    });
    // The real Commit still lands; once drained, the failure stays the tab's word on it.
    wait_real(cx, "the real commit to drain", |cx| {
        m.read_with(cx, |m, _| !m.txn().open())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.notice().map(str::to_owned)),
        Some("boom".to_owned())
    );
}

#[gpui_kit::test]
fn an_open_transaction_locks_the_mode_switch(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    assert_eq!(
        m.read_with(cx, |m, _| m.mode_blocked()).as_deref(),
        Some(txn::MODE_TXN_OPEN)
    );
    assert!(!m.update(cx, |m, cx| m.set_txn_mode(TransactionMode::Auto, cx)));
    ended(cx, &m, false);
    assert!(m.update(cx, |m, cx| m.set_txn_mode(TransactionMode::Auto, cx)));
}

#[gpui_kit::test]
fn roll_back_abandons_a_save_in_progress_and_commit_is_not_offered(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        assert!(m.stage_cell(0, 1, "z", cx) && m.save(cx))
    });
    wait_prompt(cx, &m);
    let done = m.update(cx, |m, cx| {
        let since = Some(SystemTime::now());
        m.apply(Event::Transaction {
            state: TxnState::Open,
            statements: 1,
            since,
        });
        assert!(!m.can_commit(), "no Commit while a save is in progress");
        m.end_txn(false, cx).expect("Roll back is allowed")
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.save_state()),
        SaveState::Idle,
        "the save was abandoned"
    );
    wait_real(cx, "the roll back", |_| !done.is_empty());
    assert_eq!(done.try_recv(), Ok(TxnOutcome::Ended));
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE name = 'z'"), 0);
}

#[gpui_kit::test]
fn the_idle_rollback_warns_a_minute_ahead_and_keep_open_restarts_it(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    let (base, offset) = (SystemTime::now(), Arc::new(AtomicU64::new(0)));
    let o = Arc::clone(&offset);
    m.update(cx, |m, _| {
        m.set_clock(Arc::new(move || {
            base + Duration::from_secs(o.load(Ordering::SeqCst))
        }))
    });
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let tick = |cx: &mut TestAppContext, secs: u64| {
        offset.store(secs, Ordering::SeqCst);
        cx.executor().advance_clock(TXN_TICK);
        cx.run_until_parked();
    };
    tick(cx, 14 * 60);
    assert_eq!(
        m.read_with(cx, |m, _| m.txn().warning()),
        Some(Duration::from_secs(60))
    );
    m.update(cx, |m, cx| m.keep_txn_open(cx));
    assert_eq!(m.read_with(cx, |m, _| m.txn().warning()), None);
    tick(cx, 28 * 60 - 1);
    assert!(
        m.read_with(cx, |m, _| m.txn().open()),
        "Keep open restarted the clock"
    );
    tick(cx, 29 * 60);
    wait_real(cx, "the idle roll back", |cx| {
        m.read_with(cx, |m, _| !m.txn().open())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.notice().map(str::to_owned)),
        Some(IDLE_ROLLED_BACK.to_owned())
    );
    assert_eq!(rows(&fx), 1);
}

#[gpui_kit::test]
fn a_commit_mid_script_stops_the_run_and_the_tab_says_where(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    m.update(cx, |m, cx| {
        m.run(
            "INSERT INTO t VALUES (2, 'b'); COMMIT; INSERT INTO t VALUES (3, 'c')".into(),
            cx,
        )
    });
    wait_real(cx, "the stop notice", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.notice().is_some())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.notice().map(str::to_owned)),
        Some(txn::ended_text(Engine::Sqlite, 2))
    );
    assert!(!m.read_with(cx, |m, _| m.txn().open()));
    assert_eq!(
        rows(&fx),
        2,
        "the INSERT before the COMMIT is kept; the last never ran"
    );
}

#[gpui_kit::test]
fn a_sqlite_tab_that_lost_its_runner_says_the_block_was_rolled_back(cx: &mut TestAppContext) {
    let fx = fixture(T, MANUAL);
    let m = model(cx, &fx);
    open_with(cx, &m, "INSERT INTO t VALUES (2, 'b')");
    let (statements, done) = m.update(cx, |m, cx| {
        let statements = m.txn().report().statements;
        let done = m.end_txn(true, cx).unwrap();
        m.apply(Event::Stopped {
            message: "gone".into(),
        });
        (statements, done)
    });
    let lost = TxnOutcome::Failed(lost_text(statements, false));
    assert_eq!(done.try_recv(), Ok(lost));
    assert!(!m.read_with(cx, |m, _| m.txn().open()));
}
