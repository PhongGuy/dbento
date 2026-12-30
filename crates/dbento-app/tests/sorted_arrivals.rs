//! Rows arriving on a sorted result: a job places them, and what reads the result meanwhile.
use crate::support;
use crate::support::filter::pane;
use crate::support::loaded_filter::{arrive, firsts, narrow, queried, queried_with};
use crate::support::{
    MANY, Opened, click_id, fixture, grid_table, has_tip, hover, label_of, opened, present, resize,
    spec, wait_real,
};
use dbento_app::grid_menu::{GridTarget, menu_sections};
use dbento_app::results::ResultStore;
use dbento_app::results_pane::sorting_in_text;
use dbento_app::tab_model::{AutoPause, SORTING_IN_DELAY, TabModel};
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext, px};
use std::time::Duration;

/// Two rows as a stream brings them, one above and one between the three loaded rows, and the job
/// they ask for.
fn two_more(m: &mut TabModel, cx: &mut Context<TabModel>) {
    arrive(
        m,
        "SELECT 9 AS id, 'hanna' AS name, 'n' AS note UNION ALL SELECT 2, 'cy', 'n'",
    );
    m.search_new(cx);
}
fn sort(cx: &mut TestAppContext, m: &Entity<TabModel>, sort: Option<bool>) {
    let sorted = m.update(cx, |m, cx| m.sort_loaded(0, 0, sort, cx));
    assert!(sorted, "the loaded rows sort");
}
fn waiting(cx: &mut TestAppContext, m: &Entity<TabModel>) -> u64 {
    m.read_with(cx, |m, _| m.results()[0].store.unsearched())
}

#[gpui_kit::test]
fn a_job_places_the_rows_that_arrive_on_a_sorted_result(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    m.update(cx, |m, cx| {
        two_more(m, cx);
        let store = &m.results()[0].store;
        assert_eq!((store.rows(), store.shown(), store.unsearched()), (5, 3, 2));
        assert!(!store.holds_filter() && !store.awaits_other_filter());
        // These come while the job is on its way.
        two_more(m, cx);
    });
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["9", "9", "3", "2", "2", "2", "1"]);
    assert_eq!(waiting(cx, &m), 0);
}

#[gpui_kit::test]
fn a_job_that_only_sorts_pauses_loading_as_the_sort_does(cx: &mut TestAppContext) {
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
    sort(cx, &m, Some(true));
    m.update(cx, |m, cx| {
        arrive(m, "SELECT 5000 AS x");
        m.search_new(cx);
        assert_eq!(m.results()[0].store.unsearched(), 1);
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::LocalSort));
    });
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0)[..2], ["5000", "1000"]);
}

#[gpui_kit::test]
fn what_ends_the_job_still_places_every_row(cx: &mut TestAppContext) {
    type Ends = fn(&mut TabModel, &mut Context<TabModel>);
    let ways: [(&str, Ends, [&str; 5]); 4] = [
        (
            "the filter cleared",
            |m, cx| m.clear_loaded_filters(0, cx),
            ["9", "3", "2", "2", "1"],
        ),
        (
            "its field emptied",
            |m, cx| {
                assert!(m.type_loaded(0, 1, "", cx));
                m.apply_loaded(0, cx);
            },
            ["9", "3", "2", "2", "1"],
        ),
        (
            "cleared and sorted the other way",
            |m, cx| {
                m.clear_loaded_filters(0, cx);
                assert!(m.sort_loaded(0, 0, Some(false), cx));
            },
            ["1", "2", "2", "3", "9"],
        ),
        (
            "cleared and back to loaded order",
            |m, cx| {
                m.clear_loaded_filters(0, cx);
                assert!(m.sort_loaded(0, 0, None, cx));
            },
            ["1", "2", "3", "9", "2"],
        ),
    ];
    for (what, ends, want) in ways {
        let o = queried(cx);
        let m = o.model(cx);
        sort(cx, &m, Some(true));
        narrow(cx, &m, 0, 1, "ann");
        m.update(cx, |m, cx| {
            two_more(m, cx);
            ends(m, cx);
        });
        cx.run_until_parked();
        assert_eq!(firsts(cx, &m, 0), want, "{what}");
        assert_eq!(waiting(cx, &m), 0, "{what}");
    }
}

#[gpui_kit::test]
fn a_sort_changed_under_a_filter_still_shows_the_rows_that_arrived(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    narrow(cx, &m, 0, 1, "an");
    m.update(cx, |m, cx| {
        two_more(m, cx);
        assert!(m.sort_loaded(0, 0, Some(false), cx));
    });
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["1", "3", "9"]);
    assert_eq!(waiting(cx, &m), 0);
}

#[gpui_kit::test]
fn a_new_run_drops_the_answer(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    m.update(cx, two_more);
    o.run(cx, support::loaded_filter::QUERY);
    o.idle(cx);
    cx.run_until_parked();
    assert_eq!(firsts(cx, &m, 0), ["1", "2", "3"]);
}

#[gpui_kit::test]
fn rows_released_under_a_job_stay_gone(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    m.update(cx, |m, cx| {
        two_more(m, cx);
        m.close_result(0, cx);
    });
    cx.run_until_parked();
    m.read_with(cx, |m, _| {
        let store = &m.results()[0].store;
        assert!(store.released());
        assert_eq!(
            (store.shown(), store.unsearched(), store.heap_bytes()),
            (0, 0, 0)
        );
        assert_eq!(store.received(), 5);
    });
}

/// The three rows sorted by id descending, and two more that wait with no job on its way.
fn gap(cx: &mut TestAppContext) -> Opened {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    late(cx, &m);
    o
}
/// [`two_more`] rows for which no job is asked.
fn late(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| {
        arrive(
            m,
            "SELECT 9 AS id, 'hanna' AS name, 'n' AS note UNION ALL SELECT 2, 'cy', 'n'",
        );
        cx.notify();
    });
    cx.run_until_parked();
}
/// Exports the loaded rows as CSV: what the dialog offers, the notice and the file.
fn export(cx: &mut TestAppContext, o: &Opened) -> (Option<String>, String, String) {
    click_id(cx, o.win, "result-export");
    let scope = label_of(cx, o.win, "export-scope-loaded");
    let out = o.files.path().join("rows.csv");
    let target = out.clone();
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| present(cx, o.win, "notice"));
    let notice = label_of(cx, o.win, "notice").unwrap();
    (scope, notice, std::fs::read_to_string(&out).unwrap())
}

#[gpui_kit::test]
fn an_export_writes_the_rows_that_still_wait_in_their_place(cx: &mut TestAppContext) {
    // Only a read-only connection is offered the whole result, and so the choice that counts.
    let o = queried_with(cx, "read_only = true");
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    late(cx, &m);
    let (scope, notice, written) = export(cx, &o);
    assert_eq!(scope.as_deref(), Some("Loaded rows (5)"));
    assert_eq!(notice, "Exported 5 rows to rows.csv");
    assert_eq!(
        written,
        "id,name,note\n9,hanna,n\n3,Joanna,y\n2,bob,\n2,cy,n\n1,ann,x\n"
    );
    assert_eq!(waiting(cx, &m), 2, "the shown rows were left alone");
}

#[gpui_kit::test]
fn a_filtered_export_still_admits_the_rows_not_searched(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    narrow(cx, &m, 0, 1, "an");
    late(cx, &m);
    let (_, notice, written) = export(cx, &o);
    assert_eq!(
        notice,
        "Exported 2 filtered rows to rows.csv; the column filters left out 1 loaded row. \
         2 loaded rows were not searched yet."
    );
    assert_eq!(written, "id,name,note\n3,Joanna,y\n1,ann,x\n");
}

#[gpui_kit::test]
fn a_column_copy_holds_the_rows_that_still_wait(cx: &mut TestAppContext) {
    let o = gap(cx);
    grid_table(cx, &o).update(cx, |t, cx| t.set_selection(TableSelection::Column(1), cx));
    cx.run_until_parked();
    let pane = pane(cx, &o);
    let copied = pane.update(cx, |p, cx| p.copy_selection(cx));
    assert_eq!(copied.as_deref(), Some("9\n3\n2\n2\n1"));
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.copy_selection_as_insert(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let sql = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    let ids: Vec<usize> = ["9", "3", "1"].map(|id| sql.find(id).expect(id)).into();
    assert!(ids.is_sorted(), "{sql}");
    // A row still copies as it is shown.
    grid_table(cx, &o).update(cx, |t, cx| t.set_selection(TableSelection::Row(0), cx));
    cx.run_until_parked();
    let copied = pane.update(cx, |p, cx| p.copy_selection(cx));
    assert_eq!(copied.as_deref(), Some("3\tJoanna\ty"));
}

#[gpui_kit::test]
fn a_sort_over_no_rows_offers_the_ones_that_arrive(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS id, 'a' AS name, 'n' AS note WHERE 0");
    o.idle(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    late(cx, &m);
    let offered = m.read_with(cx, |m, cx| {
        let sections = menu_sections(m, 0, GridTarget::Header(1), cx);
        let mut entries = sections.into_iter().flat_map(|s| s.entries);
        entries.all(|e| e.enabled || !(e.id == "grid-menu-export" || e.id == "grid-menu-copy"))
    });
    assert!(offered, "export and copy take the waiting rows");
    let (_, _, written) = export(cx, &o);
    assert_eq!(written, "id,name,note\n9,hanna,n\n2,cy,n\n");
}

const LINE: &str = "sorting-in";

#[gpui_kit::test]
fn the_footer_names_waiting_rows_only_once_they_have_waited(cx: &mut TestAppContext) {
    let o = gap(cx);
    let m = o.model(cx);
    let line = |cx: &mut TestAppContext| label_of(cx, o.win, LINE);
    let rows = label_of(cx, o.win, "footer-rows");
    assert_eq!(rows.as_deref(), Some("5 rows"), "all are counted at once");
    m.update(cx, TabModel::time_waiting);
    cx.executor()
        .advance_clock(SORTING_IN_DELAY - Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(line(cx), None);
    // More rows on the way do not start the wait over.
    m.update(cx, |m, cx| {
        arrive(m, "SELECT 7 AS id, 'gil' AS name, 'n' AS note");
        m.time_waiting(cx);
    });
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(
        line(cx).as_deref(),
        Some("3 loaded rows are being sorted in")
    );
    m.update(cx, TabModel::search_new);
    cx.run_until_parked();
    assert_eq!(line(cx), None, "none waits");
    // The next wait begins anew.
    late(cx, &m);
    m.update(cx, TabModel::time_waiting);
    cx.run_until_parked();
    assert_eq!(line(cx), None);
}

/// A parked, sorted result, whose footer is the busiest one: the line is whole at every width, as
/// its words or as an icon that still says them.
#[gpui_kit::test]
fn the_waiting_rows_line_is_whole_at_every_width(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    wait_real(cx, "the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    sort(cx, &m, Some(true));
    m.update(cx, |m, cx| {
        arrive(m, "SELECT 5000 AS x");
        m.time_waiting(cx);
    });
    cx.executor().advance_clock(SORTING_IN_DELAY);
    let text = "1 loaded row is being sorted in";
    let mut icons = Vec::new();
    for w in [2_400., 1_280., 900., 700., 480.] {
        resize(cx, &o, w);
        assert_eq!(label_of(cx, o.win, LINE).as_deref(), Some(text), "{w} px");
        let [line, items, footer] = [LINE, "footer-items", "result-footer"].map(|id| {
            cx.update_window(o.win, |_, w, cx| {
                w.render_frame(cx);
                w.find(id).bounds()
            })
            .unwrap()
        });
        assert!(
            line.size.width > px(8.)
                && line.left() >= items.left() - px(0.5)
                && line.right() <= items.right() + px(0.5)
                && line.top() >= footer.top()
                && line.bottom() <= footer.bottom(),
            "at {w} px {line:?} is cut by {items:?} in {footer:?}"
        );
        if line.size.width <= px(14.) {
            assert!(has_tip(cx, &o, LINE), "the icon at {w} px says its words");
            assert_eq!(label_of(cx, o.win, "tooltip-text").as_deref(), Some(text));
            hover(cx, o.win, "result-grid");
            icons.push(w);
        }
    }
    assert!(
        icons.contains(&480.) && !icons.contains(&2_400.),
        "{icons:?}"
    );
}

#[gpui_kit::test]
fn a_job_that_lands_at_once_never_reaches_the_footer(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    let mut looks = 0;
    for _ in 0..10 {
        m.update(cx, two_more);
        // Each task on its own, so that the footer is seen between the arrival and the landing.
        while waiting(cx, &m) > 0 {
            let drawn = cx.update_window(o.win, |_, w, cx| {
                w.render_frame(cx);
                w.try_find(LINE).is_some()
            });
            assert!(!drawn.unwrap(), "the wait has only begun");
            looks += 1;
            assert!(cx.executor().tick(), "a job is on its way");
        }
        cx.run_until_parked();
        assert_eq!(label_of(cx, o.win, LINE), None);
    }
    assert!(looks > 10, "{looks} looks while rows waited");
}

#[gpui_kit::test]
fn waiting_rows_under_a_filter_are_named_by_the_filter(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    sort(cx, &m, Some(true));
    narrow(cx, &m, 0, 1, "an");
    late(cx, &m);
    m.update(cx, TabModel::time_waiting);
    cx.executor().advance_clock(SORTING_IN_DELAY);
    cx.run_until_parked();
    assert_eq!(label_of(cx, o.win, LINE), None);
    assert_eq!(
        label_of(cx, o.win, "column-filter-matches").as_deref(),
        Some("2 of 3 loaded rows match, the rest is not searched")
    );
}

#[gpui_kit::test]
fn a_new_run_ends_the_wait_the_footer_names(cx: &mut TestAppContext) {
    let o = gap(cx);
    let m = o.model(cx);
    m.update(cx, TabModel::time_waiting);
    cx.executor().advance_clock(SORTING_IN_DELAY);
    cx.run_until_parked();
    assert!(present(cx, o.win, LINE));
    o.run(cx, support::loaded_filter::QUERY);
    o.idle(cx);
    assert!(!present(cx, o.win, LINE));
    // Rows that wait in the new run have a wait of their own.
    sort(cx, &m, Some(true));
    late(cx, &m);
    m.update(cx, TabModel::time_waiting);
    cx.executor()
        .advance_clock(SORTING_IN_DELAY - Duration::from_millis(1));
    cx.run_until_parked();
    assert!(!present(cx, o.win, LINE), "too early");
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert!(present(cx, o.win, LINE));
}

#[test]
fn the_waiting_text_counts_one_row_as_one() {
    assert_eq!(sorting_in_text(1), "1 loaded row is being sorted in");
    assert_eq!(
        sorting_in_text(1_000),
        "1,000 loaded rows are being sorted in"
    );
}

#[test]
fn only_a_filter_leaves_waiting_rows_untested() {
    let (columns, batches) = support::batches("SELECT 1 AS a");
    let mut s = ResultStore::new(columns);
    s.sort_local(0, true);
    s.push(batches[0].clone());
    assert_eq!((s.unplaced(), s.untested()), (1, 0));
    support::arrange::catch_up(&mut s);
    s.set_column_text(0, "=1", None);
    let job = s.filter_scan();
    support::arrange::land(&mut s, job);
    s.push(batches[0].clone());
    assert_eq!((s.unplaced(), s.untested()), (0, 1));
}
