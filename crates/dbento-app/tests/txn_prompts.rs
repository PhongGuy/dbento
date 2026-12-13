//! Closing a tab, switching its connection and Reconnect ask Commit, Roll back or Cancel
//! while a transaction is open, and act only once it has ended.
use crate::support::{
    LONG, Opened, click_id, label_of, opened, present, reload, rewrite, wait_real,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";

pub(crate) fn open_txn(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, T, "transaction_mode = \"manual\"", 0);
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    let m = o.model(cx);
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
    // The run's SQL counts as saved, so only the transaction can raise a question.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update(|cx| tab.update(cx, |t, cx| t.mark_saved(cx)));
    o
}
pub(crate) fn asked(cx: &mut TestAppContext, o: &Opened) -> String {
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "txn-ask-cancel")
    });
    label_of(cx, o.win, "confirm-detail").unwrap()
}
fn close_tab(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
pub(crate) fn tabs(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.shell.read_with(cx, |s, _| s.tabs().len())
}
pub(crate) fn rows(o: &Opened) -> i64 {
    o.fx.count("SELECT count(*) FROM t")
}
// Whether `id` is painted inside its clip; the toolbar collapses one level per frame, so a
// control at its end shows only once the row fits.
fn visible(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) -> bool {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(ElementId::from(id)).is_some_and(|e| e.visible())
    })
    .unwrap()
}

#[gpui_kit::test]
fn closing_a_tab_asks_and_commit_commits_before_it_closes(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    close_tab(cx, &o);
    assert!(asked(cx, &o).contains("Commit or roll back"));
    assert_eq!(tabs(cx, &o), 1, "nothing closes before the answer");
    click_id(cx, o.win, "txn-ask-commit");
    wait_real(cx, "the tab to close", |cx| tabs(cx, &o) == 0);
    assert_eq!(rows(&o), 2);
}

#[gpui_kit::test]
fn roll_back_on_close_rolls_back_then_closes(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    close_tab(cx, &o);
    asked(cx, &o);
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the tab to close", |cx| tabs(cx, &o) == 0);
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn cancel_keeps_the_tab_and_its_transaction(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    close_tab(cx, &o);
    asked(cx, &o);
    click_id(cx, o.win, "txn-ask-cancel");
    assert_eq!(tabs(cx, &o), 1);
    let m = o.model(cx);
    assert!(m.read_with(cx, |m, _| m.txn().open()));
}

#[gpui_kit::test]
fn a_running_statement_leaves_only_roll_back_which_cancels_it(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    o.run(cx, LONG);
    wait_real(cx, "the long statement", |cx| {
        m.read_with(cx, |m, _| m.running())
    });
    // As in `open_txn`, the run's SQL counts as saved, so only the transaction asks.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update(|cx| tab.update(cx, |t, cx| t.mark_saved(cx)));
    close_tab(cx, &o);
    asked(cx, &o);
    assert!(
        !present(cx, o.win, "txn-ask-commit"),
        "no Commit while a statement runs"
    );
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the tab to close", |cx| tabs(cx, &o) == 0);
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn switching_connection_asks_first(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let (shell, m) = (o.shell.clone(), o.model(cx));
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_tab_connection(&tab, "nopg", w, cx))
    })
    .unwrap();
    asked(cx, &o);
    assert_eq!(m.read_with(cx, |m, _| m.spec().connection.clone()), "lite");
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the switch", |cx| {
        m.read_with(cx, |m, _| m.spec().connection == "nopg")
    });
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn reconnect_after_read_only_offers_only_roll_back(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    rewrite(&o.fx, "read_only = true", "");
    reload(cx, o.win);
    wait_real(cx, "Reconnect in view", |cx| {
        visible(cx, o.win, "conn-reconnect")
    });
    click_id(cx, o.win, "conn-reconnect");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "txn-ask-rollback")
    });
    assert!(!present(cx, o.win, "txn-ask-commit"));
    assert!(
        !present(cx, o.win, "reconnect-ok"),
        "the transaction question replaces the plain one"
    );
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the read-only session", |cx| {
        m.read_with(cx, |m, _| m.read_only() == Some(true))
    });
    assert_eq!(rows(&o), 1);
}

// Opens a manual transaction on a red `lite` that writes without asking, rewrites it to
// `lite_extra` and closes the tab; returns whether the question's Commit is styled as production.
fn commit_red_after(cx: &mut TestAppContext, lite_extra: &str) -> bool {
    let o = opened(
        cx,
        T,
        "transaction_mode = \"manual\"\nconfirm_writes = false\ncolor = \"red\"",
        0,
    );
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    let m = o.model(cx);
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update(|cx| tab.update(cx, |t, cx| t.mark_saved(cx)));
    rewrite(
        &o.fx,
        &format!("transaction_mode = \"manual\"\nconfirm_writes = false\n{lite_extra}"),
        "",
    );
    reload(cx, o.win);
    close_tab(cx, &o);
    asked(cx, &o);
    assert!(
        present(cx, o.win, "txn-ask-commit"),
        "the question offers Commit"
    );
    o.shell
        .read_with(cx, |s, cx| dbento_app::shell::txn_production(s.tabs(), cx))
}

#[gpui_kit::test]
fn a_recolour_from_red_to_green_takes_the_red_off_commit(cx: &mut TestAppContext) {
    assert!(
        !commit_red_after(cx, "color = \"green\""),
        "a green connection's Commit is plain"
    );
}

#[gpui_kit::test]
fn a_recolour_with_a_session_change_keeps_commit_red(cx: &mut TestAppContext) {
    assert!(
        commit_red_after(cx, "color = \"green\"\nstatement_timeout = \"5s\""),
        "the red session still commits on production"
    );
}
