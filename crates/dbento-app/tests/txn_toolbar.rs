//! The toolbar's transaction controls: the mode switch, the indicator, Commit, Roll back and
//! the idle warning.
use crate::support::{Opened, click_id, label_of, opened, present, wait_real};
use dbento_app::runner::Event;
use dbento_app::txn::{self, TXN_TICK};
use dbento_core::{TransactionMode, TxnState};
use gpui_kit::TestAppContext;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";
const MANUAL: &str = "transaction_mode = \"manual\"";

fn shown(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the indicator", |cx| {
        present(cx, o.win, "txn-indicator")
    });
}

#[gpui_kit::test]
fn a_manual_run_shows_the_indicator_and_roll_back_clears_it(cx: &mut TestAppContext) {
    let o = opened(cx, T, MANUAL, 0);
    assert_eq!(label_of(cx, o.win, "txn-mode").as_deref(), Some("Manual"));
    assert!(!present(cx, o.win, "txn-indicator"));
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    o.idle(cx);
    shown(cx, &o);
    let text = label_of(cx, o.win, "txn-indicator").unwrap();
    assert!(
        text.starts_with("Transaction open · ") && text.ends_with(" · 1 statement"),
        "{text}"
    );
    assert_eq!(label_of(cx, o.win, "txn-commit").as_deref(), Some("Commit"));
    assert_eq!(
        label_of(cx, o.win, "txn-mode-tip").as_deref(),
        Some(txn::MODE_TXN_OPEN)
    );
    click_id(cx, o.win, "txn-rollback");
    wait_real(cx, "the indicator to go", |cx| {
        !present(cx, o.win, "txn-indicator")
    });
    assert_eq!(o.fx.count("SELECT count(*) FROM t"), 1);
}

#[gpui_kit::test]
fn the_switch_toggles_the_mode(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert_eq!(label_of(cx, o.win, "txn-mode").as_deref(), Some("Auto"));
    click_id(cx, o.win, "txn-mode");
    assert_eq!(label_of(cx, o.win, "txn-mode").as_deref(), Some("Manual"));
    let m = o.model(cx);
    assert_eq!(
        m.read_with(cx, |m, _| m.txn().mode()),
        TransactionMode::Manual
    );
}

#[gpui_kit::test]
fn a_read_only_connection_disables_the_switch_and_names_why(cx: &mut TestAppContext) {
    let o = opened(cx, T, "read_only = true", 0);
    assert_eq!(
        label_of(cx, o.win, "txn-mode-tip").as_deref(),
        Some(txn::MODE_READ_ONLY)
    );
    click_id(cx, o.win, "txn-mode");
    assert_eq!(label_of(cx, o.win, "txn-mode").as_deref(), Some("Auto"));
}

#[gpui_kit::test]
fn on_a_red_connection_commit_names_production(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"\ntransaction_mode = \"manual\"", 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    shown(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "txn-commit").as_deref(),
        Some("Commit to production")
    );
}

#[gpui_kit::test]
fn a_failed_transaction_leaves_only_roll_back(cx: &mut TestAppContext) {
    let o = opened(cx, T, MANUAL, 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    shown(cx, &o);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let since = Some(SystemTime::now());
        m.apply(Event::Transaction {
            state: TxnState::Failed,
            statements: 1,
            since,
        });
        cx.notify();
    });
    let text = label_of(cx, o.win, "txn-indicator").unwrap();
    assert!(text.starts_with("Transaction failed"), "{text}");
    click_id(cx, o.win, "txn-commit");
    assert!(
        !m.read_with(cx, |m, _| m.txn().ending()),
        "Commit is inert on a failed transaction"
    );
    click_id(cx, o.win, "txn-rollback");
    wait_real(cx, "the indicator to go", |cx| {
        !present(cx, o.win, "txn-indicator")
    });
}

#[gpui_kit::test]
fn the_idle_warning_offers_keep_open(cx: &mut TestAppContext) {
    let o = opened(cx, T, MANUAL, 0);
    let m = o.model(cx);
    let (base, offset) = (SystemTime::now(), Arc::new(AtomicU64::new(0)));
    let off = Arc::clone(&offset);
    m.update(cx, |m, _| {
        m.set_clock(Arc::new(move || {
            base + Duration::from_secs(off.load(Ordering::SeqCst))
        }))
    });
    o.run(cx, "SELECT 1");
    o.idle(cx);
    shown(cx, &o);
    offset.store(14 * 60, Ordering::SeqCst);
    cx.executor().advance_clock(TXN_TICK);
    cx.run_until_parked();
    assert!(present(cx, o.win, "txn-idle-warning"));
    click_id(cx, o.win, "txn-keep-open");
    assert!(!present(cx, o.win, "txn-idle-warning"));
}
