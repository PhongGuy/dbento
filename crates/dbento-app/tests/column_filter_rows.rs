//! What follows the shown rows once a column filter hides some: copy, export, record, inspector.
use crate::support::filter::{pane, selection};
use crate::support::loaded_filter::{narrow, queried, queried_with};
use crate::support::{
    MANY, Opened, click_id, grid_offset, grid_table, label_of, opened, present, wait_real,
};
use dbento_app::copy::copy_text;
use dbento_app::export::{Done, Rest, export_notice};
use dbento_app::grid_menu::{GridTarget, menu_sections};
use dbento_app::results_pane::ResultView;
use gpui_kit::component::table::TableSelection;
use gpui_kit::{AppContext as _, ClipboardItem, TestAppContext};

fn copied(cx: &mut TestAppContext, o: &Opened, keys: &str) -> String {
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
    cx.simulate_keystrokes(o.win, keys);
    cx.run_until_parked();
    cx.read_from_clipboard().and_then(|c| c.text()).unwrap()
}

#[gpui_kit::test]
fn a_copy_holds_shown_rows_only(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| assert!(m.sort_loaded(0, 0, Some(true), cx)));
    narrow(cx, &m, 0, 1, "ann");
    m.read_with(cx, |m, _| {
        let s = &m.results()[0].store;
        let text = |sel| copy_text(s, sel);
        assert_eq!(text(TableSelection::Column(1)).as_deref(), Some("3\n1"));
        assert_eq!(text(TableSelection::Row(1)).as_deref(), Some("1\tann\tx"));
        assert_eq!(text(TableSelection::Row(2)), None);
    });
    click_id(cx, o.win, "cell-0-0");
    assert_eq!(copied(cx, &o, "shift-end secondary-c"), "3\n1");
    click_id(cx, o.win, "cell-0-0");
    assert_eq!(
        copied(cx, &o, "shift-end shift-right shift-right secondary-c"),
        "3\tJoanna\ty\n1\tann\tx",
        "every shown row, in the order shown"
    );
}

#[gpui_kit::test]
fn a_column_without_shown_rows_copies_nothing(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    let copies = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, cx| {
            menu_sections(m, 0, GridTarget::Header(2), cx)
                .into_iter()
                .flat_map(|s| s.entries)
                .filter(|e| e.id.starts_with("grid-menu-copy") && e.enabled)
                .count()
        })
    };
    assert_eq!(copies(cx), 6, "every copy is offered");
    narrow(cx, &m, 0, 1, "nowhere");
    assert_eq!(copies(cx), 0, "nothing is left to copy");
    grid_table(cx, &o).update(cx, |t, cx| t.set_selection(TableSelection::Column(2), cx));
    assert_eq!(
        copied(cx, &o, "secondary-c"),
        "before",
        "the clipboard stays"
    );
}

#[gpui_kit::test]
fn the_selection_goes_when_other_rows_show(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    click_id(cx, o.win, "cell-1-1");
    assert_eq!(selection(cx, &o), TableSelection::Cell(1, 2));
    m.update(cx, |m, cx| assert!(m.type_loaded(0, 1, "ann", cx)));
    cx.run_until_parked();
    assert_eq!(
        selection(cx, &o),
        TableSelection::Cell(1, 2),
        "typing alone"
    );
    m.update(cx, |m, cx| m.apply_loaded(0, cx));
    cx.run_until_parked();
    assert_eq!(selection(cx, &o), TableSelection::None);
    click_id(cx, o.win, "cell-0-1");
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    cx.run_until_parked();
    assert_eq!(
        selection(cx, &o),
        TableSelection::None,
        "clearing moves rows too"
    );
}

#[gpui_kit::test]
fn the_export_writes_and_names_the_filtered_rows(cx: &mut TestAppContext) {
    let o = queried_with(cx, "read_only = true");
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    click_id(cx, o.win, "result-export");
    for (id, text) in [
        ("export-dialog", "Export filtered rows"),
        ("export-scope-loaded", "Filtered rows (2)"),
        (
            "export-scope-whole",
            "Whole result: runs the statement again, read-only",
        ),
    ] {
        assert_eq!(label_of(cx, o.win, id).as_deref(), Some(text));
    }
    let title = |cx: &mut TestAppContext| label_of(cx, o.win, "export-dialog");
    click_id(cx, o.win, "export-scope-whole");
    assert_eq!(title(cx).as_deref(), Some("Export the whole result"));
    assert_eq!(
        label_of(cx, o.win, "export-scope-note").as_deref(),
        Some("The statement timeout covers the whole export. The column filters do not apply.")
    );
    click_id(cx, o.win, "export-scope-loaded");
    assert_eq!(title(cx).as_deref(), Some("Export filtered rows"));
    let out = o.files.path().join("rows.csv");
    let target = out.clone();
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").as_deref()
            == Some(
                "Exported 2 filtered rows to rows.csv; the column filters left out 1 loaded row.",
            )
    });
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "id,name,note\n1,ann,x\n3,Joanna,y\n"
    );
    narrow(cx, &m, 0, 1, "nowhere");
    click_id(cx, o.win, "result-export");
    assert!(!present(cx, o.win, "export-dialog"), "nothing to export");
}

#[gpui_kit::test]
fn the_record_view_steps_through_the_shown_rows(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| {
            p.select_row(1, w, cx);
            p.set_view(ResultView::Record, w, cx);
        })
    })
    .unwrap();
    let at = |cx: &mut TestAppContext| label_of(cx, o.win, "record-position");
    assert_eq!(at(cx).as_deref(), Some("Row 2 of 2"));
    narrow(cx, &m, 0, 1, "!null");
    assert_eq!(
        at(cx).as_deref(),
        Some("Row 1 of 3"),
        "other rows, from the top"
    );
    narrow(cx, &m, 0, 1, "nowhere");
    assert_eq!(at(cx), None);
    assert_eq!(
        label_of(cx, o.win, "record-empty").as_deref(),
        Some("No rows")
    );
}

#[gpui_kit::test]
fn the_inspector_reads_the_row_shown_there_now(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    click_id(cx, o.win, "inspector-toggle");
    click_id(cx, o.win, "cell-0-1");
    let name = |cx: &mut TestAppContext| label_of(cx, o.win, ("inspector-value", 1usize));
    assert_eq!(name(cx).as_deref(), Some("ann"));
    narrow(cx, &m, 0, 1, "bob");
    assert_ne!(name(cx).as_deref(), Some("ann"), "that row is hidden");
    click_id(cx, o.win, "cell-0-1");
    assert_eq!(name(cx).as_deref(), Some("bob"));
    assert_eq!(
        label_of(cx, o.win, "inspector-title").as_deref(),
        Some("Row 1"),
        "a place in the shown rows"
    );
    narrow(cx, &m, 0, 1, "nowhere");
    // The kit takes a cell of a row that is not there.
    grid_table(cx, &o).update(cx, |t, cx| t.set_selection(TableSelection::Cell(0, 2), cx));
    cx.run_until_parked();
    assert_ne!(
        label_of(cx, o.win, "inspector-title").as_deref(),
        Some("Row 1"),
        "no row shows there"
    );
}

/// Draws the grid and says how many rows are loaded.
fn drawn_rows(cx: &mut TestAppContext, o: &Opened) -> u64 {
    assert!(present(cx, o.win, "result-grid"), "the grid is drawn");
    cx.run_until_parked();
    let m = o.model(cx);
    m.read_with(cx, |m, _| m.results()[0].store.rows())
}

/// Asserts that drawing the grid asks for no rows. A load marks itself under way as it is asked
/// for, before any row comes, so there is nothing to wait for.
#[track_caller]
fn asks_for_nothing(cx: &mut TestAppContext, o: &Opened, loaded: u64, why: &str) {
    let m = o.model(cx);
    // The grid asks from a frame, and what that frame changes is drawn in the next.
    for _ in 0..3 {
        assert_eq!(drawn_rows(cx, o), loaded, "{why}");
        let idle = m.read_with(cx, |m, _| m.has_more() || m.parked_at_cap().is_some());
        assert!(idle, "a load is under way: {why}");
    }
}

/// Filters the `loaded` rows, scrolls to the end, clears the filter, then scrolls again.
fn clear_at_the_end(cx: &mut TestAppContext, o: &Opened, loaded: u64) {
    let m = o.model(cx);
    let last = loaded as usize - 5;
    narrow(cx, &m, 0, 0, &format!("<={last}"));
    m.update(cx, |m, _| m.set_load_on_scroll(true));
    grid_table(cx, o).update(cx, |t, cx| t.scroll_to_row(last - 1, cx));
    asks_for_nothing(cx, o, loaded, "the pause holds at the end");
    assert_ne!(grid_offset(cx, o), 0.0, "the grid scrolled");
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    asks_for_nothing(cx, o, loaded, "clearing is no scroll");
    grid_table(cx, o).update(cx, |t, cx| t.scroll_to_row(loaded as usize - 1, cx));
    wait_real(cx, "the rows a scroll loads", |cx| {
        drawn_rows(cx, o) > loaded
    });
}

#[gpui_kit::test]
fn clearing_a_filter_at_the_end_of_the_grid_loads_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(100)));
    o.run(cx, MANY);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    clear_at_the_end(cx, &o, 100);
}

#[gpui_kit::test]
fn clearing_a_filter_over_the_first_rows_loads_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    // The grid would pull past the first rows before a filter could hold it.
    m.update(cx, |m, _| {
        m.set_max_rows(Some(10_000));
        m.set_load_on_scroll(false);
    });
    o.run(cx, MANY);
    wait_real(cx, "the pause", |cx| m.read_with(cx, |m, _| m.has_more()));
    let loaded = m.read_with(cx, |m, _| m.results()[0].store.rows());
    clear_at_the_end(cx, &o, loaded);
}

#[test]
fn an_export_says_how_many_loaded_rows_were_not_searched() {
    let done = |unsearched, rest| Done {
        rows: 12,
        rest,
        whole: false,
        sheet_full: false,
        cells_cut: 0,
        left_out: Some(8_988),
        unsearched,
    };
    let left = "Exported 12 filtered rows to o.csv; the column filters left out 8,988 loaded rows.";
    assert_eq!(export_notice(&done(0, Rest::None), "o.csv"), left);
    assert_eq!(
        export_notice(&done(1_000, Rest::None), "o.csv"),
        format!("{left} 1,000 loaded rows were not searched yet.")
    );
    assert_eq!(
        export_notice(&done(1, Rest::Withheld), "o.csv"),
        format!("{left} 1 loaded row was not searched yet. More rows are not loaded.")
    );
}
