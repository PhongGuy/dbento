//! Closing a tab, switching workspaces or closing the window with staged edits asks first.
use crate::support;
use crate::support::{Opened, label_of, launched, present, wait_real};
use dbento_app::app::AppPaths;
use dbento_app::results_pane::ResultsPane;
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a');";
const T_SQL: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";

fn t(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    o
}
fn stage_z(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)),
        "the cell stages"
    );
    cx.run_until_parked();
}
fn click(cx: &mut TestAppContext, o: &Opened, id: &'static str) {
    cx.update_window(o.win, |_, w, cx| w.click(id, cx)).unwrap();
    cx.run_until_parked();
}
fn dialog(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
}

#[gpui_kit::test]
fn closing_a_tab_with_staged_edits_asks(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    let shell = o.shell.clone();
    let close = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    close(cx);
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing the tab drops it.")
    );
    click(cx, &o, "discard-keep");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    close(cx);
    dialog(cx, &o);
    click(cx, &o, "discard-close");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 0);
}

#[gpui_kit::test]
fn a_middle_click_on_a_tab_with_staged_edits_asks_and_keep_keeps_it(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    support::middle_click(cx, o.win, ("tab", 0usize));
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing the tab drops it.")
    );
    click(cx, &o, "discard-keep");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
}

#[gpui_kit::test]
fn closing_a_tab_with_edited_sql_and_staged_edits_names_both(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 1", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        tab.read_with(cx, |t, cx| t.edited(cx)),
        "set_sql leaves the browse but edits the SQL"
    );
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing the tab drops it. Its SQL is not saved anywhere.")
    );
    click(cx, &o, "discard-close");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 0);
}

#[gpui_kit::test]
fn switching_workspaces_with_staged_edits_asks(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    let shell = o.shell.clone();
    // Another workspace, since one that cannot open is refused before anything is asked.
    let other_ws = support::fixture("", "");
    let other = other_ws.dir.path().to_path_buf();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(other, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Switching workspaces drops it.")
    );
    click(cx, &o, "discard-keep");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn quitting_with_staged_edits_asks(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    let mut v = VisualTestContext::from_window(o.win, cx);
    assert!(!v.simulate_close(), "the question holds the window");
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing Dbento drops it.")
    );
    click(cx, &o, "discard-keep");
    assert!(!cx.update(|cx| cx.windows().is_empty()));
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

// Stages an edit and opens its apply prompt, which holds the edits in a transaction.
fn prompting(cx: &mut TestAppContext) -> Opened {
    let o = t(cx);
    stage_z(cx, &o);
    click(cx, &o, "save-edits");
    wait_real(cx, "the apply prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    o
}

#[gpui_kit::test]
fn quitting_during_an_apply_prompt_asks(cx: &mut TestAppContext) {
    let o = prompting(cx);
    let mut v = VisualTestContext::from_window(o.win, cx);
    assert!(!v.simulate_close(), "the question holds the window");
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-close"));
    click(cx, &o, "discard-keep");
    assert!(!cx.update(|cx| cx.windows().is_empty()));
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn switching_workspaces_during_an_apply_prompt_asks(cx: &mut TestAppContext) {
    let o = prompting(cx);
    let shell = o.shell.clone();
    // Another workspace, since one that cannot open is refused before anything is asked.
    let other_ws = support::fixture("", "");
    let other = other_ws.dir.path().to_path_buf();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(other, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-close"));
    click(cx, &o, "discard-keep");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn quitting_with_staged_edits_and_a_lost_draft_names_both(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    let drafts = AppPaths::in_dir(o.files.path()).drafts;
    let _ = std::fs::remove_dir_all(&drafts);
    std::fs::write(&drafts, "").unwrap(); // a file where the folder goes
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 1", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let mut v = VisualTestContext::from_window(o.win, cx);
    assert!(!v.simulate_close());
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing Dbento drops it. 1 tab could not be kept as a draft.")
    );
}

// Asks the close-tab question for tab 0 and waits until it is on screen.
fn ask_tab_close(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    dialog(cx, o);
}

#[gpui_kit::test]
fn a_window_close_replaces_an_open_tab_close_question_with_its_own(cx: &mut TestAppContext) {
    let o = t(cx);
    stage_z(cx, &o);
    ask_tab_close(cx, &o);
    let mut v = VisualTestContext::from_window(o.win, cx);
    assert!(!v.simulate_close(), "the staged edits hold the window");
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing Dbento drops it.")
    );
    click(cx, &o, "discard-keep");
    // Keep answers the only question left: the tab question went away as Keep.
    assert!(!present(cx, o.win, "confirm-dialog"));
    assert!(!cx.update(|cx| cx.windows().is_empty()));
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn a_window_close_during_a_tab_close_question_closes_when_nothing_is_lost(cx: &mut TestAppContext) {
    let o = t(cx);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 1", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    ask_tab_close(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Its SQL is not saved anywhere.")
    );
    // The window keeps the SQL as a draft, so its close asks nothing and goes through.
    let mut v = VisualTestContext::from_window(o.win, cx);
    v.simulate_close();
    wait_real(cx, "the window to close", |cx| {
        cx.update(|cx| cx.windows().is_empty())
    });
}

// Types "zz" over the first row's name, leaving its editor open.
fn type_in_cell(cx: &mut TestAppContext, o: &Opened) {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| {
            assert!(p.begin_edit(0, 2, w, cx), "the cell opens")
        });
        w.render_frame(cx);
        w.input("zz", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        pane.read_with(cx, |p, _| p.editing().is_some()),
        "still open"
    );
    let edits = o.model(cx).read_with(cx, |m, _| m.edits().len());
    assert_eq!(edits, 0, "nothing is staged yet");
}
fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}

#[gpui_kit::test]
fn disconnecting_names_the_text_in_an_open_cell_editor(cx: &mut TestAppContext) {
    let o = t(cx);
    type_in_cell(cx, &o);
    let disconnect = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            o.shell.update(cx, |s, cx| s.disconnect("lite", w, cx))
        })
        .unwrap();
        dialog(cx, &o);
    };
    disconnect(cx);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Disconnecting drops it.")
    );
    click(cx, &o, "discard-keep");
    let m = o.model(cx);
    assert_eq!(m.read_with(cx, |m, _| m.edits().len()), 1, "Keep stages it");
    disconnect(cx);
    click(cx, &o, "discard-close");
    assert!(m.read_with(cx, |m, _| m.edits().is_empty() && m.events().is_none()));
}

#[gpui_kit::test]
fn closing_several_tabs_names_the_text_in_an_open_cell_editor(cx: &mut TestAppContext) {
    let o = t(cx);
    type_in_cell(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| {
            s.open_connection(0, w, cx);
            s.close_tabs_except(None, w, cx);
        })
    })
    .unwrap();
    dialog(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing the tabs drops it.")
    );
}
