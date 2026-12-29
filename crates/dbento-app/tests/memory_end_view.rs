//! The results footer at the total memory cap: its words at every width, and after a memory end.
use crate::support::{
    MANY, Opened, batches, click_id, hover, label_of, launched, opened, present, wait_real,
};
use dbento_app::results::{OwnLimit, ResultStore, own_pause};
use dbento_app::results_pane::{
    MORE_ROWS_RELEASED, MemoryStop, auto_pause_compact, auto_pause_short, auto_pause_text,
    expiry_note, expiry_note_short, expiry_tip, expiry_warns, memory_tip, note_tip,
};
use dbento_app::runner::{Event, ParkEnd, StatementEnd};
use dbento_app::tab_model::{AutoPause, Expiry};
use dbento_core::{ExecuteError, RelationKind};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Bounds, Pixels, TestAppContext, px, size};
use std::time::Duration;

const NOTE: &str = "Loading stopped: open results reached the memory limit";
const ROWS_NOTE: &str = "Loading stopped at the auto-load limit of 500,000 rows";
const HALF_NOTE: &str = "Loading stopped at half the memory budget";
const FULL_TIP: &str = "Loading does not resume by itself. Close results in other tabs or raise the limit, \
    then run the query again.";
const ROOM_TIP: &str = "There is room again. Run the query again to load more.";
const OWN_TIP: &str = "Past this limit, rows load only when asked for before the result goes idle.";

fn parked(cx: &mut TestAppContext) -> Opened {
    parked_on(cx, "")
}
/// [`parked`] on a connection with the extra settings `extra`.
fn parked_on(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = opened(cx, "", extra, 0);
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
    assert_eq!(expiry_tip(Expiry::Memory).as_deref(), Some(FULL_TIP));
    assert_eq!(
        memory_tip(MemoryStop::Query, false).as_deref(),
        Some(FULL_TIP)
    );
    assert_eq!(
        memory_tip(MemoryStop::Query, true).as_deref(),
        Some(ROOM_TIP)
    );
    assert_eq!(
        memory_tip(MemoryStop::Script, false).as_deref(),
        Some(
            "Loading does not resume by itself. Close results in other tabs or raise the limit, \
             then run the script again."
        )
    );
    assert_eq!(
        memory_tip(MemoryStop::Script, true).as_deref(),
        Some("There is room again. Run the script again to load more.")
    );
    assert_eq!(
        memory_tip(MemoryStop::Browse, false).as_deref(),
        Some(
            "Fetch next loads more now; scrolling loads on once other results are closed \
             or the limit is raised."
        )
    );
    assert_eq!(memory_tip(MemoryStop::Browse, true), None);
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

/// The `footer-note` tooltip text after hovering it, then the pointer moved off.
fn note_tooltip(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    assert!(has_tip(cx, o, "footer-note"), "the note raises a tooltip");
    let text = label_of(cx, o.win, "tooltip-text");
    hover(cx, o.win, "result-grid");
    text
}
/// Sets the shared total cap and lets the footer re-read it.
fn cap_at(cx: &mut TestAppContext, o: &Opened, cap: Option<u64>) {
    o.model(cx).update(cx, |m, cx| {
        m.set_total_cap(cap);
        cx.notify();
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_query_ended_for_memory_offers_the_memory_limit_not_more_rows(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    cap_at(cx, &o, Some(1));
    assert_eq!(label_of(cx, o.win, "footer-note").as_deref(), Some(NOTE));
    assert_eq!(
        label_of(cx, o.win, "auto-pause-raise-limit").as_deref(),
        Some("Raise limit")
    );
    for id in [
        "memory-run-again",
        "run-again",
        "raise-limit",
        "auto-load-paused",
        "fetch-next",
    ] {
        assert!(!present(cx, o.win, id), "{id} is the wrong remedy");
    }
    let want = format!("{NOTE}\n{FULL_TIP}");
    assert_eq!(note_tooltip(cx, &o).as_deref(), Some(want.as_str()));
}

#[gpui_kit::test]
fn a_query_ended_for_memory_offers_a_rerun_once_there_is_room(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    cap_at(cx, &o, Some(1));
    cap_at(cx, &o, None);
    assert_eq!(label_of(cx, o.win, "footer-note").as_deref(), Some(NOTE));
    assert_eq!(
        label_of(cx, o.win, "memory-run-again").as_deref(),
        Some("Run again")
    );
    for id in [
        "auto-pause-raise-limit",
        "run-again",
        "raise-limit",
        "fetch-next",
    ] {
        assert!(!present(cx, o.win, id), "{id} is the wrong remedy");
    }
    let want = format!("{NOTE}\n{ROOM_TIP}");
    assert_eq!(note_tooltip(cx, &o).as_deref(), Some(want.as_str()));
}

#[gpui_kit::test]
fn the_memory_rerun_runs_the_same_query_with_the_same_limit(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    cap_at(cx, &o, None);
    let m = o.model(cx);
    let (run, sql) = m.read_with(cx, |m, _| (m.run_id(), m.results()[0].sql.clone()));
    click_id(cx, o.win, "memory-run-again");
    wait_real(cx, "the rerun to park", |cx| {
        m.read_with(cx, |m, _| m.run_id() != run && m.parked_at_cap().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].sql, sql, "the same SQL");
        assert_eq!(m.max_rows(), Some(1_000), "the same row limit");
    });
    assert!(
        !present(cx, o.win, "memory-run-again"),
        "the new run is no memory end"
    );
}

/// A browse of a 5,000-row table parked at its cap.
fn browse_parked(cx: &mut TestAppContext) -> Opened {
    let big = "CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT); \
        WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
        INSERT INTO big SELECT x, 'v' FROM r;";
    let o = launched(cx, big, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    o
}
/// [`browse_parked`], then ended for memory.
fn browse_memory_ended(cx: &mut TestAppContext) -> Opened {
    let o = browse_parked(cx);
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
        m.read_with(cx, |m, _| m.continuation().is_some())
    });
    o
}

#[gpui_kit::test]
fn a_browse_ended_for_memory_says_fetch_next_works_and_with_room_shows_the_usual_note(
    cx: &mut TestAppContext,
) {
    let o = browse_memory_ended(cx);
    cap_at(cx, &o, Some(1));
    assert_eq!(label_of(cx, o.win, "footer-note").as_deref(), Some(NOTE));
    let want = format!("{NOTE}\n{}", memory_tip(MemoryStop::Browse, false).unwrap());
    assert_eq!(note_tooltip(cx, &o).as_deref(), Some(want.as_str()));
    assert!(present(cx, o.win, "fetch-next"));
    assert!(
        !present(cx, o.win, "memory-run-again"),
        "a browse continues instead"
    );
    cap_at(cx, &o, None);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(present(cx, o.win, "fetch-next"));
    for id in ["memory-run-again", "auto-pause-raise-limit"] {
        assert!(!present(cx, o.win, id), "{id} with room");
    }
}

#[gpui_kit::test]
fn a_script_ended_for_memory_says_run_the_script_again_and_offers_no_rerun(
    cx: &mut TestAppContext,
) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, &format!("SELECT 1 AS a; {MANY}"));
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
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
            !m.running() && m.results().last().is_some_and(|r| r.store.end().is_some())
        })
    });
    for (cap, room) in [(Some(1), false), (None, true)] {
        cap_at(cx, &o, cap);
        assert_eq!(label_of(cx, o.win, "footer-note").as_deref(), Some(NOTE));
        let want = format!("{NOTE}\n{}", memory_tip(MemoryStop::Script, room).unwrap());
        assert_eq!(note_tooltip(cx, &o).as_deref(), Some(want.as_str()));
        assert!(!present(cx, o.win, "memory-run-again"), "room {room}");
    }
}

// At every width the rerun stays whole inside the footer, and the note's tooltip reads whole.
#[gpui_kit::test]
fn the_memory_rerun_and_its_tooltip_read_at_every_width(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    cap_at(cx, &o, None);
    let want = format!("{NOTE}\n{ROOM_TIP}");
    for w in [1_280., 900., 480.] {
        resize(cx, &o, w);
        assert_eq!(
            note_tooltip(cx, &o).as_deref(),
            Some(want.as_str()),
            "at {w}"
        );
        let footer = bounds_of(cx, &o, "result-footer").unwrap();
        let items = bounds_of(cx, &o, "footer-items").unwrap();
        let left = bounds_of(cx, &o, "footer-left").unwrap();
        let b = bounds_of(cx, &o, "memory-run-again").unwrap_or_else(|| panic!("at {w}"));
        assert!(
            b.size.width > px(8.)
                && b.left() >= items.right() - px(0.5)
                && b.right() <= left.right() + px(0.5),
            "at {w}: {b:?} is clipped: items {items:?}, left {left:?}"
        );
        assert!(
            b.top() >= footer.top() - px(0.5) && b.bottom() <= footer.bottom() + px(0.5),
            "at {w}: {b:?} leaves the footer {footer:?}"
        );
    }
}

// Closing the other results frees room, so the stopped tab's footer re-reads the ledger.
#[gpui_kit::test]
fn a_memory_end_wakes_once_the_other_results_drop(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(
        cx,
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 100) \
         SELECT x, randomblob(10000) AS b FROM r",
    );
    let first = o.model(cx);
    wait_real(cx, "the first run", |cx| {
        first.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    let big = o.shell.read_with(cx, |s, _| s.result_ledger().total());
    click_id(cx, o.win, "tab-new");
    let b = o.model(cx);
    b.update(cx, |m, _| {
        m.set_max_rows(Some(1_000));
        m.set_total_cap(Some(big));
    });
    o.run(cx, MANY);
    wait_real(cx, "the park at the cap", |cx| {
        b.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    b.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::Memory,
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        b.read_with(cx, |m, _| {
            !m.running() && m.results()[0].store.end().is_some()
        })
    });
    assert!(
        present(cx, o.win, "auto-pause-raise-limit"),
        "the ledger is full"
    );
    let woke = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = std::rc::Rc::clone(&woke);
    cx.update(|cx| {
        cx.observe(&b, move |_, _| count.set(count.get() + 1))
            .detach()
    });
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.drop_other_results(Some(1), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(woke.get() > 0, "the stopped tab was woken");
    assert!(present(cx, o.win, "memory-run-again"), "room again");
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
    shows_whole(cx, &o);
    assert!(has_tip(cx, &o, "auto-load-paused"));
}

/// Asserts the pause note is laid out uncut inside the footer's items and the footer.
#[track_caller]
fn shows_whole(cx: &mut TestAppContext, o: &Opened) {
    let footer = bounds_of(cx, o, "result-footer").unwrap();
    let items = bounds_of(cx, o, "footer-items").unwrap();
    let note = bounds_of(cx, o, "auto-load-paused").expect("the pause note");
    let shown = note.intersect(&items).intersect(&footer);
    assert!(
        note.size.width > px(20.)
            && shown.size.width >= note.size.width - px(0.5)
            && shown.size.height >= note.size.height - px(0.5),
        "the note {note:?} is cut: items {items:?}, footer {footer:?}"
    );
}

#[gpui_kit::test]
fn a_per_result_pause_has_a_tooltip_at_the_middle_level(cx: &mut TestAppContext) {
    let o = parked(cx);
    o.model(cx).update(cx, |m, cx| {
        m.set_auto_load_rows(1_000);
        cx.notify();
    });
    to_the_middle_level(cx, &o);
    shows_whole(cx, &o);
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

#[test]
fn every_end_has_a_short_note() {
    for (by, want) in [
        (Expiry::Memory, "Stopped at the memory limit"),
        (
            Expiry::AutoLoad(OwnLimit::Rows(100_000)),
            "Stopped at 100,000 rows",
        ),
        (
            Expiry::AutoLoad(OwnLimit::Memory),
            "Stopped at half the budget",
        ),
        (Expiry::Idle, "Stream closed"),
        (Expiry::StatementTimeout, "Stream closed"),
        (Expiry::Released, "Stream closed"),
        (Expiry::Superseded, "Stream closed"),
        (Expiry::Counted, "Stream closed"),
        (Expiry::Lifetime(Duration::from_secs(300)), "Stream closed"),
    ] {
        let short = expiry_note_short(by);
        assert_eq!(short, want, "{by:?}");
        assert!(short.len() < expiry_note(by).len(), "{by:?}");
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
    pause_on_total(cx, &o);
    o
}
fn pause_on_total(cx: &mut TestAppContext, o: &Opened) {
    o.model(cx).update(cx, |m, cx| {
        m.set_total_cap(Some(1));
        cx.notify();
    });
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
    icons_whole_at_480(cx, &o);
}

// A browse offers the filter row's button too, which gives its room to the others.
#[gpui_kit::test]
fn the_narrowest_paused_browse_drops_the_filter_row_button(cx: &mut TestAppContext) {
    let o = browse_parked(cx);
    pause_on_total(cx, &o);
    resize(cx, &o, 1_280.);
    let toggle = "column-filters-toggle";
    assert!(bounds_of(cx, &o, toggle).is_some(), "there is room at 1280");
    icons_whole_at_480(cx, &o);
    assert_eq!(bounds_of(cx, &o, toggle), None, "it gives way at 480");
    resize(cx, &o, 1_280.);
    assert!(bounds_of(cx, &o, toggle).is_some(), "it comes back at 1280");
}

#[track_caller]
fn icons_whole_at_480(cx: &mut TestAppContext, o: &Opened) {
    resize(cx, o, 1_280.);
    let rows_wide = bounds_of(cx, o, "footer-rows").unwrap().size.width;
    resize(cx, o, 480.);
    let items = bounds_of(cx, o, "footer-items").unwrap();
    let left = bounds_of(cx, o, "footer-left").unwrap();
    let pause = bounds_of(cx, o, "auto-load-paused").expect("the pause icon at 480");
    let shown = pause.intersect(&items);
    assert!(
        shown.size.width >= px(12.) - px(0.01),
        "the pause icon {pause:?} is cut by {items:?}"
    );
    for id in ["fetch-next", "fetch-all", "auto-pause-raise-limit"] {
        let b = bounds_of(cx, o, id).unwrap_or_else(|| panic!("{id} at 480"));
        assert!(
            b.size.width > px(8.)
                && b.left() >= items.right() - px(0.5)
                && b.right() <= left.right() + px(0.5),
            "{id} {b:?} is clipped: items {items:?}, left {left:?}"
        );
    }
    let rows = bounds_of(cx, o, "footer-rows").unwrap();
    assert_eq!(rows.size.width, rows_wide, "the row count is cut");
    assert!(
        rows.right() <= items.right() + px(0.5),
        "{rows:?} in {items:?}"
    );
    assert!(
        has_tip(cx, o, "auto-load-paused"),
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
    cap_at(cx, &o, Some(1));
    let want = format!("{NOTE}\n{FULL_TIP}");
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
    ended(cx, "", ParkEnd::Memory)
}
/// A result parked on a connection with the settings `extra`, then ended by `by`.
fn ended(cx: &mut TestAppContext, extra: &str, by: ParkEnd) -> Opened {
    let o = parked_on(cx, extra);
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired { run_id, by });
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

/// Wider than any icon-only footer button, narrower than any that shows words.
const WORDS: f32 = 40.;

/// The bounds of `ids` in one drawn frame, `None` for an item the footer does not show.
fn frame_of<const N: usize>(
    cx: &mut TestAppContext,
    o: &Opened,
    ids: [&'static str; N],
) -> [Option<Bounds<Pixels>>; N] {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        ids.map(|id| w.try_find(id).map(|e| e.bounds()))
    })
    .unwrap()
}

/// The width of `id` as drawn, 0 when it is not shown.
fn width_of(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> f32 {
    bounds_of(cx, o, id).map_or(0., |b| f32::from(b.size.width))
}

/// Prints every footer item's width and the room the row leaves empty, for reading thresholds.
fn print_footer(cx: &mut TestAppContext, o: &Opened, at: &str) {
    let ids = [
        "footer-rows",
        "footer-note",
        "auto-load-paused",
        "result-count-progress",
        "fetch-next",
        "fetch-all",
        "auto-pause-raise-limit",
        "memory-run-again",
        "run-again",
        "footer-read-only",
        "footer-elapsed",
    ];
    let shown = frame_of(cx, o, ids);
    let [footer, left] = frame_of(cx, o, ["result-footer", "footer-left"]).map(Option::unwrap);
    // The left-hand group takes the spare room, so it starts where its last item ends.
    let end = ids
        .iter()
        .zip(&shown)
        .filter(|(id, _)| **id != "footer-elapsed")
        .filter_map(|(_, b)| b.map(|b| b.right()))
        .fold(left.left(), Pixels::max);
    let spare = left.right() - end;
    let widths: Vec<_> = ids
        .iter()
        .zip(shown)
        .filter_map(|(id, b)| b.map(|b| format!("{id} {:.0}", f32::from(b.size.width))))
        .collect();
    println!(
        "{at}: footer {:.0}, row {:.0}, spare {:.0}: {}",
        f32::from(footer.size.width),
        f32::from(footer.size.width - spare),
        f32::from(spare),
        widths.join(", ")
    );
}

/// Asserts the footer button `id` is whole inside the left-hand group, past the clipped items.
#[track_caller]
fn button_whole(cx: &mut TestAppContext, o: &Opened, id: &'static str, at: &str) -> Bounds<Pixels> {
    let [b, items, left] = frame_of(cx, o, [id, "footer-items", "footer-left"])
        .map(|b| b.unwrap_or_else(|| panic!("{at}: {id} or its group is gone")));
    assert!(
        b.size.width > px(8.)
            && b.left() >= items.right() - px(0.5)
            && b.right() <= left.right() + px(0.5),
        "{at}: {id} {b:?} is clipped: items {items:?}, left {left:?}"
    );
    b
}

// At 900 px the note gives up words before the button beside it does, full or with room.
#[gpui_kit::test]
fn a_memory_end_shortens_its_note_before_its_button_at_900(cx: &mut TestAppContext) {
    let o = ended(cx, "read_only = true", ParkEnd::Memory);
    for (cap, id, remedy) in [
        (Some(1), "auto-pause-raise-limit", FULL_TIP),
        (None, "memory-run-again", ROOM_TIP),
    ] {
        cap_at(cx, &o, cap);
        resize(cx, &o, 2_400.);
        let whole = width_of(cx, &o, "footer-note");
        print_footer(cx, &o, &format!("{id} at 2400"));
        resize(cx, &o, 900.);
        print_footer(cx, &o, &format!("{id} at 900"));
        let b = button_whole(cx, &o, id, "at 900");
        assert!(b.size.width > px(WORDS), "{id} lost its label: {b:?}");
        let note = width_of(cx, &o, "footer-note");
        assert!(
            note > WORDS && note < whole - 1.,
            "{id}: the note is {note} wide at 900 and {whole} at 2400"
        );
        assert_eq!(label_of(cx, o.win, "footer-note").as_deref(), Some(NOTE));
        let want = format!("{NOTE}\n{remedy}");
        assert_eq!(note_tooltip(cx, &o).as_deref(), Some(want.as_str()));
    }
}

// Narrowing gives up the note's words, then the time, then the button's label, in that order
// and for good, with every item whole and apart on one line at each step.
#[gpui_kit::test]
fn a_narrowing_memory_footer_gives_up_the_note_then_the_time_then_the_label(
    cx: &mut TestAppContext,
) {
    let o = ended(cx, "read_only = true", ParkEnd::Memory);
    for (cap, id) in [
        (Some(1), "auto-pause-raise-limit"),
        (None, "memory-run-again"),
    ] {
        cap_at(cx, &o, cap);
        resize(cx, &o, 2_400.);
        let whole = width_of(cx, &o, "footer-note");
        let mut given_up = Vec::new();
        for step in 0..=48u16 {
            let w = 1_440. - 20. * f32::from(step);
            let at = format!("{id} at {w}");
            resize(cx, &o, w);
            let b = button_whole(cx, &o, id, &at);
            let [rows, note, lock, end, time, items, footer] = frame_of(
                cx,
                &o,
                [
                    "footer-rows",
                    "footer-note",
                    "footer-read-only",
                    "inspector-toggle",
                    "footer-elapsed",
                    "footer-items",
                    "result-footer",
                ],
            );
            let (footer, items) = (footer.unwrap(), items.unwrap());
            assert_eq!(footer.size.height, px(32.), "{at}");
            let rows = rows.expect("the row count");
            assert!(
                rows.left() >= items.left() - px(0.5) && rows.right() <= items.right() + px(0.5),
                "{at}: footer-rows {rows:?} leaves its group {items:?}"
            );
            // The clipped group cuts the note at the narrowest level, so only what shows counts.
            let line = [
                Some(rows),
                note.map(|n| n.intersect(&items)),
                Some(b),
                lock,
                end,
                time,
            ];
            let line: Vec<_> = line.into_iter().flatten().collect();
            for b in &line {
                assert!(
                    b.top() >= footer.top() - px(0.5) && b.bottom() <= footer.bottom() + px(0.5),
                    "{at}: {b:?} leaves the line {footer:?}"
                );
            }
            for pair in line.windows(2) {
                assert!(
                    pair[1].left() >= pair[0].right() - px(0.5),
                    "{at}: {:?} overlaps {:?}",
                    pair[1],
                    pair[0]
                );
            }
            // The footer clips what runs past its edge, so an item beyond it would be cut unseen.
            let trailing = [
                id,
                "footer-read-only",
                "inspector-toggle",
                "row-view-expand",
                "footer-capacity",
                "footer-elapsed",
            ];
            for (item, b) in trailing.iter().zip(frame_of(cx, &o, trailing)) {
                let Some(b) = b else { continue };
                assert!(
                    b.right() <= footer.right() + px(0.5),
                    "{at}: {item} {b:?} runs past the footer {footer:?}"
                );
            }
            let row_view = present(cx, o.win, "row-view-expand");
            assert!(
                row_view && lock.is_some() && end.is_some(),
                "{at}: an item is gone"
            );
            let now = [
                f32::from(note.expect("the note").size.width) < whole - 1.,
                time.is_none(),
                b.size.width <= px(WORDS),
            ];
            if given_up.last() != Some(&now) {
                print_footer(cx, &o, &at);
                given_up.push(now);
            }
        }
        assert_eq!(
            given_up,
            [
                [false, false, false],
                [true, false, false],
                [true, true, false],
                [true, true, true]
            ],
            "{id}: [note shortened, time gone, label gone] from 1440 down to 480"
        );
    }
}

#[gpui_kit::test]
fn a_total_pause_keeps_fetch_next_in_words_at_900(cx: &mut TestAppContext) {
    let o = total_paused(cx);
    resize(cx, &o, 2_400.);
    let time = label_of(cx, o.win, "footer-elapsed");
    assert!(time.is_some(), "a wide footer shows the time");
    for w in [2_400., 1_280., 900.] {
        resize(cx, &o, w);
        print_footer(cx, &o, &format!("total pause at {w}"));
    }
    shows_whole(cx, &o);
    let b = button_whole(cx, &o, "fetch-next", "at 900");
    assert!(b.size.width > px(WORDS), "fetch-next is an icon: {b:?}");
    // The short words keep the full label for assistive tech.
    assert_eq!(
        label_of(cx, o.win, "fetch-next").as_deref(),
        Some("Fetch next 1,000")
    );
    // The time that made room for them reads in the row count's tooltip.
    assert!(
        !present(cx, o.win, "footer-elapsed"),
        "the time is still on"
    );
    assert!(has_tip(cx, &o, "footer-rows"));
    assert_eq!(label_of(cx, o.win, "tooltip-text"), time);
}

#[gpui_kit::test]
fn a_browse_ended_for_memory_keeps_both_buttons_in_words_at_900(cx: &mut TestAppContext) {
    let o = browse_memory_ended(cx);
    cap_at(cx, &o, Some(1));
    for w in [2_400., 900.] {
        resize(cx, &o, w);
        print_footer(cx, &o, &format!("browse at {w}"));
    }
    for id in ["fetch-next", "auto-pause-raise-limit"] {
        let b = button_whole(cx, &o, id, "at 900");
        assert!(b.size.width > px(WORDS), "{id} is an icon: {b:?}");
    }
}

// A note with no remedy has nothing to add while it shows whole; shortened, its tooltip is the
// only place its full text can be read.
#[gpui_kit::test]
fn a_shortened_note_without_a_remedy_has_its_full_text_as_tooltip(cx: &mut TestAppContext) {
    let o = ended(cx, "read_only = true", ParkEnd::Idle);
    let full = expiry_note(Expiry::Idle);
    resize(cx, &o, 2_400.);
    let whole = width_of(cx, &o, "footer-note");
    assert!(
        !has_tip(cx, &o, "footer-note"),
        "the whole note says it all"
    );
    hover(cx, o.win, "result-grid");
    for step in 0..=96u16 {
        let w = 2_400. - 20. * f32::from(step);
        resize(cx, &o, w);
        if width_of(cx, &o, "footer-note") < whole - 1. {
            print_footer(cx, &o, &format!("idle close at {w}"));
            let b = button_whole(cx, &o, "run-again", "shortened");
            assert!(b.size.width > px(WORDS), "the label went first: {b:?}");
            assert_eq!(
                label_of(cx, o.win, "footer-note").as_deref(),
                Some(full.as_str())
            );
            assert_eq!(note_tooltip(cx, &o).as_deref(), Some(full.as_str()));
            return;
        }
    }
    panic!("the note never shortened");
}

#[gpui_kit::test]
fn a_running_count_becomes_a_glyph_before_cancel_loses_its_label(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    // Far more rows than are counted while the window narrows; the cancel below ends it.
    o.run(cx, &MANY.replace("5000", "2000000000"));
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    resize(cx, &o, 2_400.);
    click_id(cx, o.win, "count");
    wait_real(cx, "the running count", |cx| {
        present(cx, o.win, "result-count-progress")
    });
    let ids = ["result-count-progress", "result-count-cancel"];
    let labelled = width_of(cx, &o, "result-count-cancel");
    let mut glyph = None;
    for step in 0..=96u16 {
        let w = 2_400. - 20. * f32::from(step);
        resize(cx, &o, w);
        let [progress, cancel] =
            frame_of(cx, &o, ids).map(|b| f32::from(b.expect("the running count").size.width));
        if progress <= 14. {
            print_footer(
                cx,
                &o,
                &format!("count at {w}, cancel {cancel} of {labelled}"),
            );
            glyph = Some(cancel);
            break;
        }
    }
    let label = label_of(cx, o.win, "result-count-progress");
    click_id(cx, o.win, "result-count-cancel");
    wait_real(cx, "the cancel", |cx| {
        !present(cx, o.win, "result-count-progress")
    });
    assert_eq!(glyph, Some(labelled), "Cancel beside the progress glyph");
    assert!(
        label.as_deref().is_some_and(|l| l.starts_with("counting ")),
        "{label:?}"
    );
}

// A failure shows no row count whose tooltip could carry the time, so the time stays on the
// line when the lock gives up its word.
#[gpui_kit::test]
fn a_failed_statement_keeps_its_time_while_its_note_is_whole(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    o.run(cx, "SELECT * FROM nope");
    o.idle(cx);
    resize(cx, &o, 2_400.);
    let ids = ["footer-read-only", "footer-note", "footer-elapsed"];
    let [_, note, time] = frame_of(cx, &o, ids);
    let whole = note.expect("the error").size.width;
    assert!(time.is_some(), "a failure shows its time");
    for step in 0..=192u16 {
        let w = 2_400. - 10. * f32::from(step);
        resize(cx, &o, w);
        let [lock, note, time] = frame_of(cx, &o, ids);
        if lock.expect("the lock").size.width <= px(14.) {
            print_footer(cx, &o, &format!("failure at {w}"));
            assert!(
                note.expect("the error").size.width >= whole - px(0.5),
                "the lock kept its word until the note was cut"
            );
            assert!(time.is_some(), "the time left with nothing to carry it");
            return;
        }
    }
    panic!("the lock never became an icon");
}

#[gpui_kit::test]
fn a_late_failure_outranks_the_memory_note(cx: &mut TestAppContext) {
    let o = memory_ended(cx);
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(0),
            message: "boom".into(),
        });
        cx.notify();
    });
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("failed afterwards: boom")
    );
}

// Two runs can end within one frame, so the footer never draws empty between them.
#[gpui_kit::test]
fn a_short_error_after_a_long_one_starts_from_the_full_footer(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    o.run(cx, &format!("SELECT * FROM {}", "n".repeat(300)));
    o.idle(cx);
    resize(cx, &o, 900.);
    let lock = |cx: &mut TestAppContext| width_of(cx, &o, "footer-read-only");
    assert!(lock(cx) <= 14., "the long error collapses the footer");
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        m.run("SELECT * FROM nope".into(), cx);
        m.apply(Event::StatementDone {
            run_id: m.run_id(),
            stmt: 0,
            end: StatementEnd::Failed(ExecuteError::database("1", "no such table: nope")),
            elapsed: Duration::from_millis(1),
        });
    });
    o.idle(cx);
    resize(cx, &o, 900.);
    assert!(lock(cx) > 14., "the short error leaves room for the words");
}

// Another tab's rows change what all results hold, which this footer's shape does not turn on.
#[gpui_kit::test]
fn a_paused_footer_keeps_its_level_while_other_results_grow(cx: &mut TestAppContext) {
    let o = total_paused(cx);
    resize(cx, &o, 900.);
    let ids = ["auto-load-paused", "fetch-next", "footer-left"];
    let before = frame_of(cx, &o, ids);
    let sentence = label_of(cx, o.win, "auto-load-paused").unwrap();
    let ledger = o.shell.read_with(cx, |s, _| s.result_ledger().clone());
    let (columns, batches) = batches(MANY);
    let mut other = ResultStore::with_ledger(columns, &ledger);
    batches.into_iter().for_each(|b| other.push(b));
    // Only the first frame after the change shows whether the footer started over.
    assert_eq!(frame_of(cx, &o, ids), before, "the footer jumped");
    assert_ne!(
        label_of(cx, o.win, "auto-load-paused").unwrap(),
        sentence,
        "the sentence names what all results hold now"
    );
}

#[gpui_kit::test]
fn a_failed_statements_time_moves_to_its_notes_tooltip(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    o.run(cx, "SELECT * FROM nope");
    o.idle(cx);
    resize(cx, &o, 2_400.);
    let time = label_of(cx, o.win, "footer-elapsed").expect("a failure shows its time");
    let note = label_of(cx, o.win, "footer-note").unwrap();
    resize(cx, &o, 480.);
    assert!(
        !present(cx, o.win, "footer-elapsed"),
        "no room for the time"
    );
    let want = format!("{note}\n{time}");
    assert_eq!(note_tooltip(cx, &o).as_deref(), Some(want.as_str()));
}
