//! The total memory cap: two tab models on one ledger; auto-load pauses in the one asking for more.
use crate::support;
use crate::support::{MANY, fixture, init_tokio, spec, wait_real};
use dbento_app::results::ResultLedger;
use dbento_app::runner::RunnerTuning;
use dbento_app::tab_model::{AutoPause, CapView, ScrollLoad, TabModel};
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
        assert_eq!(m.auto_load_paused(0), None, "a has no cap");
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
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
