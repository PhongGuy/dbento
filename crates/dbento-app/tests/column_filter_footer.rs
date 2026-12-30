//! What a result filtered over its loaded rows says: counts, what was not searched, how to clear.
use crate::support::filter::{FIELD, grid_focused, open_field, pane, typed};
use crate::support::loaded_filter::{narrow, queried, rest, shown};
use crate::support::{
    MANY, Opened, click_id, has_tip, label_of, opened, present, resize, wait_real,
};
use dbento_app::results_pane::{
    ResultView, filters_text, match_compact, match_short, match_text, rest_unsearched,
};
use dbento_app::runner::{Event, ParkEnd, StatementEnd, StopReason};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Role, TestAppContext, px};

const MATCHES: &str = "column-filter-matches";
const CLEAR: &str = "loaded-filters-clear";

fn matches(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, MATCHES)
}
fn empty(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "result-empty")
}

#[test]
fn the_texts_count_in_the_right_number_and_admit_the_rest() {
    assert_eq!(
        match_text(12, 1_000, false),
        "12 of 1,000 loaded rows match"
    );
    assert_eq!(
        match_text(12, 1_000, true),
        "12 of 1,000 loaded rows match, the rest is not searched"
    );
    assert_eq!(match_text(1, 1, false), "1 of 1 loaded row matches");
    assert_eq!(match_short(12, 500_000), "12 of 500,000 loaded rows");
    assert_eq!(match_short(0, 1), "0 of 1 loaded row");
    assert_eq!(match_compact(12, 1_000), "12 of 1,000 loaded");
    assert_eq!(filters_text(2), "2 column filters");
}

#[test]
fn only_a_whole_result_was_searched_whole() {
    assert!(rest_unsearched(None), "still streaming or paused");
    let stopped = StatementEnd::Stopped {
        rows: 5,
        reason: StopReason::User,
    };
    assert!(rest_unsearched(Some(&stopped)));
}

#[gpui_kit::test]
fn the_footer_counts_the_matches_and_clears_them(cx: &mut TestAppContext) {
    let o = queried(cx);
    assert_eq!((matches(cx, &o), present(cx, o.win, CLEAR)), (None, false));
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    assert_eq!(
        matches(cx, &o).as_deref(),
        Some("2 of 3 loaded rows match"),
        "the whole result was loaded and searched"
    );
    assert_eq!(
        label_of(cx, o.win, CLEAR).as_deref(),
        Some("Clear 1 column filter")
    );
    click_id(cx, o.win, (FIELD, 1usize));
    click_id(cx, o.win, CLEAR);
    assert_eq!((shown(cx, &o), matches(cx, &o)), (3, None));
    assert!(!present(cx, o.win, CLEAR));
    assert_eq!(
        (open_field(cx, &o), typed(cx, &o).as_str()),
        (Some(1), ""),
        "the open field shows no cleared text"
    );
    rest(cx);
    assert_eq!(shown(cx, &o), 3, "and does not filter again");
}

#[gpui_kit::test]
fn a_hidden_column_still_counts(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    m.update(cx, |m, cx| assert!(m.hide_column(0, 1, cx)));
    cx.run_until_parked();
    assert!(!present(cx, o.win, (FIELD, 1usize)));
    assert_eq!(matches(cx, &o).as_deref(), Some("2 of 3 loaded rows match"));
    click_id(cx, o.win, CLEAR);
    assert_eq!(shown(cx, &o), 3);
}

#[gpui_kit::test]
fn a_switched_off_row_still_counts(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    click_id(cx, o.win, "column-filters-toggle");
    assert!(!present(cx, o.win, (FIELD, 1usize)));
    assert_eq!(matches(cx, &o).as_deref(), Some("2 of 3 loaded rows match"));
    click_id(cx, o.win, CLEAR);
    assert_eq!(shown(cx, &o), 3);
}

#[gpui_kit::test]
fn the_record_view_says_it_too(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.set_view(ResultView::Record, w, cx))
    })
    .unwrap();
    assert_eq!(matches(cx, &o).as_deref(), Some("2 of 3 loaded rows match"));
}

/// At every width the count is there and whole, and the pause and the chip beside it.
fn whole_at_every_width(cx: &mut TestAppContext, o: &Opened, text: &str, paused: bool) {
    for w in [2_400., 1_280., 900., 700., 480.] {
        resize(cx, o, w);
        assert_eq!(matches(cx, o).as_deref(), Some(text), "{w} px");
        assert!(present(cx, o.win, CLEAR), "{w} px");
        assert_eq!(
            label_of(cx, o.win, "auto-load-paused").as_deref(),
            paused.then_some("Auto-load paused while columns are filtered"),
            "{w} px"
        );
    }
    // The last width is compact: one count, and the row count is in its tooltip.
    assert!(!present(cx, o.win, "footer-rows"), "one count at 480");
    assert!(has_tip(cx, o, MATCHES), "the row count's new place");
    let tip = label_of(cx, o.win, "tooltip-text").unwrap();
    assert!(tip.starts_with(text), "{tip:?}");
    let row_count = tip.lines().skip(1).any(|line| line.contains("rows"));
    assert!(row_count, "{tip:?}");
    crate::support::hover(cx, o.win, "result-grid");
    resize(cx, o, 2_400.);
    assert!(
        present(cx, o.win, "footer-rows"),
        "both counts where there is room"
    );
}

/// [`MANY`] with a row limit of `cap`, filtered by `text` once its first rows are there.
fn part(cx: &mut TestAppContext, cap: u64, text: &str) -> Opened {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(cap)));
    o.run(cx, MANY);
    wait_real(cx, "the first rows", |cx| {
        m.read_with(cx, |m, _| m.has_more() || m.parked_at_cap().is_some())
    });
    narrow(cx, &m, 0, 0, text);
    o
}

#[gpui_kit::test]
fn a_paused_then_stopped_result_admits_the_rest_at_every_width(cx: &mut TestAppContext) {
    let o = part(cx, 10_000, "<=12");
    let m = o.model(cx);
    let text = "12 of 2,048 loaded rows match, the rest is not searched";
    whole_at_every_width(cx, &o, text, true);
    m.update(cx, |m, cx| {
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the stop", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    assert_eq!(shown(cx, &o), 12, "a stop keeps the filter");
    whole_at_every_width(cx, &o, text, false);
}

#[gpui_kit::test]
fn a_result_cut_at_its_limit_admits_the_rest_until_all_is_loaded(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, "<=12");
    let m = o.model(cx);
    let text = "12 of 1,000 loaded rows match, the rest is not searched";
    whole_at_every_width(cx, &o, text, true);
    m.update(cx, |m, cx| {
        m.fetch_all();
        cx.notify();
    });
    wait_real(cx, "every row", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    assert_eq!(
        matches(cx, &o).as_deref(),
        Some("12 of 5,000 loaded rows match")
    );
}

#[gpui_kit::test]
fn a_result_truncated_for_good_admits_the_rest(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, "<=12");
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired {
            run_id,
            by: ParkEnd::Idle,
        });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].store.end(), Some(StatementEnd::Truncated(_)))
        })
    });
    let text = "12 of 1,000 loaded rows match, the rest is not searched";
    whole_at_every_width(cx, &o, text, false);
}

/// The footer's role and words as drawn now, without giving the runner a turn.
fn drawn(cx: &mut TestAppContext, o: &Opened) -> (Option<Role>, Option<String>) {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let e = w.find(MATCHES);
        (e.role(), e.label().map(str::to_owned))
    })
    .unwrap()
}

#[gpui_kit::test]
fn a_streaming_count_is_no_status_until_it_settles(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, "<=12");
    let m = o.model(cx);
    let text = "12 of 1,000 loaded rows match, the rest is not searched";
    let says = Some(text.to_owned());
    assert_eq!(drawn(cx, &o), (Some(Role::Status), says.clone()));
    m.update(cx, |m, cx| {
        m.fetch_all();
        assert!(m.running());
        cx.notify();
    });
    assert_eq!(drawn(cx, &o), (Some(Role::Label), says), "streaming");
}

#[gpui_kit::test]
fn nothing_matching_says_how_many_were_searched(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "nowhere");
    assert_eq!(matches(cx, &o).as_deref(), Some("0 of 3 loaded rows match"));
    assert_eq!(
        empty(cx, &o).as_deref(),
        Some("None of the 3 loaded rows match the column filters")
    );
    assert_eq!(
        label_of(cx, o.win, "result-clear-filter").as_deref(),
        Some("Clear column filters")
    );
    click_id(cx, o.win, "result-clear-filter");
    assert_eq!((shown(cx, &o), empty(cx, &o)), (3, None));
}

#[gpui_kit::test]
fn nothing_matching_yet_admits_that_more_rows_exist(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, ">4000");
    let m = o.model(cx);
    assert_eq!(
        empty(cx, &o).as_deref(),
        Some("None of the 1,000 loaded rows match the column filters. More rows are not loaded.")
    );
    m.update(cx, |m, cx| {
        m.fetch_all();
        cx.notify();
    });
    wait_real(cx, "every row", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    assert_eq!((shown(cx, &o), empty(cx, &o)), (1_000, None));
}

#[gpui_kit::test]
fn a_result_without_rows_blames_no_filter(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS a WHERE 0");
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 0, "5");
    assert_eq!(empty(cx, &o).as_deref(), Some("No rows"));
}

/// Asserts that at 480 px the count is drawn whole and the buttons beside it are not cut.
#[track_caller]
fn whole_at_480(cx: &mut TestAppContext, o: &Opened, buttons: &[&'static str]) {
    resize(cx, o, 480.);
    let mut at = |id: &'static str| {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.try_find(id).map(|e| e.bounds())
        })
        .unwrap()
        .unwrap_or_else(|| panic!("{id} at 480"))
    };
    let (items, left) = (at("footer-items"), at("footer-left"));
    let (footer, count, clear) = (at("result-footer"), at(MATCHES), at(CLEAR));
    assert!(
        count.size.width > px(60.)
            && count.left() >= footer.left()
            && count.right() <= clear.left()
            && clear.size.width > px(8.)
            && clear.right() <= footer.right(),
        "the count {count:?} or the chip {clear:?} is cut by {footer:?}"
    );
    for b in [count, clear] {
        assert!(
            b.top() >= footer.top() && b.bottom() <= footer.bottom(),
            "{b:?} leaves {footer:?}"
        );
    }
    for &id in buttons {
        let b = at(id);
        assert!(
            b.size.width > px(8.)
                && b.left() >= items.right() - px(0.5)
                && b.right() <= left.right() + px(0.5),
            "{id} {b:?} is clipped: items {items:?}, left {left:?}"
        );
    }
}

#[gpui_kit::test]
fn the_narrowest_footer_cuts_neither_the_count_nor_a_button(cx: &mut TestAppContext) {
    let o = part(cx, 2_000, ">1");
    let m = o.model(cx);
    let buttons = ["fetch-next", "fetch-all"];
    assert_eq!(match_compact(1_999, 2_000), "1,999 of 2,000 loaded");
    whole_at_480(cx, &o, &buttons);
    let pause = |cx: &mut TestAppContext| present(cx, o.win, "auto-load-paused");
    assert!(pause(cx), "the pause is an icon there");
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.set_view(ResultView::Record, w, cx))
    })
    .unwrap();
    whole_at_480(cx, &o, &buttons);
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
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    whole_at_480(cx, &o, &["memory-run-again"]);
}

#[gpui_kit::test]
fn large_counts_are_whole_at_the_narrowest_width_and_the_largest_text(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(200_000)));
    o.run(cx, &MANY.replace("5000", "150000"));
    wait_real(cx, "the first rows", |cx| {
        m.read_with(cx, |m, _| m.has_more())
    });
    m.update(cx, |m, _| m.fetch_next());
    wait_real(cx, "every row", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    narrow(cx, &m, 0, 0, ">10");
    wait_real(cx, "the scan", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.is_filtered())
    });
    assert_eq!(
        matches(cx, &o).as_deref(),
        Some("149,990 of 150,000 loaded rows match")
    );
    let store = cx
        .update(|cx| dbento_app::settings_store::store(cx))
        .unwrap();
    for size in [14, 20] {
        store.update(cx, |s, cx| s.change(cx, |v| v.ui_font.size = size));
        whole_at_480(cx, &o, &[]);
    }
}

#[gpui_kit::test]
fn the_shorter_texts_show_as_the_footer_narrows(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, "<=12");
    let mut widths = Vec::new();
    for step in 0..96u16 {
        resize(cx, &o, 2_400. - 20. * f32::from(step));
        let w = cx
            .update_window(o.win, |_, w, _| w.find(MATCHES).bounds().size.width)
            .unwrap();
        if widths.last() != Some(&w) {
            widths.push(w);
        }
    }
    assert_eq!(widths.len(), 3, "whole, short and compact: {widths:?}");
    assert!(widths[0] > widths[1] && widths[1] > widths[2], "{widths:?}");
}

#[gpui_kit::test]
fn an_empty_grid_keeps_quiet_while_rows_stream_in(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, ">9000");
    let m = o.model(cx);
    let role = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("result-empty").role()
        })
        .unwrap()
    };
    assert_eq!(role(cx), Some(Role::Status));
    m.update(cx, |m, cx| {
        m.fetch_all();
        cx.notify();
    });
    assert_eq!(role(cx), Some(Role::Label), "each batch changes the count");
}

#[gpui_kit::test]
fn clearing_by_key_leaves_the_keys_with_the_grid(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_keystrokes(o.win, "escape");
    let reached = (0..80).any(|_| {
        cx.update_window(o.win, |_, w, cx| {
            w.focus_next(cx);
            w.render_frame(cx);
            w.find(CLEAR).focused() == Some(true)
        })
        .unwrap()
    });
    assert!(reached, "the chip takes the focus");
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(shown(cx, &o), 3);
    assert!(grid_focused(cx, &o), "the chip is gone, the focus is not");
}
