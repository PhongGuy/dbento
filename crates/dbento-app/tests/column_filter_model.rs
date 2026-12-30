//! Column filters on a tab's results: where they apply, when they land, and what they hold back.
use crate::support;
use crate::support::loaded_filter::{self, QUERY, T, firsts, narrow, queried, rest};
use crate::support::{MANY, fixture, opened, ready, spec, wait_real};
use dbento_app::results_pane::{auto_pause_compact, auto_pause_short, auto_pause_text};
use dbento_app::runner::{Event, RunnerTuning, StatementEnd};
use dbento_app::tab_model::{AutoPause, CapView, FILTER_DEBOUNCE, ScrollLoad, TabModel};
use dbento_core::{Engine, ExplainMode, RelationRef, explain_request};
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext};
use std::time::Duration;

const BROWSE: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";

/// A model without a tab around it, so nothing starts the runs a browse asks for.
fn bare(cx: &mut TestAppContext, fx: &support::Fx, sql: &str) -> Entity<TabModel> {
    support::init(cx);
    support::init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(fx, "lite")));
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m
}

#[gpui_kit::test]
fn a_query_filters_its_loaded_rows_until_the_next_run(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    let run = m.read_with(cx, |m, _| m.run_id());
    narrow(cx, &m, 0, 1, "ANN");
    assert_eq!(firsts(cx, &m, 0), ["1", "3"]);
    m.update(cx, |m, cx| m.sort_loaded(0, 0, Some(true), cx));
    assert_eq!(firsts(cx, &m, 0), ["3", "1"]);
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    assert_eq!(firsts(cx, &m, 0), ["3", "2", "1"], "the sort stays");
    narrow(cx, &m, 0, 1, "bob");
    m.read_with(cx, |m, _| {
        assert_eq!(m.run_id(), run, "nothing ran");
        assert_eq!(m.results()[0].sql, QUERY, "the SQL is as it was typed");
    });
    o.run(cx, QUERY);
    o.idle(cx);
    assert_eq!(firsts(cx, &m, 0), ["1", "2", "3"]);
}

#[gpui_kit::test]
fn each_key_starts_the_rest_again(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    let part = FILTER_DEBOUNCE - Duration::from_millis(50);
    for text in ["b", "bo"] {
        m.update(cx, |m, cx| assert!(m.type_loaded(0, 1, text, cx)));
        cx.executor().advance_clock(part);
        cx.run_until_parked();
    }
    m.read_with(cx, |m, _| {
        let store = &m.results()[0].store;
        assert_eq!(store.column_field(1).unwrap().text(), "bo", "held at once");
        assert_eq!(store.shown(), 3, "the second key began the rest anew");
    });
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["2"]);
}

#[gpui_kit::test]
fn a_run_within_the_rest_drops_the_text(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| assert!(m.type_loaded(0, 1, "bob", cx)));
    o.run(cx, QUERY);
    o.idle(cx);
    rest(cx);
    assert_eq!(firsts(cx, &m, 0), ["1", "2", "3"]);
    m.read_with(cx, |m, _| {
        assert!(m.results()[0].store.column_field(1).is_none())
    });
}

#[gpui_kit::test]
fn a_scan_that_lands_after_a_new_run_changes_nothing(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    // Started and replaced before the background executor gets a turn.
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 1, "bob", cx));
        m.apply_loaded(0, cx);
        m.run(QUERY.into(), cx);
    });
    o.idle(cx);
    assert_eq!(firsts(cx, &m, 0), ["1", "2", "3"]);
}

#[gpui_kit::test]
fn typing_in_another_result_applies_the_first_at_once(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t; SELECT id, name FROM t");
    o.idle(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 1, "ann", cx));
        assert!(m.type_loaded(1, 1, "bob", cx));
    });
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["1", "3"], "applied without a rest");
    assert_eq!(firsts(cx, &m, 1), ["1", "2", "3"], "still resting");
    rest(cx);
    assert_eq!(firsts(cx, &m, 0), ["1", "3"]);
    assert_eq!(firsts(cx, &m, 1), ["2"]);
}

#[gpui_kit::test]
fn a_browse_result_and_a_result_that_is_not_there_take_no_loaded_filter(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        assert!(m.can_filter_columns(0), "its row asks the database");
        assert!(!m.type_loaded(0, 1, "ann", cx));
        assert!(!m.type_loaded(7, 0, "1", cx));
        assert!(
            m.results()[0].store.column_field(1).is_none(),
            "nothing is held"
        );
    });
}

#[gpui_kit::test]
fn a_plan_takes_no_filter(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = bare(cx, &fx, QUERY);
    let plan = explain_request(Engine::Sqlite, QUERY, ExplainMode::Plan).unwrap();
    m.update(cx, |m, cx| assert!(m.request_explain(plan, 0, cx)));
    wait_real(cx, "the plan", |cx| m.read_with(cx, |m, _| !m.running()));
    m.update(cx, |m, cx| {
        assert!(m.results()[0].plan.is_some());
        assert!(!m.type_loaded(0, 0, "1", cx));
    });
}

#[gpui_kit::test]
fn staged_edits_keep_a_filter_out(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        assert!(m.stage_cell(1, 1, "z", cx));
        // An end that rules the result out for editing leaves the staged edits behind.
        m.apply(Event::StatementDone {
            run_id: m.run_id(),
            stmt: 0,
            end: StatementEnd::Skipped,
            elapsed: Duration::ZERO,
        });
        assert!(!m.browse_result() && !m.edits().is_empty());
        assert!(!m.type_loaded(0, 1, "ann", cx), "the edit is on row 1");
        m.revert_edits(cx);
        assert!(
            m.type_loaded(0, 1, "ann", cx),
            "only the edits stood in the way"
        );
    });
}

#[gpui_kit::test]
fn no_undo_brings_edits_back_under_a_filter(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        assert!(m.stage_cell(1, 1, "z", cx));
        m.apply(Event::StatementDone {
            run_id: m.run_id(),
            stmt: 0,
            end: StatementEnd::Skipped,
            elapsed: Duration::ZERO,
        });
        m.revert_edits(cx);
        assert!(m.type_loaded(0, 1, "ann", cx));
        m.apply_loaded(0, cx);
        assert!(
            !m.can_undo() && !m.undo(cx),
            "the edit names row 1 by its place"
        );
        assert!(m.edits().is_empty());
        m.clear_loaded_filters(0, cx);
        assert!(m.undo(cx), "only the filter stood in the way");
        assert!(!m.edits().is_empty());
    });
}

#[gpui_kit::test]
fn a_filtered_result_never_becomes_editable(cx: &mut TestAppContext) {
    for (text, editable) in [(None, true), (Some("ann"), false)] {
        let fx = fixture(T, "");
        let m = bare(cx, &fx, BROWSE);
        if let Some(text) = text {
            narrow(cx, &m, 0, 1, text);
        }
        // The browse of the same table lands with the very SQL the rows came from.
        m.update(cx, |m, cx| m.load_target(RelationRef::new("main", "t"), cx));
        wait_real(cx, "the table's columns", |cx| {
            m.read_with(cx, |m, _| m.browse().is_some())
        });
        m.update(cx, |m, cx| {
            assert_eq!(m.browse().unwrap().sql(), BROWSE);
            assert_eq!(m.browse_result(), editable, "filtered by {text:?}");
            assert_eq!(m.stage_cell(1, 1, "z", cx), editable);
        });
    }
}

#[gpui_kit::test]
fn a_scan_on_its_way_already_blocks_editing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let browse = ready(cx, &fx, "t").read_with(cx, |m, _| m.browse().unwrap().clone());
    let m = bare(cx, &fx, BROWSE);
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 1, "ann", cx));
        m.apply_loaded(0, cx);
        m.set_browse(browse, cx);
        let store = &m.results()[0].store;
        assert!(store.holds_filter() && !store.is_filtered());
        assert!(!m.browse_result(), "its rows are about to move");
        m.clear_loaded_filters(0, cx);
        assert!(m.browse_result(), "only the scan stood in the way");
    });
}

#[gpui_kit::test]
fn a_filtered_result_loads_nothing_by_itself(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let fx = fixture("", "");
    let m = cx.new(|_| TabModel::new(spec(&fx, "lite")));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(1_000));
        m.run(MANY.into(), cx)
    });
    wait_real(cx, "the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.scroll_load(0)),
        Some(ScrollLoad::Fetch)
    );
    narrow(cx, &m, 0, 0, "<=1500");
    m.update(cx, |m, cx| {
        assert_eq!(m.results()[0].store.shown(), 1_000);
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::LocalFilter));
        assert!(!m.load_on_scroll(0, cx));
        m.sort_loaded(0, 0, Some(false), cx);
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::LocalFilter));
        // The page arrives while another filter is being scanned.
        assert!(m.type_loaded(0, 0, "<=1200", cx));
        m.apply_loaded(0, cx);
        m.fetch_next();
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Fetching),
            "asked for, it loads"
        );
    });
    // The rows come before the news of the next park, and until then a load is still under way.
    wait_real(cx, "the next cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.read_with(cx, |m, _| {
        let store = &m.results()[0].store;
        assert_eq!((store.rows(), store.shown()), (2_000, 1_200));
    });
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    assert_eq!(
        m.read_with(cx, |m, _| m.auto_load_paused(0)),
        Some(AutoPause::LocalSort)
    );
}

#[gpui_kit::test]
fn a_text_held_for_a_table_applies_once_the_table_is_dropped(cx: &mut TestAppContext) {
    type Drops = fn(&mut TabModel, &mut Context<TabModel>);
    let stopped: Drops = |m, cx| {
        m.cancel();
        m.flush_browse(cx);
    };
    for (how, drops) in [
        ("stopped", stopped),
        ("cleared", |m, cx| m.clear_browse(cx)),
    ] {
        let o = queried(cx);
        let m = o.model(cx);
        m.update(cx, |m, cx| {
            assert!(m.type_loaded(0, 1, "ann", cx));
            m.load_target(RelationRef::new("main", "t"), cx);
            m.apply_loaded(0, cx);
            let store = &m.results()[0].store;
            assert!(!store.holds_filter(), "{how}: other rows are on their way");
            assert_eq!(store.column_field(1).unwrap().text(), "ann", "{how}");
            drops(m, cx);
        });
        cx.run_until_parked();
        assert_eq!(firsts(cx, &m, 0), ["1", "3"], "{how}: the rows follow");
    }
}

#[gpui_kit::test]
fn a_text_cleared_while_a_table_is_on_its_way_stays_cleared(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 1, "ann", cx));
        m.load_target(RelationRef::new("main", "t"), cx);
        m.apply_loaded(0, cx);
        m.clear_loaded_filters(0, cx);
        m.cancel();
        m.flush_browse(cx);
    });
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["1", "2", "3"]);
}

#[gpui_kit::test]
fn a_text_held_for_a_table_goes_with_the_rows_it_replaces(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    let run = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 1, "ann", cx));
        m.load_target(RelationRef::new("main", "t"), cx);
        m.apply_loaded(0, cx);
    });
    wait_real(cx, "the table's rows", |cx| {
        m.read_with(cx, |m, _| m.run_id() != run && !m.running())
    });
    rest(cx);
    assert_eq!(firsts(cx, &m, 0), ["1", "2", "3"]);
    m.read_with(cx, |m, _| {
        assert!(m.browse().is_some());
        assert!(m.results()[0].store.column_field(1).is_none());
    });
}

#[gpui_kit::test]
fn a_tab_closed_during_a_scan_is_let_go(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = bare(cx, &fx, QUERY);
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 1, "ann", cx));
        m.apply_loaded(0, cx);
        drop(m.close(cx));
    });
    let weak = m.downgrade();
    drop(m);
    rest(cx);
    assert!(weak.upgrade().is_none(), "the scan keeps no tab");
}

#[gpui_kit::test]
fn a_result_closed_during_the_rest_or_a_scan_stays_empty(cx: &mut TestAppContext) {
    for scanning in [false, true] {
        let o = opened(cx, T, "", 0);
        o.run(cx, "SELECT id, name FROM t; SELECT id, name FROM t");
        o.idle(cx);
        let m = o.model(cx);
        m.update(cx, |m, cx| {
            assert!(m.type_loaded(0, 1, "ann", cx));
            if scanning {
                m.apply_loaded(0, cx);
            }
            assert!(m.close_result(0, cx));
        });
        rest(cx);
        m.read_with(cx, |m, _| {
            let store = &m.results()[0].store;
            assert!(store.released() && !store.holds_filter(), "{scanning}");
            assert_eq!(store.shown(), 0, "{scanning}");
        });
        assert_eq!(firsts(cx, &m, 1), ["1", "2", "3"], "{scanning}");
    }
}

#[gpui_kit::test]
fn rows_that_pour_in_during_a_scan_are_scanned_too(cx: &mut TestAppContext) {
    let (_, batches) = support::batches(MANY);
    support::init(cx);
    support::init_tokio(cx);
    let fx = fixture("", "");
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), RunnerTuning::default()));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(10_000));
        m.run(MANY.into(), cx)
    });
    wait_real(cx, "the pause", |cx| m.read_with(cx, |m, _| m.has_more()));
    let loaded = m.update(cx, |m, cx| {
        assert!(m.type_loaded(0, 0, "=5", cx));
        m.apply_loaded(0, cx);
        // All of it lands before the scan gets a turn, and nothing asks for its search.
        for batch in std::iter::repeat_n(&batches, 5).flatten() {
            m.apply(Event::Batch {
                run_id: m.run_id(),
                stmt: 0,
                batch: batch.clone(),
            });
        }
        m.results()[0].store.rows()
    });
    assert!(loaded > 25_000);
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["5"; 6]);
}

#[gpui_kit::test]
fn rows_asked_for_under_a_filter_are_filtered(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let fx = fixture("", "");
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), RunnerTuning::default()));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(10_000));
        m.run(MANY.into(), cx)
    });
    let counts = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, _| {
            let store = &m.results()[0].store;
            (store.rows(), store.shown())
        })
    };
    wait_real(cx, "the pause", |cx| m.read_with(cx, |m, _| m.has_more()));
    let (first, _) = counts(cx);
    narrow(cx, &m, 0, 0, ">4990");
    assert_eq!(counts(cx), (first, 0));
    m.update(cx, |m, _| m.pull());
    wait_real(cx, "the next batch", |cx| {
        m.read_with(cx, |m, _| m.has_more())
    });
    let (rows, shown) = counts(cx);
    assert!(rows > first && rows < 5_000 && shown == 0, "{rows} {shown}");
    m.update(cx, |m, _| m.fetch_all());
    wait_real(cx, "every row", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    assert_eq!(counts(cx), (5_000, 10));
}

#[test]
fn the_pause_says_why() {
    let p = AutoPause::LocalFilter;
    assert_eq!(
        auto_pause_text(p),
        "Auto-load paused while columns are filtered"
    );
    assert_eq!(auto_pause_short(p), "auto-load paused");
    assert_eq!(auto_pause_compact(p), None, "an icon, as for a local sort");
}

#[gpui_kit::test]
fn one_scan_at_a_time_searches_a_burst(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let mark = |m: &TabModel| m.results()[0].store.filter_mark();
    let before = m.read_with(cx, |m, _| mark(m));
    m.update(cx, |m, cx| {
        for id in 10..20 {
            loaded_filter::arrive(m, &format!("SELECT {id} AS id, 'ann' AS name, 'n' AS note"));
            m.search_new(cx);
        }
        let store = &m.results()[0].store;
        assert_eq!(
            (store.rows(), store.searched()),
            (13, 3),
            "none is tested here"
        );
        assert_eq!(store.shown(), 2);
    });
    cx.run_until_parked();
    m.read_with(cx, |m, _| {
        let store = &m.results()[0].store;
        assert_eq!((store.searched(), store.shown()), (13, 12));
        assert_eq!(mark(m), before);
    });
}
