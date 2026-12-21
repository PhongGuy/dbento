//! The results footer at the total memory cap: its words at every width, and after a memory end.
use crate::support::{MANY, Opened, hover, label_of, launched, opened, present, wait_real};
use dbento_app::results::{OwnLimit, own_pause};
use dbento_app::results_pane::{auto_pause_short, expiry_note, expiry_tip, expiry_warns};
use dbento_app::runner::{Event, ParkEnd};
use dbento_app::tab_model::{AutoPause, Expiry};
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, px, size};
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
