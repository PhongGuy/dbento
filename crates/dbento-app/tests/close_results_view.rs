//! Closing results in the pane: the X, the middle click and the menu, which result shows next,
//! what is kept and said, and what the last close leaves.
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::palette::PaletteCommand;
use dbento_app::persist::load_json;
use dbento_app::results_pane::{ResultView, ResultsPane};
use dbento_app::runner::Event;
use dbento_app::staged::GridRow;
use dbento_core::{CellRef, EditValue, RelationKind};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Entity, Focusable as _, TestAppContext, VisualTestContext, px, size,
};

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

/// The editor's height and the results body's, 0 while the pane is hidden.
fn heights(cx: &mut TestAppContext, o: &Opened) -> (f32, f32) {
    // A split settles over a few frames after a panel is hidden, shown or resized.
    for _ in 0..4 {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    cx.update_window(o.win, |_, w, _| {
        let high = |id: &'static str| {
            w.try_find(id)
                .map_or(0., |e| f32::from(e.bounds().size.height))
        };
        (high("editor"), high("result-grid"))
    })
    .unwrap()
}
/// `ran`, with the editor dragged to 200 px.
fn split(cx: &mut TestAppContext, sql: &str) -> Opened {
    let o = ran(cx, sql);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let split = tab.read_with(cx, |t, _| t.split_state().clone());
    cx.update_window(o.win, |_, w, cx| {
        split.update(cx, |s, cx| s.resize_panel(0, px(200.), w, cx))
    })
    .unwrap();
    let (editor, results) = heights(cx, &o);
    assert!((editor - 200.).abs() < 1. && results > 100., "{editor}");
    o
}
fn editor_focused(cx: &mut TestAppContext, o: &Opened) -> bool {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let editor = tab.read_with(cx, |t, _| t.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.read(cx).focus_handle(cx).is_focused(w)
    })
    .unwrap()
}
fn saved_height(o: &Opened) -> Option<f32> {
    let path = AppPaths::in_dir(o.files.path()).state;
    load_json::<SavedState>(&path).value.editor_height
}
fn close_window(cx: &mut TestAppContext, o: &Opened) {
    let mut v = VisualTestContext::from_window(o.win, cx);
    v.simulate_close();
    wait_real(cx, "the window to close", |cx| cx.windows().is_empty());
}

#[gpui_kit::test]
fn the_last_close_gives_the_editor_the_page_and_the_keys(cx: &mut TestAppContext) {
    let o = split(cx, "SELECT 1; SELECT 2");
    let (editor, results) = heights(cx, &o);
    click_id(cx, o.win, ("result-close", 0usize));
    assert_eq!(heights(cx, &o), (editor, results), "one is still open");
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    click_id(cx, o.win, ("result-close", 1usize));
    let (full, hidden) = heights(cx, &o);
    assert_eq!(hidden, 0.);
    assert!(full > editor + results, "{full}");
    assert!(editor_focused(cx, &o));
}

#[gpui_kit::test]
fn the_next_result_or_error_opens_the_pane_at_its_old_height(cx: &mut TestAppContext) {
    let o = split(cx, "SELECT 1");
    for next in [
        "SELECT 2",
        "SELEC 1",
        "UPDATE t SET name = 'z' WHERE id = 1",
    ] {
        click_id(cx, o.win, ("result-close", 0usize));
        assert_eq!(heights(cx, &o).1, 0.);
        o.run(cx, next);
        o.idle(cx);
        let (editor, results) = heights(cx, &o);
        assert!((editor - 200.).abs() < 1. && results > 100., "{next}");
    }
    click_id(cx, o.win, ("result-close", 0usize));
    assert_eq!(heights(cx, &o).1, 0.);
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::ConnectFailed {
            message: "refused".into(),
            fix: None,
            retarget: Vec::new(),
        });
        cx.notify();
    });
    assert!((heights(cx, &o).0 - 200.).abs() < 1.);
    assert!(present(cx, o.win, "connect-error"), "the pane says why");
}

#[gpui_kit::test]
fn a_hidden_pane_leaves_the_saved_height_alone(cx: &mut TestAppContext) {
    let o = split(cx, "SELECT 1");
    click_id(cx, o.win, ("result-close", 0usize));
    assert_eq!(heights(cx, &o).1, 0.);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    assert_eq!(tab.read_with(cx, |t, cx| t.editor_height(cx)), Some(200.));
    click_id(cx, o.win, "tab-new");
    click_id(cx, o.win, ("tab", 0usize));
    assert_eq!(heights(cx, &o).1, 0., "still hidden on the way back");
    close_window(cx, &o);
    assert_eq!(saved_height(&o), Some(200.));
}

#[gpui_kit::test]
fn a_pane_shown_after_a_smaller_window_fits_as_an_open_one_does(cx: &mut TestAppContext) {
    let [open, hidden] = [false, true].map(|hide| {
        let o = split(cx, "SELECT 1");
        cx.simulate_window_resize(o.win, size(px(1200.), px(900.)));
        heights(cx, &o);
        if hide {
            click_id(cx, o.win, ("result-close", 0usize));
        }
        cx.simulate_window_resize(o.win, size(px(700.), px(420.)));
        assert_eq!(heights(cx, &o).1 == 0., hide, "hidden until the next run");
        o.run(cx, "SELECT 2");
        o.idle(cx);
        heights(cx, &o)
    });
    assert!(open.0 >= 60. && open.1 >= 60., "both have room: {open:?}");
    let off = (open.0 - hidden.0).abs().max((open.1 - hidden.1).abs());
    assert!(off < 2., "{open:?} open, {hidden:?} back from hidden");
}

#[gpui_kit::test]
fn discarding_the_last_result_focuses_the_editor_and_keep_moves_nothing(cx: &mut TestAppContext) {
    let o = edited(cx);
    let before = heights(cx, &o);
    for (answer, hides) in [("discard-keep", false), ("discard-edits", true)] {
        click_id(cx, o.win, ("result-close", 0usize));
        wait_real(cx, "the question", |cx| {
            present(cx, o.win, "confirm-dialog")
        });
        click_id(cx, o.win, answer);
        let now = heights(cx, &o);
        assert_eq!(now == before, !hides, "{answer}");
        assert_eq!(now.1 == 0., hides, "{answer}");
    }
    assert!(editor_focused(cx, &o));
}

#[gpui_kit::test]
fn a_late_failure_of_no_statement_shows_while_the_pane_is_closed(cx: &mut TestAppContext) {
    let o = split(cx, "SELECT 1");
    click_id(cx, o.win, ("result-close", 0usize));
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: None,
            message: "deferred constraint failed".into(),
        });
        cx.notify();
    });
    assert_eq!(heights(cx, &o).1, 0.);
    let says = label_of(cx, o.win, "status-session").unwrap_or_default();
    assert!(says.contains("deferred constraint failed"), "{says:?}");
}

#[gpui_kit::test]
fn the_last_close_gives_the_record_view_up_to_the_inspector(cx: &mut TestAppContext) {
    let o = ran(cx, "SELECT 1; SELECT 2");
    let inspect = PaletteCommand::ToggleRowInspector;
    cx.update_window(o.win, |_, w, cx| {
        o.shell
            .update(cx, |s, cx| s.run_palette_command(inspect, w, cx))
    })
    .unwrap();
    click_id(cx, o.win, "row-view-expand");
    let view = |cx: &mut TestAppContext| pane(cx, &o).read_with(cx, |p, _| p.view());
    click_id(cx, o.win, ("result-close", 1usize));
    assert_eq!(view(cx), ResultView::Record, "one is still open");
    assert!(!present(cx, o.win, "inspector-close"));
    click_id(cx, o.win, ("result-close", 0usize));
    assert_eq!(view(cx), ResultView::Grid);
    assert!(present(cx, o.win, "inspector-close"));
    o.run(cx, "SELECT 3");
    o.idle(cx);
    assert!(
        present(cx, o.win, "result-grid"),
        "the next one opens there"
    );
}
