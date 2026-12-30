//! Undo and redo that wait for an open field say so and name it.
use crate::support::{Opened, click_id, hover, label_of, launched, present};
use dbento_app::keymap::{RedoEdit, UndoEdit};
use dbento_app::record_form::RecordForm;
use dbento_app::results_pane::ResultsPane;
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{Action, AppContext as _, Entity, Focusable as _, TestAppContext};
use std::time::Duration;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic BLOB, raw BLOB); \
                 INSERT INTO t VALUES (1, 'b', x'01', x'02'), (2, 'a', NULL, NULL);";
const PIC: &str = "Undo waits for the open field \"pic\". Correct its text or press Escape in it \
                   first.";

fn browsing(cx: &mut TestAppContext, setup: &str) -> Opened {
    let o = launched(cx, setup, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    // Leaving a field reaches its listener only in an active window.
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    cx.run_until_parked();
    o
}
fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn stage(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    let stages = m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx));
    assert!(stages, "the cell stages");
    cx.run_until_parked();
}
fn staged(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.model(cx).read_with(cx, |m, _| m.edits().len())
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
fn press(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}
// Types bytes that do not parse into the record view's field `col`, then hides it behind the
// grid, which takes the keys.
fn hide_bad_field(cx: &mut TestAppContext, o: &Opened, col: usize) {
    click_id(cx, o.win, "row-view-expand");
    click_id(cx, o.win, ("record-value", col));
    type_text(cx, o, "zz");
    click_id(cx, o.win, "row-view-expand");
    focus_grid(cx, o);
}
fn focus_grid(cx: &mut TestAppContext, o: &Opened) {
    let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    cx.run_until_parked();
}
// Opens the inspector on row 0.
fn inspect(cx: &mut TestAppContext, o: &Opened) -> Entity<RecordForm> {
    click_id(cx, o.win, "inspector-toggle");
    let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.set_selected_cell(0, 1, cx));
    cx.run_until_parked();
    (o.shell).read_with(cx, |s, cx| s.inspector().read(cx).form().unwrap().clone())
}
// Dispatches `step` with the keys in `form`, outside its open field.
fn step_in(cx: &mut TestAppContext, o: &Opened, form: &Entity<RecordForm>, step: Box<dyn Action>) {
    cx.update_window(o.win, |_, w, cx| {
        form.read(cx).focus_handle(cx).focus(w, cx);
        w.dispatch_action(step, cx);
    })
    .unwrap();
    cx.run_until_parked();
}
fn notice(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "notice")
}

#[gpui_kit::test]
fn undo_in_the_grid_names_the_hidden_field_that_holds_it(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    hide_bad_field(cx, &o, 2);
    press(cx, &o, "secondary-z");
    assert_eq!(notice(cx, &o).as_deref(), Some(PIC));
    assert_eq!(staged(cx, &o), 1, "the step waits");

    // What the notice asks for lets the step through.
    let form = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
    click_id(cx, o.win, "row-view-expand");
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    press(cx, &o, "escape");
    assert_eq!(form.read_with(cx, |f, _| f.editing()), None);
    assert_eq!(staged(cx, &o), 1, "Escape stages nothing");
    press(cx, &o, "secondary-z");
    assert_eq!(staged(cx, &o), 0);
}

#[gpui_kit::test]
fn redo_says_that_it_waits(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    assert!(o.model(cx).update(cx, |m, cx| m.undo(cx)));
    hide_bad_field(cx, &o, 2);
    let form = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
    // Only a step that exists is held back, so Undo has nothing to say here.
    press(cx, &o, "secondary-z");
    assert_eq!(notice(cx, &o), None, "nothing to undo");
    click_id(cx, o.win, "row-view-expand");
    step_in(cx, &o, &form, Box::new(RedoEdit));
    assert_eq!(notice(cx, &o), Some(PIC.replace("Undo", "Redo")));
    assert_eq!(staged(cx, &o), 0);
}

#[gpui_kit::test]
fn undo_in_the_inspector_names_its_open_field(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    let form = inspect(cx, &o);
    click_id(cx, o.win, ("inspector-value", 2usize));
    type_text(cx, &o, "zz");
    step_in(cx, &o, &form, Box::new(UndoEdit));
    assert_eq!(notice(cx, &o).as_deref(), Some(PIC));
    assert_eq!(staged(cx, &o), 1);
}

#[gpui_kit::test]
fn undo_in_the_inspector_names_the_grids_open_cell(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    let form = inspect(cx, &o);
    let pane = pane(cx, &o);
    let opens = cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.begin_edit(1, 2, w, cx))
    });
    assert!(opens.unwrap(), "the cell editor opens");
    step_in(cx, &o, &form, Box::new(UndoEdit));
    let says = notice(cx, &o).unwrap_or_default();
    assert_eq!(
        says,
        "Undo waits for the open field \"name\". Stage it or press Escape in it first."
    );
    assert_eq!(staged(cx, &o), 1);
}

// Only text that cannot be staged needs correcting, and only the first field named decides.
#[gpui_kit::test]
fn text_that_could_be_staged_is_not_called_wrong(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    let form = inspect(cx, &o);
    for (col, name, text) in [(1usize, "name", "q"), (2, "pic", "\\x0a")] {
        click_id(cx, o.win, ("inspector-value", col));
        type_text(cx, &o, text);
        step_in(cx, &o, &form, Box::new(UndoEdit));
        let says = format!(
            "Undo waits for the open field \"{name}\". Stage it or press Escape in it first."
        );
        assert_eq!(notice(cx, &o), Some(says));
        cx.update_window(o.win, |_, w, cx| {
            form.update(cx, |f, cx| f.finish_edit(false, w, cx))
        })
        .unwrap();
    }
    assert_eq!(staged(cx, &o), 1);

    click_id(cx, o.win, ("inspector-value", 2usize));
    type_text(cx, &o, "zz");
    let pane = pane(cx, &o);
    let opens = cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.begin_edit(1, 2, w, cx))
    });
    assert!(opens.unwrap(), "the cell editor opens");
    step_in(cx, &o, &form, Box::new(UndoEdit));
    assert_eq!(
        notice(cx, &o).as_deref(),
        Some(
            "Undo waits for the open field \"name\" and 1 more. Stage them or press Escape in \
             them first."
        )
    );
}

#[gpui_kit::test]
fn two_open_fields_are_named_and_counted(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    inspect(cx, &o);
    click_id(cx, o.win, ("inspector-value", 2usize));
    type_text(cx, &o, "zz");
    hide_bad_field(cx, &o, 3);
    press(cx, &o, "secondary-z");
    assert_eq!(
        notice(cx, &o).as_deref(),
        Some(
            "Undo waits for the open field \"raw\" and 1 more. Correct their text or press \
             Escape in them first."
        )
    );
}

#[gpui_kit::test]
fn the_name_shows_its_hidden_characters(cx: &mut TestAppContext) {
    let o = browsing(cx, &T.replace("pic", "\"p\u{202e}c\""));
    stage(cx, &o);
    hide_bad_field(cx, &o, 2);
    press(cx, &o, "secondary-z");
    assert_eq!(notice(cx, &o), Some(PIC.replace("pic", "p\\u{202e}c")));
}

#[gpui_kit::test]
fn undo_in_the_focused_field_undoes_typing_without_a_notice(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    click_id(cx, o.win, "row-view-expand");
    click_id(cx, o.win, ("record-value", 2usize));
    let form = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    type_text(cx, &o, "zz");
    // One press past the first typed text, so the empty history is covered too.
    for _ in 0..4 {
        press(cx, &o, "secondary-z");
        assert_eq!(notice(cx, &o), None);
    }
    assert_ne!(editor.read_with(cx, |e, _| e.value().to_string()), "zz");
    assert_eq!(staged(cx, &o), 1);
}

#[gpui_kit::test]
fn the_disabled_undo_button_says_why(cx: &mut TestAppContext) {
    let o = browsing(cx, T);
    stage(cx, &o);
    hide_bad_field(cx, &o, 2);
    o.assert_inert(cx, "undo-edits");
    hover(cx, o.win, "undo-edits");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert!(present(cx, o.win, "tooltip"), "a tooltip shows");
    let says = label_of(cx, o.win, "tooltip-text");
    assert_eq!(says.as_deref(), Some(PIC));
}
