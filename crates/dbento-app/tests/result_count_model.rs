//! The tab tracks one result count: which results offer it, why one is off, its progress,
//! how it ended, and the late end a re-run drops.
use crate::support::{fixture, init_tokio, ready, spec, wait_prompt, wait_real};
use dbento_app::export::file_options;
use dbento_app::runner::{CountFailed, Event, RunnerTuning, StatementEnd};
use dbento_app::tab_model::{
    COUNT_BUSY, COUNT_IN_TXN, COUNT_LOADING, COUNT_REFUSED, COUNT_WRITES, CapView, CountState,
    CountTool, EarlierCount, Expiry, SaveState, ScrollLoad, TabModel,
};
use dbento_core::export::{CountError, ExportFormat};
use dbento_core::{Engine, TransactionMode};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::time::SystemTime;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, x); INSERT INTO t(x) VALUES (1),(2),(3);";
const BIG: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, x); \
    WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2500) INSERT INTO t(x) SELECT n FROM r;";
const FIVE_K: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r";
/// One row that takes a second or more to compute, so the statement before it ends first.
const SLOW_ONE_ROW: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2000000) SELECT count(*) FROM r";

fn model(cx: &mut TestAppContext, fx: &crate::support::Fx) -> Entity<TabModel> {
    init_tokio(cx);
    cx.new(|_| TabModel::new(spec(fx, "lite")))
}

fn run_to_end(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
}

/// Runs `sql` at a `cap`-row limit and waits for it to park there.
fn parked(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str, cap: u64) {
    m.update(cx, |m, _| m.set_max_rows(Some(cap)));
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
}

fn state(cx: &mut TestAppContext, m: &Entity<TabModel>) -> CountState {
    m.read_with(cx, |m, _| m.results()[0].count.clone())
}

fn wait_state(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    what: &str,
    done: impl Fn(&CountState) -> bool,
) {
    wait_real(cx, what, |cx| {
        m.read_with(cx, |m, _| done(&m.results()[0].count))
    });
}

#[gpui_kit::test]
fn a_capped_read_offers_a_count_and_a_complete_one_hides_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run_to_end(cx, &m, "SELECT x FROM t");
    m.read_with(cx, |m, _| {
        assert!(
            m.count_offer(0).is_none(),
            "a complete result already has its count"
        )
    });
    parked(cx, &m, "SELECT x FROM t", 2);
    m.read_with(cx, |m, _| assert!(matches!(m.count_offer(0), Some(Ok(_)))));
}

#[gpui_kit::test]
fn a_write_and_an_open_transaction_turn_the_count_off_with_a_reason(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, _| m.set_max_rows(Some(2)));
    run_to_end(cx, &m, "INSERT INTO t(x) SELECT x FROM t RETURNING x");
    m.read_with(cx, |m, _| {
        let end = format!("{:?}", m.results()[0].store.end());
        assert!(matches!(m.count_offer(0), Some(Err(COUNT_WRITES))), "{end}");
    });
    let manual = cx.new(|_| TabModel::new(spec(&fx, "lite")));
    assert!(manual.update(cx, |m, cx| m.set_txn_mode(TransactionMode::Manual, cx)));
    run_to_end(cx, &manual, "INSERT INTO t(x) VALUES (9)");
    assert!(
        manual.read_with(cx, |m, _| m.txn().open()),
        "the insert left the transaction open"
    );
    parked(cx, &manual, "SELECT x FROM t", 2);
    manual.read_with(cx, |m, _| {
        assert!(matches!(m.count_offer(0), Some(Err(COUNT_IN_TXN))))
    });
}

#[gpui_kit::test]
fn a_count_shows_progress_and_cancel_leaves_at_least(cx: &mut TestAppContext) {
    // Read-only, so the count's cut of the parked result settles instead of draining.
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, HUGE, 1_000);
    assert!(
        m.update(cx, |m, cx| m.start_count(0, cx)),
        "the count starts"
    );
    wait_state(
        cx,
        &m,
        "progress",
        |s| matches!(s, CountState::Counting { rows, .. } if *rows > 0),
    );
    m.read_with(cx, |m, _| {
        assert!(m.ticking(), "the elapsed time moves");
        assert_eq!(m.counting(), Some(0));
    });
    m.update(cx, |m, _| m.cancel_count());
    wait_state(
        cx,
        &m,
        "the cancel",
        |s| matches!(s, CountState::Cancelled { at_least } if *at_least > 0),
    );
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.rows(), 1_000, "the loaded rows stay");
        assert!(m.counting().is_none() && !m.ticking());
    });
}

#[gpui_kit::test]
fn a_count_ends_with_the_exact_total(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        !matches!(s, CountState::Idle | CountState::Counting { .. })
    });
    let s = state(cx, &m);
    assert!(
        matches!(
            s,
            CountState::Done {
                rows: 5_000,
                extra_results: 0,
                stale: false,
                ..
            }
        ),
        "{s:?}"
    );
}

#[gpui_kit::test]
fn a_rerun_drops_the_late_end_of_its_count(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, HUGE, 1_000);
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(
        cx,
        &m,
        "progress",
        |s| matches!(s, CountState::Counting { rows, .. } if *rows > 0),
    );
    let CountState::Counting { id, .. } = state(cx, &m) else {
        panic!("counting")
    };
    // Another count's events never touch this one.
    m.update(cx, |m, _| {
        m.apply(Event::CountProgress {
            count_id: id + 1,
            rows: 7,
        });
        m.apply(Event::CountDone {
            count_id: id + 1,
            result: Err(CountFailed::SessionReopened),
        });
    });
    assert!(
        matches!(state(cx, &m), CountState::Counting { id: got, rows, .. } if got == id && rows != 7)
    );
    // The old count's end, delivered after the re-run built new results, is dropped by its id.
    run_to_end(cx, &m, "SELECT 1");
    m.update(cx, |m, _| {
        m.apply(Event::CountProgress {
            count_id: id,
            rows: 9,
        });
        m.apply(Event::CountDone {
            count_id: id,
            result: Err(CountFailed::SessionReopened),
        });
    });
    assert_eq!(
        state(cx, &m),
        CountState::Idle,
        "the new result never takes the old count's end"
    );
}

/// Starts a count of result 0 and answers it Busy at once, as a runner that refused it does.
fn refused_count(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| {
        assert!(m.start_count(0, cx), "the count starts");
        let CountState::Counting { id, .. } = m.results()[0].count else {
            panic!("counting")
        };
        m.apply(Event::CountDone {
            count_id: id,
            result: Err(CountFailed::Busy),
        });
    });
}

#[gpui_kit::test]
fn a_refused_count_restores_the_earlier_count_and_says_why(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let fresh = model(cx, &fx);
    parked(cx, &fresh, FIVE_K, 1_000);
    refused_count(cx, &fresh);
    assert_eq!(state(cx, &fresh), CountState::Idle, "no count had run");
    assert_eq!(
        fresh.read_with(cx, |m, _| m.notice().map(str::to_owned)),
        Some(COUNT_REFUSED.to_owned()),
        "the refusal says why"
    );
    let counted = model(cx, &fx);
    parked(cx, &counted, FIVE_K, 1_000);
    assert!(counted.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &counted, "the total", |s| {
        !matches!(s, CountState::Idle | CountState::Counting { .. })
    });
    refused_count(cx, &counted);
    let s = state(cx, &counted);
    assert!(
        matches!(
            s,
            CountState::Done {
                rows: 5_000,
                extra_results: 0,
                stale: false,
                ..
            }
        ),
        "the earlier total stays: {s:?}"
    );
}

#[gpui_kit::test]
fn export_and_count_exclude_each_other(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, HUGE, 1_000);
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    let out = fx.dir.path().join("x.csv");
    m.read_with(cx, |m, _| {
        assert!(m.whole_export(0).is_none(), "no export while counting");
        assert!(m.count_offer(0).is_none(), "one count at a time");
    });
    let to = out.clone();
    let started = m.update(cx, |m, cx| {
        m.start_export(
            0,
            ExportFormat::Csv,
            to,
            file_options(Engine::Sqlite, false),
            cx,
        )
    });
    assert!(!started, "an export waits for the count");
    m.update(cx, |m, _| m.cancel_count());
    wait_state(cx, &m, "the cancel", |s| {
        matches!(s, CountState::Cancelled { .. })
    });
    let to = out.clone();
    assert!(m.update(cx, |m, cx| m.start_export(
        0,
        ExportFormat::Csv,
        to,
        file_options(Engine::Sqlite, false),
        cx
    )));
    m.read_with(cx, |m, _| {
        assert!(m.count_offer(0).is_none(), "no count while exporting")
    });
    assert!(!m.update(cx, |m, cx| m.start_count(0, cx)));
    m.update(cx, |m, _| m.cancel_export());
    wait_real(cx, "the export's end", |cx| {
        m.read_with(cx, |m, _| m.export_end().is_some())
    });
}

#[gpui_kit::test]
fn a_staged_browse_counts_the_committed_rows(cx: &mut TestAppContext) {
    let fx = fixture(BIG, "");
    let m = ready(cx, &fx, "t");
    assert!(
        m.read_with(cx, |m, _| matches!(m.count_offer(0), Some(Ok(_)))),
        "a capped browse offers a count"
    );
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        !matches!(s, CountState::Idle | CountState::Counting { .. })
    });
    let s = state(cx, &m);
    assert!(
        matches!(
            s,
            CountState::Done {
                rows: 2_500,
                extra_results: 0,
                stale: false,
                ..
            }
        ),
        "{s:?}"
    );
    assert!(
        !m.read_with(cx, |m, _| m.edits().is_empty()),
        "the staged edit stays"
    );
}

/// A browse of `t` whose filter is cheap for the first rows and slow past them, so a count of
/// it runs long after the capped browse has parked.
fn slow_count_browse(cx: &mut TestAppContext, fx: &crate::support::Fx) -> Entity<TabModel> {
    let m = model(cx, fx);
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &dbento_app::browse::BrowseEvent, cx| {
            if let dbento_app::browse::BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    let filter = "id <= 1100 OR length(hex(zeroblob(500000 + id))) > 0";
    m.update(cx, |m, cx| {
        m.load_target_filtered(
            dbento_core::RelationRef::new("main", "t"),
            Some(filter.into()),
            cx,
        )
    });
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    m
}

#[gpui_kit::test]
fn a_save_cancels_a_running_count_and_applies_once_it_ends(cx: &mut TestAppContext) {
    let fx = fixture(BIG, "");
    let m = slow_count_browse(cx, &fx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    // The count's open read would fail the save's COMMIT, so no apply may start beside it.
    let mut overlapped = false;
    wait_real(cx, "the save's prompt", |cx| {
        m.read_with(cx, |m, _| {
            let applying = !matches!(m.save_state(), SaveState::Idle | SaveState::Stopping);
            overlapped |= applying && m.counting().is_some();
            m.apply_prompt().is_some()
        })
    });
    assert!(!overlapped, "the apply started while the count still ran");
    assert!(
        matches!(state(cx, &m), CountState::Cancelled { .. }),
        "the save cancelled the count: {:?}",
        state(cx, &m)
    );
}

#[gpui_kit::test]
fn count_is_off_while_a_later_statement_runs(cx: &mut TestAppContext) {
    let fx = fixture(BIG, "read_only = true");
    let m = model(cx, &fx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    let sql = format!("SELECT x FROM t; {SLOW_ONE_ROW}");
    m.update(cx, |m, cx| m.run(sql, cx));
    wait_real(cx, "result 0 truncated while the next runs", |cx| {
        m.read_with(cx, |m, _| {
            let first = m.results().first().map(|r| r.store.end());
            let second_open = m.results().get(1).is_none_or(|r| r.store.end().is_none());
            matches!(first, Some(Some(StatementEnd::Truncated(_)))) && m.running() && second_open
        })
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.count_offer_state(0),
            Some(Err(COUNT_BUSY)),
            "Count waits for the run"
        );
        assert!(
            m.whole_export(0).is_none(),
            "no whole export while the run goes on"
        );
    });
    assert!(
        !m.update(cx, |m, cx| m.start_count(0, cx)),
        "a busy run starts no count"
    );
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        let second = &m.results()[1];
        assert!(
            matches!(second.store.end(), Some(StatementEnd::Complete(_))),
            "the later statement ran to its end: {:?}",
            second.store.end()
        );
        assert_eq!(second.store.rows(), 1, "the later statement's one row");
        assert_eq!(
            m.count_offer_state(0),
            Some(Ok(())),
            "Count is offered once the run ends"
        );
    });
}

#[gpui_kit::test]
fn a_count_on_a_parked_query_offers_run_again(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        assert!(
            matches!(m.results()[0].store.end(), Some(StatementEnd::Truncated(o)) if o.rows == 1_000)
        );
        assert!(m.can_run_again(), "a closed stream re-runs with the next limit");
        assert_eq!(m.scroll_load(0), None, "a query never re-runs by itself");
    });
}

#[gpui_kit::test]
fn count_is_off_while_fetch_all_loads(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 100);
    m.update(cx, |m, _| m.fetch_all());
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.count_offer_state(0),
            Some(Err(COUNT_LOADING)),
            "the fetch still loads"
        );
    });
    assert!(
        !m.update(cx, |m, cx| m.start_count(0, cx)),
        "a loading fetch starts no count"
    );
    wait_real(cx, "the fetch's end", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    m.read_with(cx, |m, _| {
        let r = &m.results()[0];
        assert!(
            matches!(r.store.end(), Some(StatementEnd::Complete(_))),
            "the fetch ran to the end: {:?}",
            r.store.end()
        );
        assert_eq!(r.store.rows(), 5_000, "every row loaded");
        assert!(
            m.count_offer_state(0).is_none(),
            "a complete result hides Count"
        );
    });
}

#[gpui_kit::test]
fn count_is_off_at_the_first_rows_pause(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    init_tokio(cx);
    let tuning = RunnerTuning {
        first_rows: 10,
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), tuning));
    m.update(cx, |m, _| m.set_max_rows(None));
    m.update(cx, |m, cx| m.run(FIVE_K.into(), cx));
    wait_real(cx, "the first-rows pause", |cx| {
        m.read_with(cx, |m, _| m.paused().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.count_offer_state(0),
            Some(Err(COUNT_LOADING)),
            "rows still load"
        );
        assert!(
            m.whole_export(0).is_none(),
            "no whole export while rows load"
        );
    });
}

#[gpui_kit::test]
fn a_browse_whose_target_is_settling_hides_count_even_while_loading(cx: &mut TestAppContext) {
    let fx = fixture(BIG, "");
    let m = ready(cx, &fx, "t");
    assert!(
        m.read_with(cx, |m, _| m.parked_at_cap().is_some()),
        "the browse parks at its cap"
    );
    m.update(cx, |m, _| m.fetch_all());
    let rel = dbento_core::RelationRef::new("main", "t");
    m.update(cx, |m, cx| {
        m.defer_target(rel, dbento_core::Browse::default(), cx)
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.count_offer_state(0),
            None,
            "a browse with no settled target has no Count, busy or not"
        )
    });
}

#[gpui_kit::test]
fn a_count_marks_the_park_it_closed_as_counted(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Ended {
                expired: Some(Expiry::Counted)
            })
        )
    });
}

#[gpui_kit::test]
fn a_refused_count_leaves_no_superseded_mark(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let refusals: [fn() -> CountFailed; 2] =
        [|| CountFailed::SessionReopened, || CountFailed::Busy];
    for refusal in refusals {
        let m = model(cx, &fx);
        parked(cx, &m, FIVE_K, 1_000);
        m.update(cx, |m, cx| {
            assert!(m.start_count(0, cx));
            let CountState::Counting { id, .. } = m.results()[0].count else {
                panic!("counting")
            };
            // The runner answers a Count it will not run with a failed CountDone and no cut.
            m.apply(Event::CountDone {
                count_id: id,
                result: Err(refusal()),
            });
            assert_eq!(m.cap_view(0), Some(CapView::Parked { rows: 1_000 }));
            assert_eq!(
                m.scroll_load(0),
                Some(ScrollLoad::Fetch),
                "the park still fetches"
            );
        });
        // The real runner still counts at the cap and cuts the park; that end is no Count's.
        wait_real(cx, "the run", |cx| {
            m.read_with(cx, |m, _| {
                !m.running() && m.results()[0].store.end().is_some()
            })
        });
        m.read_with(cx, |m, _| {
            assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }))
        });
    }
}

#[gpui_kit::test]
fn a_count_while_fetching_is_refused_and_the_fetch_parks_unmarked(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    m.update(cx, |m, cx| {
        m.fetch_next();
        assert_eq!(m.cap_view(0), Some(CapView::Fetching));
        assert_eq!(m.count_offer_state(0), Some(Err(COUNT_LOADING)));
        assert!(!m.start_count(0, cx), "a fetching result starts no count");
    });
    wait_real(cx, "the fetch's park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.results()[0].store.rows(),
            2_000,
            "the fetch loaded its rows"
        );
        assert_eq!(m.cap_view(0), Some(CapView::Parked { rows: 2_000 }));
        assert_eq!(m.results()[0].count, CountState::Idle);
        assert_eq!(
            m.count_offer_state(0),
            Some(Ok(())),
            "the park offers Count"
        );
    });
}

#[gpui_kit::test]
fn a_count_records_when_it_ended(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    let before = SystemTime::now();
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    let CountState::Done {
        rows,
        extra_results,
        at,
        stale,
    } = state(cx, &m)
    else {
        panic!("done")
    };
    assert_eq!((rows, extra_results, stale), (5_000, 0, false));
    assert!(
        at >= before && at <= SystemTime::now(),
        "{at:?} not between {before:?} and now"
    );
}

#[gpui_kit::test]
fn a_timed_out_count_says_after_how_many_rows(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    m.update(cx, |m, cx| {
        assert!(m.start_count(0, cx));
        let CountState::Counting { id, .. } = m.results()[0].count else {
            panic!("counting")
        };
        m.apply(Event::CountDone {
            count_id: id,
            result: Err(CountFailed::Count(CountError::TimedOut { rows: 8_192 })),
        });
    });
    assert_eq!(
        state(cx, &m),
        CountState::Failed("timed out after 8,192 rows".into())
    );
}

#[gpui_kit::test]
fn a_commit_keeps_the_count_and_marks_it_from_before(cx: &mut TestAppContext) {
    let fx = fixture(BIG, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    let run = m.read_with(cx, |m, _| m.run_id());
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_real(cx, "the commit's re-run", |cx| {
        m.read_with(cx, |m, _| m.run_id() > run && m.parked_at_cap().is_some())
    });
    let s = state(cx, &m);
    assert!(
        matches!(
            s,
            CountState::Done {
                rows: 2_500,
                stale: true,
                ..
            }
        ),
        "the count survives the re-run, marked from before the commit: {s:?}"
    );
    let t = m.read_with(cx, |m, _| m.count_tool(Some(0)));
    assert!(
        matches!(
            t,
            CountTool::Ready {
                done: Some(EarlierCount { stale: true, .. }),
                ..
            }
        ),
        "the toolbar knows the total is from before the commit: {t:?}"
    );
}

#[gpui_kit::test]
fn a_filter_change_drops_the_count(cx: &mut TestAppContext) {
    let fx = fixture(BIG, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    let run = m.read_with(cx, |m, _| m.run_id());
    assert!(m.update(cx, |m, cx| m.apply_filter("id > 10", cx)));
    wait_real(cx, "the filtered run", |cx| {
        m.read_with(cx, |m, _| m.run_id() > run && !m.results().is_empty())
    });
    assert_eq!(state(cx, &m), CountState::Idle);
}

#[gpui_kit::test]
fn a_pending_commit_carry_never_reaches_a_plain_run(cx: &mut TestAppContext) {
    use std::{cell::Cell, rc::Rc};
    let fx = fixture(BIG, "");
    let m = model(cx, &fx);
    // The subscriber stops running browse SQL before the commit, so its carry stays pending.
    let follow = Rc::new(Cell::new(true));
    let gate = Rc::clone(&follow);
    cx.update(|cx| {
        cx.subscribe(&m, move |m, e: &dbento_app::browse::BrowseEvent, cx| {
            if let dbento_app::browse::BrowseEvent::Run(sql) = e
                && gate.get()
            {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| {
        m.load_target(dbento_core::RelationRef::new("main", "t"), cx)
    });
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    follow.set(false);
    m.update(cx, |m, cx| m.commit(cx));
    wait_real(cx, "the commit", |cx| {
        m.read_with(cx, |m, _| m.edits().is_empty())
    });
    m.update(cx, |m, cx| m.clear_browse(cx));
    run_to_end(cx, &m, "SELECT x FROM t");
    assert_eq!(
        state(cx, &m),
        CountState::Idle,
        "a plain run inherits no count"
    );
}

#[gpui_kit::test]
fn a_carry_whose_rerun_was_refused_never_reaches_the_next_browse_run(cx: &mut TestAppContext) {
    use dbento_app::browse::BrowseEvent;
    use dbento_app::tab_model::Fence;
    use std::{cell::Cell, rc::Rc};
    let fx = fixture(BIG, "");
    let m = model(cx, &fx);
    // Armed, the subscriber fences the tab around the commit's re-run, so begin_run refuses it.
    let refuse = Rc::new(Cell::new(false));
    let armed = Rc::clone(&refuse);
    cx.update(|cx| {
        cx.subscribe(&m, move |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                let fenced = armed.replace(false);
                m.update(cx, |m, cx| {
                    if fenced {
                        m.set_fence(Some(Fence::Gone), cx);
                    }
                    m.run(sql, cx);
                    if fenced {
                        m.set_fence(None, cx);
                    }
                });
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| {
        m.load_target(dbento_core::RelationRef::new("main", "t"), cx)
    });
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    refuse.set(true);
    let run = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| m.commit(cx));
    wait_real(cx, "the refused re-run", |cx| {
        m.read_with(cx, |m, _| m.edits().is_empty() && !refuse.get())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.run_id()),
        run,
        "the fenced re-run never started"
    );
    assert!(m.update(cx, |m, cx| m.apply_filter("id > 10", cx)));
    wait_real(cx, "the filtered run", |cx| {
        m.read_with(cx, |m, _| m.run_id() > run && !m.results().is_empty())
    });
    assert_eq!(
        state(cx, &m),
        CountState::Idle,
        "a filter change after a refused re-run inherits no count"
    );
}

#[gpui_kit::test]
fn run_again_after_a_count_loads_every_counted_row(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    init_tokio(cx);
    // A short idle complete reads the re-run past its first-rows pause with no click.
    let tuning = RunnerTuning {
        idle_complete: std::time::Duration::from_millis(50),
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), tuning));
    parked(cx, &m, FIVE_K, 100);
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_state(cx, &m, "the total", |s| {
        matches!(s, CountState::Done { .. })
    });
    wait_real(cx, "the closed stream", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.can_run_again())
    });
    let run = m.read_with(cx, |m, _| m.run_id());
    assert!(m.update(cx, |m, cx| m.run_again(cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.max_rows()),
        Some(10_000),
        "the step that holds 5,000, not 1,000"
    );
    wait_real(cx, "every row", |cx| {
        m.read_with(cx, |m, _| {
            m.run_id() > run
                && !m.running()
                && m.results().first().is_some_and(|r| r.store.rows() == 5_000)
        })
    });
}
