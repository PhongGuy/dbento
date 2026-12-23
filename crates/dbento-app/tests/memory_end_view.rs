//! The results footer at the total memory cap: its words at every width, and after a memory end.
use crate::support::{MANY, Opened, hover, label_of, launched, opened, present, wait_real};
use dbento_app::results::{OwnLimit, own_pause};
use dbento_app::results_pane::{
    auto_pause_compact, auto_pause_short, auto_pause_text, expiry_note, expiry_tip, expiry_warns,
    note_tip,
};
use dbento_app::runner::{Event, ParkEnd};
use dbento_app::tab_model::{AutoPause, Expiry};
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Bounds, Pixels, TestAppContext, px, size};
use std::time::Duration;

const NOTE: &str = "Loading stopped: open results reached the memory limit";
const ROWS_NOTE: &str = "Loading stopped at the auto-load limit of 500,000 rows";
const HALF_NOTE: &str = "Loading stopped at half the memory budget";
const OWN_TIP: &str = "Past this limit, rows load only when asked for before the result goes idle.";

fn parked(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    o
}
fn resize(cx: &mut TestAppContext, o: &Opened, w: f32) {
    cx.simulate_window_resize(o.win, size(px(w), px(800.)));
    for _ in 0..3 {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}
/// The drawn width of the pause note.
fn width(cx: &mut TestAppContext, o: &Opened) -> f32 {
    cx.update_window(o.win, |_, w, _| {
        w.try_find("auto-load-paused")
            .map_or(0., |e| f32::from(e.bounds().size.width))
    })
    .unwrap()
}
/// Whether hovering `id` raises a tooltip.
fn has_tip(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> bool {
    hover(cx, o.win, id);
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    present(cx, o.win, "tooltip")
}
/// Narrows the window until the pause note is neither whole nor an icon: the middle level.
fn to_the_middle_level(cx: &mut TestAppContext, o: &Opened) {
    resize(cx, o, 2_400.);
    let whole = width(cx, o);
    assert!(whole > 100., "the whole sentence shows: {whole}");
    for step in 1..90u16 {
        resize(cx, o, 2_400. - 20. * f32::from(step));
        let w = width(cx, o);
        if w < whole - 1. {
            assert!(w > 20., "the note went from whole to an icon: {w}");
            return;
        }
    }
    panic!("the note never shortened");
}

#[test]
fn the_memory_texts_read_as_the_spec_says() {
    assert_eq!(expiry_note(Expiry::Memory), NOTE);
    assert_eq!(
        expiry_tip(Expiry::Memory).as_deref(),
        Some("Close other results or raise the limit, then run again.")
    );
    assert!(expiry_warns(Expiry::Memory));
    let total = AutoPause::Total {
        held: 3 << 29,
        cap: 1 << 30,
    };
    assert_eq!(
        auto_pause_short(total),
        "Paused at the 1.0 GiB memory limit"
    );
    for p in [AutoPause::Rows(1), AutoPause::Memory, AutoPause::LocalSort] {
        assert_eq!(auto_pause_short(p), "auto-load paused");
    }
}

#[gpui_kit::test]
fn a_query_ended_for_memory_offers_the_memory_limit_not_more_rows(cx: &mut TestAppContext) {
    let o = parked(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::Memory,
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results()[0].store.end().is_some()
        })
    });
    assert_eq!(label_of(cx, o.win, "footer-note").as_deref(), Some(NOTE));
    assert_eq!(
        label_of(cx, o.win, "auto-pause-raise-limit").as_deref(),
        Some("Raise limit")
    );
    for id in ["run-again", "raise-limit", "auto-load-paused", "fetch-next"] {
        assert!(!present(cx, o.win, id), "{id} is the wrong remedy");
    }
    assert!(has_tip(cx, &o, "footer-note"));
}

#[gpui_kit::test]
fn the_total_pause_keeps_its_sentence_at_the_middle_level(cx: &mut TestAppContext) {
    let o = parked(cx);
    o.model(cx).update(cx, |m, cx| {
        m.set_total_cap(Some(1));
        cx.notify();
    });
    to_the_middle_level(cx, &o);
    let label = label_of(cx, o.win, "auto-load-paused").unwrap_or_default();
    assert!(label.contains("of the 1 byte limit"), "{label}");
    assert!(has_tip(cx, &o, "auto-load-paused"));
}

#[gpui_kit::test]
fn a_per_result_pause_has_a_tooltip_at_the_middle_level(cx: &mut TestAppContext) {
    let o = parked(cx);
    o.model(cx).update(cx, |m, cx| {
        m.set_auto_load_rows(1_000);
        cx.notify();
    });
    to_the_middle_level(cx, &o);
    assert!(has_tip(cx, &o, "auto-load-paused"));
}

#[test]
fn the_own_pause_names_the_ceiling_before_half_the_budget() {
    assert_eq!(own_pause(999, 0, 1_000, 100), None);
    assert_eq!(own_pause(1_000, 0, 1_000, 100), Some(OwnLimit::Rows(1_000)));
    assert_eq!(
        own_pause(1_000, 50, 1_000, 100),
        Some(OwnLimit::Rows(1_000))
    );
    assert_eq!(own_pause(0, 49, 1_000, 100), None);
    assert_eq!(own_pause(0, 50, 1_000, 100), Some(OwnLimit::Memory));
    assert_eq!(
        own_pause(0, u64::MAX, 1_000, u64::MAX),
        Some(OwnLimit::Memory)
    );
}

#[test]
fn the_auto_load_texts_name_the_limit() {
    let rows = Expiry::AutoLoad(OwnLimit::Rows(500_000));
    let half = Expiry::AutoLoad(OwnLimit::Memory);
    assert_eq!(expiry_note(rows), ROWS_NOTE);
    assert_eq!(expiry_note(half), HALF_NOTE);
    for by in [rows, half] {
        assert_eq!(expiry_tip(by).as_deref(), Some(OWN_TIP));
        assert!(expiry_warns(by));
    }
}

#[gpui_kit::test]
fn a_query_ended_at_its_auto_load_limit_names_it_and_offers_more_rows(cx: &mut TestAppContext) {
    let o = parked(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::AutoLoad(OwnLimit::Rows(500_000)),
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results()[0].store.end().is_some()
        })
    });
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some(ROWS_NOTE)
    );
    assert!(
        present(cx, o.win, "run-again"),
        "a later run may load past it"
    );
    assert!(
        !present(cx, o.win, "auto-pause-raise-limit"),
        "no setting to raise"
    );
    assert!(has_tip(cx, &o, "footer-note"));
}

#[gpui_kit::test]
fn a_browse_ended_at_its_row_ceiling_shows_the_end_not_the_pause(cx: &mut TestAppContext) {
    let big = "CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT); \
        WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
        INSERT INTO big SELECT x, 'v' FROM r;";
    let o = launched(cx, big, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    // The 1,000 rows parked at the cap are at the ceiling, so it ends there as the runner would.
    m.update(cx, |m, cx| {
        m.set_auto_load_rows(1_000);
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::AutoLoad(OwnLimit::Rows(1_000)),
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.continuation().is_some())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m.auto_load_paused(0)),
        Some(AutoPause::Rows(1_000)),
        "the ceiling still pauses it"
    );
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Loading stopped at the auto-load limit of 1,000 rows")
    );
    assert!(!present(cx, o.win, "auto-load-paused"), "one reason, once");
}

#[test]
fn the_total_pause_has_a_compact_text_and_the_others_none() {
    let total = AutoPause::Total {
        held: 3 << 29,
        cap: 1 << 30,
    };
    assert_eq!(
        auto_pause_compact(total).as_deref(),
        Some("Paused at 1.0 GiB")
    );
    for p in [AutoPause::Rows(1), AutoPause::Memory, AutoPause::LocalSort] {
        assert_eq!(auto_pause_compact(p), None, "{p:?}");
    }
}

#[test]
fn a_note_tip_carries_the_note_with_its_remedy_and_the_bare_note_only_at_the_last_level() {
    let note = expiry_note(Expiry::Memory);
    let remedy = expiry_tip(Expiry::Memory);
    let both = format!("{note}\n{}", remedy.as_deref().unwrap());
    for last in [false, true] {
        assert_eq!(
            note_tip(&note, remedy.as_deref(), last).as_deref(),
            Some(both.as_str())
        );
    }
    let idle = expiry_note(Expiry::Idle);
    assert_eq!(expiry_tip(Expiry::Idle), None);
    assert_eq!(note_tip(&idle, None, false), None);
    assert_eq!(note_tip(&idle, None, true).as_deref(), Some(idle.as_str()));
}

/// A result paused at a 1-byte total cap, so the total pause is the footer's note.
fn total_paused(cx: &mut TestAppContext) -> Opened {
    let o = parked(cx);
    o.model(cx).update(cx, |m, cx| {
        m.set_total_cap(Some(1));
        cx.notify();
    });
    o
}
fn bounds_of(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> Option<Bounds<Pixels>> {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).map(|e| e.bounds())
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_total_pause_reads_at_every_width_with_the_explorer_shown(cx: &mut TestAppContext) {
    let o = total_paused(cx);
    let p = o
        .model(cx)
        .read_with(cx, |m, _| m.auto_load_paused(0))
        .expect("the total pause");
    let sentence = auto_pause_text(p);
    // The whole sentence needs a wide window; at 1280 the shorter words still read.
    resize(cx, &o, 2_400.);
    let whole = width(cx, &o);
    assert!(whole > 600., "at 2400 the whole sentence shows: {whole}");
    resize(cx, &o, 1_280.);
    let shorter = width(cx, &o);
    assert!(shorter > 150., "at 1280 the pause is {shorter} wide");
    // At 900 the shorter words give way to the compact text, not straight to an icon.
    resize(cx, &o, 900.);
    let w = width(cx, &o);
    assert!(
        w > 20. && w < shorter - 1.,
        "at 900 the pause is {w} wide, not the compact text"
    );
    assert_eq!(
        label_of(cx, o.win, "auto-load-paused").as_deref(),
        Some(sentence.as_str())
    );
    // At the smallest window the pause is an icon, and its remedy stays whole beside it.
    resize(cx, &o, 480.);
    let w = width(cx, &o);
    assert!(w > 0. && w <= 14., "at 480 the pause is {w} wide");
    let footer = bounds_of(cx, &o, "result-footer").unwrap();
    let left = bounds_of(cx, &o, "footer-left").unwrap();
    let items = bounds_of(cx, &o, "footer-items").unwrap();
    let raise = bounds_of(cx, &o, "auto-pause-raise-limit").expect("raise limit at 480");
    assert!(
        raise.size.width > px(8.) && raise.size.width <= px(28.),
        "{raise:?}"
    );
    assert!(
        raise.left() >= items.right() - px(0.5) && raise.right() <= left.right() + px(0.5),
        "{raise:?} is clipped: items {items:?}, left {left:?}"
    );
    assert!(
        raise.top() >= footer.top() - px(0.5) && raise.bottom() <= footer.bottom() + px(0.5),
        "{raise:?} leaves the footer {footer:?}"
    );
}

// At the smallest window with the explorer shown, the pause icon, both fetch buttons and the
// remedy all stay whole beside an uncut row count, and the icon still raises its tooltip.
#[gpui_kit::test]
fn the_narrowest_paused_footer_keeps_its_icons_whole(cx: &mut TestAppContext) {
    let o = total_paused(cx);
    resize(cx, &o, 1_280.);
    let rows_wide = bounds_of(cx, &o, "footer-rows").unwrap().size.width;
    resize(cx, &o, 480.);
    let items = bounds_of(cx, &o, "footer-items").unwrap();
    let left = bounds_of(cx, &o, "footer-left").unwrap();
    let pause = bounds_of(cx, &o, "auto-load-paused").expect("the pause icon at 480");
    let shown = pause.intersect(&items);
    assert!(
        shown.size.width >= px(12.) - px(0.01),
        "the pause icon {pause:?} is cut by {items:?}"
    );
    for id in ["fetch-next", "fetch-all", "auto-pause-raise-limit"] {
        let b = bounds_of(cx, &o, id).unwrap_or_else(|| panic!("{id} at 480"));
        assert!(
            b.size.width > px(8.)
                && b.left() >= items.right() - px(0.5)
                && b.right() <= left.right() + px(0.5),
            "{id} {b:?} is clipped: items {items:?}, left {left:?}"
        );
    }
    let rows = bounds_of(cx, &o, "footer-rows").unwrap();
    assert_eq!(rows.size.width, rows_wide, "the row count is cut");
    assert!(
        rows.right() <= items.right() + px(0.5),
        "{rows:?} in {items:?}"
    );
    assert!(
        has_tip(cx, &o, "auto-load-paused"),
        "the pause icon raises no tooltip"
    );
}

#[gpui_kit::test]
fn the_memory_note_tooltip_carries_the_note_and_its_remedy(cx: &mut TestAppContext) {
    let o = parked(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::Memory,
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results()[0].store.end().is_some()
        })
    });
    let want = format!("{NOTE}\n{}", expiry_tip(Expiry::Memory).unwrap());
    for w in [1_280., 480.] {
        resize(cx, &o, w);
        assert!(has_tip(cx, &o, "footer-note"), "at {w}");
        assert_eq!(
            label_of(cx, o.win, "tooltip-text").as_deref(),
            Some(want.as_str()),
            "at {w}"
        );
        hover(cx, o.win, "result-grid");
    }
}

/// A parked result whose memory end has landed, so `footer-note` carries the long memory tip.
fn memory_ended(cx: &mut TestAppContext) -> Opened {
    let o = parked(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::Memory,
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results()[0].store.end().is_some()
        })
    });
    o
}

/// Turns on floating client decorations, narrows the window to `w` and returns the visible
/// frame inside the shadow inset the kit border then sets.
fn client_frame(cx: &mut TestAppContext, o: &Opened, w: f32) -> Bounds<Pixels> {
    use gpui_kit::{Decorations, Tiling};
    cx.simulate_window_decorations_change(
        o.win,
        Decorations::Client {
            tiling: Tiling::default(),
        },
    );
    resize(cx, o, w);
    let inset = cx
        .update_window(o.win, |_, w, _| w.client_inset())
        .unwrap()
        .expect("the client border sets its inset");
    assert!(inset > px(0.), "{inset:?}");
    Bounds::new(
        gpui_kit::point(inset, inset),
        size(px(w) - inset * 2., px(800.) - inset * 2.),
    )
}

/// Moves the pointer to `at` and waits out the tooltip delay.
fn hover_at(cx: &mut TestAppContext, o: &Opened, at: gpui_kit::Point<Pixels>) {
    use gpui_kit::{InputEvent as _, Modifiers, MouseMoveEvent};
    cx.update_window(o.win, |_, w, cx| {
        w.dispatch_event(
            MouseMoveEvent {
                position: at,
                pressed_button: None,
                modifiers: Modifiers::default(),
            }
            .to_platform_input(),
            cx,
        );
        w.render_frame(cx);
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
}

/// The pointer's position in the window.
fn pointer(cx: &mut TestAppContext, o: &Opened) -> gpui_kit::Point<Pixels> {
    cx.update_window(o.win, |_, w, _| w.mouse_position())
        .unwrap()
}

fn assert_frame_inside(tip: Bounds<Pixels>, frame: Bounds<Pixels>, at: &str) {
    let m = px(4.) - px(0.5);
    assert!(
        tip.left() >= frame.left() + m
            && tip.right() <= frame.right() - m
            && tip.top() >= frame.top() + m
            && tip.bottom() <= frame.bottom() - m,
        "{at}: the tooltip {tip:?} is not 4 px inside the frame {frame:?}"
    );
}

// A tooltip opens beside the pointer, not a shadow's width away from it.
#[gpui_kit::test]
fn the_note_tooltip_sits_by_the_pointer_at_1280(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    resize(cx, &o, 1_280.);
    assert!(has_tip(cx, &o, "footer-note"));
    let at = pointer(cx, &o);
    let tip = bounds_of(cx, &o, "tooltip-frame").expect("the tooltip frame");
    assert!(
        (tip.left() - at.x).abs() <= px(2.),
        "the tooltip {tip:?} is not by the pointer {at:?}"
    );
    // The footer sits at the window's bottom, so the box may flip above the pointer.
    let below = tip.top() >= at.y - px(0.5) && tip.top() <= at.y + px(6.);
    let above = tip.bottom() <= at.y + px(0.5) && tip.bottom() >= at.y - px(6.);
    assert!(
        below || above,
        "the tooltip {tip:?} is not beside the pointer {at:?}"
    );
}

// A tooltip raised at either edge of a narrow window stays inside the client frame, not the
// bare viewport with its shadow, and its text wraps at the cap instead of overflowing.
#[gpui_kit::test]
fn the_tooltips_stay_inside_the_window_frame_at_480(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    let frame = client_frame(cx, &o, 480.);
    let note = bounds_of(cx, &o, "footer-note").expect("the note");
    hover_at(
        cx,
        &o,
        gpui_kit::point(note.left() + px(1.), note.center().y),
    );
    let tip = bounds_of(cx, &o, "tooltip-frame").expect("the note tooltip by the left edge");
    assert_frame_inside(tip, frame, "by the left edge");
    let text = bounds_of(cx, &o, "tooltip-text").expect("the tooltip text");
    assert!(
        text.size.width <= px(344.5) && text.size.width > px(200.),
        "the text does not wrap at the cap: {text:?}"
    );
    assert!(
        text.size.height > px(40.),
        "the note and its remedy fit no more than two lines: {text:?}"
    );
    assert!(
        text.left() >= tip.left() && text.right() <= tip.right(),
        "{text:?} overflows {tip:?}"
    );
    hover(cx, o.win, "result-grid");
    let end = bounds_of(cx, &o, "inspector-toggle").expect("the inspector toggle");
    hover_at(
        cx,
        &o,
        gpui_kit::point(end.right() - px(1.), end.center().y),
    );
    let tip = bounds_of(cx, &o, "tooltip-frame").expect("the toggle tooltip by the right edge");
    assert_frame_inside(tip, frame, "by the right edge");
}
