//! A browse change whose run never starts: the rows drawn keep the filters and the sort that
//! picked them, in the tab and in the saved session, and the typed texts wait in their fields.
use crate::support::filter::{FIELD, browsed, conditions, landed, reason, type_where, where_text};
use crate::support::{
    Opened, click_id, exec, label_of, opened, present, wait_idle, wait_real, wait_unlocked,
};
use dbento_app::app::AppPaths;
use dbento_app::runner::{Event, SETTINGS_LOST};
use dbento_app::tab_model::{COLUMNS_BLOCKED, Fence};
use dbento_core::{Browse, ColumnFilter, ParamValue, ParamValues, RelationRef, Sort};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

/// The WHERE text, the column filters and the sorted column of the saved session's only tab.
fn saved(cx: &mut TestAppContext, o: &Opened) -> (Option<String>, Vec<String>, Option<String>) {
    cx.run_until_parked();
    let raw = std::fs::read_to_string(AppPaths::in_dir(o.files.path()).state).unwrap();
    let state: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let browse = &state["sessions"][0]["tabs"][0]["table"]["browse"];
    assert!(browse.is_object(), "the tab is saved as a browse: {state}");
    let text = |v: &serde_json::Value| v.as_str().map(str::to_owned);
    let none = Vec::new();
    let columns = browse["columns"].as_array().unwrap_or(&none).iter();
    (
        text(&browse["filter"]),
        columns
            .map(|c| {
                format!(
                    "{} {}",
                    c["column"].as_str().unwrap(),
                    c["text"].as_str().unwrap()
                )
            })
            .collect(),
        text(&browse["sort"]["column"]),
    )
}
/// The table shown, its WHERE text and its sorted column; the editor must hold their SQL.
fn browse(cx: &mut TestAppContext, o: &Opened) -> (String, Option<String>, Option<String>) {
    cx.run_until_parked();
    let (sql, model) = o.shell.read_with(cx, |s, cx| {
        let tab = s.tab().unwrap().read(cx);
        (tab.sql(cx), tab.model().clone())
    });
    model.read_with(cx, |m, _| {
        let state = m.browse().unwrap();
        assert_eq!(sql, state.sql(), "the editor holds the SQL of the rows");
        assert!(m.browse_result(), "the rows are the browse's");
        let b = state.browse().clone();
        (
            state.target().relation().name().to_owned(),
            b.filter,
            b.sort.map(|s| s.column),
        )
    })
}
fn rows(cx: &mut TestAppContext, o: &Opened) -> Option<u64> {
    o.model(cx)
        .read_with(cx, |m, _| m.results().first().map(|r| r.store.rows()))
}
fn asked(cx: &mut TestAppContext, o: &Opened) {
    let model = o.model(cx);
    wait_real(cx, "the prompt for values", |cx| {
        model.read_with(cx, |m, _| m.params_ask().is_some())
    });
}
/// Presses Escape and lets it go.
fn press_escape(cx: &mut TestAppContext, o: &Opened) {
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    cx.run_until_parked();
}
/// Gives every placeholder asked for the value `text`.
fn answer(cx: &mut TestAppContext, o: &Opened, text: &str) {
    asked(cx, o);
    o.model(cx).update(cx, |m, cx| {
        let mut values = ParamValues::default();
        for p in m.params_ask().unwrap().placeholders.clone() {
            values.set(p.name, ParamValue::Text(text.into()));
        }
        m.answer_params(Some(values), cx);
    });
}
/// Drops the session after its settings changed, so the tab refuses its next run once.
fn lose_settings(cx: &mut TestAppContext, o: &Opened) {
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettingsChanged { database: None });
        drop(m.disconnect(cx));
    });
    cx.run_until_parked();
}
/// `t` filtered to the two names with "ann" in them.
fn on_ann(cx: &mut TestAppContext) -> Opened {
    let o = browsed(cx, "t");
    o.model(cx).update(cx, |m, cx| {
        m.set_column_draft("name", "ann", cx);
        assert!(m.apply_filters("", cx), "the text is usable");
    });
    landed(cx, &o, 2);
    o
}

#[gpui_kit::test]
fn a_run_that_never_starts_leaves_the_rows_their_filters(cx: &mut TestAppContext) {
    for (way, filter) in [
        ("escape", "id = ?"),
        ("unnumbered", "id = ?2"),
        ("lost", "id > 0"),
    ] {
        // The WHERE text alone, and with a column's text.
        for typed in ["ann", "bob"] {
            let o = on_ann(cx);
            let ann = || vec!["name ann".to_owned()];
            type_where(cx, &o, filter);
            click_id(cx, o.win, (FIELD, 1usize));
            cx.simulate_keystrokes(o.win, "secondary-a");
            cx.simulate_input(o.win, typed);
            if way == "lost" {
                lose_settings(cx, &o);
            }
            cx.simulate_keystrokes(o.win, "enter");
            if way == "escape" {
                asked(cx, &o);
                assert_eq!(saved(cx, &o), (None, ann(), None), "saved while it asks");
                cx.simulate_keystrokes(o.win, "escape");
            }
            let at = format!("{way}, {typed}");
            assert_eq!(browse(cx, &o), ("t".into(), None, None), "{at}");
            assert_eq!(conditions(cx, &o), ann(), "{at}");
            assert_eq!(rows(cx, &o), Some(2), "{at}: the rows stay");
            assert_eq!(saved(cx, &o), (None, ann(), None), "{at}: saved");
            assert_eq!(
                label_of(cx, o.win, "column-filters-clear").as_deref(),
                Some("Clear 1 column filter"),
                "{at}"
            );
            assert!(present(cx, o.win, (FIELD, 1usize)), "{at}: the filter row");
            let model = o.model(cx);
            // What was typed waits to be corrected.
            assert_eq!(where_text(cx, &o), filter, "{at}");
            model.read_with(cx, |m, _| {
                assert_eq!(m.column_field("name").0, typed, "{at}");
                assert!(m.params_ask().is_none() && !m.running(), "{at}");
                let lost = (way == "lost").then_some(SETTINGS_LOST);
                assert_eq!(m.notice(), lost, "{at}");
            });
            type_where(cx, &o, "id > 0");
            cx.simulate_keystrokes(o.win, "enter");
            landed(cx, &o, if typed == "ann" { 2 } else { 1 });
            assert_eq!(conditions(cx, &o), [format!("name {typed}")], "{at}");
        }
    }
}

#[gpui_kit::test]
fn a_run_that_waited_for_its_values_is_saved_once_it_starts(cx: &mut TestAppContext) {
    let o = on_ann(cx);
    type_where(cx, &o, "id = ?");
    cx.simulate_keystrokes(o.win, "enter");
    answer(cx, &o, "1");
    landed(cx, &o, 1);
    let want = (Some("id = ?".into()), vec!["name ann".into()], None);
    assert_eq!(saved(cx, &o), want);
}

#[gpui_kit::test]
fn a_sort_or_a_chip_whose_run_never_starts_changes_nothing(cx: &mut TestAppContext) {
    let o = on_ann(cx);
    type_where(cx, &o, "id = ?");
    cx.simulate_keystrokes(o.win, "enter");
    answer(cx, &o, "1");
    landed(cx, &o, 1);
    // Typed on, not entered: giving up the run must not lose it either.
    type_where(cx, &o, "id = ? AND");
    for way in ["sort", "chip"] {
        if way == "sort" {
            click_id(cx, o.win, ("result-col", 0usize));
        } else {
            click_id(cx, o.win, "column-filters-clear");
        }
        asked(cx, &o);
        press_escape(cx, &o);
        let shown = ("t".to_owned(), Some("id = ?".to_owned()), None);
        assert_eq!(browse(cx, &o), shown, "{way}");
        assert_eq!(conditions(cx, &o), ["name ann"], "{way}");
        assert_eq!(rows(cx, &o), Some(1), "{way}");
        assert!(!present(cx, o.win, ("result-sort", 0usize)), "{way}");
        assert_eq!(where_text(cx, &o), "id = ? AND", "{way}");
        let session = (Some("id = ?".to_owned()), vec!["name ann".to_owned()], None);
        assert_eq!(saved(cx, &o), session, "{way}");
    }
    let sorted = o
        .model(cx)
        .update(cx, |m, cx| m.set_sort(Some(Sort::new("id", true)), cx));
    assert!(sorted);
    answer(cx, &o, "1");
    landed(cx, &o, 1);
    assert_eq!(
        browse(cx, &o).2.as_deref(),
        Some("id"),
        "a started run sorts"
    );
}

#[gpui_kit::test]
fn another_table_whose_run_never_starts_leaves_this_one(cx: &mut TestAppContext) {
    for way in ["escape", "lost"] {
        let o = on_ann(cx);
        let model = o.model(cx);
        type_where(cx, &o, "id >");
        if way == "lost" {
            lose_settings(cx, &o);
        }
        let filter = if way == "lost" { "a = 'x'" } else { "a = ?" };
        model.update(cx, |m, cx| {
            m.set_column_draft("n", "5", cx);
            let browse = Browse::new(Some(filter.into()), None);
            m.load_target_browse(RelationRef::new("main", "loose"), browse, cx);
        });
        if way == "escape" {
            asked(cx, &o);
            cx.simulate_keystrokes(o.win, "escape");
        } else {
            wait_real(cx, "the refusal", |cx| {
                model.read_with(cx, |m, _| m.notice().is_some())
            });
        }
        assert_eq!(browse(cx, &o), ("t".into(), None, None), "{way}");
        assert_eq!(rows(cx, &o), Some(2), "{way}");
        assert_eq!(conditions(cx, &o), ["name ann"], "{way}");
        assert_eq!(where_text(cx, &o), "id >", "{way}");
        assert_eq!(
            model.read_with(cx, |m, _| m.column_field("n").0.to_owned()),
            "5",
            "{way}"
        );
        assert_eq!(saved(cx, &o), (None, vec!["name ann".into()], None));
    }
}

// The rows of a plain query have no browse to go back to, so they go.
#[gpui_kit::test]
fn a_table_whose_run_never_starts_does_not_stand_over_a_querys_rows(cx: &mut TestAppContext) {
    let o = opened(cx, crate::support::filter::T, "", 0);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    assert_eq!(rows(cx, &o), Some(3));
    o.model(cx).update(cx, |m, cx| {
        let browse = Browse::new(Some("id = ?".into()), None)
            .with_columns(vec![ColumnFilter::new("name", "ann")]);
        m.load_target_browse(RelationRef::new("main", "t"), browse, cx);
    });
    asked(cx, &o);
    cx.simulate_keystrokes(o.win, "escape");
    cx.run_until_parked();
    assert_eq!(rows(cx, &o), None, "no unfiltered rows beside the filters");
    assert_eq!(reason(cx, &o), None);
    assert_eq!(where_text(cx, &o), "id = ?");
    // Run asks again and shows the filtered table.
    click_id(cx, o.win, "run-all");
    answer(cx, &o, "1");
    landed(cx, &o, 1);
}

#[gpui_kit::test]
fn a_fence_or_a_close_before_the_values_leaves_the_rows_their_filters(cx: &mut TestAppContext) {
    for way in ["fence", "fence, no values", "close"] {
        let o = on_ann(cx);
        type_where(cx, &o, "id = ?");
        cx.simulate_keystrokes(o.win, "enter");
        asked(cx, &o);
        let model = o.model(cx);
        let run = model.update(cx, |m, cx| {
            if way == "close" {
                drop(m.close(cx));
            } else {
                m.set_fence(Some(Fence::Gone), cx);
            }
            let values = (way != "fence, no values").then(ParamValues::default);
            m.answer_params(values, cx);
            m.run_id()
        });
        assert_eq!(browse(cx, &o), ("t".into(), None, None), "{way}");
        assert_eq!(conditions(cx, &o), ["name ann"], "{way}");
        assert_eq!(rows(cx, &o), Some(2), "{way}");
        assert_eq!(where_text(cx, &o), "id = ?", "{way}: stays typed");
        let session = (None, vec!["name ann".to_owned()], None);
        assert_eq!(saved(cx, &o), session, "{way}");
        assert_eq!(model.read_with(cx, |m, _| m.run_id()), run, "{way}");
    }
}

/// Stages an edit on `t`, then has a save find its row changed and the reload its columns, so the
/// table is due to be read anew. Every read of the file waits until the answer is dropped.
fn changed_columns(cx: &mut TestAppContext, o: &Opened) -> rusqlite::Connection {
    let model = o.model(cx);
    let staged = model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx));
    assert!(staged, "stages");
    exec(&o.fx, "UPDATE t SET name = name || 'x'");
    assert!(model.update(cx, |m, cx| m.save(cx)), "saves");
    wait_idle(cx, &model);
    wait_unlocked(cx, &o.fx);
    exec(&o.fx, "ALTER TABLE t ADD COLUMN extra TEXT");
    let reloads = model.update(cx, |m, cx| m.reload_conflicts(cx));
    assert!(reloads, "reloads");
    wait_real(cx, "the changed columns", |cx| {
        model.read_with(cx, |m, _| m.notice() == Some(COLUMNS_BLOCKED))
    });
    let lock = rusqlite::Connection::open(o.fx.dir.path().join("data/app.db")).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    lock
}
/// The session's answers to a Stop do not start the reload again, also when the pump looks.
fn assert_stays_stopped(cx: &mut TestAppContext, o: &Opened) {
    let model = o.model(cx);
    let run = model.read_with(cx, |m, _| m.run_id());
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            m.flush_stale(cx);
            assert!(m.target_pending().is_none(), "no read starts by itself");
            assert_eq!(m.run_id(), run, "no run starts by itself");
        });
    }
}

#[gpui_kit::test]
fn a_stopped_reload_the_app_started_waits_for_the_next_run(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let lock = changed_columns(cx, &o);
    model.update(cx, |m, cx| {
        // With the edit taken back the pump loads the table anew.
        m.undo(cx);
        m.flush_stale(cx);
        assert!(m.target_pending().is_some(), "the table is being read");
        m.cancel();
        m.flush_browse(cx);
    });
    drop(lock);
    assert_stays_stopped(cx, &o);
    assert_eq!(rows(cx, &o), Some(3), "the rows stay");
    model.update(cx, |m, cx| {
        assert!(m.stage_cell(0, 1, "z", cx));
        assert!(!m.can_save(), "the old columns take no edit");
        m.undo(cx);
        assert!(m.edits().is_empty());
        m.flush_stale(cx);
        assert!(m.target_pending().is_none(), "still not by itself");
    });
    click_id(cx, o.win, "run-all");
    wait_real(cx, "the fresh rows", |cx| {
        model.read_with(cx, |m, _| {
            let columns = m.results().first().map(|r| r.store.columns().len());
            columns == Some(4) && !m.running()
        })
    });
}

#[gpui_kit::test]
fn a_stopped_reload_leaves_the_rows_their_filters(cx: &mut TestAppContext) {
    for way in ["stop", "disconnect"] {
        let o = on_ann(cx);
        let model = o.model(cx);
        let ann = (None, vec!["name ann".to_owned()], None);
        let lock = changed_columns(cx, &o);
        click_id(cx, o.win, "column-filters-clear");
        let question = model.read_with(cx, |m, _| m.discard_question().unwrap().id);
        model.update(cx, |m, cx| m.answer_discard(question, true, cx));
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            assert!(m.target_pending().is_some(), "the table is being read");
            if way == "stop" {
                m.cancel();
                m.flush_browse(cx);
            } else {
                drop(m.disconnect(cx));
            }
        });
        drop(lock);
        if way == "stop" {
            assert_stays_stopped(cx, &o);
        }
        assert_eq!(browse(cx, &o), ("t".into(), None, None), "{way}");
        assert_eq!(rows(cx, &o), Some(2));
        assert_eq!(conditions(cx, &o), ["name ann"]);
        assert!(present(cx, o.win, "column-filters-clear"));
        assert_eq!(saved(cx, &o), ann);
        click_id(cx, o.win, "run-all");
        wait_real(cx, "the fresh rows", |cx| {
            model.read_with(cx, |m, _| {
                let fresh = m
                    .results()
                    .first()
                    .is_some_and(|r| r.store.columns().len() == 4);
                fresh && !m.running()
            })
        });
        landed(cx, &o, 2);
        assert_eq!(saved(cx, &o), ann);
        click_id(cx, o.win, "column-filters-clear");
        landed(cx, &o, 3);
        assert_eq!(saved(cx, &o), (None, Vec::new(), None));
    }
}

#[gpui_kit::test]
fn a_stopped_load_does_not_leave_a_querys_rows_under_a_waiting_table(cx: &mut TestAppContext) {
    let o = opened(cx, crate::support::filter::T, "", 0);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    let model = o.model(cx);
    model.update(cx, |m, cx| {
        let browse = Browse::new(Some("id = ?".into()), None);
        m.load_target_browse(RelationRef::new("main", "t"), browse, cx);
    });
    asked(cx, &o);
    model.update(cx, |m, cx| {
        m.load_target(RelationRef::new("main", "loose"), cx);
        m.cancel();
        m.flush_browse(cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(cx, &o), None, "no unfiltered rows beside the filter");
    assert_eq!(
        model.read_with(cx, |m, _| m.notice().map(str::to_owned)),
        Some("loose did not open: stopped before the table loaded".into()),
        "why they went"
    );
}
