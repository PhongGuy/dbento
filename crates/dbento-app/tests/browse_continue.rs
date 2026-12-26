//! An expired browse result continues past its loaded rows: by keyset, unsorted or sorted, and
//! by re-running and skipping when the sort cannot page by key; each ends with exactly the rows
//! of one uncapped run.
use crate::support;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::support::{MANY, browsing, exec, fixture, init_tokio, spec, wait_real};
use dbento_app::browse::BrowseEvent;
use dbento_app::history::HistoryLog;
use dbento_app::link::LinkState;
use dbento_app::results_pane::{skip_notice, summary};
use dbento_app::runner::{Event, RunnerSpec, RunnerTuning, StatementEnd, StopReason};
use dbento_app::staged::{GridRow, sort_cell};
use dbento_app::tab_model::{CapView, Continuation, CountState, Expiry, ScrollLoad, TabModel};
use dbento_core::{
    CellRef, Change, EditValue, History, HistoryEntry, HistoryFilter, RelationRef, Sort,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const LITE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, v TEXT); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO t SELECT x, x % 7, 'v' || x FROM r; \
    CREATE TABLE bt(id INTEGER PRIMARY KEY, g INTEGER, v TEXT, b BLOB); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO bt SELECT x, x % 7, 'v' || x, CAST(x % 7 AS BLOB) FROM r; \
    CREATE TABLE lt(id INTEGER PRIMARY KEY, loose); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO lt SELECT x, CASE WHEN x < 1000 THEN x ELSE CAST(x || CAST(X'ff' AS TEXT) AS BLOB) END FROM r;";
/// Keys without a declared type: numbers, text that is not UTF-8 from the 1,000th row on, and
/// a pair whose second part is NULL in every 1,000th row.
const UNTYPED: &str = "CREATE TABLE n(k PRIMARY KEY, v); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO n SELECT x, 'v' || x FROM r; \
    CREATE TABLE raw(k PRIMARY KEY, v); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO raw SELECT CASE WHEN x < 1000 THEN x ELSE x || CAST(X'ff' AS TEXT) END, x FROM r; \
    CREATE TABLE gap(a, b, PRIMARY KEY (a, b)); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO gap SELECT x, CASE WHEN x % 1000 = 0 THEN NULL ELSE x END FROM r;";
const PG: &str = "CREATE TABLE t(id int PRIMARY KEY, g int, v text); \
    INSERT INTO t SELECT x, x % 7, 'v' || x FROM generate_series(1, 2500) x; \
    CREATE TABLE heap(a int); INSERT INTO heap SELECT x FROM generate_series(1, 2500) x;";

/// No first-rows pause below the cap, and parks that expire after 300 ms.
fn tuning() -> RunnerTuning {
    RunnerTuning {
        first_rows: 100_000,
        park_at_cap: Duration::from_millis(300),
        ..RunnerTuning::default()
    }
}
/// Result 0 has ended and the run is over (`RunDone` applied), so `continuation()` is settled.
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "result 0 to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}
/// Continues until result 0 ends Complete; returns each continuation used.
fn drain(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Vec<Continuation> {
    let mut used = Vec::new();
    loop {
        ended(cx, m);
        let (complete, next) = m.read_with(cx, |m, _| {
            (
                matches!(m.results()[0].store.end(), Some(StatementEnd::Complete(_))),
                m.continuation(),
            )
        });
        if complete {
            return used;
        }
        used.push(next.expect("an expired browse continues"));
        assert!(
            m.update(cx, |m, cx| m.continue_browse(cx)),
            "the browse continues"
        );
        assert!(used.len() < 10, "the browse never completed");
    }
}
fn rows_of(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Vec<Vec<String>> {
    m.read_with(cx, |m, _| {
        let s = &m.results()[0].store;
        (0..s.rows())
            .map(|r| {
                (0..s.columns().len())
                    .map(|c| format!("{:?}", s.cell(r, c)))
                    .collect()
            })
            .collect()
    })
}
fn ids(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Vec<String> {
    m.read_with(cx, |m, _| {
        let s = &m.results()[0].store;
        (0..s.rows())
            .map(|r| match s.cell(r, 0) {
                Some(CellRef::Text(t)) => t.to_owned(),
                other => panic!("an id, got {other:?}"),
            })
            .collect()
    })
}
fn browse_sql_of(cx: &mut TestAppContext, m: &Entity<TabModel>) -> String {
    m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned())
}
/// `sql` run once with no row cap, as `rows_of` reads it.
fn uncapped(cx: &mut TestAppContext, spec: RunnerSpec, sql: &str) -> Vec<Vec<String>> {
    let m = cx.new(|_| TabModel::with_tuning(spec, tuning()));
    m.update(cx, |m, cx| {
        m.set_max_rows(None);
        m.run(sql.to_owned(), cx)
    });
    ended(cx, &m);
    assert!(
        m.read_with(cx, |m, _| matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Complete(_))
        )),
        "the browse ends complete"
    );
    rows_of(cx, &m)
}
fn skips(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Rc<RefCell<Vec<u64>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&seen);
    cx.update(|cx| {
        cx.subscribe(m, move |_, e: &BrowseEvent, _| {
            if let BrowseEvent::Skipped { rows } = e {
                out.borrow_mut().push(*rows);
            }
        })
        .detach();
    });
    seen
}
fn entries(path: &Path) -> Vec<HistoryEntry> {
    History::open(path)
        .map(|h| h.recent(&HistoryFilter::default(), 100))
        .unwrap_or_default()
}
/// The tokio runtime the tab runs on, started for this test.
fn runtime(cx: &mut TestAppContext) -> tokio::runtime::Handle {
    init_tokio(cx);
    cx.update(|cx| dbento_app::tokio_bridge::handle(cx))
}
/// A browse of `public.<table>` on a fresh Postgres database built by `setup`. The caller
/// holds `rt.enter()` for the whole test, since a container's drop needs a runtime.
fn pg_browse(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Handle,
    setup: &str,
    table: &str,
) -> (
    dbento_testkit::PgDb,
    tempfile::TempDir,
    RunnerSpec,
    Entity<TabModel>,
) {
    let (db, dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(setup).await.unwrap() });
    let m = cx.new(|_| TabModel::with_tuning(spec.clone(), tuning()));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| {
        m.load_target(RelationRef::new("public", table), cx)
    });
    (db, dir, spec, m)
}

#[test]
fn the_skip_notice_reads_as_the_spec_says() {
    assert_eq!(
        skip_notice(1_000),
        "This browse cannot continue by key, so Dbento re-read the table from the start and skipped the 1,000 rows already loaded; rows changed since may repeat or be missed."
    );
}

#[gpui_kit::test]
fn an_unsorted_browse_continues_by_keyset_and_matches_one_uncapped_run(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let log = cx.new(|_| HistoryLog::new(path.clone()));
    m.update(cx, |m, _| m.set_history(log));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Ended {
                expired: Some(Expiry::Idle)
            })
        );
        assert_eq!(m.continuation(), Some(Continuation::Keyset));
    });
    assert!(m.update(cx, |m, cx| m.stage_cell(5, 2, "w", cx)));
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Truncated(o)) if o.rows == 2000
        ));
        assert_eq!(m.results()[0].sql, m.browse().unwrap().sql());
        assert_eq!(m.edits().cell(5, 2), Some(&EditValue::Text("w".into())));
    });
    assert_eq!(drain(cx, &m), [Continuation::Keyset]);
    let sql = browse_sql_of(cx, &m);
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec(&fx, "lite"), &sql));
    m.update(cx, |m, cx| m.flush_history(cx));
    wait_real(cx, "the first run's entry", |_| !entries(&path).is_empty());
    assert_eq!(entries(&path).len(), 1, "a continuation records no entry");
}

#[gpui_kit::test]
fn a_refused_sort_continues_by_skipping_and_says_so(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "bt", tuning(), "");
    let skipped = skips(cx, &m);
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("b", cx)));
    assert_eq!(
        drain(cx, &m),
        [Continuation::Skip(1000), Continuation::Skip(2000)]
    );
    assert_eq!(*skipped.borrow(), [1000, 2000]);
    let sql = browse_sql_of(cx, &m);
    assert!(sql.ends_with("ORDER BY b ASC, id ASC"), "{sql}");
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec(&fx, "lite"), &sql));
}

#[gpui_kit::test]
fn a_keyset_continuation_never_repeats_a_row_written_meanwhile(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    exec(
        &fx,
        "INSERT INTO t VALUES (0, 0, 'early'), (9999, 0, 'late')",
    );
    assert_eq!(drain(cx, &m), [Continuation::Keyset, Continuation::Keyset]);
    let ids = ids(cx, &m);
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "no row twice");
    assert_eq!(ids.len(), 2501);
    assert!(ids.iter().any(|i| i == "9999"));
    assert!(
        !ids.iter().any(|i| i == "0"),
        "a row before the key is not fetched"
    );
}

#[gpui_kit::test]
fn a_failed_continuation_keeps_the_loaded_rows_and_says_why(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    exec(&fx, "ALTER TABLE t RENAME TO gone");
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Truncated(o)) if o.rows == 1000
        ));
        assert_eq!(m.results()[0].store.rows(), 1000);
        assert!(
            m.notice()
                .is_some_and(|n| n.starts_with("Could not fetch more: ")),
            "{:?}",
            m.notice()
        );
        assert_eq!(
            m.continuation(),
            Some(Continuation::Keyset),
            "it can be tried again"
        );
    });
}

#[gpui_kit::test]
fn only_an_expired_keyed_browse_continues(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let parked = RunnerTuning {
        park_at_cap: Duration::from_secs(30),
        ..tuning()
    };
    let m = browsing(cx, &fx, "t", parked, "");
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert_eq!(m.read_with(cx, |m, _| m.continuation()), None);
    assert!(!m.update(cx, |m, cx| m.continue_browse(cx)));
    let q = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), tuning()));
    q.update(cx, |q, cx| q.run(MANY.into(), cx));
    ended(cx, &q);
    q.read_with(cx, |q, _| {
        assert!(matches!(
            q.cap_view(0),
            Some(CapView::Ended { expired: Some(_) })
        ));
        assert_eq!(q.continuation(), None, "a query tab never continues");
    });
}

#[gpui_kit::test]
fn postgres_continuations_match_one_uncapped_run(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (_db, _dir, spec, m) = pg_browse(cx, &rt, PG, "t");
    assert_eq!(drain(cx, &m), [Continuation::Keyset, Continuation::Keyset]);
    let sql = browse_sql_of(cx, &m);
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec.clone(), &sql));
    assert!(m.update(cx, |m, cx| m.cycle_sort("g", cx)));
    assert_eq!(drain(cx, &m), [Continuation::Keyset, Continuation::Keyset]);
    let sql = browse_sql_of(cx, &m);
    assert!(sql.ends_with("ORDER BY g ASC, id ASC"), "{sql}");
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec, &sql));
}

#[gpui_kit::test]
fn a_postgres_ctid_browse_does_not_continue(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (_db, _dir, _spec, m) = pg_browse(cx, &rt, PG, "heap");
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(matches!(
            m.cap_view(0),
            Some(CapView::Ended { expired: Some(_) })
        ));
        assert_eq!(m.continuation(), None);
    });
}

#[gpui_kit::test]
fn a_continuation_adds_its_time_to_the_browse(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    m.update(cx, |m, cx| {
        let before = m.results()[0].elapsed.expect("the first load's time");
        let Some(StatementEnd::Truncated(outcome)) = m.results()[0].store.end() else {
            panic!("an expired browse ends truncated");
        };
        let outcome = outcome.clone();
        assert!(m.continue_browse(cx));
        let later = Instant::now() + Duration::from_secs(5);
        let ticking = m.elapsed_at(0, later).unwrap();
        assert!(ticking > before + Duration::from_secs(4), "{ticking:?}");
        // The continuation's runner reports only its own time; the footer shows the browse's.
        let own = Duration::from_secs(60);
        m.apply(Event::ParkedAtCap {
            run_id: m.run_id(),
            stmt: 0,
            outcome,
            elapsed: own,
        });
        assert_eq!(m.results()[0].elapsed, Some(before + own));
        assert_eq!(m.elapsed_at(0, later), Some(before + own));
    });
}

#[gpui_kit::test]
fn staged_edits_expect_what_the_store_still_holds_after_a_continuation(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.continuation()),
        Some(Continuation::Keyset)
    );
    assert!(m.update(cx, |m, cx| m.stage_cell(5, 2, "w", cx)));
    assert!(m.update(cx, |m, cx| m.delete_row(7, cx)));
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    // A run asks first and drops nothing, so the staged rows still index the loaded rows.
    assert!(!m.update(cx, |m, cx| m.request_run("SELECT 1".into(), cx)));
    m.read_with(cx, |m, _| {
        assert!(m.discard_question().is_some());
        let store = &m.results()[0].store;
        assert!(store.rows() > 8);
        let (changes, rows) = m.edits().changes();
        assert_eq!(rows, vec![GridRow::Loaded(5), GridRow::Loaded(7)]);
        for (change, at) in changes.into_iter().zip(rows) {
            let GridRow::Loaded(row) = at else {
                panic!("{at:?}")
            };
            let expected = match change {
                Change::Update { expected, .. } | Change::Delete { expected, .. } => expected,
                other @ (Change::Insert { .. } | _) => panic!("{other:?}"),
            };
            assert!(!expected.is_empty());
            for (name, value) in expected {
                let col = store
                    .columns()
                    .iter()
                    .position(|c| c.name() == name)
                    .unwrap();
                assert_eq!(store.cell(row, col), sort_cell(&value));
            }
        }
    });
}

#[gpui_kit::test]
fn a_continuation_on_a_red_connection_appends_without_asking(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "color = \"red\"");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    assert!(m.read_with(cx, |m, _| m.confirms_writes()));
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    // Dbento's own browse SQL never writes, so the continuation ends without a question.
    wait_real(cx, "the continuation to end or ask", |cx| {
        m.read_with(cx, |m, _| {
            m.confirm().is_some() || (!m.running() && m.results()[0].store.end().is_some())
        })
    });
    m.read_with(cx, |m, _| {
        assert!(m.confirm().is_none(), "the continuation asked");
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Truncated(o)) if o.rows == 2000
        ));
    });
}

/// Result 0's held heap after the first page of an expired browse of `t`.
fn first_page_heap(cx: &mut TestAppContext, fx: &support::Fx) -> u64 {
    let m = browsing(cx, fx, "t", tuning(), "");
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.results()[0].store.rows(),
            1000,
            "the first page is 1,000 rows"
        );
        m.results()[0].store.heap_bytes() as u64
    })
}
/// An expired 1,000-row browse of `t` whose run had a memory budget of `bytes`.
fn budgeted(cx: &mut TestAppContext, fx: &support::Fx, bytes: u64) -> Entity<TabModel> {
    let m = browsing(cx, fx, "t", tuning(), "");
    m.update(cx, |m, _| m.set_max_result_bytes(bytes));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.run_limits().max_result_bytes,
            bytes,
            "the run took the budget"
        );
        assert_eq!(
            m.results()[0].store.rows(),
            1000,
            "the budget admits the first page"
        );
    });
    m
}

#[gpui_kit::test]
fn a_keyset_continuation_counts_the_heap_already_held(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let h = first_page_heap(cx, &fx);
    let m = budgeted(cx, &fx, h + h / 2);
    assert_eq!(
        m.read_with(cx, |m, _| m.continuation()),
        Some(Continuation::Keyset)
    );
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.results()[0].store.rows(),
            1000,
            "the next page would pass the budget"
        );
        assert!(m.results()[0].store.heap_bytes() as u64 <= h + h / 2);
    });
}

#[gpui_kit::test]
fn a_keyset_browse_with_no_budget_left_offers_no_continuation(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let h = first_page_heap(cx, &fx);
    let m = budgeted(cx, &fx, h);
    let before = m.read_with(cx, |m, _| m.run_id());
    assert_eq!(m.read_with(cx, |m, _| m.continuation()), None);
    assert!(!m.update(cx, |m, cx| m.continue_browse(cx)));
    assert_eq!(m.read_with(cx, |m, _| m.run_id()), before);
}

#[gpui_kit::test]
fn a_continuation_stopped_by_the_memory_budget_ends_the_browse(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let h = first_page_heap(cx, &fx);
    let m = budgeted(cx, &fx, h + h / 2);
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        let r = &m.results()[0];
        assert!(
            matches!(
                r.store.end(),
                Some(StatementEnd::Stopped {
                    rows: 1000,
                    reason: StopReason::MemoryBudget
                })
            ),
            "{:?}",
            r.store.end()
        );
        assert_eq!(summary(r), "1,000 rows (memory budget)");
        assert_eq!(m.continuation(), None, "continuing is over");
    });
}

#[gpui_kit::test]
fn an_unsorted_browse_continues_on_scroll(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    let before = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| {
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue));
        assert!(m.load_on_scroll(0, cx));
        assert_eq!(m.run_id(), before + 1);
        assert_eq!(m.scroll_load(0), None, "the continuation is running");
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| assert_eq!(m.results()[0].store.rows(), 2000));
}

#[gpui_kit::test]
fn a_refused_sort_never_continues_by_itself(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "bt", tuning(), "");
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("b", cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.continuation(), Some(Continuation::Skip(1000)));
        assert_eq!(m.scroll_load(0), None);
    });
}

#[gpui_kit::test]
fn an_expired_continuation_waits_for_the_next_scroll(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.load_on_scroll_at(0, -800.0, cx)));
    ended(cx, &m);
    m.update(cx, |m, cx| {
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue));
        assert!(
            !m.load_on_scroll_at(0, -800.0, cx),
            "the expiry alone continues nothing"
        );
        assert!(m.load_on_scroll_at(0, -1600.0, cx));
    });
}

#[gpui_kit::test]
fn a_failed_continuation_never_continues_by_itself(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    exec(&fx, "ALTER TABLE t RENAME TO gone");
    assert!(m.update(cx, |m, cx| m.load_on_scroll(0, cx)));
    ended(cx, &m);
    exec(&fx, "ALTER TABLE gone RENAME TO t");
    let failed_run = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| {
        assert_eq!(
            m.continuation(),
            Some(Continuation::Keyset),
            "the button retries"
        );
        assert_eq!(m.scroll_load(0), None);
        assert!(!m.load_on_scroll(0, cx));
        assert_eq!(m.run_id(), failed_run, "no second run");
        assert!(m.continue_browse(cx), "an explicit click clears the latch");
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.rows(), 2000);
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue));
    });
}

#[gpui_kit::test]
fn a_stopped_continuation_never_continues_by_itself(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    m.update(cx, |m, cx| {
        assert!(m.load_on_scroll(0, cx));
        m.cancel();
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| assert_eq!(m.scroll_load(0), None));
    let sql = browse_sql_of(cx, &m);
    m.update(cx, |m, cx| m.run(sql, cx));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.scroll_load(0),
            Some(ScrollLoad::Continue),
            "a new run clears the latch"
        )
    });
}

#[gpui_kit::test]
fn an_idle_stop_leaves_auto_load_alone(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| {
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue))
    });
}

#[gpui_kit::test]
fn a_continuation_the_runner_refuses_never_continues_by_itself(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    m.update(cx, |m, cx| {
        assert!(m.load_on_scroll(0, cx));
        // The runner refuses a run after losing a session switch, before any statement.
        let run_id = m.run_id();
        m.apply(Event::SettingsLost { run_id });
        m.apply(Event::RunDone { run_id });
        assert!(
            m.results()[0].store.end().is_some(),
            "result 0 ends as it stood"
        );
        assert_eq!(
            m.continuation(),
            Some(Continuation::Keyset),
            "the button retries"
        );
        assert_eq!(
            m.scroll_load(0),
            None,
            "a refused load is never retried by itself"
        );
    });
}

#[gpui_kit::test]
fn a_count_on_a_parked_browse_leaves_it_continuable(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let parked = RunnerTuning {
        park_at_cap: Duration::from_secs(30),
        ..tuning()
    };
    let m = browsing(cx, &fx, "t", parked, "");
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert!(
        m.update(cx, |m, cx| m.start_count(0, cx)),
        "a parked browse counts"
    );
    assert_eq!(
        m.read_with(cx, |m, _| m.continuation()),
        None,
        "nothing continues beside the count"
    );
    wait_real(cx, "the count", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { .. })
        })
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.continuation(),
            Some(Continuation::Keyset),
            "the count closed the stream, so the browse continues by key"
        );
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue));
    });
    assert!(m.update(cx, |m, cx| m.load_on_scroll(0, cx)));
    // The continuation runs on this tab's 30 s park, so it re-parks at 2,000 rather than ending.
    wait_real(cx, "the continuation's park", |cx| {
        m.read_with(cx, |m, _| {
            m.parked_at_cap().is_some() && m.results()[0].store.rows() == 2000
        })
    });
}

/// A browse of `t` on a 30 s park, so a Count can be sent over the live stream.
fn parked_browse(cx: &mut TestAppContext, fx: &support::Fx) -> Entity<TabModel> {
    let parked = RunnerTuning {
        park_at_cap: Duration::from_secs(30),
        ..tuning()
    };
    let m = browsing(cx, fx, "t", parked, "");
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m
}
/// Counts result 0 to its total over the park and waits for the closed stream to settle.
fn count_to_done(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    assert!(
        m.update(cx, |m, cx| m.start_count(0, cx)),
        "a parked browse counts"
    );
    wait_real(cx, "the count", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { rows: 2500, .. })
        })
    });
    ended(cx, m);
}
/// Presses Fetch next as the footer wires it (a continuation once the stream is closed, a
/// fetch over a live park) until result 0 ends Complete; returns how many continued by key.
fn fetch_next_to_the_end(cx: &mut TestAppContext, m: &Entity<TabModel>) -> usize {
    let mut keyset = 0;
    for _ in 0..10 {
        wait_real(cx, "a park or an end", |cx| {
            m.read_with(cx, |m, _| {
                !m.running()
                    && (m.parked_at_cap().is_some() || m.results()[0].store.end().is_some())
            })
        });
        let (complete, how, parked) = m.read_with(cx, |m, _| {
            (
                matches!(m.results()[0].store.end(), Some(StatementEnd::Complete(_))),
                m.continuation(),
                m.parked_at_cap().is_some(),
            )
        });
        if complete {
            return keyset;
        }
        match how {
            Some(Continuation::Keyset) => {
                keyset += 1;
                assert!(
                    m.update(cx, |m, cx| m.continue_browse(cx)),
                    "the browse continues"
                );
            }
            other => {
                assert!(
                    parked,
                    "a dead end: no continuation ({other:?}) and no park"
                );
                m.update(cx, |m, _| m.fetch_next());
            }
        }
    }
    panic!("the browse never completed");
}
/// Result 0 holds every id of `t` exactly once, in key order.
fn every_row_once(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    let want: Vec<String> = (1..=2500).map(|i| i.to_string()).collect();
    assert_eq!(ids(cx, m), want, "every row once, in key order");
}

#[gpui_kit::test]
fn a_counted_parked_browse_fetches_next_to_every_row_once(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = parked_browse(cx, &fx);
    count_to_done(cx, &m);
    assert!(
        fetch_next_to_the_end(cx, &m) >= 1,
        "the closed stream continues by key"
    );
    every_row_once(cx, &m);
}

#[gpui_kit::test]
fn a_browse_fetched_to_two_thousand_then_counted_reaches_every_row_once(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = parked_browse(cx, &fx);
    m.update(cx, |m, _| m.fetch_next());
    wait_real(cx, "the second park", |cx| {
        m.read_with(cx, |m, _| {
            m.parked_at_cap().is_some() && m.results()[0].store.rows() == 2000
        })
    });
    count_to_done(cx, &m);
    assert!(
        fetch_next_to_the_end(cx, &m) >= 1,
        "the closed stream continues by key"
    );
    every_row_once(cx, &m);
}

#[gpui_kit::test]
fn a_browse_closed_by_a_count_continues_with_load_on_scroll_off(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let parked = RunnerTuning {
        park_at_cap: Duration::from_secs(30),
        ..tuning()
    };
    let m = browsing(cx, &fx, "t", parked, "");
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, _| m.set_load_on_scroll(false));
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    wait_real(cx, "the count", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { .. })
        })
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.continuation(),
            Some(Continuation::Keyset),
            "the switch only stops loading by itself"
        );
        assert_eq!(m.scroll_load(0), None, "the switch is off");
    });
    assert!(
        m.update(cx, |m, cx| m.continue_browse(cx)),
        "the button continues"
    );
}

#[gpui_kit::test]
fn a_sorted_browse_continues_by_key_and_matches_one_uncapped_run(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    let skipped = skips(cx, &m);
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("g", cx)));
    assert_eq!(drain(cx, &m), [Continuation::Keyset, Continuation::Keyset]);
    assert!(
        skipped.borrow().is_empty(),
        "a keyed continuation skips nothing"
    );
    let sql = browse_sql_of(cx, &m);
    assert!(sql.ends_with("ORDER BY g ASC, id ASC"), "{sql}");
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec(&fx, "lite"), &sql));
}

#[gpui_kit::test]
fn a_descending_sort_with_nulls_continues_by_key(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    exec(&fx, "UPDATE t SET g = NULL WHERE id % 3 = 0");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.set_sort(Some(Sort::new("g", true)), cx)));
    assert_eq!(drain(cx, &m), [Continuation::Keyset, Continuation::Keyset]);
    let sql = browse_sql_of(cx, &m);
    assert!(sql.ends_with("ORDER BY g DESC, id DESC"), "{sql}");
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec(&fx, "lite"), &sql));
}

#[gpui_kit::test]
fn a_keyed_sorted_browse_continues_on_scroll(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("g", cx)));
    ended(cx, &m);
    let before = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| {
        assert_eq!(m.continuation(), Some(Continuation::Keyset));
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue));
        assert!(m.load_on_scroll(0, cx));
        assert_eq!(m.run_id(), before + 1);
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| assert_eq!(m.results()[0].store.rows(), 2000));
}

#[gpui_kit::test]
fn a_staged_edit_on_the_last_row_leaves_the_cursor_on_the_loaded_value(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let m = browsing(cx, &fx, "t", tuning(), "");
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("g", cx)));
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.stage_cell(999, 1, "99", cx)));
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    let ids = ids(cx, &m);
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        (ids.len(), unique.len()),
        (2000, 2000),
        "no row twice, none skipped"
    );
}

/// Result 0's held heap after the first page of an expired browse of `t` sorted on `g`.
fn sorted_first_page_heap(cx: &mut TestAppContext, fx: &support::Fx) -> u64 {
    let m = browsing(cx, fx, "t", tuning(), "");
    ended(cx, &m);
    assert!(
        m.update(cx, |m, cx| m.cycle_sort("g", cx)),
        "the sort cycles"
    );
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.results()[0].store.rows(),
            1000,
            "the sorted first page is 1,000 rows"
        );
        m.results()[0].store.heap_bytes() as u64
    })
}

#[gpui_kit::test]
fn a_sorted_browse_with_no_budget_left_falls_back_to_skip(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    let h = sorted_first_page_heap(cx, &fx);
    let m = browsing(cx, &fx, "t", tuning(), "");
    m.update(cx, |m, _| m.set_max_result_bytes(h));
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("g", cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.run_limits().max_result_bytes,
            h,
            "the sorted run took the budget"
        );
        assert_eq!(
            m.results()[0].store.rows(),
            1000,
            "the budget admits the sorted page"
        );
        assert_eq!(m.continuation(), Some(Continuation::Skip(1000)));
    });
}

#[gpui_kit::test]
fn a_sorted_browse_whose_last_value_cannot_page_by_key_falls_back_to_skip(cx: &mut TestAppContext) {
    let fx = fixture(LITE, "");
    // SQLite orders BLOBs after numbers, so the 1,000th row in `loose` order is a BLOB
    // of '1000' and a byte that is not UTF-8.
    let m = browsing(cx, &fx, "lt", tuning(), "");
    let skipped = skips(cx, &m);
    ended(cx, &m);
    assert!(m.update(cx, |m, cx| m.cycle_sort("loose", cx)));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.continuation(), Some(Continuation::Skip(1000)));
        assert_eq!(m.scroll_load(0), None, "a Skip never loads by itself");
    });
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)));
    ended(cx, &m);
    assert_eq!(*skipped.borrow(), [1000]);
    m.read_with(cx, |m, _| assert_eq!(m.results()[0].store.rows(), 2000));
}

#[gpui_kit::test]
fn an_untyped_number_key_continues_by_key(cx: &mut TestAppContext) {
    let fx = fixture(UNTYPED, "");
    let m = browsing(cx, &fx, "n", tuning(), "");
    let skipped = skips(cx, &m);
    assert_eq!(drain(cx, &m), [Continuation::Keyset, Continuation::Keyset]);
    assert!(skipped.borrow().is_empty());
    let sql = browse_sql_of(cx, &m);
    assert_eq!(rows_of(cx, &m), uncapped(cx, spec(&fx, "lite"), &sql));
}

/// An unsorted browse of `table` whose every last key has no cursor: no scroll continues it,
/// and asking re-reads it by skipping to exactly the rows of one uncapped run.
fn skips_only_when_asked(cx: &mut TestAppContext, table: &str) {
    let fx = fixture(UNTYPED, "");
    let m = browsing(cx, &fx, table, tuning(), "");
    let skipped = skips(cx, &m);
    ended(cx, &m);
    m.update(cx, |m, cx| {
        let run = m.run_id();
        assert_eq!(m.continuation(), Some(Continuation::Skip(1000)), "{table}");
        assert_eq!(m.scroll_load(0), None, "a Skip never loads by itself");
        assert!(!m.load_on_scroll(0, cx), "a scroll never starts a Skip");
        assert_eq!(m.run_id(), run, "the scroll ran nothing");
    });
    assert_eq!(
        drain(cx, &m),
        [Continuation::Skip(1000), Continuation::Skip(2000)],
        "{table}"
    );
    assert_eq!(*skipped.borrow(), [1000, 2000], "each Skip says so");
    let sql = browse_sql_of(cx, &m);
    let full = uncapped(cx, spec(&fx, "lite"), &sql);
    assert_eq!(rows_of(cx, &m), full, "{table} equals one uncapped run");
}

#[gpui_kit::test]
fn a_last_key_that_is_not_utf8_skips_only_when_asked(cx: &mut TestAppContext) {
    skips_only_when_asked(cx, "raw");
}

#[gpui_kit::test]
fn a_last_key_holding_null_skips_only_when_asked(cx: &mut TestAppContext) {
    skips_only_when_asked(cx, "gap");
}

// Loading more rows after a stopped load reconnects a lost session. The old Stop must not reach it.
#[gpui_kit::test]
fn a_load_on_a_new_session_after_a_stopped_one_runs_whole(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (db, _dir, _spec, m) = pg_browse(cx, &rt, PG, "t");
    ended(cx, &m);
    m.update(cx, |m, cx| {
        assert!(m.continue_browse(cx), "the browse continues");
        m.cancel();
    });
    ended(cx, &m);
    let state = |m: &TabModel| (m.cancels_fired(), m.results()[0].store.rows());
    assert_eq!(m.read_with(cx, |m, _| state(m)), (1, 1000));
    rt.block_on(async {
        let end = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                   WHERE datname = current_database() AND pid <> pg_backend_pid()";
        db.admin().await.batch_execute(end).await.unwrap();
    });
    wait_real(cx, "the lost session", |cx| {
        m.read_with(cx, |m, _| m.link() == LinkState::Idle)
    });
    m.update(cx, |m, cx| assert!(m.continue_browse(cx), "it loads again"));
    ended(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| state(m)),
        (1, 2000),
        "nobody pressed Stop"
    );
}
