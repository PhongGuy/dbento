//! The total memory cap: two tab models on one ledger; auto-load pauses in the one asking for more.
use crate::support;
use crate::support::{MANY, browsing, fixture, init_tokio, spec, wait_real};
use dbento_app::results::{ResultLedger, ResultStore};
use dbento_app::runner::RunnerTuning;
use dbento_app::tab_model::{AutoPause, CapView, Continuation, ScrollLoad, TabModel};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::time::Duration;

/// A model over `lite` with a 1,000-row cap and a long park, charging `ledger`.
fn on_ledger(cx: &mut TestAppContext, fx: &support::Fx, ledger: &ResultLedger) -> Entity<TabModel> {
    init_tokio(cx);
    let tuning = RunnerTuning {
        park_at_cap: Duration::from_secs(30),
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec(fx, "lite"), tuning));
    m.update(cx, |m, _| {
        m.set_ledger(ledger.clone());
        m.set_max_rows(Some(1_000));
    });
    m
}
fn park(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| m.run(MANY.into(), cx));
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
}
fn held(cx: &mut TestAppContext, m: &Entity<TabModel>) -> u64 {
    m.read_with(cx, |m, _| {
        m.results()
            .iter()
            .map(|r| r.store.heap_bytes() as u64)
            .sum()
    })
}

#[test]
fn a_ledger_is_full_at_its_cap_and_never_without_one() {
    let ledger = ResultLedger::new();
    assert_eq!(ledger.cap(), None, "off by default");
    assert!(!ledger.is_full(), "no cap is never full");
    let shared = ledger.clone();
    shared.set_cap(Some(1));
    assert_eq!(ledger.cap(), Some(1), "a clone shares the cap");
    assert!(!ledger.is_full(), "nothing is held");
    let (columns, batches) = support::batches("SELECT 1");
    let mut store = ResultStore::with_ledger(columns, &ledger);
    batches.into_iter().for_each(|b| store.push(b));
    assert!(ledger.is_full(), "over the cap");
    shared.set_cap(Some(ledger.total()));
    assert!(ledger.is_full(), "at the cap counts as full");
    shared.set_cap(Some(ledger.total() + 1));
    assert!(!ledger.is_full(), "below the cap");
    shared.set_cap(None);
    assert!(!ledger.is_full(), "the cap is off again");
}

#[gpui_kit::test]
fn a_models_stores_are_charged_to_its_ledger(cx: &mut TestAppContext) {
    let (fx, ledger) = (fixture("", ""), ResultLedger::new());
    let a = on_ledger(cx, &fx, &ledger);
    park(cx, &a);
    let h = held(cx, &a);
    assert!(h > 0);
    assert_eq!(ledger.total(), h);
    a.read_with(cx, |m, _| {
        assert_eq!(m.ledger().total(), h);
        assert_eq!(m.total_cap(), None, "no cap unless set");
    });
    // A model never given a ledger keeps its own, and charges nothing shared.
    init_tokio(cx);
    let own = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), RunnerTuning::default()));
    own.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    park(cx, &own);
    assert_eq!(ledger.total(), h);
    let own_held = held(cx, &own);
    own.read_with(cx, |m, _| assert_eq!(m.ledger().total(), own_held));
}

#[gpui_kit::test]
fn b_pauses_at_the_total_while_a_holds_it_and_fetch_next_still_runs(cx: &mut TestAppContext) {
    let (fx, ledger) = (fixture("", ""), ResultLedger::new());
    let (a, b) = (on_ledger(cx, &fx, &ledger), on_ledger(cx, &fx, &ledger));
    park(cx, &a);
    let h = held(cx, &a);
    let cap = h + h / 2;
    b.update(cx, |m, _| m.set_total_cap(Some(cap)));
    park(cx, &b);
    let total = ledger.total();
    assert!(total >= cap, "{total} < {cap}");
    b.update(cx, |m, _| {
        assert_eq!(
            m.results()[0].store.rows(),
            1_000,
            "a first run still gets its first page"
        );
        assert_eq!(
            m.auto_load_paused(0),
            Some(AutoPause::Total { held: total, cap })
        );
        assert_eq!(m.scroll_load(0), None);
        m.fetch_next();
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Fetching),
            "an explicit fetch still runs"
        );
    });
    a.read_with(cx, |m, _| {
        assert_eq!(
            m.total_cap(),
            Some(cap),
            "one cap for every tab on the ledger"
        );
        assert_eq!(
            m.auto_load_paused(0),
            Some(AutoPause::Total { held: total, cap })
        );
        assert_eq!(m.scroll_load(0), None);
    });
}

#[gpui_kit::test]
fn rerunning_a_releases_its_bytes_and_b_loads_again(cx: &mut TestAppContext) {
    let (fx, ledger) = (fixture("", ""), ResultLedger::new());
    let (a, b) = (on_ledger(cx, &fx, &ledger), on_ledger(cx, &fx, &ledger));
    park(cx, &a);
    let h = held(cx, &a);
    b.update(cx, |m, _| m.set_total_cap(Some(h + h / 2)));
    park(cx, &b);
    assert!(b.read_with(cx, |m, _| m.auto_load_paused(0)).is_some());
    a.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "a's re-run", |cx| {
        a.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    let (ha, hb) = (held(cx, &a), held(cx, &b));
    assert_eq!(ledger.total(), ha + hb);
    b.read_with(cx, |m, _| {
        assert_eq!(m.auto_load_paused(0), None);
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
    });
}

#[gpui_kit::test]
fn dropping_a_releases_its_bytes(cx: &mut TestAppContext) {
    let (fx, ledger) = (fixture("", ""), ResultLedger::new());
    let (a, b) = (on_ledger(cx, &fx, &ledger), on_ledger(cx, &fx, &ledger));
    park(cx, &a);
    park(cx, &b);
    let _closing = a.update(cx, |m, cx| m.close(cx));
    drop(a);
    cx.run_until_parked();
    // GPUI frees a dropped entity at the next effect flush, which an update brings.
    cx.update(|_| {});
    assert_eq!(ledger.total(), held(cx, &b));
}

#[gpui_kit::test]
fn the_per_result_pauses_win_over_the_total(cx: &mut TestAppContext) {
    let (fx, ledger) = (fixture("", ""), ResultLedger::new());
    let b = on_ledger(cx, &fx, &ledger);
    b.update(cx, |m, _| {
        m.set_total_cap(Some(1));
        m.set_auto_load_rows(1_000);
    });
    park(cx, &b);
    b.update(cx, |m, cx| {
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::Rows(1_000)));
        m.set_auto_load_rows(1_000_000);
        assert!(matches!(
            m.auto_load_paused(0),
            Some(AutoPause::Total { cap: 1, .. })
        ));
        assert!(m.sort_loaded(0, 0, Some(true), cx));
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::LocalSort));
    });
}

#[gpui_kit::test]
fn off_never_pauses_and_a_lowered_cap_drops_nothing(cx: &mut TestAppContext) {
    let (fx, ledger) = (fixture("", ""), ResultLedger::new());
    let b = on_ledger(cx, &fx, &ledger);
    park(cx, &b);
    let before = ledger.total();
    b.update(cx, |m, _| {
        m.set_total_cap(Some(1));
        assert!(matches!(
            m.auto_load_paused(0),
            Some(AutoPause::Total { .. })
        ));
        assert_eq!(m.results()[0].store.rows(), 1_000, "no rows are dropped");
        m.set_total_cap(None);
        assert_eq!(m.auto_load_paused(0), None);
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
    });
    assert_eq!(ledger.total(), before);
}

/// A typed key, a key without a declared type, and a key whose 1,000th row holds a NULL.
const BROWSED: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO t SELECT x, x % 7 FROM r; \
    CREATE TABLE n(k PRIMARY KEY, v); INSERT INTO n SELECT id, g FROM t; \
    CREATE TABLE gap(a, b, PRIMARY KEY (a, b)); \
    INSERT INTO gap SELECT id, CASE WHEN id % 1000 = 0 THEN NULL ELSE id END FROM t;";

fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "result 0 to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}

/// An expired browse of `table`, sorted on `sort` when given, with its first 1,000 rows loaded.
fn expired(
    cx: &mut TestAppContext,
    fx: &support::Fx,
    table: &str,
    sort: Option<&str>,
) -> Entity<TabModel> {
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: Duration::from_millis(300),
        ..RunnerTuning::default()
    };
    let m = browsing(cx, fx, table, tuning, "");
    ended(cx, &m);
    if let Some(column) = sort {
        assert!(
            m.update(cx, |m, cx| m.cycle_sort(column, cx)),
            "the sort cycles"
        );
        ended(cx, &m);
    }
    m
}

#[gpui_kit::test]
fn the_total_holds_a_keyset_continuation_until_asked(cx: &mut TestAppContext) {
    let fx = fixture(BROWSED, "");
    for (table, sort) in [("t", None), ("t", Some("g")), ("n", None)] {
        let m = expired(cx, &fx, table, sort);
        m.update(cx, |m, cx| {
            assert_eq!(m.continuation(), Some(Continuation::Keyset), "{table}");
            assert_eq!(m.scroll_load(0), Some(ScrollLoad::Continue), "{table}");
            m.set_total_cap(Some(1));
            assert!(
                matches!(m.auto_load_paused(0), Some(AutoPause::Total { cap: 1, .. })),
                "{table} {sort:?}"
            );
            let run = m.run_id();
            assert!(!m.load_on_scroll(0, cx), "{table} {sort:?} scrolls on");
            assert_eq!(m.run_id(), run, "the scroll ran nothing");
            assert!(m.continue_browse(cx), "asking still continues");
        });
        ended(cx, &m);
        m.read_with(cx, |m, _| assert_eq!(m.results()[0].store.rows(), 2_000));
    }
}

#[gpui_kit::test]
fn a_skip_re_run_at_the_total_runs_only_when_asked(cx: &mut TestAppContext) {
    let fx = fixture(BROWSED, "");
    let m = expired(cx, &fx, "gap", None);
    m.update(cx, |m, cx| {
        m.set_total_cap(Some(1));
        assert_eq!(m.continuation(), Some(Continuation::Skip(1_000)));
        assert!(!m.load_on_scroll(0, cx), "a scroll never starts a Skip");
        assert!(m.continue_browse(cx), "asking still continues");
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| assert_eq!(m.results()[0].store.rows(), 2_000));
}
