//! Quit, Close others, a workspace switch and Disconnect ask the transaction question for
//! every tab they would end, and go on only once each transaction has ended.
use crate::support::{click_id, files_changed, fixture, label_of, present, rewrite, wait_real};
use crate::txn_prompts::{asked, open_txn, rows, tabs};
use gpui_kit::{AppContext as _, TestAppContext};

#[gpui_kit::test]
fn quit_asks_and_roll_back_lets_the_window_close(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.title_close(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(asked(cx, &o).starts_with("Closing Dbento"));
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the window to close", |cx| {
        cx.update(|cx| cx.windows().is_empty())
    });
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn closing_every_tab_asks_and_commit_commits_first(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tabs_except(None, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(asked(cx, &o).starts_with("Closing these tabs"));
    assert_eq!(tabs(cx, &o), 1, "nothing closes before the answer");
    click_id(cx, o.win, "txn-ask-commit");
    wait_real(cx, "the tabs to close", |cx| tabs(cx, &o) == 0);
    assert_eq!(rows(&o), 2);
}

#[gpui_kit::test]
fn a_workspace_switch_asks_and_cancel_stays(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let other = fixture("", "");
    let switch = |cx: &mut TestAppContext| {
        let (shell, dir) = (o.shell.clone(), other.dir.path().to_path_buf());
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.switch_workspace(dir, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap();
    let here = || canon(o.fx.dir.path());
    let current = |cx: &mut TestAppContext| {
        o.shell
            .read_with(cx, |s, _| s.workspace().map(|w| canon(w.dir())))
    };
    switch(cx);
    assert!(asked(cx, &o).starts_with("Switching workspaces"));
    click_id(cx, o.win, "txn-ask-cancel");
    assert_eq!(current(cx), Some(here()));
    assert!(o.model(cx).read_with(cx, |m, _| m.txn().open()));
    switch(cx);
    asked(cx, &o);
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the switch", |cx| {
        current(cx) == Some(canon(other.dir.path()))
    });
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn disconnect_asks_only_for_its_connection(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    let disconnect = |cx: &mut TestAppContext, conn: &'static str| {
        let shell = o.shell.clone();
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.disconnect(conn, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    disconnect(cx, "nopg");
    assert!(!present(cx, o.win, "txn-ask-cancel"));
    assert!(m.read_with(cx, |m, _| m.txn().open()));
    disconnect(cx, "lite");
    assert!(asked(cx, &o).starts_with("Disconnecting"));
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the disconnect", |cx| {
        m.read_with(cx, |m, _| m.events().is_none())
    });
    assert_eq!(rows(&o), 1);
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn a_tab_that_cannot_commit_at_the_answer_stops_the_quit_and_says_so(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.title_close(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    asked(cx, &o);
    // The connection turns read-only while the question is up, so Commit is refused.
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    wait_real(cx, "the read-only fence", |cx| {
        m.read_with(cx, |m, _| !m.can_commit())
    });
    click_id(cx, o.win, "txn-ask-commit");
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    assert!(
        label_of(cx, o.win, "confirm-detail")
            .unwrap()
            .starts_with("Closing Dbento did not go ahead")
    );
    assert!(!cx.update(|cx| cx.windows().is_empty()), "the window stays");
    assert!(m.read_with(cx, |m, _| m.txn().open()));
}
