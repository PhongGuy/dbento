//! Rows arriving on a sorted result: a job places them, and what reads the result meanwhile.
use crate::support;
use crate::support::loaded_filter::{arrive, firsts, narrow, queried};
use crate::support::{MANY, fixture, spec, wait_real};
use dbento_app::tab_model::{AutoPause, TabModel};
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext};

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
