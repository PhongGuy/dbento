//! Closing results in the pane: the X, the middle click and the menu, which result shows next,
//! what is kept and said, and what the last close leaves.
use dbento_app::results_pane::ResultsPane;
use dbento_app::staged::GridRow;
use dbento_core::{CellRef, EditValue, RelationKind};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};

use crate::support::{
    LONG, MANY, Opened, click_id, label_of, launched, middle_click, opened, present, wait_real,
};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";
const BROWSE: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";
const THREE: &str = "SELECT 11 AS a; SELECT 22 AS a; SELECT 33 AS a";

fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn ran(cx: &mut TestAppContext, sql: &str) -> Opened {
    let o = opened(cx, T, "", 0);
    o.run(cx, sql);
    o.idle(cx);
    o
}
/// The indexes of the result tabs on show.
fn tabs(cx: &mut TestAppContext, o: &Opened) -> Vec<usize> {
    (0..5)
        .filter(|ix| present(cx, o.win, ("statement-result", *ix)))
        .collect()
}
fn shown(cx: &mut TestAppContext, o: &Opened) -> Option<usize> {
    let pane = pane(cx, o);
    pane.read_with(cx, |p, cx| p.displayed(cx))
}
/// The text the grid draws in its first cell.
fn first_cell(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    let pane = pane(cx, o);
    let at = pane.read_with(cx, |p, cx| p.table().read(cx).delegate().stmt);
    let m = o.model(cx);
    m.read_with(cx, |m, _| match m.open_result(at)?.store.cell(0, 0) {
        Some(CellRef::Text(t)) => Some(t.to_owned()),
        _ => None,
    })
}
fn menu(cx: &mut TestAppContext, o: &Opened, ix: usize) {
    cx.update_window(o.win, |_, w, cx| {
        w.right_click(("statement-result", ix), cx)
    })
    .unwrap();
    cx.run_until_parked();
}
fn notice(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "notice")
}
/// Table `t` browsed with one cell staged.
fn edited(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, BROWSE);
    let m = o.model(cx);
    let set = m.update(cx, |m, cx| {
        m.set_value(GridRow::Loaded(0), 1, EditValue::Text("b".into()), cx)
    });
    assert!(set, "the edit is staged");
    cx.run_until_parked();
    o
}
fn staged(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.model(cx).read_with(cx, |m, _| m.edits().len())
}

#[gpui_kit::test]
fn the_x_closes_its_own_result_and_the_grid_shows_the_next(cx: &mut TestAppContext) {
    let o = ran(cx, THREE);
    assert_eq!(
        label_of(cx, o.win, ("result-close", 1usize)).as_deref(),
        Some("Close result")
    );
    click_id(cx, o.win, ("statement-result", 1usize));
    assert_eq!(first_cell(cx, &o).as_deref(), Some("22"));
    click_id(cx, o.win, ("result-close", 1usize));
    assert_eq!(tabs(cx, &o), [0, 2]);
    // Results 2 and 3 have the same shape, so only a rebuilt grid shows the right one.
    assert_eq!(shown(cx, &o), Some(2), "the next one to the right");
    assert_eq!(first_cell(cx, &o).as_deref(), Some("33"));
    click_id(cx, o.win, ("result-close", 2usize));
    assert_eq!(shown(cx, &o), Some(0), "none to the right, so the left one");
    assert_eq!(first_cell(cx, &o).as_deref(), Some("11"));
}

#[gpui_kit::test]
fn closing_another_result_keeps_the_picked_one(cx: &mut TestAppContext) {
    let o = ran(cx, THREE);
    click_id(cx, o.win, ("statement-result", 1usize));
    click_id(cx, o.win, ("result-close", 2usize));
    assert_eq!((tabs(cx, &o), shown(cx, &o)), (vec![0, 1], Some(1)));
}

#[gpui_kit::test]
fn a_middle_click_closes_without_picking(cx: &mut TestAppContext) {
    let o = ran(cx, THREE);
    click_id(cx, o.win, ("statement-result", 2usize));
    middle_click(cx, o.win, ("statement-result", 0usize));
    assert_eq!((tabs(cx, &o), shown(cx, &o)), (vec![1, 2], Some(2)));
}

#[gpui_kit::test]
fn the_menu_closes_one_the_others_or_all(cx: &mut TestAppContext) {
    let o = ran(cx, THREE);
    menu(cx, &o, 0);
    for id in [
        "result-menu-close",
        "result-menu-close-others",
        "result-menu-close-all",
    ] {
        assert!(present(cx, o.win, id), "{id}");
    }
    click_id(cx, o.win, "result-menu-close");
    assert_eq!(tabs(cx, &o), [1, 2]);
    menu(cx, &o, 1);
    click_id(cx, o.win, "result-menu-close-others");
    assert_eq!(tabs(cx, &o), [1]);
    o.run(cx, THREE);
    o.idle(cx);
    menu(cx, &o, 1);
    click_id(cx, o.win, "result-menu-close-all");
    assert_eq!(tabs(cx, &o), Vec::<usize>::new());
    assert_eq!(notice(cx, &o), None);
}

#[gpui_kit::test]
fn a_new_run_takes_the_open_menu_away(cx: &mut TestAppContext) {
    let o = ran(cx, THREE);
    menu(cx, &o, 0);
    let m = o.model(cx);
    m.update(cx, |m, cx| m.run(THREE.into(), cx));
    o.idle(cx);
    assert!(!present(cx, o.win, "result-menu-close"));
    assert_eq!(tabs(cx, &o), [0, 1, 2]);
}

#[gpui_kit::test]
fn a_refused_close_names_the_result_and_why(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, &format!("SELECT 1; SELECT 2; BEGIN; {MANY}"));
    let m = o.model(cx);
    wait_real(cx, "the pause", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    click_id(cx, o.win, ("result-close", 3usize));
    assert_eq!(
        notice(cx, &o).as_deref(),
        Some("Kept Result 4 (open transaction).")
    );
    assert_eq!(tabs(cx, &o), [0, 1, 2, 3]);
    menu(cx, &o, 0);
    click_id(cx, o.win, "result-menu-close-all");
    assert_eq!(tabs(cx, &o), [3], "what may close does");
    m.read_with(cx, |m, _| {
        assert!(
            m.parked_at_cap().is_some(),
            "the kept result is left as it was"
        );
    });
}

#[gpui_kit::test]
fn a_result_with_more_to_run_after_it_is_kept(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, &format!("{LONG}; SELECT 1"));
    let m = o.model(cx);
    wait_real(cx, "the first statement", |cx| {
        m.read_with(cx, |m, _| m.any_open())
    });
    click_id(cx, o.win, ("result-close", 0usize));
    assert_eq!(notice(cx, &o).as_deref(), Some("Kept Result 1 (running)."));
    m.update(cx, |m, _| m.cancel());
    o.idle(cx);
}

#[gpui_kit::test]
fn staged_edits_ask_and_keep_leaves_everything(cx: &mut TestAppContext) {
    let o = edited(cx);
    click_id(cx, o.win, ("result-close", 0usize));
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-keep");
    assert_eq!((tabs(cx, &o), staged(cx, &o)), (vec![0], 1));
    assert_eq!(notice(cx, &o), None, "a question is no refusal");
    menu(cx, &o, 0);
    click_id(cx, o.win, "result-menu-close-all");
    wait_real(cx, "the question again", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-edits");
    cx.run_until_parked();
    assert_eq!((tabs(cx, &o), staged(cx, &o)), (vec![], 0));
}

#[gpui_kit::test]
fn text_still_being_typed_is_staged_before_the_close_asks(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, BROWSE);
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        assert!(pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx)));
        w.input("typed", cx);
    })
    .unwrap();
    click_id(cx, o.win, ("result-close", 0usize));
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-keep");
    assert_eq!(staged(cx, &o), 1);
}

#[gpui_kit::test]
fn a_value_panel_draft_keeps_its_result(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, BROWSE);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    let (pane, panel) = (
        pane(cx, &o),
        o.shell.read_with(cx, |s, _| s.value_panel().clone()),
    );
    let table = pane.read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.set_selected_cell(0, 2, cx));
    wait_real(cx, "the draft editor", |cx| {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        panel.read_with(cx, |p, _| p.draft().is_some())
    });
    let editor = panel.read_with(cx, |p, _| p.draft().cloned().unwrap());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.focus(w, cx));
        w.input("draft", cx);
    })
    .unwrap();
    cx.run_until_parked();
    click_id(cx, o.win, ("result-close", 0usize));
    assert_eq!(
        notice(cx, &o).as_deref(),
        Some("Kept Result 1 (unsaved value edits).")
    );
    assert_eq!(tabs(cx, &o), [0]);
    assert!(panel.read_with(cx, |p, _| p.pinned().is_some()));
}
