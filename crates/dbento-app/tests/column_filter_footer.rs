//! What a result filtered over its loaded rows says: counts, what was not searched, how to clear.
use crate::support::filter::{FIELD, grid_focused, open_field, pane, typed};
use crate::support::loaded_filter::{T, arrive, narrow, queried, rest, shown};
use crate::support::{
    MANY, Opened, click_id, has_tip, label_of, opened, present, resize, wait_real,
};
use dbento_app::results_pane::{
    ResultView, filters_text, match_compact, match_short, match_text, rest_unsearched,
};
use dbento_app::runner::{Event, ParkEnd, StatementEnd, StopReason};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Focusable as _, Role, TestAppContext, px};
use std::time::Duration;

const MATCHES: &str = "column-filter-matches";
const REST: &str = "column-filter-rest";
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

fn stopped(rows: u64) -> StatementEnd {
    StatementEnd::Stopped {
        rows,
        reason: StopReason::User,
    }
}

#[test]
fn only_a_whole_result_was_searched_whole() {
    assert!(rest_unsearched(None), "still streaming or paused");
    assert!(rest_unsearched(Some(&stopped(5))));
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
        let admits = text.ends_with("the rest is not searched");
        assert_eq!(present(cx, o.win, REST), admits, "drawn at {w} px");
        if admits {
            rest_is_whole(cx, o);
        }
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

/// Asserts that the footer draws all of ", the rest is not searched".
#[track_caller]
fn rest_is_whole(cx: &mut TestAppContext, o: &Opened) {
    let [rest, clear, footer] = [REST, CLEAR, "result-footer"].map(|id| {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.find(id).bounds()
        })
        .unwrap()
    });
    assert!(rest.size.width > px(60.), "{rest:?}");
    assert!(
        rest.left() >= footer.left() && rest.right() <= clear.left(),
        "{rest:?} is cut before {clear:?} in {footer:?}"
    );
    assert!(
        rest.top() >= footer.top() && rest.bottom() <= footer.bottom(),
        "{rest:?} leaves {footer:?}"
    );
}

/// The words that matter less give way first, so 1,280 px have room for the rest.
#[gpui_kit::test]
fn the_rest_is_admitted_while_rows_arrive(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, "<=12");
    let m = o.model(cx);
    resize(cx, &o, 1_280.);
    rest_is_whole(cx, &o);
    m.update(cx, |m, cx| {
        m.fetch_all();
        assert!(m.running());
        cx.notify();
    });
    // Frames without a turn for the runner: the footer fits itself to its new texts.
    for _ in 0..4 {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
    }
    assert!(m.read_with(cx, |m, _| m.running()), "still arriving");
    rest_is_whole(cx, &o);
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
    let mut sizes = Vec::new();
    for step in 0..96u16 {
        resize(cx, &o, 2_400. - 20. * f32::from(step));
        let size = cx
            .update_window(o.win, |_, w, _| w.find(MATCHES).bounds().size)
            .unwrap();
        if sizes.last() != Some(&size) {
            sizes.push(size);
        }
        rest_is_whole(cx, &o);
    }
    let line = sizes[0].height;
    let widths: Vec<_> = (sizes.iter().take_while(|s| s.height == line))
        .map(|s| s.width)
        .collect();
    assert_eq!(widths.len(), 3, "whole, short and compact: {sizes:?}");
    assert!(widths[0] > widths[1] && widths[1] > widths[2], "{widths:?}");
    // Narrower yet it wraps rather than being cut.
    assert!(sizes.len() > 3, "{sizes:?}");
    let wrapped = sizes.iter().skip(3).all(|s| s.height > line);
    assert!(wrapped, "{sizes:?}");
}

#[gpui_kit::test]
fn an_empty_grid_leaves_the_speaking_to_the_footer(cx: &mut TestAppContext) {
    let o = part(cx, 1_000, ">9000");
    let m = o.model(cx);
    let role = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("result-empty").role()
        })
        .unwrap()
    };
    assert_eq!(role(cx), Some(Role::Label), "the footer is the status");
    m.update(cx, |m, cx| {
        m.fetch_all();
        cx.notify();
    });
    assert_eq!(role(cx), Some(Role::Label), "each batch changes the count");
}

/// Moves the focus to the chip and presses Enter.
fn press_clear(cx: &mut TestAppContext, o: &Opened) {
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
}

#[gpui_kit::test]
fn clearing_by_key_leaves_the_keys_with_the_grid(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_keystrokes(o.win, "escape");
    press_clear(cx, &o);
    assert_eq!(shown(cx, &o), 3);
    assert!(grid_focused(cx, &o), "the chip is gone, the focus is not");
}

fn show_record(cx: &mut TestAppContext, o: &Opened) {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.set_view(ResultView::Record, w, cx))
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_failed_result_still_counts_in_the_record_view(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    let fails = MANY.replace(
        "SELECT x FROM r",
        "SELECT abs(CASE x WHEN 4000 THEN -9223372036854775807 - 1 ELSE x END) AS x FROM r",
    );
    o.run(cx, &fails);
    wait_real(cx, "the first rows", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    narrow(cx, &m, 0, 0, "<=12");
    show_record(cx, &o);
    m.update(cx, |m, _| m.fetch_all());
    wait_real(cx, "the failure", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    let (loaded, failed) = m.read_with(cx, |m, _| {
        let store = &m.results()[0].store;
        let failed = matches!(store.end(), Some(StatementEnd::Failed(_)));
        (store.rows(), failed)
    });
    assert!(failed && loaded >= 1_000, "{loaded} rows, then the error");
    let text = match_text(12, loaded, true);
    assert!(text.ends_with("the rest is not searched"), "{text}");
    for w in [2_400., 1_280., 900., 480.] {
        resize(cx, &o, w);
        assert_eq!(matches(cx, &o).as_deref(), Some(text.as_str()), "{w} px");
        assert_eq!(
            label_of(cx, o.win, "record-position").as_deref(),
            Some("Row 1 of 12"),
            "{w} px"
        );
        assert!(present(cx, o.win, CLEAR), "{w} px");
    }
    click_id(cx, o.win, CLEAR);
    assert_eq!((shown(cx, &o), matches(cx, &o)), (loaded, None));
}

#[gpui_kit::test]
fn a_filter_without_a_loaded_row_counts_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS a WHERE 0");
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 0, "5");
    assert!(m.read_with(cx, |m, _| m.results()[0].store.is_filtered()));
    for w in [2_400., 480.] {
        resize(cx, &o, w);
        assert_eq!(matches(cx, &o), None, "{w} px: no \"0 of 0 loaded\"");
        assert!(present(cx, o.win, "footer-rows"), "{w} px");
    }
}

#[gpui_kit::test]
fn clearing_by_key_in_the_record_view_leaves_the_keys_with_the_record(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    show_record(cx, &o);
    press_clear(cx, &o);
    assert_eq!(shown(cx, &o), 3);
    let record = pane(cx, &o).read_with(cx, |p, _| p.record_form().clone());
    let focused = cx
        .update_window(o.win, |_, w, cx| record.focus_handle(cx).is_focused(w))
        .unwrap();
    assert!(focused, "the arrow keys step on");
}

#[gpui_kit::test]
fn the_footer_counts_the_result_that_shows(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t; SELECT id, name FROM t");
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let mut show = |ix: usize| {
        click_id(cx, o.win, ("statement-result", ix));
        (matches(cx, &o), present(cx, o.win, CLEAR))
    };
    let counted = (Some("2 of 3 loaded rows match".to_owned()), true);
    assert_eq!(show(0), counted);
    assert_eq!(show(1), (None, false), "the other result is whole");
    assert_eq!(show(0), counted, "and back");
    click_id(cx, o.win, CLEAR);
    assert_eq!((shown(cx, &o), matches(cx, &o)), (3, None));
}

/// While rows wait for their search, each text counts the searched ones and says that some are
/// left, a result that is loaded whole included.
#[gpui_kit::test]
fn rows_not_searched_yet_are_not_counted_as_searched(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    let more = |cx: &mut TestAppContext| {
        m.update(cx, |m, cx| {
            arrive(m, "SELECT 9 AS id, 'ann' AS name, 'n' AS note");
            cx.notify();
        })
    };
    narrow(cx, &m, 0, 1, "ann");
    more(cx);
    let part = "2 of 3 loaded rows match, the rest is not searched";
    assert_eq!(drawn(cx, &o), (Some(Role::Label), Some(part.into())));
    show_record(cx, &o);
    assert_eq!(matches(cx, &o).as_deref(), Some(part), "in the record view");
    m.update(cx, |m, cx| m.search_new(cx));
    cx.run_until_parked();
    let whole = "3 of 4 loaded rows match".to_owned();
    assert_eq!(drawn(cx, &o), (Some(Role::Status), Some(whole)));
}

#[gpui_kit::test]
fn nothing_matching_so_far_says_how_many_rows_still_wait(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "zoe");
    m.update(cx, |m, cx| {
        arrive(m, "SELECT 9 AS id, 'zoe' AS name, 'n' AS note");
        cx.notify();
    });
    let none = "None of the 3 loaded rows match the column filters.";
    assert_eq!(
        empty(cx, &o),
        Some(format!("{none} 1 loaded row is not searched yet."))
    );
    m.update(cx, |m, cx| {
        arrive(m, "SELECT 10 AS id, 'zoe' AS name, 'n' AS note");
        m.apply(Event::StatementDone {
            run_id: m.run_id(),
            stmt: 0,
            end: stopped(4),
            elapsed: Duration::ZERO,
        });
        cx.notify();
    });
    assert_eq!(
        empty(cx, &o),
        Some(format!(
            "{none} 2 loaded rows are not searched yet. More rows are not loaded."
        ))
    );
    m.update(cx, |m, cx| m.search_new(cx));
    cx.run_until_parked();
    assert_eq!((shown(cx, &o), empty(cx, &o)), (2, None));
}

#[gpui_kit::test]
fn a_filter_before_the_first_row_admits_that_nothing_was_searched(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS a WHERE 0");
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 0, "5");
    m.update(cx, |m, cx| {
        arrive(m, "SELECT 5 AS a UNION ALL SELECT 6");
        cx.notify();
    });
    assert_eq!(
        matches(cx, &o).as_deref(),
        Some("0 of 0 loaded rows match, the rest is not searched")
    );
    assert_eq!(
        empty(cx, &o).as_deref(),
        Some("2 loaded rows are not searched yet.")
    );
}

#[gpui_kit::test]
fn a_single_searched_row_is_one_row(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS a");
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 0, "5");
    assert_eq!(
        empty(cx, &o).as_deref(),
        Some("The 1 loaded row does not match the column filters")
    );
}

/// The export and the footer agree on whether rows are left, also for a result that was stopped.
#[gpui_kit::test]
fn the_export_of_a_stopped_result_admits_the_rest(cx: &mut TestAppContext) {
    let o = part(cx, 10_000, "<=12");
    let m = o.model(cx);
    m.update(cx, |m, cx| {
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the stop", |cx| {
        m.read_with(cx, |m, _| m.results()[0].store.end().is_some())
    });
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-save");
    let target = o.files.path().join("rows.csv");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| present(cx, o.win, "notice"));
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some(
            "Exported 12 filtered rows to rows.csv; the column filters left out 2,036 loaded \
             rows. More rows are not loaded."
        )
    );
}
