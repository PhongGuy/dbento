//! The shell charges every tab to one ledger, applies the memory setting, and wakes tabs on a free.
use crate::support::{MANY, Opened, opened, wait_real};
use dbento_app::settings::{DEFAULT_RESULTS_MEMORY_GIB, Settings};
use dbento_app::settings_store;
use dbento_app::tab_model::{AutoPause, ScrollLoad, TabModel};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::cell::Cell;
use std::rc::Rc;

fn set(cx: &mut TestAppContext, f: impl FnOnce(&mut Settings)) {
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, f));
    cx.run_until_parked();
}
fn models(cx: &mut TestAppContext, o: &Opened) -> Vec<Entity<TabModel>> {
    o.shell.read_with(cx, |s, cx| {
        s.tabs()
            .iter()
            .map(|t| t.read(cx).model().clone())
            .collect()
    })
}
fn new_tab(cx: &mut TestAppContext, o: &Opened) {
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.new_tab(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn park(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(1_000));
        m.run(MANY.into(), cx)
    });
    wait_real(cx, "the park", |cx| {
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
fn ledger(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.shell.read_with(cx, |s, _| s.result_ledger().total())
}
/// The label of `id` in the frame as last drawn. Unlike `label_of` it forces no fresh frame,
/// which would hide a footer nothing redrew.
fn drawn_label(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, _| {
        w.try_find(id).and_then(|e| e.label().map(str::to_owned))
    })
    .unwrap()
}
fn cap_all(cx: &mut TestAppContext, ms: &[Entity<TabModel>], cap: u64) {
    for m in ms {
        m.update(cx, |m, cx| {
            m.set_total_cap(Some(cap));
            cx.notify();
        });
    }
}
fn gib(n: u64) -> Option<u64> {
    Some(n << 30)
}

#[gpui_kit::test]
fn every_tab_charges_the_shells_one_ledger(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    let ms = models(cx, &o);
    assert_eq!(ms.len(), 2);
    park(cx, &ms[0]);
    park(cx, &ms[1]);
    let (a, b) = (held(cx, &ms[0]), held(cx, &ms[1]));
    assert!(a > 0 && b > 0);
    assert_eq!(ledger(cx, &o), a + b);
}

#[gpui_kit::test]
fn the_setting_reaches_open_and_new_tabs_and_wakes_them(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    let want = gib(u64::from(DEFAULT_RESULTS_MEMORY_GIB));
    assert_eq!(m.read_with(cx, |m, _| m.total_cap()), want, "the default");
    let hits = Rc::new(Cell::new(0));
    let _watch = cx.update(|cx| {
        let hits = Rc::clone(&hits);
        cx.observe(&m, move |_, _| hits.set(hits.get() + 1))
    });
    set(cx, |s| s.results_memory_gib = 4);
    assert_eq!(m.read_with(cx, |m, _| m.total_cap()), gib(4));
    assert!(hits.get() > 0, "a changed cap re-renders the tab");
    set(cx, |s| s.results_memory_gib = 0);
    assert_eq!(m.read_with(cx, |m, _| m.total_cap()), None, "Off");
    new_tab(cx, &o);
    assert_eq!(
        o.model(cx).read_with(cx, |m, _| m.total_cap()),
        None,
        "a new tab takes the setting"
    );
}

#[gpui_kit::test]
fn a_changed_cap_wakes_every_open_tab(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    let hits: Vec<_> = models(cx, &o)
        .iter()
        .map(|m| {
            let hits = Rc::new(Cell::new(0));
            let seen = Rc::clone(&hits);
            cx.update(|cx| cx.observe(m, move |_, _| seen.set(seen.get() + 1)))
                .detach();
            hits
        })
        .collect();
    set(cx, |s| s.results_memory_gib = 4);
    for (ix, h) in hits.iter().enumerate() {
        assert!(h.get() > 0, "tab {ix} re-renders");
    }
}

#[gpui_kit::test]
fn closing_a_tab_releases_its_bytes(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    {
        let ms = models(cx, &o);
        park(cx, &ms[0]);
        park(cx, &ms[1]);
    }
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let left = models(cx, &o);
    assert_eq!(left.len(), 1, "closing asked nothing");
    assert_eq!(ledger(cx, &o), held(cx, &left[0]));
}

#[gpui_kit::test]
fn a_rerun_that_frees_bytes_wakes_the_other_tabs(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    let ms = models(cx, &o);
    park(cx, &ms[0]);
    park(cx, &ms[1]);
    // The other tab is held back by the total, so the free below is one it must hear.
    let total = ledger(cx, &o);
    ms[1].update(cx, |m, _| m.set_total_cap(Some(total)));
    cx.run_until_parked();
    let hits = Rc::new(Cell::new(0));
    let _watch = cx.update(|cx| {
        let hits = Rc::clone(&hits);
        cx.observe(&ms[1], move |_, _| hits.set(hits.get() + 1))
    });
    let before = ledger(cx, &o);
    ms[0].update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the re-run", |cx| {
        ms[0].read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    cx.run_until_parked();
    assert!(ledger(cx, &o) < before);
    assert!(hits.get() > 0, "the other tab re-reads the total");
}

/// Three tabs: the first two parked and paused by the total cap, the third with a finished
/// result that has nothing left to load. Returns the three models and a notify counter on each
/// of the last two.
fn paused_trio(cx: &mut TestAppContext, o: &Opened) -> (Vec<Entity<TabModel>>, [Rc<Cell<u32>>; 2]) {
    new_tab(cx, o);
    new_tab(cx, o);
    let ms = models(cx, o);
    assert_eq!(ms.len(), 3, "three tabs open");
    park(cx, &ms[0]);
    park(cx, &ms[1]);
    ms[2].update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the third tab's end", |cx| {
        ms[2].read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    let total = ledger(cx, o);
    ms[1].update(cx, |m, _| m.set_total_cap(Some(total)));
    assert!(
        matches!(
            ms[1].read_with(cx, |m, _| m.auto_load_paused(0)),
            Some(AutoPause::Total { .. })
        ),
        "the second tab is held back by the total"
    );
    assert_eq!(
        ms[2].read_with(cx, |m, _| m.auto_load_paused(0)),
        None,
        "the third tab has nothing left to load"
    );
    cx.run_until_parked();
    let hits = [Rc::new(Cell::new(0)), Rc::new(Cell::new(0))];
    for (m, h) in ms[1..].iter().zip(&hits) {
        let h = Rc::clone(h);
        cx.update(|cx| cx.observe(m, move |_, _| h.set(h.get() + 1)))
            .detach();
    }
    (ms, hits)
}

#[gpui_kit::test]
fn a_free_wakes_only_the_tabs_the_total_paused(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let (ms, [paused, free]) = paused_trio(cx, &o);
    ms[0].update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the re-run", |cx| {
        ms[0].read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    cx.run_until_parked();
    assert_eq!(
        ms[1].read_with(cx, |m, _| m.auto_load_paused(0)),
        None,
        "the free lifts the pause"
    );
    assert!(paused.get() > 0, "the paused tab re-reads the total");
    assert_eq!(free.get(), 0, "a tab the total never paused is left alone");
}

#[gpui_kit::test]
fn a_free_below_the_cap_leaves_a_loadable_tab_asleep(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    let ms = models(cx, &o);
    park(cx, &ms[0]);
    park(cx, &ms[1]);
    // The cap is above the total, so neither tab was paused and the free is news to neither.
    let cap = ledger(cx, &o) * 2;
    cap_all(cx, &ms, cap);
    cx.run_until_parked();
    assert_eq!(
        ms[1].read_with(cx, |m, _| m.scroll_load(0)),
        Some(ScrollLoad::Fetch),
        "the other tab can load"
    );
    let hits = Rc::new(Cell::new(0));
    let _watch = cx.update(|cx| {
        let hits = Rc::clone(&hits);
        cx.observe(&ms[1], move |_, _| hits.set(hits.get() + 1))
    });
    let before = ledger(cx, &o);
    ms[0].update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the re-run", |cx| {
        ms[0].read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    cx.run_until_parked();
    assert!(ledger(cx, &o) < before, "the re-run freed bytes");
    assert_eq!(hits.get(), 0, "a tab the total never paused is left alone");
}

#[gpui_kit::test]
fn closing_a_tab_wakes_the_tab_the_total_paused(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let (ms, [paused, _]) = paused_trio(cx, &o);
    let held_one = ms[1].clone();
    drop(ms);
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        held_one.read_with(cx, |m, _| m.auto_load_paused(0)),
        None,
        "the close lifts the pause"
    );
    assert!(paused.get() > 0, "the paused tab re-reads the total");
}

#[gpui_kit::test]
fn closing_the_shown_tab_clears_the_next_tabs_paused_footer(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    {
        let ms = models(cx, &o);
        park(cx, &ms[0]);
        park(cx, &ms[1]);
        // Both tabs are paused, so a frame left over from the closed tab still says so.
        let total = ledger(cx, &o);
        cap_all(cx, &ms, total);
        assert!(
            matches!(
                ms[0].read_with(cx, |m, _| m.auto_load_paused(0)),
                Some(AutoPause::Total { .. })
            ),
            "the next tab is held back by the total"
        );
    }
    let before = drawn_label(cx, &o, "auto-load-paused");
    assert!(before.is_some(), "the shown tab says it is paused");
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.close_tab_at(1, w, cx))
    })
    .unwrap();
    assert_eq!(
        drawn_label(cx, &o, "auto-load-paused"),
        None,
        "the close lifts the pause the next tab shows"
    );
    assert!(
        drawn_label(cx, &o, "fetch-next").is_some(),
        "the next tab's footer is drawn"
    );
}

#[gpui_kit::test]
fn a_background_fetch_past_the_cap_pauses_the_shown_footer(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    new_tab(cx, &o);
    let ms = models(cx, &o);
    park(cx, &ms[0]);
    park(cx, &ms[1]);
    let cap = ledger(cx, &o) + 1;
    cap_all(cx, &ms, cap);
    assert_eq!(
        drawn_label(cx, &o, "auto-load-paused"),
        None,
        "below the cap"
    );
    ms[0].update(cx, |m, cx| {
        m.fetch_next();
        cx.notify();
    });
    wait_real(cx, "the background fetch", |cx| {
        ms[0].read_with(cx, |m, _| m.results()[0].store.rows() >= 2_000)
    });
    let shown = drawn_label(cx, &o, "auto-load-paused");
    assert!(
        shown
            .as_deref()
            .is_some_and(|s| s.contains("limit for all results")),
        "the shown tab says the total paused it: {shown:?}"
    );
}
