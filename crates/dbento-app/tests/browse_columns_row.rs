//! The filter row over a browsed table: typing asks nothing, Enter asks the database.
use crate::support::filter::{
    FIELD, browsed, conditions, grid_focused, landed, open_field, pane, typed,
};
use crate::support::{Opened, click_id, exec, label_of, present, wait_real};
use dbento_app::results_pane::ResultView;
use dbento_app::settings_store;
use dbento_core::{Browse, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};

/// Ends only when it is stopped.
const ENDLESS: &str = "(WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
                       SELECT count(*) FROM r) > 0";

/// Types `text` in the WHERE bar, over what it holds, without running it.
fn type_where(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let input = pane(cx, o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| {
            s.set_value("", w, cx);
            s.focus(w, cx);
        });
        w.input(text, cx);
    })
    .unwrap();
}
fn where_text(cx: &mut TestAppContext, o: &Opened) -> String {
    pane(cx, o).read_with(cx, |p, cx| p.filter_input().read(cx).value().to_string())
}
/// Typing reaches the WHERE bar, so the focus is on something drawn.
fn where_bar_takes_the_keys(cx: &mut TestAppContext, o: &Opened) {
    assert!(present(cx, o.win, "browse-filter-input"), "the bar shows");
    let before = where_text(cx, o);
    cx.simulate_input(o.win, "~");
    assert_eq!(
        where_text(cx, o),
        format!("{before}~"),
        "typing lands in it"
    );
}
/// Whether the open field has the focus.
fn field_focused(cx: &mut TestAppContext, o: &Opened) -> bool {
    let input = pane(cx, o).read_with(cx, |p, _| p.column_filter_input().clone());
    cx.update_window(o.win, |_, w, cx| input.focus_handle(cx).is_focused(w))
        .unwrap()
}
fn run_id(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.model(cx).read_with(cx, |m, _| m.run_id())
}
/// Runs the table unfiltered with the focus on the grid, where a remembered field would open.
fn a_later_run_opens_no_field(cx: &mut TestAppContext, o: &Opened, rows: u64) {
    let (table, model) = (
        pane(cx, o).read_with(cx, |p, _| p.table().clone()),
        o.model(cx),
    );
    cx.update_window(o.win, |_, w, cx| {
        table.focus_handle(cx).focus(w, cx);
        model.update(cx, |m, cx| {
            assert!(m.apply_filter("", cx), "nothing is staged any more");
        });
    })
    .unwrap();
    landed(cx, o, rows);
    assert_eq!(open_field(cx, o), None, "the run was not its own");
}
/// Presses Enter with `WHERE` text the server refuses or never ends, from the name field.
fn enter_from_name(cx: &mut TestAppContext, o: &Opened, filter: &str) {
    type_where(cx, o, filter);
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "enter");
}

#[gpui_kit::test]
fn enter_filters_in_the_database_and_returns_to_the_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let run = o.model(cx).read_with(cx, |m, _| m.run_id());
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.run_until_parked();
    assert_eq!(
        o.model(cx).read_with(cx, |m, _| m.run_id()),
        run,
        "typing asks nothing"
    );
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 2);
    assert_eq!(conditions(cx, &o), ["name ann"]);
    assert_eq!(
        (open_field(cx, &o), typed(cx, &o).as_str()),
        (Some(1), "ann")
    );
    cx.simulate_input(o.win, "a");
    assert_eq!(typed(cx, &o), "anna", "the caret is at the end");
    // Escape puts the applied text back, and once more leaves the field.
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(
        (open_field(cx, &o), typed(cx, &o).as_str()),
        (Some(1), "ann")
    );
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(open_field(cx, &o), None);
}

#[gpui_kit::test]
fn a_bad_value_shows_its_reason_and_enter_goes_to_its_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 2usize));
    cx.simulate_input(o.win, "abc");
    cx.simulate_keystrokes(o.win, "shift-tab");
    cx.simulate_input(o.win, "ann");
    let run = o.model(cx).read_with(cx, |m, _| m.run_id());
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.run_id()), run);
    assert_eq!(
        (open_field(cx, &o), typed(cx, &o).as_str()),
        (Some(2), "abc")
    );
    assert_eq!(
        label_of(cx, o.win, (FIELD, 2usize)).as_deref(),
        Some("Filter n: abc, this column holds numbers")
    );
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name: ann"),
        "what was typed elsewhere stays"
    );
}

#[gpui_kit::test]
fn the_where_bar_applies_the_fields_too(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    let input = pane(cx, &o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.input("id > 1", cx);
    })
    .unwrap();
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 1);
    assert_eq!(conditions(cx, &o), ["name ann"]);
    assert_eq!(open_field(cx, &o), None, "the focus was in the WHERE bar");
}

#[gpui_kit::test]
fn a_row_address_has_no_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "loose");
    assert!(present(cx, o.win, ("result-col", 0usize)), "rowid is shown");
    assert!(!present(cx, o.win, (FIELD, 0usize)));
    click_id(cx, o.win, "cell-0-0");
    cx.simulate_keystrokes(o.win, "secondary-f");
    assert_eq!(open_field(cx, &o), Some(1), "the first column with a field");
    cx.simulate_keystrokes(o.win, "shift-tab");
    assert_eq!(open_field(cx, &o), Some(1));
}

#[gpui_kit::test]
fn a_focus_moved_during_the_run_stays_where_it_is(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    let editor = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    // In one update, so the rows cannot land in between.
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.run_filters(w, cx));
        editor.update(cx, |e, cx| e.focus(w, cx));
    })
    .unwrap();
    landed(cx, &o, 2);
    assert_eq!(open_field(cx, &o), None);
}

#[gpui_kit::test]
fn keeping_the_edits_puts_the_open_field_back(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "bob");
    cx.simulate_keystrokes(o.win, "enter");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-keep");
    wait_real(cx, "the answer", |cx| {
        model.read_with(cx, |m, _| m.discard_question().is_none())
    });
    cx.run_until_parked();
    assert_eq!(typed(cx, &o), "");
    assert_eq!(model.read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn a_run_that_fails_never_opens_the_field_later(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let run = model.read_with(cx, |m, _| m.run_id());
    let input = pane(cx, &o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.input("nosuch = 1", cx);
    })
    .unwrap();
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "enter");
    wait_real(cx, "the refused run", |cx| {
        model.read_with(cx, |m, _| {
            m.run_id() > run && !m.running() && !m.browse_result()
        })
    });
    cx.run_until_parked();
    assert!(model.update(cx, |m, cx| m.apply_filter("", cx)));
    landed(cx, &o, 2);
    assert_eq!(open_field(cx, &o), None);
}

#[gpui_kit::test]
fn discarding_the_edits_returns_to_the_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "bob");
    cx.simulate_keystrokes(o.win, "enter");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-edits");
    landed(cx, &o, 1);
    assert_eq!(
        (open_field(cx, &o), typed(cx, &o).as_str()),
        (Some(1), "bob")
    );
}

#[gpui_kit::test]
fn a_bad_value_in_a_hidden_column_is_told_under_the_where_bar(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    click_id(cx, o.win, (FIELD, 2usize));
    cx.simulate_input(o.win, "abc");
    cx.run_until_parked();
    assert!(model.update(cx, |m, cx| m.hide_column(0, 2, cx)));
    cx.run_until_parked();
    let run = model.read_with(cx, |m, _| m.run_id());
    let input = pane(cx, &o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| s.focus(w, cx));
        w.press("enter", cx);
    })
    .unwrap();
    assert_eq!(
        label_of(cx, o.win, "browse-filter-error").as_deref(),
        Some("the filter on n: this column holds numbers (typed: abc)")
    );
    assert_eq!(model.read_with(cx, |m, _| m.run_id()), run, "nothing ran");
}

#[gpui_kit::test]
fn a_bad_value_that_shows_nowhere_is_told_under_the_where_bar(cx: &mut TestAppContext) {
    // The setting stays off for the rest of the test, so its turn is the last.
    for record in [true, false] {
        let o = browsed(cx, "t");
        click_id(cx, o.win, (FIELD, 2usize));
        cx.simulate_input(o.win, "abc");
        if record {
            let pane = pane(cx, &o);
            cx.update_window(o.win, |_, w, cx| {
                pane.update(cx, |p, cx| p.set_view(ResultView::Record, w, cx));
            })
            .unwrap();
        } else {
            let store = cx.update(|cx| settings_store::store(cx)).unwrap();
            store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = false));
        }
        cx.run_until_parked();
        let run = run_id(cx, &o);
        type_where(cx, &o, "id > 1");
        cx.simulate_keystrokes(o.win, "enter");
        assert_eq!(
            label_of(cx, o.win, "browse-filter-error").as_deref(),
            Some("the filter on n: this column holds numbers (typed: abc)")
        );
        let model = o.model(cx);
        model.read_with(cx, |m, _| {
            assert_eq!(m.run_id(), run, "nothing ran");
            assert_eq!(m.results()[0].store.rows(), 3, "the rows stay");
            assert_eq!(m.removable_misfits(), 0, "the tab is not held");
            assert_eq!(m.column_field("n").0, "abc", "the typed text stays");
        });
        assert_eq!(where_text(cx, &o), "id > 1");
    }
}

#[gpui_kit::test]
fn a_reason_shown_in_its_field_replaces_the_one_under_the_where_bar(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    click_id(cx, o.win, (FIELD, 2usize));
    cx.simulate_input(o.win, "abc");
    model.update(cx, |m, cx| m.refuse_draft(cx));
    assert!(present(cx, o.win, "browse-filter-error"));
    cx.simulate_keystrokes(o.win, "enter");
    assert!(!present(cx, o.win, "browse-filter-error"));
    assert_eq!(
        (open_field(cx, &o), typed(cx, &o).as_str()),
        (Some(2), "abc")
    );
    assert!(field_focused(cx, &o));
}

#[gpui_kit::test]
fn a_filter_that_finds_nothing_returns_to_the_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "zzz");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 0);
    assert_eq!(open_field(cx, &o), Some(1));
    assert!(present(cx, o.win, (FIELD, 1usize)));
    cx.simulate_input(o.win, "z");
    assert_eq!(typed(cx, &o), "zzzz");
}

#[gpui_kit::test]
fn a_server_error_leaves_the_keys_in_the_where_bar(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    enter_from_name(cx, &o, "nosuch = 1");
    wait_real(cx, "the error", |cx| present(cx, o.win, "result-error"));
    assert_eq!(open_field(cx, &o), None);
    assert_eq!(conditions(cx, &o), ["name ann"], "kept to be corrected");
    assert_eq!(where_text(cx, &o), "nosuch = 1");
    where_bar_takes_the_keys(cx, &o);
    type_where(cx, &o, "id > 0");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 2);
    assert!(model.read_with(cx, |m, _| m.filter_error().is_none()));
}

#[gpui_kit::test]
fn a_running_filter_is_cancelled_by_key_and_leaves_the_keys_in_the_where_bar(
    cx: &mut TestAppContext,
) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let run = run_id(cx, &o);
    enter_from_name(cx, &o, ENDLESS);
    wait_real(cx, "the run", |cx| {
        model.read_with(cx, |m, _| m.run_id() > run && m.running())
    });
    cx.simulate_keystrokes(o.win, "secondary-.");
    wait_real(cx, "the stop", |cx| {
        model.read_with(cx, |m, _| !m.running())
    });
    assert_eq!(open_field(cx, &o), None);
    where_bar_takes_the_keys(cx, &o);
    a_later_run_opens_no_field(cx, &o, 2);
}

#[gpui_kit::test]
fn a_tab_held_by_the_enter_leaves_the_keys_in_the_where_bar(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    exec(&o.fx, "ALTER TABLE t DROP COLUMN n");
    click_id(cx, o.win, (FIELD, 2usize));
    cx.simulate_input(o.win, "5");
    // The table is read again as Enter is pressed, and comes back without the column.
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        model.update(cx, |m, cx| {
            m.load_target_browse(RelationRef::new("main", "t"), Browse::default(), cx);
        });
        pane.update(cx, |p, cx| p.run_filters(w, cx));
    })
    .unwrap();
    wait_real(cx, "the hold", |cx| {
        model.read_with(cx, |m, _| m.deferred_target().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "browse-filter-error").as_deref(),
        Some("no column n to filter (typed: 5)")
    );
    assert_eq!(open_field(cx, &o), None);
    where_bar_takes_the_keys(cx, &o);
}

#[gpui_kit::test]
fn a_question_that_goes_away_opens_no_field_later(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "bob");
    cx.simulate_keystrokes(o.win, "enter");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    model.update(cx, |m, cx| {
        m.undo(cx);
        assert!(m.apply_filter("id > 1", cx), "nothing is staged any more");
    });
    landed(cx, &o, 2);
    assert!(!present(cx, o.win, "confirm-dialog"));
    assert_eq!(open_field(cx, &o), None);
}

#[gpui_kit::test]
fn a_run_given_up_at_its_values_opens_no_field_later(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    enter_from_name(cx, &o, "id = ?");
    wait_real(cx, "the prompt", |cx| {
        model.read_with(cx, |m, _| m.params_ask().is_some())
    });
    model.update(cx, |m, cx| m.answer_params(None, cx));
    cx.run_until_parked();
    a_later_run_opens_no_field(cx, &o, 2);
}

#[gpui_kit::test]
fn keeping_the_edits_leaves_the_keys_in_the_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "bob");
    cx.simulate_keystrokes(o.win, "enter");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    click_id(cx, o.win, "discard-keep");
    wait_real(cx, "the answer", |cx| {
        model.read_with(cx, |m, _| m.discard_question().is_none())
    });
    assert!(!present(cx, o.win, "confirm-dialog"));
    assert_eq!(open_field(cx, &o), Some(1));
    cx.simulate_input(o.win, "o");
    assert_eq!(typed(cx, &o), "o");
    model.update(cx, |m, cx| m.undo(cx));
    a_later_run_opens_no_field(cx, &o, 3);
}

// Ctrl+Enter is the tab's Run in every input: it runs the editor's text and no typed filter.
#[gpui_kit::test]
fn the_run_key_in_the_where_bar_runs_the_editor(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let run = run_id(cx, &o);
    type_where(cx, &o, "id > 1");
    cx.simulate_keystrokes(o.win, "secondary-enter");
    wait_real(cx, "the run", |cx| run_id(cx, &o) > run);
    landed(cx, &o, 3);
    let filter = |m: &dbento_app::tab_model::TabModel| m.browse().unwrap().browse().filter.clone();
    assert_eq!(o.model(cx).read_with(cx, |m, _| filter(m)), None);
    assert_eq!(where_text(cx, &o), "id > 1", "still only typed");
}

#[gpui_kit::test]
fn the_run_key_in_a_field_runs_the_editor(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let run = run_id(cx, &o);
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "secondary-enter");
    wait_real(cx, "the run", |cx| run_id(cx, &o) > run);
    landed(cx, &o, 3);
    let none: [&str; 0] = [];
    assert_eq!(conditions(cx, &o), none, "the typed text is not applied");
    let model = o.model(cx);
    assert_eq!(
        model.read_with(cx, |m, _| m.column_field("name").0.to_owned()),
        "ann",
        "still only typed"
    );
    assert!(grid_focused(cx, &o), "the keys are on something drawn");
}

#[gpui_kit::test]
fn the_grid_gives_its_focus_to_the_where_bar_only_when_no_rows_come(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    click_id(cx, o.win, "cell-0-1");
    assert!(model.update(cx, |m, cx| m.apply_filter("id > 1", cx)));
    landed(cx, &o, 2);
    assert!(grid_focused(cx, &o));
    assert!(model.update(cx, |m, cx| m.apply_filter("nosuch = 1", cx)));
    wait_real(cx, "the error", |cx| present(cx, o.win, "result-error"));
    where_bar_takes_the_keys(cx, &o);
}
