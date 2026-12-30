//! The filter row over a browsed table: typing asks nothing, Enter asks the database.
use crate::support::filter::enter_on;
use crate::support::filter::{
    FIELD, browsed, conditions, grid_focused, landed, open_field, pane, reason, type_where, typed,
    where_text,
};
use crate::support::{Opened, click_id, exec, label_of, opened, present, wait_real};
use dbento_app::palette::Mode;
use dbento_app::results_pane::ResultView;
use dbento_app::settings_store;
use dbento_app::tab_model::TabModel;
use dbento_core::{Browse, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};

/// Ends only when it is stopped.
const ENDLESS: &str = "(WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
                       SELECT count(*) FROM r) > 0";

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
        Some("Filter name: ann, not applied yet"),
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
fn a_refused_enter_tells_its_reason_in_words_until_it_is_corrected(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let on_n = "the filter on n: this column holds numbers (typed: abc)";
    click_id(cx, o.win, (FIELD, 2usize));
    for way in ["escape", "backspace"] {
        cx.simulate_input(o.win, "abc");
        assert_eq!(reason(cx, &o), None, "nothing is refused while typing");
        cx.simulate_keystrokes(o.win, "enter");
        assert_eq!(reason(cx, &o).as_deref(), Some(on_n), "{way}");
        assert_eq!(
            (open_field(cx, &o), typed(cx, &o).as_str()),
            (Some(2), "abc")
        );
        assert!(field_focused(cx, &o));
        if way == "escape" {
            cx.simulate_keystrokes(o.win, "escape");
        } else {
            cx.simulate_keystrokes(o.win, "backspace backspace backspace");
            cx.simulate_input(o.win, "5");
        }
        assert_eq!(reason(cx, &o), None, "{way} takes the reason away");
    }
}

// The focus is on nothing drawn once the chip is gone, so the grid must take it.
#[gpui_kit::test]
fn a_field_left_open_does_not_keep_the_grid_from_its_keys(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        let table = pane.read(cx).table().clone();
        table.focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    assert_eq!(open_field(cx, &o), Some(1), "open, without the focus");
    let model = o.model(cx);
    model.update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        assert!(m.apply_filters("", cx));
    });
    landed(cx, &o, 2);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, (FIELD, 0usize));
    enter_on(cx, &o, "column-filters-clear");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    cx.simulate_keystrokes(o.win, "escape");
    cx.run_until_parked();
    assert!(grid_focused(cx, &o));
}

#[gpui_kit::test]
fn a_tab_that_is_not_shown_takes_no_focus_when_its_rows_come(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let (first, hidden) = (o.model(cx), pane(cx, &o));
    o.open_relation(cx, "loose", dbento_core::RelationKind::Table);
    landed(cx, &o, 1);
    let shell = o.shell.clone();
    let show = |cx: &mut TestAppContext, ix| {
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.activate(ix, w, cx))
        })
        .unwrap();
    };
    show(cx, 0);
    enter_from_name(cx, &o, SLOW);
    show(cx, 1);
    cx.update_window(o.win, |_, w, cx| w.blur(cx)).unwrap();
    assert!(first.read_with(cx, |m, _| m.running()), "still on its way");
    wait_real(cx, "the hidden run", |cx| {
        first.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
    let (input, table, open) = hidden.read_with(cx, |p, cx| {
        let open = p.open_filter_column(cx);
        (p.column_filter_input().clone(), p.table().clone(), open)
    });
    assert_eq!(open, None, "no field opens where nobody sees it");
    cx.update_window(o.win, |_, w, cx| {
        assert!(!input.focus_handle(cx).is_focused(w));
        assert!(!table.focus_handle(cx).is_focused(w));
    })
    .unwrap();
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
    // The typed text was never applied, so the run without it finds every row.
    a_later_run_opens_no_field(cx, &o, 3);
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

/// Runs for a second or so before it answers.
const SLOW: &str = "(WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                    WHERE x < 4000000) SELECT count(*) FROM r) > 0";

/// Opens the palette in the active window, since an inactive one is told of no focus.
fn open_palette(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        w.activate_window();
        shell.update(cx, |s, cx| s.open_palette(Mode::All, w, cx));
    })
    .unwrap();
}
/// Opens the palette over the run on its way, and closes it once the rows are in.
fn palette_over_the_run(cx: &mut TestAppContext, o: &Opened) {
    let model = o.model(cx);
    open_palette(cx, o);
    let waits = model.read_with(cx, |m, _| m.running() && m.results().is_empty());
    assert!(waits, "the palette opens before the rows");
    wait_real(cx, "the rows", |cx| {
        model.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.rows() == 3)
        })
    });
    cx.simulate_keystrokes(o.win, "escape");
    wait_real(cx, "the close", |cx| !present(cx, o.win, "palette"));
}

#[gpui_kit::test]
fn a_palette_closed_after_the_rows_landed_gives_the_grid_its_keys(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, "cell-0-1");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.apply_filter(SLOW, cx)));
    palette_over_the_run(cx, &o);
    assert!(grid_focused(cx, &o));
}

#[gpui_kit::test]
fn a_palette_over_a_query_gives_the_grid_its_keys(cx: &mut TestAppContext) {
    let o = opened(cx, crate::support::filter::T, "", 0);
    o.run(cx, "SELECT id FROM t");
    o.idle(cx);
    click_id(cx, o.win, "cell-0-0");
    assert!(grid_focused(cx, &o));
    let model = o.model(cx);
    let sql = format!("SELECT id FROM t WHERE {SLOW}");
    assert!(model.update(cx, |m, cx| m.request_run(sql, cx)));
    palette_over_the_run(cx, &o);
    assert!(grid_focused(cx, &o));
}

#[gpui_kit::test]
fn a_palette_closed_after_a_run_failed_gives_the_where_bar_its_keys(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    click_id(cx, o.win, "cell-0-1");
    open_palette(cx, &o);
    assert!(present(cx, o.win, "palette"), "over the grid");
    assert!(model.update(cx, |m, cx| m.apply_filter("nosuch = 1", cx)));
    wait_real(cx, "the error", |cx| present(cx, o.win, "result-error"));
    cx.simulate_keystrokes(o.win, "escape");
    wait_real(cx, "the close", |cx| !present(cx, o.win, "palette"));
    where_bar_takes_the_keys(cx, &o);
}

#[gpui_kit::test]
fn the_focus_has_a_name_while_the_run_has_no_grid(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let run = run_id(cx, &o);
    enter_from_name(cx, &o, ENDLESS);
    wait_real(cx, "the run", |cx| {
        model.read_with(cx, |m, _| m.run_id() > run && m.running())
    });
    assert_eq!(
        label_of(cx, o.win, "results-focus").as_deref(),
        Some("Results")
    );
    let focused = cx
        .update_window(o.win, |_, w, _| w.find("results-focus").focused())
        .unwrap();
    assert_eq!(focused, Some(true));
    cx.simulate_keystrokes(o.win, "secondary-.");
    wait_real(cx, "the stop", |cx| {
        model.read_with(cx, |m, _| !m.running())
    });
}

#[gpui_kit::test]
fn a_newer_run_opens_no_field_for_the_one_it_replaced(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let run = run_id(cx, &o);
    enter_from_name(cx, &o, ENDLESS);
    wait_real(cx, "the run", |cx| {
        model.read_with(cx, |m, _| m.run_id() > run && m.running())
    });
    assert!(model.update(cx, |m, cx| m.apply_filter("", cx)));
    landed(cx, &o, 2);
    assert_eq!(open_field(cx, &o), None);
    assert!(grid_focused(cx, &o), "the focus was free to return");
}

#[gpui_kit::test]
fn a_hop_before_the_run_opens_no_field_on_the_other_table(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    exec(
        &o.fx,
        "CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO u VALUES (1, 'x')",
    );
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    let load = |m: &mut TabModel, name: &str, cx: &mut gpui_kit::Context<TabModel>| {
        m.load_target_browse(RelationRef::new("main", name), Browse::default(), cx);
    };
    // Enter is held back for the table being read again, and the hop comes before it runs.
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        model.update(cx, |m, cx| load(m, "t", cx));
        pane.update(cx, |p, cx| p.run_filters(w, cx));
    })
    .unwrap();
    model.update(cx, |m, cx| load(m, "u", cx));
    wait_real(cx, "the other table", |cx| {
        model.read_with(cx, |m, _| {
            let shown = m.browse().map(|b| b.target().relation().name());
            m.browse_result() && !m.running() && shown == Some("u")
        })
    });
    cx.run_until_parked();
    assert_eq!(open_field(cx, &o), None);
}

#[gpui_kit::test]
fn a_reason_goes_with_the_text_it_quotes(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let on_id = "the filter on id: this column holds numbers (typed: x)";
    let on_n = "the filter on n: this column holds numbers (typed: abc)";
    let refuse = |cx: &mut TestAppContext| {
        model.update(cx, |m, cx| {
            m.set_column_draft("id", "x", cx);
            m.set_column_draft("n", "abc", cx);
            m.refuse_draft(cx);
        });
        let both = format!("{on_id}; {on_n}");
        assert_eq!(reason(cx, &o), Some(both), "both are told");
    };
    let draft = |cx: &mut TestAppContext, column: &str, text: &str| {
        model.update(cx, |m, cx| m.set_column_draft(column, text, cx));
        reason(cx, &o)
    };
    refuse(cx);
    let both = Some(format!("{on_id}; {on_n}"));
    assert_eq!(draft(cx, "name", "ann"), both, "another field's text");
    assert_eq!(draft(cx, "id", "5").as_deref(), Some(on_n), "corrected");
    assert_eq!(draft(cx, "n", ""), None, "dropped");
    // Keeping staged edits drops every typed text at once.
    refuse(cx);
    model.update(cx, |m, cx| {
        assert!(m.stage_cell(0, 1, "z", cx), "stages");
        assert!(!m.apply_filter("id > 1", cx), "asks");
        let question = m.discard_question().unwrap().id;
        m.answer_discard(question, false, cx);
    });
    assert_eq!(reason(cx, &o), None, "dropped by Keep");
    // A reason about the WHERE text is not the fields' to take away.
    model.update(cx, |m, cx| m.apply_filter("id > 1) OR (1", cx));
    let told = reason(cx, &o);
    assert!(told.is_some(), "the WHERE text is refused");
    assert_eq!(draft(cx, "id", "5"), told);
}

#[gpui_kit::test]
fn the_question_holds_the_where_text_and_the_fields_together(cx: &mut TestAppContext) {
    for discard in [false, true] {
        let o = browsed(cx, "t");
        let model = o.model(cx);
        assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
        enter_from_name(cx, &o, "id < 3");
        wait_real(cx, "the question", |cx| {
            present(cx, o.win, "confirm-dialog")
        });
        let answer = if discard {
            "discard-edits"
        } else {
            "discard-keep"
        };
        click_id(cx, o.win, answer);
        wait_real(cx, "the answer", |cx| {
            model.read_with(cx, |m, _| m.discard_question().is_none())
        });
        let (rows, filter, field, edits) = if discard {
            (1, "id < 3", "ann", 0)
        } else {
            (3, "", "", 1)
        };
        landed(cx, &o, rows);
        assert_eq!(where_text(cx, &o), filter);
        assert_eq!(
            (open_field(cx, &o), typed(cx, &o).as_str()),
            (Some(1), field)
        );
        model.read_with(cx, |m, _| {
            let applied = m.browse().unwrap().browse();
            assert_eq!(applied.filter.as_deref().unwrap_or_default(), filter);
            assert_eq!(m.applied_text("name"), field);
            assert_eq!(m.edits().len(), edits);
        });
    }
}

#[gpui_kit::test]
fn a_text_that_is_not_applied_says_so_once_its_field_is_left(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let name = |cx: &mut TestAppContext| label_of(cx, o.win, (FIELD, 1usize)).unwrap();
    let hint = |cx: &mut TestAppContext| present(cx, o.win, ("column-filter-hint", 1usize));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    assert_eq!(name(cx), "Filter name: ann", "still being typed");
    cx.simulate_keystrokes(o.win, "tab");
    assert_eq!(name(cx), "Filter name: ann, not applied yet");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 2);
    assert_eq!(name(cx), "Filter name: ann", "applied");
    assert!(!hint(cx));
    // Emptied over the applied filter, which still picks the rows.
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_keystrokes(o.win, "secondary-a delete tab");
    assert_eq!(name(cx), "Filter name, not applied yet");
    assert!(hint(cx), "it tells how to clear the filter");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 3);
    assert_eq!(name(cx), "Filter name");
    assert!(!hint(cx));
    // Blank over nothing asks for nothing, and a mistake keeps its own words.
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, " ");
    cx.simulate_keystrokes(o.win, "tab");
    cx.simulate_input(o.win, "abc");
    cx.simulate_keystrokes(o.win, "shift-tab shift-tab");
    assert!(!name(cx).contains("not applied"), "{}", name(cx));
    assert!(!hint(cx));
    assert_eq!(
        label_of(cx, o.win, (FIELD, 2usize)).as_deref(),
        Some("Filter n: abc, this column holds numbers")
    );
}

/// A text left behind without Tab or Enter, by a click elsewhere, is as little applied.
#[gpui_kit::test]
fn a_text_whose_field_lost_the_focus_is_not_applied_yet(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let name = |cx: &mut TestAppContext| label_of(cx, o.win, (FIELD, 1usize)).unwrap();
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    assert_eq!(name(cx), "Filter name: ann", "still being typed");
    click_id(cx, o.win, "cell-0-0");
    cx.run_until_parked();
    assert!(grid_focused(cx, &o));
    assert_eq!(name(cx), "Filter name: ann, not applied yet");
    // The focus back in the field means that it is typed in again.
    click_id(cx, o.win, (FIELD, 1usize));
    assert_eq!(name(cx), "Filter name: ann");
}
