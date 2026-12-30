//! Beside the filter row: the chip that clears every filter and the switch that hides the row.
use crate::support::filter::{
    FIELD, browsed, conditions, enter, enter_on, grid_focused, landed, pane, reason, type_where,
    typed, where_text,
};
use crate::support::{Opened, click_id, label_of, present, wait_real};
use dbento_app::results_pane::ResultView;
use dbento_app::settings_store;
use dbento_core::{Browse, ColumnFilter, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, px, size};

#[gpui_kit::test]
fn the_chip_and_the_empty_text_name_the_column_filters(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    assert!(!present(cx, o.win, "column-filters-clear"));
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "zzz");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 0);
    assert_eq!(
        label_of(cx, o.win, "result-empty").as_deref(),
        Some("No rows match the column filters")
    );
    assert_eq!(
        label_of(cx, o.win, "column-filters-clear").as_deref(),
        Some("Clear 1 column filter")
    );
    click_id(cx, o.win, "result-clear-filter");
    landed(cx, &o, 3);
    assert_eq!(conditions(cx, &o), [""; 0]);
    click_id(cx, o.win, (FIELD, 1usize));
    assert_eq!(typed(cx, &o), "");
    cx.simulate_input(o.win, "bob");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 1);
    click_id(cx, o.win, "column-filters-clear");
    landed(cx, &o, 3);
}

#[gpui_kit::test]
fn the_toggle_hides_the_row_and_keeps_the_filters(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    enter(cx, &o, 2);
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    let on = |cx: &mut TestAppContext| store.read_with(cx, |s, _| s.get().column_filters);
    assert!(on(cx), "on by default");
    click_id(cx, o.win, "column-filters-toggle");
    assert!(!on(cx));
    assert!(!present(cx, o.win, (FIELD, 1usize)));
    assert!(present(cx, o.win, ("result-col", 1usize)));
    assert!(present(cx, o.win, "column-filters-clear"));
    assert_eq!(conditions(cx, &o), ["name ann"]);
    // Asking for a field brings the row back.
    click_id(cx, o.win, "cell-0-1");
    cx.simulate_keystrokes(o.win, "secondary-f");
    cx.run_until_parked();
    assert!(on(cx));
    assert!(present(cx, o.win, (FIELD, 1usize)));
    assert_eq!(typed(cx, &o), "ann");
}

#[gpui_kit::test]
fn a_refused_run_keeps_the_chip(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    model.update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        assert!(m.apply_filters("nosuch = 1", cx));
    });
    wait_real(cx, "the refused run", |cx| {
        model.read_with(cx, |m, _| !m.running() && !m.browse_result())
    });
    cx.run_until_parked();
    assert!(present(cx, o.win, "column-filters-clear"));
}

#[gpui_kit::test]
fn a_hidden_column_still_counts(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    enter(cx, &o, 2);
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.hide_column(0, 1, cx)));
    cx.run_until_parked();
    assert!(!present(cx, o.win, (FIELD, 1usize)));
    assert_eq!(
        label_of(cx, o.win, "column-filters-clear").as_deref(),
        Some("Clear 1 column filter")
    );
}

#[gpui_kit::test]
fn the_chip_frees_a_table_held_by_a_filter_that_does_not_fit(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let gone = Browse::default().with_columns(vec![ColumnFilter::new("gone", "x")]);
    model.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "t"), gone, cx)
    });
    wait_real(cx, "the refusal", |cx| {
        model.read_with(cx, |m, _| m.filter_error().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "browse-filter-error").as_deref(),
        Some("no column gone to filter (typed: x)")
    );
    assert!(!present(cx, o.win, ("result-col", 0usize)), "no rows show");
    click_id(cx, o.win, "column-filters-clear");
    landed(cx, &o, 3);
    assert!(!present(cx, o.win, "browse-filter-error"));
    assert!(!present(cx, o.win, "column-filters-clear"));
}

#[gpui_kit::test]
fn remove_takes_only_the_filters_that_do_not_fit(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(!present(cx, o.win, "browse-filter-remove"));
    let browse = Browse::default().with_columns(vec![
        ColumnFilter::new("n", "abc"),
        ColumnFilter::new("name", "ann"),
        ColumnFilter::new("gone", "x"),
    ]);
    model.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "t"), browse, cx)
    });
    wait_real(cx, "the refusal", |cx| {
        model.read_with(cx, |m, _| m.filter_error().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "browse-filter-remove").as_deref(),
        Some("Remove 2 filters")
    );
    assert_eq!(
        label_of(cx, o.win, "result-empty").as_deref(),
        Some("Table not loaded")
    );
    click_id(cx, o.win, "browse-filter-remove");
    landed(cx, &o, 2);
    assert_eq!(conditions(cx, &o), ["name ann"]);
    assert!(!present(cx, o.win, "browse-filter-remove"));
    assert!(!present(cx, o.win, "browse-filter-error"));
}

// The table was never described, so nothing is known about its filters.
#[gpui_kit::test]
fn a_load_cut_short_offers_no_remove_button(cx: &mut TestAppContext) {
    for stop in [true, false] {
        let o = browsed(cx, "t");
        let model = o.model(cx);
        let gone = Browse::default().with_columns(vec![ColumnFilter::new("gone", "x")]);
        model.update(cx, |m, cx| {
            m.load_target_browse(RelationRef::new("main", "t"), gone, cx);
            if stop {
                m.cancel();
                m.flush_browse(cx);
            } else {
                drop(m.disconnect(cx));
            }
        });
        wait_real(cx, "the reason", |cx| {
            model.read_with(cx, |m, _| m.filter_error().is_some())
        });
        let why = if stop { "stopped" } else { "disconnected" };
        assert_eq!(
            label_of(cx, o.win, "browse-filter-error"),
            Some(format!("{why} before the table loaded"))
        );
        assert_eq!(
            label_of(cx, o.win, "result-empty").as_deref(),
            Some("Table not loaded")
        );
        assert!(!present(cx, o.win, "browse-filter-remove"));
        // The next run describes the table, and then the button is there.
        assert!(model.update(cx, |m, cx| m.request_run("SELECT 1".into(), cx)));
        wait_real(cx, "the refusal", |cx| {
            model.read_with(cx, |m, _| m.removable_misfits() == 1)
        });
        assert_eq!(
            label_of(cx, o.win, "browse-filter-remove").as_deref(),
            Some("Remove filter")
        );
    }
}

#[gpui_kit::test]
fn the_chip_drops_typed_texts_and_keeps_the_where_text(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    model.update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        m.set_column_draft("n", "5", cx);
        assert!(m.apply_filters("id < 3", cx));
    });
    landed(cx, &o, 1);
    // Typed and never applied: the chip does not count it, yet clears it.
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "abc");
    assert_eq!(
        label_of(cx, o.win, "column-filters-clear").as_deref(),
        Some("Clear 2 column filters")
    );
    click_id(cx, o.win, "column-filters-clear");
    landed(cx, &o, 2);
    assert_eq!(where_text(cx, &o), "id < 3");
    for column in ["id", "name", "n"] {
        let text = model.read_with(cx, |m, _| m.column_field(column).0.to_owned());
        assert_eq!(text, "", "{column}");
    }
    assert!(!present(cx, o.win, "column-filters-clear"));
}

#[gpui_kit::test]
fn the_keyboard_works_the_chip_and_ends_in_the_grid(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    o.model(cx).update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        assert!(m.apply_filters("", cx));
    });
    landed(cx, &o, 2);
    enter_on(cx, &o, "column-filters-clear");
    landed(cx, &o, 3);
    assert!(
        grid_focused(cx, &o),
        "the chip is gone, so the grid has the keys"
    );
}

#[gpui_kit::test]
fn the_keyboard_works_the_remove_button_and_the_toggle(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let gone = Browse::default().with_columns(vec![ColumnFilter::new("gone", "x")]);
    model.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "t"), gone, cx)
    });
    wait_real(cx, "the refusal", |cx| {
        model.read_with(cx, |m, _| m.removable_misfits() == 1)
    });
    cx.run_until_parked();
    enter_on(cx, &o, "browse-filter-remove");
    landed(cx, &o, 3);
    assert!(
        grid_focused(cx, &o),
        "the button is gone, so the grid has the keys"
    );
    enter_on(cx, &o, "column-filters-toggle");
    cx.run_until_parked();
    assert!(!present(cx, o.win, (FIELD, 1usize)));
}

#[gpui_kit::test]
fn the_toggle_shows_only_over_a_grid_with_a_filter_row(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    assert_eq!(
        label_of(cx, o.win, "column-filters-toggle").as_deref(),
        Some("Filter row")
    );
    let pane = pane(cx, &o);
    for (view, shows) in [(ResultView::Record, false), (ResultView::Grid, true)] {
        cx.update_window(o.win, |_, w, cx| {
            pane.update(cx, |p, cx| p.set_view(view, w, cx));
        })
        .unwrap();
        assert_eq!(present(cx, o.win, "column-filters-toggle"), shows);
    }
    let o = crate::support::opened(cx, crate::support::filter::T, "", 0);
    assert!(
        !present(cx, o.win, "column-filters-toggle"),
        "no result yet"
    );
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    assert!(present(cx, o.win, "column-filters-toggle"));
}

#[gpui_kit::test]
fn the_empty_text_names_the_where_text_and_the_column_filters(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    o.model(cx).update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        assert!(m.apply_filters("id > 99", cx));
    });
    landed(cx, &o, 0);
    assert_eq!(
        label_of(cx, o.win, "result-empty").as_deref(),
        Some("No rows match id > 99 and the column filters")
    );
    click_id(cx, o.win, "result-clear-filter");
    landed(cx, &o, 3);
    assert_eq!(where_text(cx, &o), "");
    assert_eq!(conditions(cx, &o), [""; 0]);
}

#[gpui_kit::test]
fn a_long_reason_wraps_and_leaves_the_remove_button_whole(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let many = (0..12).map(|i| ColumnFilter::new(format!("gone_{i}"), "some typed text"));
    let browse = Browse::default().with_columns(many.collect());
    model.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "t"), browse, cx)
    });
    wait_real(cx, "the refusal", |cx| {
        model.read_with(cx, |m, _| m.removable_misfits() == 12)
    });
    let (w, h) = dbento_app::app::MIN_WINDOW;
    cx.simulate_window_resize(o.win, size(px(w), px(h)));
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let row = w.find("browse-filter").bounds();
        let (why, remove) = (
            w.find("browse-filter-error").bounds(),
            w.find("browse-filter-remove").bounds(),
        );
        assert!(why.size.height > px(40.), "the reason wraps: {why:?}");
        assert!(why.right() <= remove.left(), "{why:?} {remove:?}");
        assert!(remove.right() <= row.right(), "{remove:?} in {row:?}");
        assert!(
            remove.size.width > px(100.),
            "its words are whole: {remove:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_chip_asks_before_it_drops_staged_edits(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    model.update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        assert!(m.apply_filters("", cx));
    });
    landed(cx, &o, 2);
    for keep in [true, false] {
        if keep {
            assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
        }
        click_id(cx, o.win, "column-filters-clear");
        wait_real(cx, "the question", |cx| {
            present(cx, o.win, "confirm-dialog")
        });
        if keep {
            cx.simulate_keystrokes(o.win, "escape");
            cx.run_until_parked();
            assert_eq!(conditions(cx, &o), ["name ann"]);
            assert!(
                model.read_with(cx, |m, _| !m.edits().is_empty()),
                "the edit stays"
            );
        } else {
            click_id(cx, o.win, "discard-edits");
        }
    }
    landed(cx, &o, 3);
    assert_eq!(conditions(cx, &o), [""; 0]);
}

const UNBALANCED: &str = "id > 0) OR (id < 9";
const WHY_UNBALANCED: &str = "the filter closes a parenthesis it did not open";
const WHY_GONE: &str = "no column gone to filter (typed: x)";

/// `t` held by these filters.
fn held(cx: &mut TestAppContext, filter: Option<&str>, columns: &[(&str, &str)]) -> Opened {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let columns = columns.iter().map(|(c, text)| ColumnFilter::new(*c, *text));
    let browse = Browse::new(filter.map(str::to_owned), None).with_columns(columns.collect());
    model.update(cx, |m, cx| {
        m.load_target_browse(RelationRef::new("main", "t"), browse, cx)
    });
    wait_real(cx, "the refusal", |cx| {
        model.read_with(cx, |m, _| m.filter_error().is_some())
    });
    cx.run_until_parked();
    o
}

#[gpui_kit::test]
fn a_refused_where_text_keeps_the_misfits_of_a_held_tab(cx: &mut TestAppContext) {
    let o = held(cx, None, &[("gone", "x"), ("name", "ann")]);
    // The second Enter must not name the column twice.
    for _ in 0..2 {
        type_where(cx, &o, UNBALANCED);
        cx.simulate_keystrokes(o.win, "enter");
        let both = format!("{WHY_GONE}; {WHY_UNBALANCED}");
        assert_eq!(reason(cx, &o), Some(both));
        assert_eq!(
            label_of(cx, o.win, "browse-filter-remove").as_deref(),
            Some("Remove filter")
        );
    }
    // The table cannot load beside a refused text, so what is left to correct stays.
    click_id(cx, o.win, "browse-filter-remove");
    assert_eq!(reason(cx, &o).as_deref(), Some(WHY_UNBALANCED));
    assert!(!present(cx, o.win, "browse-filter-remove"));
    assert_eq!(where_text(cx, &o), UNBALANCED);
    assert_eq!(conditions(cx, &o), ["name ann"]);
    type_where(cx, &o, "id < 9");
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 2);
    assert_eq!(reason(cx, &o), None);
}

#[gpui_kit::test]
fn the_chip_of_a_held_tab_leaves_a_refused_where_text_alone(cx: &mut TestAppContext) {
    for (saved, column) in [(true, "name"), (true, "gone"), (false, "gone")] {
        for corrected in [false, true] {
            let o = held(cx, saved.then_some(UNBALANCED), &[(column, "x")]);
            if !saved {
                type_where(cx, &o, UNBALANCED);
                cx.simulate_keystrokes(o.win, "enter");
            }
            let text = if corrected { "id < 9" } else { UNBALANCED };
            if corrected {
                type_where(cx, &o, text);
            }
            click_id(cx, o.win, "column-filters-clear");
            let at = format!("saved {saved}, {column}, corrected {corrected}");
            assert_eq!(conditions(cx, &o), [""; 0], "{at}");
            assert!(!present(cx, o.win, "column-filters-clear"), "{at}");
            assert_eq!(where_text(cx, &o), text, "{at}");
            assert_eq!(reason(cx, &o).as_deref(), Some(WHY_UNBALANCED), "{at}");
            assert!(!present(cx, o.win, ("result-col", 0usize)), "{at}: no rows");
            type_where(cx, &o, "id < 9");
            cx.simulate_keystrokes(o.win, "enter");
            landed(cx, &o, 3);
        }
    }
}

#[gpui_kit::test]
fn the_chip_shortens_before_the_where_bar_does(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    o.model(cx).update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        m.set_column_draft("id", "1", cx);
        assert!(m.apply_filters("id < 3", cx));
    });
    landed(cx, &o, 1);
    let widths = |cx: &mut TestAppContext, width: f32| {
        cx.simulate_window_resize(o.win, size(px(width), px(700.)));
        // The width is known after one frame and drawn for in the next.
        for _ in 0..3 {
            present(cx, o.win, "browse-filter");
        }
        assert_eq!(
            label_of(cx, o.win, "column-filters-clear").as_deref(),
            Some("Clear 2 column filters"),
            "at {width}"
        );
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            let width = |id: &'static str| w.find(id).bounds().size.width;
            (width("browse-filter-input"), width("column-filters-clear"))
        })
        .unwrap()
    };
    let (_, full) = widths(cx, 1_400.);
    let (input, short) = widths(cx, 480.);
    assert!(input >= px(120.), "room to type: {input:?}");
    assert!(short < full / 2., "{short:?} of {full:?}");
    assert_eq!(widths(cx, 1_400.).1, full, "the words come back");
}
