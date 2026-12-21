//! Returning freed result memory: the trimmer's rules, then the shell calling the hook once a
//! closed tab or a rerun has let go of a large result.
use crate::support::{Opened, opened_with, wait_real};
use dbento_app::memory_trim::{TRIM_AT, TRIM_QUIET, Trimmer};
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

#[test]
fn a_fall_under_the_threshold_never_fires() {
    let (mut t, start) = (Trimmer::new(), Instant::now());
    t.on_ledger_fall(TRIM_AT - 1, start);
    assert!(!t.poll(start + TRIM_QUIET * 10));
    assert!(t.is_idle(), "nothing will fire, so the trimmer is idle");
}

#[test]
fn a_large_fall_fires_once_after_the_quiet_time() {
    let (mut t, start) = (Trimmer::new(), Instant::now());
    t.on_ledger_fall(64 * MIB, start);
    assert!(!t.is_idle());
    assert!(!t.poll(start), "not before the quiet time");
    assert!(!t.poll(start + TRIM_QUIET / 2), "not before the quiet time");
    assert!(
        t.poll(start + TRIM_QUIET),
        "fires once the quiet time passes"
    );
    t.finished();
    assert!(!t.poll(start + TRIM_QUIET * 5), "fires only once");
    assert!(t.is_idle());
}

#[test]
fn falls_in_quick_succession_coalesce_into_one_fire() {
    let (mut t, start) = (Trimmer::new(), Instant::now());
    let step = Duration::from_millis(100);
    for n in 0..5u32 {
        t.on_ledger_fall(64 * MIB, start + step * n);
    }
    let last = start + step * 4;
    assert_eq!(
        t.due(),
        Some(last + TRIM_QUIET),
        "the latest fall restarts the wait"
    );
    assert!(
        !t.poll(start + TRIM_QUIET),
        "the wait counts from the latest fall"
    );
    assert!(t.poll(last + TRIM_QUIET));
    t.finished();
    assert!(!t.poll(last + TRIM_QUIET * 5));
}

#[test]
fn no_second_fire_while_one_is_in_flight() {
    let (mut t, start) = (Trimmer::new(), Instant::now());
    t.on_ledger_fall(64 * MIB, start);
    assert!(t.poll(start + TRIM_QUIET));
    t.on_ledger_fall(64 * MIB, start + TRIM_QUIET);
    assert!(!t.poll(start + TRIM_QUIET * 5), "one trim at a time");
    assert!(!t.is_idle(), "a trim in flight is not idle");
    assert_eq!(t.due(), None, "nothing is due while one is in flight");
    t.finished();
    assert!(
        t.poll(start + TRIM_QUIET * 5),
        "the fall during the trim fires once it finishes"
    );
}

#[test]
fn small_falls_that_add_up_past_the_threshold_fire() {
    let (mut t, start) = (Trimmer::new(), Instant::now());
    for _ in 0..3 {
        t.on_ledger_fall(12 * MIB, start);
    }
    assert!(t.poll(start + TRIM_QUIET));
}

// About 48 MiB in one result: a 1 MiB blob per row.
const BIG: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 48) SELECT x, zeroblob(1048576) AS b FROM r";

/// The app on a fresh fixture with its first connection open, and the count of trim calls.
fn counted(cx: &mut TestAppContext) -> (Opened, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let hook = Arc::clone(&calls);
    let o = opened_with(cx, "", "", 0, move |s| {
        s.release_memory = Some(Arc::new(move || {
            hook.fetch_add(1, Ordering::SeqCst);
        }));
    });
    (o, calls)
}

fn filled(cx: &mut TestAppContext, o: &Opened) {
    o.run(cx, BIG);
    let m = o.model(cx);
    wait_real(cx, "the big result", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    let held = o.shell.read_with(cx, |s, _| s.result_ledger().total());
    assert!(held > 40 * MIB, "the result holds {held} bytes");
}

fn settle(cx: &mut TestAppContext) {
    cx.executor().advance_clock(TRIM_QUIET * 2);
    cx.run_until_parked();
}

#[gpui_kit::test]
fn closing_a_tab_with_a_large_result_trims_once(cx: &mut TestAppContext) {
    let (o, calls) = counted(cx);
    filled(cx, &o);
    settle(cx);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "filling frees nothing");
    // Its typed SQL counts as saved, so closing asks nothing.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |t, cx| t.mark_saved(cx));
    // The test holds no tab handle past the close, or the model would outlive it.
    drop(tab);
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        o.shell.read_with(cx, |s, _| s.tabs().is_empty()),
        "the tab closed"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "not before the quiet time");
    settle(cx);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(o.shell.read_with(cx, |s, _| s.memory_trim_idle()));
}

#[gpui_kit::test]
fn rerunning_a_large_result_trims_once(cx: &mut TestAppContext) {
    let (o, calls) = counted(cx);
    filled(cx, &o);
    settle(cx);
    filled(cx, &o);
    settle(cx);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
