//! Text that cannot be staged keeps its form on its row while the grid moves on: the form says
//! so, acts on that row, and catches up once the text is corrected or given up.
use crate::open_editors::{
    DROPPED, T_SQL, clicked, field, inspected, inspector_form, staged, type_in_field,
    type_in_inspector,
};
use crate::support::{Opened, click_id, label_of, launched, present, wait_real};
use dbento_app::record_form::RecordForm;
use dbento_app::results_pane::ResultsPane;
use dbento_core::{EditValue, RelationKind};
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, Focusable as _, TestAppContext};

const HELD: &str = "Row 1 stays here until the text in \"pic\" is corrected. Press Escape in the \
                    field to drop it.";

fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn press(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}
fn label(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> Option<String> {
    label_of(cx, o.win, id)
}
fn has_keys(cx: &mut TestAppContext, o: &Opened, form: &Entity<RecordForm>) -> bool {
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.read(cx).focus_handle(cx).is_focused(w)
    })
    .unwrap()
}
// Puts the keys in the open field, with `text` in place of its own.
fn retype(cx: &mut TestAppContext, o: &Opened, form: &Entity<RecordForm>, text: &str) {
    let editor = form.read_with(cx, |f, _| f.editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| {
            e.set_value(text.to_owned(), w, cx);
            e.focus(w, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
}
// Row 1's `pic` holds text that cannot be staged while the grid is on row 2.
fn held(cx: &mut TestAppContext) -> (Opened, Entity<RecordForm>) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    click_id(cx, o.win, "cell-1-0");
    let form = inspector_form(cx, &o);
    (o, form)
}
fn zz() -> Option<(usize, String)> {
    Some((2, "zz".to_owned()))
}

#[gpui_kit::test]
fn the_inspector_says_why_it_stays_until_the_grid_is_back(cx: &mut TestAppContext) {
    let (o, _) = held(cx);
    assert_eq!(label(cx, &o, "inspector-title").as_deref(), Some("Row 1"));
    assert_eq!(label(cx, &o, "inspector-held").as_deref(), Some(HELD));
    assert_eq!(inspected(cx, &o), zz());
    click_id(cx, o.win, "cell-0-0");
    assert!(!present(cx, o.win, "inspector-held"), "one row again");
    assert_eq!(inspected(cx, &o), zz());
}

#[gpui_kit::test]
fn delete_marks_the_row_the_inspector_shows(cx: &mut TestAppContext) {
    let (o, _) = held(cx);
    click_id(cx, o.win, "inspector-delete");
    let deleted = (o.model(cx)).read_with(cx, |m, _| [0, 1].map(|row| m.edits().is_deleted(row)));
    assert_eq!(deleted, [true, false]);
}

// The press must not move the inspector on before the click lands.
#[gpui_kit::test]
fn a_button_pressed_after_the_correction_acts_on_the_row_it_was_pressed_on(
    cx: &mut TestAppContext,
) {
    for (id, want) in [
        ("inspector-delete", ([true, false], None)),
        ("inspector-duplicate", ([false, false], Some(vec![10]))),
    ] {
        let (o, form) = held(cx);
        retype(cx, &o, &form, "\\x0a");
        click_id(cx, o.win, id);
        let got = (o.model(cx)).read_with(cx, |m, _| {
            let e = m.edits();
            let copy = match e.new_cell(0, 2) {
                Some(EditValue::Bytes(b)) => Some(b.clone()),
                _ => None,
            };
            ([0, 1].map(|row| e.is_deleted(row)), copy)
        });
        assert_eq!(got, want, "{id}");
    }
}

#[gpui_kit::test]
fn a_cleared_selection_keeps_the_text_in_sight(cx: &mut TestAppContext) {
    let (o, _) = held(cx);
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.clear_selection(cx));
    cx.run_until_parked();
    assert_eq!(label(cx, &o, "inspector-held").as_deref(), Some(HELD));
    assert!(present(cx, o.win, "inspector-editor"));
    assert_eq!(inspected(cx, &o), zz());
}

#[gpui_kit::test]
fn escape_drops_the_text_and_the_inspector_catches_up(cx: &mut TestAppContext) {
    let (o, form) = held(cx);
    assert!(present(cx, o.win, "inspector-held"), "held first");
    retype(cx, &o, &form, "zz");
    press(cx, &o, "escape");
    assert_eq!(label(cx, &o, "inspector-title").as_deref(), Some("Row 2"));
    assert!(!present(cx, o.win, "inspector-held"));
    assert_eq!((inspected(cx, &o), staged(cx, &o)), (None, 0));
    assert_eq!(label(cx, &o, "notice"), None, "Escape was the user's own");
}

#[gpui_kit::test]
fn corrected_text_stages_on_its_own_row_and_the_inspector_catches_up(cx: &mut TestAppContext) {
    let (o, form) = held(cx);
    retype(cx, &o, &form, "\\x0a");
    press(cx, &o, "enter");
    let cell = (o.model(cx)).read_with(cx, |m, _| m.edits().cell(0, 2).cloned());
    assert_eq!(cell, Some(EditValue::Bytes(vec![10])));
    assert_eq!(staged(cx, &o), 1);
    assert_eq!(label(cx, &o, "inspector-title").as_deref(), Some("Row 2"));
    assert!(!present(cx, o.win, "inspector-held"));
}

// The pane notifies for its own reasons, such as rows arriving, while the user still types.
#[gpui_kit::test]
fn a_correction_is_not_staged_halfway(cx: &mut TestAppContext) {
    let (o, form) = held(cx);
    retype(cx, &o, &form, "\\x0a");
    pane(cx, &o).update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(inspected(cx, &o), Some((2, "\\x0a".to_owned())));
    assert_eq!(staged(cx, &o), 0);
}

#[gpui_kit::test]
fn next_row_waits_in_the_record_view_and_gives_the_field_the_keys(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_field(cx, &o, 2, "zz");
    let pane = pane(cx, &o);
    let form = pane.read_with(cx, |p, _| p.record_form().clone());
    let at = |cx: &mut TestAppContext| -> TableSelection {
        pane.read_with(cx, |p, cx| p.table().read(cx).selection())
    };
    let before = at(cx);
    click_id(cx, o.win, "record-next");
    assert_eq!(field(cx, &o), zz());
    assert_eq!(
        label(cx, &o, "record-position").as_deref(),
        Some("Row 1 of 2")
    );
    assert_eq!(at(cx), before, "the grid's row stays too");
    assert!(has_keys(cx, &o, &form), "the field has the keys");
    let steps = cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.step_record(1, w, cx))
    });
    assert!(!steps.unwrap());
}

#[gpui_kit::test]
fn duplicate_waits_for_text_that_cannot_be_staged(cx: &mut TestAppContext) {
    let (o, form) = held(cx);
    click_id(cx, o.win, "inspector-duplicate");
    let inserted = (o.model(cx)).read_with(cx, |m, _| m.edits().inserted());
    assert_eq!(inserted, 0);
    assert_eq!(inspected(cx, &o), zz());
    assert!(has_keys(cx, &o, &form), "the field has the keys");
}

#[gpui_kit::test]
fn duplicate_copies_the_text_of_the_open_field(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let form = inspector_form(cx, &o);
    retype(cx, &o, &form, "\\x0a");
    click_id(cx, o.win, "inspector-duplicate");
    let (cell, copy) = (o.model(cx)).read_with(cx, |m, _| {
        let e = m.edits();
        (e.cell(0, 2).cloned(), e.new_cell(0, 2).cloned())
    });
    let bytes = Some(EditValue::Bytes(vec![10]));
    assert_eq!((cell, copy), (bytes.clone(), bytes));
    assert_eq!(label(cx, &o, "notice"), None, "nothing was dropped");
}

#[gpui_kit::test]
fn an_inserted_row_says_that_it_drops_the_text(cx: &mut TestAppContext) {
    let (o, _) = held(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.add_row(cx)).is_some());
    cx.run_until_parked();
    assert_eq!(inspected(cx, &o), None);
    assert_eq!(label(cx, &o, "notice").as_deref(), Some(DROPPED));
}

#[gpui_kit::test]
fn a_field_opened_but_not_typed_in_goes_without_a_word(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let form = inspector_form(cx, &o);
    retype(cx, &o, &form, "\\x01");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.add_row(cx)).is_some());
    cx.run_until_parked();
    assert_eq!(inspected(cx, &o), None);
    assert_eq!(label(cx, &o, "notice"), None);
}

#[gpui_kit::test]
fn loading_more_rows_leaves_the_text_where_it_is(cx: &mut TestAppContext) {
    let big = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic BLOB); \
               WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
               INSERT INTO t SELECT x, 'v', x'00' FROM r;";
    let o = launched(cx, big, "");
    o.open_relation(cx, "t", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the first rows", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_in_inspector(cx, &o);
    click_id(cx, o.win, "cell-1-0");
    let rows = m.read_with(cx, |m, _| m.results()[0].store.rows());
    click_id(cx, o.win, "fetch-next");
    wait_real(cx, "more rows", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.rows() > rows)
    });
    cx.run_until_parked();
    assert_eq!(inspected(cx, &o), zz());
    assert_eq!(label(cx, &o, "inspector-held").as_deref(), Some(HELD));
    assert_eq!(label(cx, &o, "notice"), None);
}

#[gpui_kit::test]
fn a_run_says_that_it_drops_the_text(cx: &mut TestAppContext) {
    let (o, _) = held(cx);
    let m = o.model(cx);
    let run = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| m.run(T_SQL.into(), cx));
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| m.run_id() != run && !m.running())
    });
    cx.run_until_parked();
    assert_eq!(inspected(cx, &o), None);
    assert_eq!(label(cx, &o, "notice").as_deref(), Some(DROPPED));
}
