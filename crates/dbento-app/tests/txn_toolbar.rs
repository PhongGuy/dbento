//! The toolbar's transaction controls: the mode switch, the indicator, Commit, Roll back and
//! the idle warning.
use crate::support::{Opened, click_id, label_of, opened, present, reload, rewrite, wait_real};
use dbento_app::query_tab::TOOLBAR_LEVELS;
use dbento_app::runner::Event;
use dbento_app::txn::{self, TXN_TICK};
use dbento_core::{TransactionMode, TxnState};
use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Bounds, Pixels, px, size};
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

// Resizes the window and draws a few frames, since the toolbar collapses one level per frame.
fn resize(cx: &mut TestAppContext, win: AnyWindowHandle, w: f32) {
    cx.simulate_window_resize(win, size(px(w), px(600.)));
    for _ in 0..(TOOLBAR_LEVELS + 2) {
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}

fn bounds(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: &'static str,
) -> Option<Bounds<Pixels>> {
    cx.update_window(win, move |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).map(|e| e.bounds())
    })
    .unwrap()
}

// Whether `inner` lies wholly within `outer`, allowing for rounding.
fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    let e = px(0.5);
    inner.size.width > e
        && inner.left() >= outer.left() - e
        && inner.right() <= outer.right() + e
        && inner.top() >= outer.top() - e
        && inner.bottom() <= outer.bottom() + e
}

// The toolbar items a transaction must not push out of view.
const LEAD: [&str; 4] = [
    "query-connection",
    "production-band",
    "run-split",
    "conn-reconnect",
];

// Which of LEAD show in full inside the toolbar at a window `w` wide.
fn lead_shown(cx: &mut TestAppContext, win: AnyWindowHandle, w: f32) -> Vec<&'static str> {
    resize(cx, win, w);
    let bar = bounds(cx, win, "query-toolbar").expect("a toolbar");
    LEAD.into_iter()
        .filter(|id| bounds(cx, win, id).is_some_and(|b| inside(b, bar)))
        .collect()
}

// Asserts each of `ids` lies wholly inside the window, the tab area and the transaction row at
// a window `w` wide, and returns which of LEAD show.
fn txn_in_view(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    w: f32,
    ids: &[&'static str],
) -> Vec<&'static str> {
    let lead = lead_shown(cx, win, w);
    let view = cx
        .update_window(win, |_, w, _| {
            Bounds::new(Default::default(), w.viewport_size())
        })
        .unwrap();
    let tabs = bounds(cx, win, "tab-area").expect("a tab area");
    let row = bounds(cx, win, "txn-row").expect("the transaction row");
    assert!(
        inside(row, view) && inside(row, tabs),
        "at {w} the row {row:?} is cut"
    );
    for id in ids {
        let b = bounds(cx, win, id).unwrap_or_else(|| panic!("at {w} no {id}"));
        assert!(
            inside(b, view) && inside(b, tabs) && inside(b, row),
            "at {w} {id} {b:?} is outside the row {row:?} or the tab area {tabs:?}"
        );
    }
    lead
}

#[gpui_kit::test]
fn every_transaction_control_stays_in_view_down_to_the_narrowest_window(cx: &mut TestAppContext) {
    // A production tab with an open transaction whose settings then changed under it.
    let red = format!("color = \"red\"\n{MANUAL}");
    let o = opened(cx, T, &red, 0);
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
    rewrite(&o.fx, &format!("{red}\nstatement_timeout = \"1s\""), "");
    reload(cx, o.win);
    assert!(present(cx, o.win, "conn-reconnect"));
    let (min_w, _) = dbento_app::app::MIN_WINDOW;
    let widths = [1200., 900., 700., min_w];
    let ids = ["txn-indicator", "txn-commit", "txn-rollback"];
    let plain: Vec<_> = widths
        .iter()
        .map(|w| txn_in_view(cx, o.win, *w, &ids))
        .collect();
    // The idle warning and Keep open join them.
    offset.store(14 * 60, Ordering::SeqCst);
    cx.executor().advance_clock(TXN_TICK);
    cx.run_until_parked();
    let all = [&ids[..], &["txn-idle-warning", "txn-keep-open"]].concat();
    let warned: Vec<_> = widths
        .iter()
        .map(|w| txn_in_view(cx, o.win, *w, &all))
        .collect();
    // With the transaction gone, the toolbar shows the same lead items at each width.
    click_id(cx, o.win, "txn-rollback");
    wait_real(cx, "the indicator to go", |cx| {
        !present(cx, o.win, "txn-indicator")
    });
    assert!(!present(cx, o.win, "txn-row"));
    for (i, w) in widths.iter().enumerate() {
        let none = lead_shown(cx, o.win, *w);
        assert_eq!(
            plain[i], none,
            "at {w} an open transaction changes the toolbar"
        );
        assert_eq!(
            warned[i], none,
            "at {w} the idle warning changes the toolbar"
        );
    }
}
