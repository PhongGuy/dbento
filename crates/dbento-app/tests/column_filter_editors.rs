//! An open cell editor or record field and a filter over the loaded rows. A filter needs a result
//! that is no browsed table and an editor needs one that is, so they meet only where the SQL is
//! edited under an open editor. Whatever moves the rows then, no text lands on another one.
use crate::open_editors::{
    DROPPED, T_SQL, clicked, field, inspected, inspector_form, staged, type_in_field,
    type_in_inspector,
};
use crate::support::filter::{FIELD, pane, selection};
use crate::support::loaded_filter::{narrow, rest, shown};
use crate::support::{Opened, click_id, exec, label_of, opened, present, wait_real};
use dbento_app::results_pane::ResultsPane;
use dbento_core::{EditValue, RelationRef};
use gpui_kit::component::table::TableSelection;
use gpui_kit::{AppContext as _, Context, Focusable as _, TestAppContext, Window};

fn on_pane<R>(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut ResultsPane, &mut Window, &mut Context<ResultsPane>) -> R,
) -> R {
    let pane = pane(cx, o);
    let done = cx
        .update_window(o.win, |_, w, cx| pane.update(cx, |p, cx| f(p, w, cx)))
        .unwrap();
    cx.run_until_parked();
    done
}
/// Opens the cell editor on table row `row`, column `name`, and types over it.
fn type_in_cell(cx: &mut TestAppContext, o: &Opened, row: usize) {
    let opens = on_pane(cx, o, |p, w, cx| p.begin_edit(row, 2, w, cx));
    assert!(opens, "the cell editor opens");
    cx.simulate_input(o.win, "typed");
    let at = Some((row as u64, 1));
    assert_eq!(editing(cx, o), at, "on the row asked for");
}
fn editing(cx: &mut TestAppContext, o: &Opened) -> Option<(u64, usize)> {
    pane(cx, o).read_with(cx, |p, _| p.editing())
}
/// Ends the browse as an edit of its SQL does. The rows stay, with fields that filter them.
fn edit_sql(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    let ended = m.update(cx, |m, cx| m.request_clear_browse(cx));
    assert!(ended, "nothing staged stands in the way");
    cx.run_until_parked();
    let (browses, takes) = m.read_with(cx, |m, _| (m.browse_result(), m.can_filter_columns(0)));
    assert_eq!((browses, takes), (false, true), "its loaded rows filter");
}
/// Clears the filter and browses the table again, which runs it anew: its rows take edits.
fn browse_again(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        m.clear_loaded_filters(0, cx);
        m.load_target(RelationRef::new("main", "t"), cx);
    });
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
}
/// The first column of the row the inspector shows.
fn inspected_id(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, ("inspector-value", 0usize))
}
/// The three ways the shown rows change under a filter: by one, by another, by none.
fn move_rows(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    // The first row, `b`, is hidden, so row 2 takes its place.
    narrow(cx, &m, 0, 1, "=a");
    assert_eq!(shown(cx, o), 1, "row 2 alone");
    narrow(cx, &m, 0, 1, "=b");
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    cx.run_until_parked();
    assert_eq!(shown(cx, o), 2, "every row again");
}

#[gpui_kit::test]
fn a_filter_that_lands_closes_the_cell_editor_and_stages_nothing(cx: &mut TestAppContext) {
    for row in [0, 1] {
        let o = clicked(cx, "");
        type_in_cell(cx, &o, row);
        edit_sql(cx, &o);
        let m = o.model(cx);
        // Only typed so far, the filter moved no row yet.
        m.update(cx, |m, cx| assert!(m.type_loaded(0, 1, "=a", cx)));
        cx.run_until_parked();
        assert_eq!(editing(cx, &o), Some((row as u64, 1)), "row {row}, typed");
        rest(cx);
        assert_eq!((shown(cx, &o), editing(cx, &o)), (1, None), "row {row}");
        assert!(!present(cx, o.win, "cell-editor"), "row {row}");
        assert!(!present(cx, o.win, "cell-editor-away"), "row {row}");
        cx.simulate_keystrokes(o.win, "enter");
        browse_again(cx, &o);
        assert_eq!((staged(cx, &o), editing(cx, &o)), (0, None), "row {row}");
    }
}

/// The editor out of view is drawn in the header, where the filter row draws its own field.
#[gpui_kit::test]
fn an_editor_out_of_view_goes_with_the_filter_that_lands(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    exec(
        &o.fx,
        "WITH RECURSIVE r(x) AS (SELECT 3 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
         INSERT INTO t(id, name) SELECT x, 'a' FROM r;",
    );
    // The reload shows the new rows.
    let m = o.model(cx);
    m.update(cx, |m, cx| m.run(T_SQL.into(), cx));
    wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| {
            m.browse_result() && !m.running() && m.results()[0].store.rows() == 300
        })
    });
    cx.run_until_parked();
    type_in_cell(cx, &o, 0);
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.scroll_to_row(250, cx));
    crate::support::resize(cx, &o, 1_280.);
    assert!(present(cx, o.win, "cell-editor-away"), "out of view");
    edit_sql(cx, &o);
    assert!(present(cx, o.win, "cell-editor-away"), "the rows stand");
    // Both inputs live in the header now; the keys are the filter field's.
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "=a");
    let text = pane(cx, &o).read_with(cx, |p, cx| p.cell_editor().read(cx).value().to_string());
    assert_eq!(text, "typed", "the editor took none of it");
    rest(cx);
    assert_eq!((shown(cx, &o), editing(cx, &o)), (299, None));
    assert!(!present(cx, o.win, "cell-editor-away"));
    let focused = cx
        .update_window(o.win, |_, w, cx| {
            let input = pane_input(&o, cx);
            input.read(cx).focus_handle(cx).is_focused(w)
        })
        .unwrap();
    assert!(focused, "the filter field keeps the keys");
    assert_eq!(staged(cx, &o), 0);
}
fn pane_input(
    o: &Opened,
    cx: &gpui_kit::App,
) -> gpui_kit::Entity<gpui_kit::component::input::InputState> {
    let tab = o.shell.read(cx).tab().unwrap().read(cx);
    tab.results_pane().read(cx).column_filter_input().clone()
}

/// "zz" is no text for `pic`, so it holds the inspector on its row while the grid moves on.
#[gpui_kit::test]
fn a_held_inspector_lets_go_when_the_filter_lands(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    click_id(cx, o.win, "cell-1-0");
    edit_sql(cx, &o);
    let m = o.model(cx);
    m.update(cx, |m, cx| assert!(m.type_loaded(0, 1, "=a", cx)));
    cx.run_until_parked();
    assert_eq!(
        inspected(cx, &o),
        Some((2, "zz".into())),
        "typed, not applied"
    );
    assert_eq!(
        inspected_id(cx, &o).as_deref(),
        Some("1"),
        "still its own row"
    );
    rest(cx);
    assert_eq!(inspected(cx, &o), None);
    assert_eq!(label_of(cx, o.win, "notice").as_deref(), Some(DROPPED));
    assert!(!present(cx, o.win, "inspector-held"));
    move_rows(cx, &o);
    browse_again(cx, &o);
    assert_eq!((staged(cx, &o), inspected(cx, &o)), (0, None));
}

/// Text that parses would be staged by any other move off its row, so it matters most here.
#[gpui_kit::test]
fn text_that_could_be_staged_never_lands_on_the_row_that_moves_in(cx: &mut TestAppContext) {
    for record in [false, true] {
        let o = clicked(cx, "");
        if record {
            type_in_field(cx, &o, 1, "typed");
        } else {
            type_in_inspector(cx, &o);
            let form = inspector_form(cx, &o);
            let editor = form.read_with(cx, |f, _| f.editor().clone());
            cx.update_window(o.win, |_, w, cx| {
                editor.update(cx, |e, cx| e.set_value("\\x0a", w, cx))
            })
            .unwrap();
        }
        edit_sql(cx, &o);
        move_rows(cx, &o);
        let open = if record {
            field(cx, &o)
        } else {
            inspected(cx, &o)
        };
        assert_eq!(open, None, "record {record}");
        browse_again(cx, &o);
        cx.simulate_keystrokes(o.win, "enter");
        assert_eq!(staged(cx, &o), 0, "record {record}");
    }
}

/// The inspector follows another tab while the filter lands in the one its text belongs to.
#[gpui_kit::test]
fn a_form_kept_for_another_tab_lets_go_of_rows_that_moved(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let m = o.model(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| s.new_tab(w, cx)))
        .unwrap();
    cx.run_until_parked();
    assert_ne!(o.model(cx).entity_id(), m.entity_id(), "another tab");
    m.update(cx, |m, cx| assert!(m.request_clear_browse(cx)));
    narrow(cx, &m, 0, 1, "=a");
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.activate(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(o.model(cx).entity_id(), m.entity_id(), "back");
    assert_eq!(inspected(cx, &o), None);
    // The filter left no row selected; the next one picked is the one that moved in.
    assert!(present(cx, o.win, "inspector-empty"));
    click_id(cx, o.win, "cell-0-0");
    assert_eq!(inspected_id(cx, &o).as_deref(), Some("2"));
    assert_eq!((staged(cx, &o), inspected(cx, &o)), (0, None));
}

#[gpui_kit::test]
fn a_filtered_result_opens_no_editor(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    edit_sql(cx, &o);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "=a");
    assert!(!on_pane(cx, &o, |p, w, cx| p.begin_edit(0, 2, w, cx)));
    let form = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
    let opens = cx.update_window(o.win, |_, w, cx| {
        form.update(cx, |f, cx| f.begin_edit(1, w, cx))
    });
    assert!(!opens.unwrap(), "nor the record view");
}

/// Edits belong to result 0 of a browse. Another result filters beside it and takes none.
#[gpui_kit::test]
fn a_filter_on_a_later_result_opens_no_editor_there(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS a; SELECT 1 AS a UNION SELECT 2;");
    o.idle(cx);
    let m = o.model(cx);
    assert_eq!(m.read_with(cx, |m, _| m.results().len()), 2);
    narrow(cx, &m, 1, 0, "=2");
    let rows = m.read_with(cx, |m, _| {
        [0, 1].map(|ix: usize| m.results()[ix].store.shown())
    });
    assert_eq!(rows, [1, 1], "the first result keeps its rows");
    for stmt in [0, 1] {
        let form = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
        let opens = cx.update_window(o.win, |_, w, cx| {
            form.update(cx, |f, cx| {
                f.show(stmt, 0, w, cx);
                f.begin_edit(0, w, cx)
            })
        });
        assert!(!opens.unwrap(), "result {stmt}");
    }
    assert!(!on_pane(cx, &o, |p, w, cx| p.begin_edit(0, 1, w, cx)));
}

/// Down in a browsed table's field marks a cell, which closes an editor open on another one.
#[gpui_kit::test]
fn down_from_a_field_stages_the_open_editor_on_its_own_row(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_cell(cx, &o, 1);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_keystrokes(o.win, "down");
    cx.run_until_parked();
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 1));
    assert_eq!(editing(cx, &o), None);
    let cells = o
        .model(cx)
        .read_with(cx, |m, _| [0, 1].map(|row| m.edits().cell(row, 1).cloned()));
    assert_eq!(cells, [None, Some(EditValue::Text("typed".into()))]);
}
