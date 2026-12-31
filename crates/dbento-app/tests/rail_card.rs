//! The side bar's hover card in a window: when it shows, what it says and where it stands.
use crate::support::label_of;
use crate::support::rail::{CARD, bar, bounds, focused, move_to, pass};
use dbento_app::keymap::chip_keys;
use dbento_app::rail::card::HOVER_DELAY;
use dbento_app::rail::{Entry, Shows, face};
use dbento_app::theme::Appearance;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, point, px};

#[gpui_kit::test]
fn one_card_shows_after_the_delay_and_switches_at_once(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.rest_on(cx, "history-toggle");
    pass(cx, HOVER_DELAY / 2);
    assert_eq!(b.card(cx), None);
    pass(cx, HOVER_DELAY / 2);
    assert_eq!(b.card(cx).as_deref(), Some("History"));
    b.rest_on(cx, "rail-queries");
    assert_eq!(b.card(cx).as_deref(), Some("Saved queries"));
    let cards = cx
        .update_window(b.win, |_, w, cx| {
            w.render_frame(cx);
            w.find_all(CARD).len()
        })
        .unwrap();
    assert_eq!(cards, 1);
    let beside = bounds(cx, b.win, "rail").right() + px(100.);
    move_to(cx, b.win, point(beside, px(200.)));
    assert_eq!(b.card(cx), None);
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None);
}

#[gpui_kit::test]
fn every_card_says_the_name_line_and_shortcut_the_button_announces(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.show(
        cx,
        Shows {
            waiting: 3,
            appearance: Appearance::Light,
            ..Shows::default()
        },
    );
    for entry in Entry::ALL {
        b.hovered(cx, entry.id());
        let name = label_of(cx, b.win, entry.id());
        assert_eq!(b.card(cx), name, "{entry:?}");
        let told = cx
            .update_window(b.win, |_, w, _| {
                w.find(entry.id()).description().map(str::to_owned)
            })
            .unwrap()
            .unwrap();
        let line = label_of(cx, b.win, "rail-card-line").unwrap();
        let waiting = label_of(cx, b.win, "rail-card-waiting");
        assert_eq!(
            waiting.is_some(),
            entry == Entry::Approvals,
            "only Approvals waits"
        );
        let said = waiting.map_or(line.clone(), |w| format!("{w}. {line}"));
        assert_eq!(said, told, "{entry:?}");
        let keys = cx.read(|cx| face(entry, &Shows::default(), cx).keys);
        assert_eq!(
            label_of(cx, b.win, "rail-card-keys"),
            keys.map(|k| chip_keys(&k)),
            "{entry:?}"
        );
    }
}

#[gpui_kit::test]
fn the_card_stands_beside_its_icon_inside_the_window(cx: &mut TestAppContext) {
    for (w, h) in [(600., 500.), (480., 320.), (200., 320.)] {
        let b = bar(cx, w, h);
        for entry in Entry::ALL {
            b.hovered(cx, entry.id());
            let (icon, at) = (bounds(cx, b.win, entry.id()), bounds(cx, b.win, CARD));
            assert!((at.left() - icon.right() - px(8.)).abs() < px(1.), "{at:?}");
            assert!(at.size.width <= px(280.), "{at:?}");
            assert!(at.right() <= px(w - 4.), "{entry:?} at {w}: {at:?}");
            assert!(at.top() >= px(4.) && at.bottom() <= px(h - 4.), "{at:?}");
        }
        let (icon, at) = (
            bounds(cx, b.win, "rail-appearance"),
            bounds(cx, b.win, CARD),
        );
        assert!(at.top() < icon.bottom() && at.bottom() > icon.top());
    }
}

#[gpui_kit::test]
fn the_arrows_move_the_card_and_escape_hides_only_it(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    assert_eq!(b.card(cx).as_deref(), Some("Explorer"), "at once");
    b.press(cx, "down");
    assert_eq!(b.card(cx).as_deref(), Some("Saved queries"));
    b.press(cx, "escape");
    assert_eq!(b.card(cx), None);
    assert!(focused(cx, b.win, "rail-queries"), "the focus stays");
    b.press(cx, "down");
    assert_eq!(b.card(cx).as_deref(), Some("History"));
    b.press(cx, "tab");
    assert_eq!(b.card(cx), None);
}

#[gpui_kit::test]
fn the_theme_used_from_the_keyboard_keeps_a_live_card(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    b.press(cx, "end");
    b.press(cx, "enter");
    assert_eq!(b.used(cx), [Entry::Theme]);
    b.show(
        cx,
        Shows {
            appearance: Appearance::Dark,
            ..Shows::default()
        },
    );
    assert_eq!(b.card(cx).as_deref(), Some("Theme: Dark"));
}

#[gpui_kit::test]
fn a_key_hides_a_hover_card_and_still_does_its_work(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.hovered(cx, "rail-settings");
    b.press(cx, "tab");
    assert!(focused(cx, b.win, "rail-explorer"), "Tab moved the focus");
    assert_eq!(b.card(cx).as_deref(), Some("Explorer"));
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx).as_deref(), Some("Explorer"));
}

#[gpui_kit::test]
fn a_key_in_another_window_leaves_the_card(cx: &mut TestAppContext) {
    let other = bar(cx, 600., 500.);
    let b = bar(cx, 600., 500.);
    b.hovered(cx, "history-toggle");
    other.press(cx, "x");
    assert_eq!(b.card(cx).as_deref(), Some("History"));
}
