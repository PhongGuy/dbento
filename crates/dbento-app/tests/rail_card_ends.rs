//! What sends the side bar's card away: the mouse, the window, a scroll, a panel.
use crate::support::rail::{CARD, activate, bar, bounds, move_to, pass, press, send};
use crate::support::{click_id, label_of, opened, present};
use dbento_app::rail::card::HOVER_DELAY;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Focusable as _, InputEvent as _, MouseButton, MouseDownEvent, MouseExitEvent,
    MouseMoveEvent, MouseUpEvent, ScrollDelta, TestAppContext, VisualTestContext, point, px, size,
};

#[gpui_kit::test]
fn a_click_shows_no_card_until_the_pointer_left(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    click_id(cx, b.win, "history-toggle");
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None);
    let at = bounds(cx, b.win, "history-toggle").center();
    move_to(cx, b.win, at + point(px(3.), px(3.)));
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None, "a nudge on the icon is not a return");
    move_to(cx, b.win, point(px(300.), px(200.)));
    b.hovered(cx, "history-toggle");
}

#[gpui_kit::test]
fn a_press_that_drags_over_the_icons_shows_no_card(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    let (from, to) = (
        bounds(cx, b.win, "history-toggle").center(),
        bounds(cx, b.win, "rail-queries").center(),
    );
    let down = MouseDownEvent {
        button: MouseButton::Left,
        position: from,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    };
    let held = MouseMoveEvent {
        position: to,
        pressed_button: Some(MouseButton::Left),
        modifiers: Default::default(),
    };
    let up = MouseUpEvent {
        button: MouseButton::Left,
        position: to,
        modifiers: Default::default(),
        click_count: 1,
    };
    move_to(cx, b.win, from);
    send(cx, b.win, down.to_platform_input());
    send(cx, b.win, held.to_platform_input());
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None, "a held button moves nothing");
    send(cx, b.win, up.to_platform_input());
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None, "nor does its release");
    assert_eq!(b.used(cx), []);
}

#[gpui_kit::test]
fn a_menu_over_the_bar_takes_the_card_and_gives_none(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.hovered(cx, "history-toggle");
    b.host.update(cx, |h, cx| {
        h.cover = true;
        cx.notify();
    });
    b.rest_on(cx, "rail-queries");
    assert_eq!(b.card(cx), None);
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None);
}

#[gpui_kit::test]
fn leaving_the_window_or_its_activation_hides_the_card(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.hovered(cx, "history-toggle");
    let exit = MouseExitEvent {
        position: bounds(cx, b.win, "history-toggle").center(),
        ..Default::default()
    };
    send(cx, b.win, exit.to_platform_input());
    assert_eq!(b.card(cx), None);

    pass(cx, HOVER_DELAY * 10);
    b.hovered(cx, "history-toggle");
    VisualTestContext::from_window(b.win, cx).deactivate_window();
    cx.run_until_parked();
    assert_eq!(b.card(cx), None);
}

#[gpui_kit::test]
fn scrolling_a_low_bar_hides_the_card_and_the_arrows_carry_it(cx: &mut TestAppContext) {
    let b = bar(cx, 480., 180.);
    b.press(cx, "tab");
    b.press(cx, "end");
    let icon = bounds(cx, b.win, "rail-appearance");
    let at = bounds(cx, b.win, CARD);
    assert!(
        at.top() < icon.bottom() && at.bottom() > icon.top(),
        "the card {at:?} stands at the icon's new place {icon:?}"
    );
    cx.update_window(b.win, |_, w, cx| {
        let up = ScrollDelta::Pixels(point(px(0.), px(20.)));
        w.scroll("rail", up, cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(b.card(cx), None);
}

#[gpui_kit::test]
fn an_icon_moving_under_a_still_pointer(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.hovered(cx, "rail-settings");
    cx.simulate_window_resize(b.win, size(px(600.), px(400.)));
    cx.run_until_parked();
    assert_eq!(b.card(cx), None, "a hover card goes");

    b.press(cx, "tab");
    b.press(cx, "end");
    cx.simulate_window_resize(b.win, size(px(600.), px(500.)));
    cx.run_until_parked();
    let (icon, at) = (
        bounds(cx, b.win, "rail-appearance"),
        bounds(cx, b.win, CARD),
    );
    assert!(
        at.top() < icon.bottom() && at.bottom() > icon.top(),
        "a focus card follows"
    );
}

#[gpui_kit::test]
fn a_panel_opening_hides_the_card_and_a_second_enter_closes_the_panel(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    activate(cx, o.win);
    let rail = o.shell.read_with(cx, |s, _| s.rail().clone());
    cx.update_window(o.win, |_, w, cx| rail.focus_handle(cx).focus(w, cx))
        .unwrap();
    press(cx, o.win, "down");
    press(cx, o.win, "down");
    assert_eq!(label_of(cx, o.win, CARD).as_deref(), Some("History"));
    press(cx, o.win, "enter");
    assert!(present(cx, o.win, "history-panel"));
    assert!(!present(cx, o.win, CARD));
    press(cx, o.win, "enter");
    assert!(!present(cx, o.win, "history-panel"));
}

#[gpui_kit::test]
fn an_icon_moving_away_ends_the_wait_for_its_card(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.rest_on(cx, "rail-settings");
    cx.simulate_window_resize(b.win, size(px(600.), px(400.)));
    pass(cx, HOVER_DELAY * 10);
    assert_eq!(b.card(cx), None);
}

#[gpui_kit::test]
fn returning_to_the_window_brings_no_focus_card_back(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    assert_eq!(b.card(cx).as_deref(), Some("Explorer"));
    for (away, back) in [("down", "up"), ("shift-tab", "tab")] {
        VisualTestContext::from_window(b.win, cx).deactivate_window();
        cx.run_until_parked();
        assert_eq!(b.card(cx), None, "the window went");
        activate(cx, b.win);
        assert_eq!(b.card(cx), None, "the window came back");
        b.press(cx, away);
        b.press(cx, back);
        assert_eq!(b.card(cx).as_deref(), Some("Explorer"), "the focus moved");
    }
}

#[gpui_kit::test]
fn resting_on_an_icon_after_returning_shows_its_card(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    VisualTestContext::from_window(b.win, cx).deactivate_window();
    cx.run_until_parked();
    activate(cx, b.win);
    b.hovered(cx, "rail-explorer");
}
