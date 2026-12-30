//! The footer of an expired browse offers to continue in place, and a continuation that cannot
//! page by key says why.
use crate::support::{
    Opened, grid_offset, grid_table, label_of, launched, present, wait_idle, wait_prompt, wait_real,
};
use dbento_app::results::OwnLimit;
use dbento_app::results_pane::{MORE_ROWS_RELEASED, fetch_next_label, skip_notice};
use dbento_app::runner::{Event, ParkEnd};
use dbento_app::staged::GridRow;
use dbento_app::tab_model::Aftermath;
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::time::Duration;

const BIG: &str = "CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT, b BLOB); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
    INSERT INTO big SELECT x, 'v', x'00' FROM r;";

/// `big` opened as the explorer does, parked at the default 1,000-row cap, then expired.
pub(crate) fn expired_big(cx: &mut TestAppContext, sort: Option<&str>) -> Opened {
    expired_big_by(cx, sort, ParkEnd::Idle)
}

/// As `expired_big`, with the park ended for the reason `by` gives.
fn expired_big_by(cx: &mut TestAppContext, sort: Option<&str>, by: ParkEnd) -> Opened {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    if let Some(column) = sort {
        assert!(
            m.update(cx, |m, cx| m.cycle_sort(column, cx)),
            "the sort cycles"
        );
        wait_real(cx, "the sorted park", |cx| {
            m.read_with(cx, |m, _| {
                m.parked_at_cap().is_some()
                    && m.results()[0]
                        .sql
                        .ends_with(&format!("ORDER BY {column} ASC, id ASC"))
            })
        });
    }
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired { run_id, by });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.continuation().is_some())
    });
    o
}

#[test]
fn the_continuing_note_reads_as_the_spec_says() {
    assert_eq!(
        MORE_ROWS_RELEASED,
        "More rows available (connection released)"
    );
}

#[gpui_kit::test]
fn fetch_next_continues_an_expired_browse_in_place(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    assert_eq!(
        label_of(cx, o.win, "fetch-next").as_deref(),
        Some(fetch_next_label(1_000).as_str())
    );
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(!present(cx, o.win, "raise-limit"));
    assert!(!present(cx, o.win, "run-again"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
}

#[gpui_kit::test]
fn a_count_on_a_parked_browse_leaves_fetch_next_that_loads_more(cx: &mut TestAppContext) {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    cx.update_window(o.win, |_, w, cx| w.click("count", cx))
        .unwrap();
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("1,000 of 5,000 rows")
    });
    wait_real(cx, "the continue offer", |cx| {
        label_of(cx, o.win, "footer-note").as_deref() == Some(MORE_ROWS_RELEASED)
    });
    assert_eq!(
        label_of(cx, o.win, "fetch-next").as_deref(),
        Some(fetch_next_label(1_000).as_str())
    );
    assert!(!present(cx, o.win, "run-again"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000 of 5,000 rows")
    });
    wait_real(cx, "the second park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "fetch-all").as_deref(),
        Some("Fetch all 5,000")
    );
}

#[gpui_kit::test]
fn the_status_bar_says_paused_for_a_browse_that_can_continue(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    assert_eq!(
        label_of(cx, o.win, "status-paused").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(!present(cx, o.win, "status-truncated"));
}

#[gpui_kit::test]
fn a_refused_sort_continuation_says_why(cx: &mut TestAppContext) {
    let o = expired_big(cx, Some("b"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    let want = skip_notice(1_000);
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").as_deref() == Some(want.as_str())
    });
}

#[gpui_kit::test]
fn a_keyed_sorted_continuation_shows_no_notice(cx: &mut TestAppContext) {
    let o = expired_big(cx, Some("v"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
    assert!(
        !present(cx, o.win, "notice"),
        "a keyed continuation says nothing"
    );
}

fn scroll_to_end(cx: &mut TestAppContext, o: &Opened) {
    grid_table(cx, o).update(cx, |t, cx| t.scroll_to_row(999, cx));
    assert!(present(cx, o.win, "result-grid"), "the grid renders");
    assert_ne!(grid_offset(cx, o), 0.0, "the grid did not scroll");
}

#[gpui_kit::test]
fn scrolling_to_the_end_continues_an_expired_browse(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    let m = o.model(cx);
    let before = m.read_with(cx, |m, _| m.run_id());
    scroll_to_end(cx, &o);
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
    assert!(
        m.read_with(cx, |m, _| m.run_id()) > before,
        "a keyset continuation ran"
    );
}

#[gpui_kit::test]
fn scrolling_continues_a_keyed_sorted_browse(cx: &mut TestAppContext) {
    let o = expired_big(cx, Some("v"));
    let m = o.model(cx);
    let before = m.read_with(cx, |m, _| m.run_id());
    scroll_to_end(cx, &o);
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
    assert!(
        m.read_with(cx, |m, _| m.run_id()) > before,
        "a keyed continuation ran"
    );
}

// A guard: it passes on unchanged code too, and must keep passing once scrolling loads.
#[gpui_kit::test]
fn scrolling_never_continues_a_refused_sort(cx: &mut TestAppContext) {
    let o = expired_big(cx, Some("b"));
    let m = o.model(cx);
    let before = m.read_with(cx, |m, _| m.run_id());
    scroll_to_end(cx, &o);
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(present(cx, o.win, "result-grid"));
    }
    assert_eq!(m.read_with(cx, |m, _| m.run_id()), before);
    assert_eq!(
        label_of(cx, o.win, "footer-rows").as_deref(),
        Some("1,000+ rows")
    );
}

#[gpui_kit::test]
fn a_browse_closed_by_its_lifetime_continues_in_place(cx: &mut TestAppContext) {
    let o = expired_big_by(cx, None, ParkEnd::Lifetime(Duration::from_secs(300)));
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(!present(cx, o.win, "run-again"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
}

fn loaded(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.model(cx)
        .read_with(cx, |m, _| m.results().first().map_or(0, |r| r.store.rows()))
}

/// A parked browse scrolled to its end, which loads a second page and parks again.
fn scrolled_to_a_second_page(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    scroll_to_end(cx, o);
    wait_real(cx, "the scrolled page", |cx| {
        present(cx, o.win, "result-grid")
            && loaded(cx, o) == 2_000
            && m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
}

/// Waits for a fresh browse run to park, then checks no second page follows by itself.
fn one_page_at_the_top(
    cx: &mut TestAppContext,
    o: &Opened,
    sql_has: &str,
    sql_lacks: Option<&str>,
) {
    let m = o.model(cx);
    wait_real(cx, "the fresh park", |cx| {
        present(cx, o.win, "result-grid")
            && m.read_with(cx, |m, _| {
                m.parked_at_cap().is_some()
                    && m.results()[0].sql.contains(sql_has)
                    && !sql_lacks.is_some_and(|s| m.results()[0].sql.contains(s))
            })
    });
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(present(cx, o.win, "result-grid"), "the grid renders");
    }
    assert!(
        m.read_with(cx, |m, _| m.parked_at_cap().is_some()),
        "no fetch started by itself"
    );
    assert_eq!(loaded(cx, o), 1_000, "a fresh browse loads one page");
    assert_eq!(grid_offset(cx, o), 0.0, "a fresh browse starts at the top");
}

#[gpui_kit::test]
fn a_filter_applied_from_a_scrolled_browse_loads_one_page(cx: &mut TestAppContext) {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    scrolled_to_a_second_page(cx, &o);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.apply_filter("id > 0", cx)));
    one_page_at_the_top(cx, &o, "id > 0", None);
}

#[gpui_kit::test]
fn a_filter_cleared_from_a_scrolled_browse_loads_one_page(cx: &mut TestAppContext) {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.apply_filter("id > 0", cx)));
    one_page_at_the_top(cx, &o, "id > 0", None);
    scrolled_to_a_second_page(cx, &o);
    assert!(m.update(cx, |m, cx| m.apply_filter("", cx)));
    one_page_at_the_top(cx, &o, "big", Some("id > 0"));
}

/// A parked browse scrolled to the middle of its first page, and that offset.
fn mid_page(cx: &mut TestAppContext) -> (Opened, f32) {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    grid_table(cx, &o).update(cx, |t, cx| t.scroll_to_row(500, cx));
    assert!(present(cx, o.win, "result-grid"), "the grid renders");
    let y = grid_offset(cx, &o);
    assert_ne!(y, 0.0, "the grid did not scroll");
    (o, y)
}

/// Saves and commits the staged edits, then waits for the browse re-run to park again.
fn committed(cx: &mut TestAppContext, o: &Opened) {
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    wait_real(cx, "the re-run's park", |cx| {
        present(cx, o.win, "result-grid") && m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(present(cx, o.win, "result-grid"), "the grid renders");
    }
    assert!(
        m.read_with(cx, |m, _| m.parked_at_cap().is_some()),
        "no fetch started by itself"
    );
    assert_eq!(loaded(cx, o), 1_000, "the re-run loads one page");
}

#[gpui_kit::test]
fn a_commit_from_mid_page_keeps_the_offset(cx: &mut TestAppContext) {
    let (o, y) = mid_page(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(500, 1, "w", cx)));
    committed(cx, &o);
    assert_eq!(
        grid_offset(cx, &o),
        y,
        "the commit's re-run keeps its place"
    );
}

// A delete leaves no kept rows and nothing was counted, so no other carry marks the re-run.
#[gpui_kit::test]
fn a_delete_commit_from_mid_page_keeps_the_offset(cx: &mut TestAppContext) {
    let (o, y) = mid_page(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.delete_rows(&[GridRow::Loaded(500)], cx)));
    committed(cx, &o);
    assert_eq!(
        grid_offset(cx, &o),
        y,
        "the commit's re-run keeps its place"
    );
}

#[gpui_kit::test]
fn a_filter_after_a_kept_commit_starts_at_the_top(cx: &mut TestAppContext) {
    let (o, _) = mid_page(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(500, 1, "w", cx)));
    committed(cx, &o);
    scrolled_to_a_second_page(cx, &o);
    assert!(m.update(cx, |m, cx| m.apply_filter("id > 0", cx)));
    one_page_at_the_top(cx, &o, "id > 0", None);
}

// A guard: a continuation appends below the rows in view, so the grid keeps its offset.
#[gpui_kit::test]
fn a_scrolled_continuation_keeps_the_offset(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    scroll_to_end(cx, &o);
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(present(cx, o.win, "result-grid"));
    }
    assert_ne!(grid_offset(cx, &o), 0.0, "a continuation keeps the scroll");
}

#[gpui_kit::test]
fn a_browse_ended_at_its_auto_load_limit_says_so_and_still_continues(cx: &mut TestAppContext) {
    let o = expired_big_by(cx, None, ParkEnd::AutoLoad(OwnLimit::Rows(500_000)));
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Loading stopped at the auto-load limit of 500,000 rows")
    );
    assert!(!present(cx, o.win, "auto-pause-raise-limit"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
}

#[gpui_kit::test]
fn a_browse_ended_for_memory_says_so_and_still_continues(cx: &mut TestAppContext) {
    let o = expired_big_by(cx, None, ParkEnd::Memory);
    o.model(cx).update(cx, |m, cx| {
        m.set_total_cap(Some(1));
        assert!(m.auto_load_paused(0).is_some(), "the total also pauses it");
        cx.notify();
    });
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Loading stopped: open results reached the memory limit")
    );
    assert!(!present(cx, o.win, "auto-load-paused"), "one reason, once");
    assert!(present(cx, o.win, "auto-pause-raise-limit"));
    assert!(!present(cx, o.win, "run-again"));
    assert!(!present(cx, o.win, "raise-limit"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
}

/// A late failure outranks the offer to continue, which stays; continuing clears the failure.
#[gpui_kit::test]
fn a_late_failure_outranks_the_continuing_note(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(0),
            message: "boom".into(),
        });
        cx.notify();
    });
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("failed afterwards: boom")
    );
    assert!(
        !present(cx, o.win, "status-paused"),
        "the status bar offers no more rows beside a failure"
    );
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
    assert_ne!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("failed afterwards: boom")
    );
}

/// The runner answers a refused run with no statement event, so nothing newer replaces the failure.
#[gpui_kit::test]
fn a_refused_continuation_keeps_the_late_failure(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(0),
            message: "boom".into(),
        });
        assert!(m.continue_browse(cx), "the continuation is sent");
        let run_id = m.run_id();
        m.apply(Event::SettingsLost { run_id });
        m.apply(Event::RunDone { run_id });
        assert_eq!(m.results()[0].after, Aftermath::Failed("boom".into()));
    });
}
