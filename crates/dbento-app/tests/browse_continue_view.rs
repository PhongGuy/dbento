//! The footer of an expired browse offers to continue in place, and a continuation that cannot
//! page by key says why.
use crate::open_editors::{field, inspected, inspector_form, type_in_field, type_in_inspector};
use crate::open_field_asks::{notice, pane};
use crate::support::{
    Opened, click_id, exec, grid_offset, grid_table, label_of, launched, present, value_of,
    wait_idle, wait_prompt, wait_real,
};
use dbento_app::results::OwnLimit;
use dbento_app::results_pane::{MORE_ROWS_RELEASED, fetch_next_label, skip_notice};
use dbento_app::runner::{Event, ParkEnd};
use dbento_app::staged::GridRow;
use dbento_app::tab_model::{Aftermath, COLUMNS_BLOCKED};
use dbento_core::{EditValue, RelationKind};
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

/// Where text is typed over the first row: its `v` in the grid, its `b` in a form.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Editor {
    Cell,
    Record,
    Inspector,
}
const EDITORS: [Editor; 3] = [Editor::Cell, Editor::Record, Editor::Inspector];

impl Editor {
    fn open(self) -> Option<(usize, String)> {
        let col = if self == Editor::Cell { 1 } else { 2 };
        Some((col, "zz".to_owned()))
    }
    /// The one edit that `correct` leaves, on the first row.
    fn assert_staged(self, cx: &mut TestAppContext, o: &Opened) {
        let (col, want) = match self {
            Editor::Cell => (1, EditValue::Text("right".into())),
            Editor::Record | Editor::Inspector => (2, EditValue::Bytes(vec![10])),
        };
        o.model(cx).read_with(cx, |m, _| {
            assert_eq!(m.edits().len(), 1, "{self:?}");
            assert_eq!(m.edits().cell(0, col), Some(&want), "{self:?}");
        });
    }
}

/// Types `zz`, which a BLOB does not take, so a form stages it only once it is corrected.
fn type_zz(cx: &mut TestAppContext, o: &Opened, editor: Editor) {
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    match editor {
        Editor::Cell => {
            let pane = pane(cx, o);
            cx.update_window(o.win, |_, w, cx| {
                assert!(pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx)), "opens");
                w.render_frame(cx);
                w.input("zz", cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        Editor::Record => type_in_field(cx, o, 2, "zz"),
        Editor::Inspector => type_in_inspector(cx, o),
    }
    assert_eq!(typed(cx, o, editor), editor.open(), "{editor:?}");
}
/// The open field's column and text.
fn typed(cx: &mut TestAppContext, o: &Opened, editor: Editor) -> Option<(usize, String)> {
    match editor {
        Editor::Cell => pane(cx, o).read_with(cx, |p, cx| {
            let (row, col) = p.editing()?;
            assert_eq!(row, 0, "the row it was opened on");
            Some((col, p.cell_editor().read(cx).value().to_string()))
        }),
        Editor::Record => field(cx, o),
        Editor::Inspector => inspected(cx, o),
    }
}
/// Corrects the open field's text and stages it.
fn correct(cx: &mut TestAppContext, o: &Opened, editor: Editor) {
    let pane = pane(cx, o);
    let form = match editor {
        Editor::Cell => None,
        Editor::Record => Some(pane.read_with(cx, |p, _| p.record_form().clone())),
        Editor::Inspector => Some(inspector_form(cx, o)),
    };
    cx.update_window(o.win, |_, w, cx| {
        if let Some(form) = form {
            let input = form.read(cx).editor().clone();
            input.update(cx, |e, cx| e.set_value("\\x0a", w, cx));
        } else {
            let input = pane.read(cx).cell_editor().clone();
            input.update(cx, |e, cx| e.set_value("right", w, cx));
        }
        pane.update(cx, |p, cx| p.stage_open_editors(w, cx));
    })
    .unwrap();
    cx.run_until_parked();
}
/// Asks for the next page by a scroll or by Fetch next. The record view has no grid to scroll, and
/// a click would stage what is typed in a cell.
fn next_page(cx: &mut TestAppContext, o: &Opened, scrolls: bool, editor: Editor) {
    match (scrolls, editor) {
        (false, Editor::Cell) => {
            let m = o.model(cx);
            assert!(m.update(cx, |m, cx| m.continue_browse(cx)), "continues");
        }
        (false, Editor::Record | Editor::Inspector) => click_id(cx, o.win, "fetch-next"),
        (true, Editor::Record) => {
            let m = o.model(cx);
            let loads = m.update(cx, |m, cx| m.load_on_scroll_at(0, -800., cx));
            assert!(loads, "a scroll loads");
        }
        (true, Editor::Cell | Editor::Inspector) => scroll_to_end(cx, o),
    }
}

#[gpui_kit::test]
fn open_text_outlives_the_next_page_and_is_saved_to_its_own_row(cx: &mut TestAppContext) {
    for editor in EDITORS {
        for scrolls in [true, false] {
            let what = format!("{editor:?}, scrolls: {scrolls}");
            let o = expired_big(cx, None);
            let m = o.model(cx);
            type_zz(cx, &o, editor);
            let before = m.read_with(cx, |m, _| m.run_id());
            next_page(cx, &o, scrolls, editor);
            wait_real(cx, &what, |cx| {
                let _renders = present(cx, o.win, "footer-rows");
                loaded(cx, &o) == 2_000
                    && m.read_with(cx, |m, _| !m.running() || m.parked_at_cap().is_some())
            });
            assert!(m.read_with(cx, |m, _| m.run_id()) > before, "{what}: a run");
            assert_eq!(typed(cx, &o, editor), editor.open(), "{what}");
            assert_eq!(notice(cx, &o), None, "{what}: nothing was dropped");
            correct(cx, &o, editor);
            editor.assert_staged(cx, &o);
            assert!(m.update(cx, |m, cx| m.save(cx)), "{what}: saves");
            wait_prompt(cx, &m);
            m.update(cx, |m, cx| m.commit(cx));
            wait_idle(cx, &m);
            let (col, want) = match editor {
                Editor::Cell => ("v", "right"),
                Editor::Record | Editor::Inspector => ("hex(b)", "0A"),
            };
            assert_eq!(value_of(&o.fx, "big", col, 1), want, "{what}");
            let written =
                o.fx.count("SELECT count(*) FROM big WHERE v <> 'v' OR b <> x'00'");
            assert_eq!(written, 1, "{what}: no other row");
        }
    }
}

#[gpui_kit::test]
fn a_click_on_fetch_next_keeps_what_is_typed_in_a_cell(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    type_zz(cx, &o, Editor::Cell);
    click_id(cx, o.win, "fetch-next");
    wait_real(cx, "the second thousand", |cx| loaded(cx, &o) == 2_000);
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.stage_open_editors(w, cx));
    })
    .unwrap();
    let m = o.model(cx);
    let staged = m.read_with(cx, |m, _| m.edits().cell(0, 1).cloned());
    assert_eq!(staged, Some(EditValue::Text("zz".into())));
}

#[gpui_kit::test]
fn a_page_under_an_open_cell_is_drawn(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    type_zz(cx, &o, Editor::Cell);
    scroll_to_end(cx, &o);
    wait_real(cx, "the second thousand", |cx| {
        present(cx, o.win, "result-grid") && loaded(cx, &o) == 2_000
    });
    grid_table(cx, &o).update(cx, |t, cx| t.scroll_to_row(1_500, cx));
    assert!(present(cx, o.win, "result-grid"));
    assert_eq!(
        label_of(cx, o.win, "cell-1500-0").as_deref(),
        Some("1501"),
        "a row of the new page"
    );
}

/// A page with other columns lands nothing, so the field still names the column it was typed in.
#[gpui_kit::test]
fn open_text_outlives_a_page_whose_columns_changed(cx: &mut TestAppContext) {
    for editor in EDITORS {
        let o = expired_big(cx, None);
        let m = o.model(cx);
        type_zz(cx, &o, editor);
        exec(
            &o.fx,
            "ALTER TABLE big DROP COLUMN v; ALTER TABLE big ADD COLUMN v TEXT",
        );
        next_page(cx, &o, false, editor);
        wait_real(cx, "the changed columns", |cx| {
            m.read_with(cx, |m, _| {
                !m.running() && m.notice() == Some(COLUMNS_BLOCKED)
            })
        });
        assert_eq!(typed(cx, &o, editor), editor.open(), "{editor:?}");
        m.read_with(cx, |m, _| {
            let store = &m.results()[0].store;
            let names: Vec<_> = store.columns().iter().map(|c| c.name()).collect();
            assert_eq!((names, store.rows()), (vec!["id", "v", "b"], 1_000));
        });
        correct(cx, &o, editor);
        editor.assert_staged(cx, &o);
        assert!(!m.update(cx, |m, cx| m.save(cx)), "{editor:?}: not saved");
    }
}

#[gpui_kit::test]
fn a_menu_open_over_the_next_page_acts_on_its_own_cell(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    let m = o.model(cx);
    cx.update_window(o.win, |_, w, cx| w.right_click("cell-1-1", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(m.update(cx, |m, cx| m.load_on_scroll_at(0, -800., cx)));
    wait_real(cx, "the second thousand", |cx| loaded(cx, &o) == 2_000);
    click_id(cx, o.win, "grid-menu-set-null");
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits().len(), 1);
        assert_eq!(m.edits().cell(1, 1), Some(&EditValue::Null));
    });
}

/// A page is a run of its own, so afterwards the run's id is ahead of the run that brought the rows.
#[gpui_kit::test]
fn a_result_picked_after_a_page_is_shown(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    click_id(cx, o.win, "fetch-next");
    wait_real(cx, "the second thousand", |cx| loaded(cx, &o) == 2_000);
    o.run(cx, "SELECT 11 AS a; SELECT 22 AS a");
    wait_real(cx, "both results", |cx| {
        o.model(cx)
            .read_with(cx, |m, _| !m.running() && m.results().len() == 2)
    });
    for ix in [1, 0] {
        click_id(cx, o.win, ("statement-result", ix));
        let at = pane(cx, &o).read_with(cx, |p, cx| (p.displayed(cx), p.subject(cx)));
        assert_eq!(at, (Some(ix), Some(ix)));
    }
}
