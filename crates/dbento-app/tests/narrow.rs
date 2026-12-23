use crate::support;
use crate::support::wait_real;
use crate::support::{label_of, opened, present, reload, rewrite};
use dbento_app::query_tab::{TOOLBAR_LEVELS, toolbar_level};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, ElementId, Pixels, TestAppContext, px, size,
};

const T: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3);";
// The query toolbar's items, left to right.
const TOOLBAR: [&str; 12] = [
    "query-connection",
    "read-only-badge",
    "production-band",
    "run-split",
    "count-tip",
    "format-tip",
    "explain-tip",
    "cancel-idle",
    "query-save-tip",
    "row-limit",
    "conn-chip",
    "run-summary",
];

// Resizes the window and lets the split settle, which takes a frame after the resize.
fn resize(cx: &mut TestAppContext, win: AnyWindowHandle, w: f32, h: f32) {
    cx.simulate_window_resize(win, size(px(w), px(h)));
    for _ in 0..3 {
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}
fn bounds(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Option<Bounds<Pixels>> {
    let id = id.into();
    cx.update_window(win, move |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).map(|e| e.bounds())
    })
    .unwrap()
}
fn width(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) -> f32 {
    f32::from(bounds(cx, win, id).unwrap().size.width)
}

#[gpui_kit::test]
fn a_shrinking_window_takes_width_from_the_tab_area_not_the_explorer(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    resize(cx, o.win, 1440., 900.);
    let explorer = width(cx, o.win, "sidebar");
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [(900., 600.), (700., 600.)] {
        resize(cx, o.win, w, h);
        let sidebar = width(cx, o.win, "sidebar");
        assert!(
            (sidebar - explorer).abs() < 1.,
            "at {w}x{h} the explorer went from {explorer} to {sidebar}"
        );
    }
    // At the smallest window both give a little, and neither drops below a usable width.
    resize(cx, o.win, min_w, min_h);
    let (sidebar, tabs) = (width(cx, o.win, "sidebar"), width(cx, o.win, "tab-area"));
    assert!(sidebar >= 180., "the explorer is {sidebar}");
    assert!(tabs >= 220., "the tab area is {tabs}");
}

#[gpui_kit::test]
fn the_query_toolbar_keeps_its_items_apart_in_a_narrow_window(cx: &mut TestAppContext) {
    // A production tab whose settings changed under it, after a run: every toolbar item shows.
    let o = opened(cx, T, "color = \"red\"", 0);
    o.run(cx, "SELECT 1; SELECT 2");
    o.idle(cx);
    rewrite(&o.fx, "color = \"red\"\nread_only = true", "");
    reload(cx, o.win);
    assert!(present(cx, o.win, "conn-chip"));
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [(900., 600.), (min_w, min_h)] {
        resize(cx, o.win, w, h);
        let bar = bounds(cx, o.win, "query-toolbar").unwrap();
        let tabs = bounds(cx, o.win, "tab-area").unwrap();
        assert!(bar.right() <= tabs.right() + px(0.5), "{bar:?} in {tabs:?}");
        let shown: Vec<_> = TOOLBAR
            .iter()
            .filter_map(|id| bounds(cx, o.win, *id).map(|b| (*id, b)))
            .filter(|(_, b)| b.size.width > px(0.5))
            .collect();
        for pair in shown.windows(2) {
            let ((a, ab), (b, bb)) = (pair[0], pair[1]);
            assert!(
                bb.left() >= ab.right() - px(0.5),
                "at {w}x{h} {b} {bb:?} overlaps {a} {ab:?}"
            );
        }
        // The connection, its production chip and Run always show in full.
        for id in ["query-connection", "production-band", "run-split"] {
            let b = bounds(cx, o.win, id).unwrap();
            assert!(
                b.right() <= bar.right() + px(0.5),
                "at {w}x{h} {id} {b:?} past {bar:?}"
            );
        }
        assert!(width(cx, o.win, "query-connection") >= 60., "at {w}x{h}");
        // A wide enough window keeps every item, the row limit included, inside the toolbar.
        if w >= 900. {
            for (id, b) in &shown {
                assert!(
                    b.right() <= bar.right() + px(0.5),
                    "at {w}x{h} {id} {b:?} past {bar:?}"
                );
            }
            assert!(shown.iter().any(|(id, _)| *id == "row-limit"));
        }
    }
    // Widening the window again brings back what the narrow one dropped.
    resize(cx, o.win, 1920., 1080.);
    assert!(present(cx, o.win, "run-summary"));
    assert!(present(cx, o.win, "run-keys"));
}

// Resizes the window and draws enough frames for the toolbar to settle one level per frame.
fn resize_settled(cx: &mut TestAppContext, win: AnyWindowHandle, w: f32, h: f32) {
    cx.simulate_window_resize(win, size(px(w), px(h)));
    for _ in 0..(TOOLBAR_LEVELS + 2) {
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
fn run_keeps_its_label_after_all_and_read_only_have_dropped_theirs(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    assert!(present(cx, o.win, "read-only-badge"));
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    resize_settled(cx, o.win, 1400., min_h.max(600.));
    // Wide, everything is labelled; All and the badge are measured here.
    let all_labelled = width(cx, o.win, "run-all");
    let badge_labelled = width(cx, o.win, "read-only-badge");
    // Run labelled without its key hint is the narrowest it may get, measured on the first
    // frame that has dropped the hint while All still shows its label.
    let mut run_labelled = None;
    let mut all_bare_badge_labelled = false;
    let mut w = 1400.;
    while w >= min_w {
        resize_settled(cx, o.win, w, min_h.max(600.));
        let run = width(cx, o.win, "run");
        let (all, badge) = (
            width(cx, o.win, "run-all"),
            width(cx, o.win, "read-only-badge"),
        );
        if run_labelled.is_none() && !present(cx, o.win, "run-keys") && all >= all_labelled - 0.5 {
            run_labelled = Some(run);
        }
        if let Some(least) = run_labelled {
            assert!(
                run >= least - 0.5,
                "at {w} Run is {run} wide, under its labelled {least}"
            );
        }
        if all < all_labelled - 0.5 && badge >= badge_labelled - 0.5 {
            all_bare_badge_labelled = true;
        }
        w -= 20.;
    }
    assert!(run_labelled.is_some(), "the Run key hint never dropped");
    assert!(
        all_bare_badge_labelled,
        "no width showed All bare while the read-only badge kept its text"
    );
}

#[test]
fn the_toolbar_collapses_on_overflow_and_comes_back_once_the_width_returns() {
    let mut needed = [None; TOOLBAR_LEVELS];
    // A 700 px row in a 600 px toolbar collapses a level and remembers what it needed.
    assert_eq!(toolbar_level(0, &mut needed, px(700.), px(600.)), 1);
    assert_eq!(needed[0], Some(px(700.)));
    // It stays collapsed until the toolbar is that wide again.
    assert_eq!(toolbar_level(1, &mut needed, px(650.), px(650.)), 1);
    assert_eq!(toolbar_level(1, &mut needed, px(700.), px(700.)), 0);
    // A wide toolbar returns past every level it has room for at once.
    needed = [None; TOOLBAR_LEVELS];
    needed[0] = Some(px(700.));
    needed[1] = Some(px(650.));
    assert_eq!(toolbar_level(2, &mut needed, px(800.), px(800.)), 0);
    // The last level never collapses further: its row fits the toolbar by truncating.
    let last = TOOLBAR_LEVELS;
    assert_eq!(toolbar_level(last, &mut needed, px(900.), px(100.)), last);
}

#[gpui_kit::test]
fn the_production_rule_overlays_the_toolbar_instead_of_pushing_it_down(cx: &mut TestAppContext) {
    let plain = opened(cx, T, "", 0);
    let top = |cx: &mut TestAppContext, win| {
        let (bar, tabs) = (
            bounds(cx, win, "query-toolbar").unwrap(),
            bounds(cx, win, "tab-bar").unwrap(),
        );
        bar.top() - tabs.bottom()
    };
    let expected = top(cx, plain.win);
    rewrite(&plain.fx, "color = \"red\"", "");
    reload(cx, plain.win);
    // The open tab keeps its old colour until it reconnects; a new one opens as production.
    support::open_connection_row(cx, plain.win, "lite");
    assert!(present(cx, plain.win, "production-band"));
    assert_eq!(top(cx, plain.win), expected);
    let rule = bounds(cx, plain.win, "production-rule").unwrap();
    let bar = bounds(cx, plain.win, "query-toolbar").unwrap();
    assert_eq!((rule.top(), rule.size.height), (bar.top(), px(2.)));
}

// A client-decorated window pads each untiled side with the border's shadow; layout gets the rest.
#[test]
fn the_usable_size_leaves_out_the_shadow_on_each_untiled_side() {
    use dbento_app::shell::usable_size;
    use gpui_kit::{Decorations, Tiling};
    let viewport = size(px(1000.), px(700.));
    let floating = Decorations::Client {
        tiling: Tiling::default(),
    };
    assert_eq!(
        usable_size(viewport, floating, Some(px(20.))),
        size(px(960.), px(660.))
    );
    let left_half = Decorations::Client {
        tiling: Tiling {
            top: true,
            left: true,
            right: false,
            bottom: true,
        },
    };
    assert_eq!(
        usable_size(viewport, left_half, Some(px(20.))),
        size(px(980.), px(700.))
    );
    assert_eq!(
        usable_size(viewport, Decorations::Server, Some(px(20.))),
        viewport
    );
    assert_eq!(usable_size(viewport, floating, None), viewport);
}

// Tooltip text wraps at 344 px, or narrower in a frame too small for that box.
#[test]
fn the_tooltip_cap_narrows_below_a_360_px_frame() {
    use dbento_app::theme::tip_cap;
    assert_eq!(tip_cap(px(1000.)), px(344.));
    assert_eq!(tip_cap(px(360.)), px(344.));
    assert_eq!(tip_cap(px(320.)), px(304.));
    assert_eq!(tip_cap(px(10.)), px(0.));
}

// Whether `inner` lies within `outer`'s left and right edges, allowing for rounding.
fn within(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left() - px(0.5) && inner.right() <= outer.right() + px(0.5)
}

#[gpui_kit::test]
fn the_start_panel_fits_the_tab_area_and_drops_its_chips_only_when_they_do_not_fit(
    cx: &mut TestAppContext,
) {
    let o = opened(cx, "", "", 0);
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-w", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(present(cx, o.win, "start-card"));
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [(1600., 900.), (640., 480.), (min_w, min_h)] {
        resize(cx, o.win, w, h);
        let (card, tabs) = (
            bounds(cx, o.win, "start-card").unwrap(),
            bounds(cx, o.win, "tab-area").unwrap(),
        );
        assert!(within(card, tabs), "at {w}x{h} {card:?} in {tabs:?}");
        let title = bounds(cx, o.win, "start-title").unwrap();
        assert!(within(title, card), "at {w}x{h} the title {title:?}");
        for ix in 0..4usize {
            let row = bounds(cx, o.win, ("start-action", ix)).unwrap();
            assert!(within(row, card), "at {w}x{h} row {ix} {row:?}");
            let label = bounds(cx, o.win, ("start-label", ix)).unwrap();
            assert!(within(label, row), "at {w}x{h} label {ix} {label:?}");
            match bounds(cx, o.win, ("start-keys", ix)) {
                Some(keys) => {
                    assert!(within(keys, row), "at {w}x{h} keys {ix} {keys:?}");
                    assert!(keys.left() >= label.right(), "at {w}x{h} keys {ix} overlap");
                }
                // A wide pane keeps every chip; only a narrow one drops them.
                None => assert!(w < 1600., "at {w}x{h} keys {ix} dropped"),
            }
        }
    }
    // The smallest window has no room for the longest row with its chip.
    assert!(bounds(cx, o.win, ("start-keys", 2usize)).is_none());
    // Widening the window brings the chips back.
    resize(cx, o.win, 1600., 900.);
    assert!(bounds(cx, o.win, ("start-keys", 2usize)).is_some());
}

const FIVE_K: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
// The footer's left-hand items, left to right.
const FOOTER: [&str; 6] = [
    "footer-rows",
    "result-count-total",
    "local-sort",
    "auto-load-paused",
    "fetch-next",
    "fetch-all",
];

#[gpui_kit::test]
fn the_results_footer_stays_one_line_in_the_smallest_window(cx: &mut TestAppContext) {
    // A parked, locally sorted result: the busiest footer the toolbar Count leaves behind.
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, cx| assert!(m.sort_loaded(0, 0, Some(true), cx)));
    resize(cx, o.win, 1440., 900.);
    let rows_wide = bounds(cx, o.win, "footer-rows").unwrap().size.width;
    let sort_wide = bounds(cx, o.win, "local-sort").unwrap().size.width;
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    // Down to a mid-sized window every item stays whole, apart and on the footer's line.
    for (w, h) in [(1440., 900.), (900., 600.), (700., 600.)] {
        resize(cx, o.win, w, h);
        let footer = bounds(cx, o.win, "result-footer").unwrap();
        assert_eq!(footer.size.height, px(28.), "at {w}x{h}");
        // `inspector-toggle-tip` has no test_support; the kit button inside it does.
        let end = bounds(cx, o.win, "inspector-toggle").unwrap();
        let shown: Vec<_> = FOOTER
            .iter()
            .filter_map(|id| bounds(cx, o.win, *id).map(|b| (*id, b)))
            .filter(|(_, b)| b.size.width > px(0.5))
            .collect();
        for (id, b) in &shown {
            assert!(
                b.right() <= end.left() + px(0.5),
                "at {w}x{h} {id} {b:?} runs into {end:?}"
            );
            assert!(
                b.top() >= footer.top() - px(0.5) && b.bottom() <= footer.bottom() + px(0.5),
                "at {w}x{h} {id} {b:?} leaves the footer line {footer:?}"
            );
        }
        for pair in shown.windows(2) {
            let ((a, ab), (b, bb)) = (pair[0], pair[1]);
            assert!(
                bb.left() >= ab.right() - px(0.5),
                "at {w}x{h} {b} {bb:?} overlaps {a} {ab:?}"
            );
        }
        let rows = bounds(cx, o.win, "footer-rows").unwrap().size.width;
        assert_eq!(rows, rows_wide, "at {w}x{h} the row count is cut");
        for id in ["fetch-next", "fetch-all"] {
            assert!(
                shown.iter().any(|(s, _)| *s == id),
                "at {w}x{h} {id} is gone"
            );
        }
    }
    // The mid-sized window has collapsed the sort note to its icon.
    let sort = bounds(cx, o.win, "local-sort").unwrap().size.width;
    assert!(
        sort <= px(14.),
        "at 700 the sort note is still {sort:?} wide"
    );
    // At the smallest window the left-hand group clips: the row count stays whole and
    // nothing it shows reaches the right-hand buttons.
    resize(cx, o.win, min_w, min_h);
    let footer = bounds(cx, o.win, "result-footer").unwrap();
    assert_eq!(footer.size.height, px(28.), "at the smallest window");
    let end = bounds(cx, o.win, "inspector-toggle").unwrap();
    let left = bounds(cx, o.win, "footer-left").unwrap();
    assert!(
        left.right() <= end.left() + px(0.5),
        "{left:?} runs into {end:?}"
    );
    let rows = bounds(cx, o.win, "footer-rows").unwrap();
    assert_eq!(rows.size.width, rows_wide, "the row count is cut");
    assert!(
        rows.right() <= left.right() + px(0.5),
        "the row count {rows:?} is clipped by {left:?}"
    );
    for id in FOOTER {
        let Some(b) = bounds(cx, o.win, id) else {
            continue;
        };
        let visible = b.intersect(&left);
        assert!(
            visible.size.width <= px(0.5) || visible.right() <= end.left() + px(0.5),
            "{id} {visible:?} shows under {end:?}"
        );
        assert!(
            b.top() >= footer.top() - px(0.5) && b.bottom() <= footer.bottom() + px(0.5),
            "{id} {b:?} leaves the footer line {footer:?}"
        );
    }
    // The fetch buttons stay whole beside the clipped group, never inside it.
    let items = bounds(cx, o.win, "footer-items").unwrap();
    for id in ["fetch-next", "fetch-all"] {
        let b = bounds(cx, o.win, id).unwrap_or_else(|| panic!("{id} at the smallest window"));
        assert!(b.size.width > px(8.), "{id} {b:?} has no width");
        assert!(
            b.left() >= items.right() - px(0.5) && b.right() <= left.right() + px(0.5),
            "{id} {b:?} is clipped: items {items:?}, left {left:?}"
        );
    }
    // The read-only lock shown as an icon still says so to assistive tech.
    assert_eq!(
        label_of(cx, o.win, "footer-read-only").as_deref(),
        Some("read-only"),
        "the footer's read-only icon lost its label"
    );
    // A wide window brings the full words back.
    resize(cx, o.win, 1440., 900.);
    let sort = bounds(cx, o.win, "local-sort").unwrap().size.width;
    assert_eq!(sort, sort_wide, "the sort note stays collapsed");
}

// Where `ids` sit in the frame the window last drew by itself, without drawing another.
fn as_drawn(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    ids: &[&'static str],
) -> Vec<Option<Bounds<Pixels>>> {
    cx.update_window(win, |_, w, _| {
        ids.iter()
            .map(|id| w.try_find(*id).map(|e| e.bounds()))
            .collect()
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_footer_and_toolbar_settle_after_a_resize_without_further_input(cx: &mut TestAppContext) {
    // A parked, locally sorted result fills both the toolbar and the footer.
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, cx| assert!(m.sort_loaded(0, 0, Some(true), cx)));
    resize(cx, o.win, 1440., 900.);
    const WATCHED: [&str; 7] = [
        "footer-left",
        "local-sort",
        "fetch-next",
        "inspector-toggle",
        "run-split",
        "count-tip",
        "row-limit",
    ];
    // Only the resize itself, then whatever frames the window asks for on its own.
    cx.simulate_window_resize(o.win, size(px(480.), px(800.)));
    cx.run_until_parked();
    let settled = as_drawn(cx, o.win, &WATCHED);
    for _ in 0..4 {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    assert_eq!(
        settled,
        as_drawn(cx, o.win, &WATCHED),
        "the footer and toolbar kept changing after the resize had settled"
    );
}

#[gpui_kit::test]
fn a_memory_footer_settles_after_a_resize_each_way_without_further_input(cx: &mut TestAppContext) {
    const WATCHED: [&str; 6] = [
        "footer-left",
        "footer-note",
        "memory-run-again",
        "footer-read-only",
        "footer-elapsed",
        "inspector-toggle",
    ];
    let o = opened(cx, "", "read_only = true", 0);
    ended(cx, &o, FIVE_K, dbento_app::runner::ParkEnd::Memory);
    resize(cx, o.win, 1440., 800.);
    let wide = as_drawn(cx, o.win, &WATCHED);
    let mut drawn = Vec::new();
    // Only each resize itself, then whatever frames the window asks for on its own.
    for w in [480., 1440.] {
        cx.simulate_window_resize(o.win, size(px(w), px(800.)));
        cx.run_until_parked();
        let settled = as_drawn(cx, o.win, &WATCHED);
        for _ in 0..4 {
            cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(
            settled,
            as_drawn(cx, o.win, &WATCHED),
            "the footer kept changing after the resize to {w} had settled"
        );
        drawn.push(settled);
    }
    let button = |f: &[Option<Bounds<Pixels>>]| f[2].expect("run again").size.width;
    assert!(button(&drawn[0]) <= px(28.), "at 480: {:?}", drawn[0]);
    assert_eq!(drawn[1], wide, "1440 does not come back as it was");
}

// Whether each Start row's chip is in the frame the window last drew by itself.
fn start_chips_as_drawn(cx: &mut TestAppContext, win: AnyWindowHandle) -> Vec<bool> {
    cx.update_window(win, |_, w, _| {
        (0..4usize)
            .map(|ix| w.try_find(("start-keys", ix)).is_some())
            .collect()
    })
    .unwrap()
}

// A window resize always gets a second frame from the split settling, so the dock is what
// narrows the Start panel here: it moves the tab area's width without resizing the split.
#[gpui_kit::test]
fn the_start_panel_chips_settle_when_the_dock_opens_or_closes_without_further_input(
    cx: &mut TestAppContext,
) {
    let o = opened(cx, "", "", 0);
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-w", cx))
        .unwrap();
    cx.run_until_parked();
    // Wide enough for every chip until the dock takes its share of the tab area.
    resize(cx, o.win, 800., 800.);
    assert_eq!(start_chips_as_drawn(cx, o.win), [true; 4]);
    for open in [true, false] {
        o.shell.update(cx, |s, cx| s.toggle_history(cx));
        cx.run_until_parked();
        let settled = start_chips_as_drawn(cx, o.win);
        assert_eq!(settled, [!open; 4], "with the dock open: {open}");
        for _ in 0..4 {
            cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(
            settled,
            start_chips_as_drawn(cx, o.win),
            "with the dock open: {open}, the chips kept changing after the toggle had settled"
        );
    }
}

// Parks `sql` at a 1,000-row cap, then ends the park as its idle expiry would.
fn expired(cx: &mut TestAppContext, o: &support::Opened, sql: &str) {
    ended(cx, o, sql, dbento_app::runner::ParkEnd::Idle);
}
// Parks `sql` at a 1,000-row cap, then ends the park as `by` would.
fn ended(cx: &mut TestAppContext, o: &support::Opened, sql: &str, by: dbento_app::runner::ParkEnd) {
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, sql);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(dbento_app::runner::Event::ParkExpired { run_id, by });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().last().is_some_and(|r| r.store.end().is_some())
        })
    });
}

#[gpui_kit::test]
fn the_footer_text_buttons_become_whole_icons_in_the_smallest_window(cx: &mut TestAppContext) {
    let (min_w, _) = dbento_app::app::MIN_WINDOW;
    for (id, sql, label) in [
        ("run-again", FIVE_K.to_owned(), "Run again with 10,000"),
        (
            "raise-limit",
            format!("SELECT 1;\n{FIVE_K}"),
            "Raise limit to 10,000",
        ),
    ] {
        let o = opened(cx, "", "read_only = true", 0);
        expired(cx, &o, &sql);
        resize(cx, o.win, min_w, 800.);
        let left = bounds(cx, o.win, "footer-left").unwrap();
        let b = bounds(cx, o.win, id).unwrap();
        assert!(
            b.size.width <= px(28.) && b.right() <= left.right() + px(0.5),
            "{id} {b:?} is not a whole icon inside {left:?}"
        );
        assert_eq!(label_of(cx, o.win, id).as_deref(), Some(label), "{id}");
        // Widening the window brings the words back.
        resize(cx, o.win, 1440., 900.);
        assert!(bounds(cx, o.win, id).unwrap().size.width > px(60.), "{id}");
    }
}

#[gpui_kit::test]
fn run_again_stays_whole_beside_a_count_in_the_smallest_window(cx: &mut TestAppContext) {
    // A counted, locally sorted, read-only park: the count text crowds the left-hand group.
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, cx| assert!(m.sort_loaded(0, 0, Some(true), cx)));
    support::click_id(cx, o.win, "count");
    wait_real(cx, "the closed stream", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.parked_at_cap().is_none())
    });
    wait_real(cx, "run again", |cx| present(cx, o.win, "run-again"));
    let (min_w, min_h) = dbento_app::app::MIN_WINDOW;
    for (w, h) in [
        (1440., 900.),
        (900., 600.),
        (700., 600.),
        (min_w, 800.),
        (min_w, min_h),
    ] {
        resize(cx, o.win, w, h);
        let footer = bounds(cx, o.win, "result-footer").unwrap();
        let left = bounds(cx, o.win, "footer-left").unwrap();
        let end = bounds(cx, o.win, "inspector-toggle").unwrap();
        let b = bounds(cx, o.win, "run-again").unwrap();
        // The left-hand group clips what it cannot fit: whatever it lays out past its edge
        // lands under the row view buttons unseen. Run again must show inside the group or
        // in the room between it and those buttons.
        let shown = b.right() <= left.right() + px(0.5)
            || (b.left() >= left.right() - px(0.5) && b.right() <= end.left() + px(0.5));
        assert!(
            shown,
            "at {w}x{h} run-again {b:?} is clipped by footer-left {left:?} under {end:?}"
        );
        assert!(
            within(b, footer),
            "at {w}x{h} run-again {b:?} leaves {footer:?}"
        );
        assert!(
            b.size.width > px(10.),
            "at {w}x{h} run-again {b:?} is squashed"
        );
    }
    let b = bounds(cx, o.win, "run-again").unwrap();
    assert!(
        b.size.width <= px(28.),
        "at the smallest window run-again {b:?} is not an icon"
    );
    assert_eq!(
        label_of(cx, o.win, "footer-read-only").as_deref(),
        Some("read-only")
    );
}
