//! The side bar redraws by itself: these tests read the frame the window drew, never force one.
use crate::support::opened;
use crate::support::rail::{Bar, CARD, activate, bar, bounds, card_as_drawn};
use dbento_app::rail::card::HOVER_DELAY;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Focusable as _, InputEvent as _, MouseMoveEvent, TestAppContext,
    VisualTestContext, px, size,
};

fn rest(cx: &mut TestAppContext, b: &Bar, id: &'static str) {
    let event = MouseMoveEvent {
        position: bounds(cx, b.win, id).center(),
        pressed_button: None,
        modifiers: Default::default(),
    };
    cx.update_window(b.win, |_, w, cx| {
        w.dispatch_event(event.to_platform_input(), cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_hover_card_draws_as_its_wait_ends(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    rest(cx, &b, "history-toggle");
    cx.executor().advance_clock(HOVER_DELAY);
    assert_eq!(card_as_drawn(cx, b.win).as_deref(), Some("History"));
}

#[gpui_kit::test]
fn a_focus_card_draws_as_the_focus_arrives(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    cx.simulate_keystrokes(b.win, "tab");
    assert_eq!(card_as_drawn(cx, b.win).as_deref(), Some("Explorer"));
    cx.simulate_keystrokes(b.win, "down");
    assert_eq!(card_as_drawn(cx, b.win).as_deref(), Some("Saved queries"));
}

#[gpui_kit::test]
fn the_arrows_draw_the_card_in_the_app(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    activate(cx, o.win);
    let rail = o.shell.read_with(cx, |s, _| s.rail().clone());
    cx.update_window(o.win, |_, w, cx| rail.focus_handle(cx).focus(w, cx))
        .unwrap();
    cx.simulate_keystrokes(o.win, "down");
    assert_eq!(card_as_drawn(cx, o.win).as_deref(), Some("Saved queries"));
}

#[gpui_kit::test]
fn a_focus_card_goes_as_the_focus_leaves(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    cx.simulate_keystrokes(b.win, "tab");
    // Forced, so that this test is about the redraw of the blur alone.
    assert!(b.card(cx).is_some());
    cx.simulate_keystrokes(b.win, "tab");
    assert_eq!(card_as_drawn(cx, b.win), None);
}

#[gpui_kit::test]
fn a_low_bar_scrolls_as_the_focus_arrives(cx: &mut TestAppContext) {
    let b = bar(cx, 480., 180.);
    cx.simulate_keystrokes(b.win, "tab");
    cx.simulate_keystrokes(b.win, "end");
    let (rail, last) = cx
        .update_window(b.win, |_, w, _| {
            (w.find("rail").bounds(), w.find("rail-appearance").bounds())
        })
        .unwrap();
    assert!(
        last.top() >= rail.top() && last.bottom() <= rail.bottom(),
        "{last:?} in {rail:?}"
    );
}

#[gpui_kit::test]
fn the_card_goes_with_the_window_and_stays_away_as_it_returns(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    cx.simulate_keystrokes(b.win, "tab");
    assert!(b.card(cx).is_some());
    VisualTestContext::from_window(b.win, cx).deactivate_window();
    assert_eq!(card_as_drawn(cx, b.win), None);
    activate(cx, b.win);
    assert_eq!(card_as_drawn(cx, b.win), None);
}

#[gpui_kit::test]
fn a_hover_card_goes_in_the_frame_that_moves_its_icon(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.hovered(cx, "rail-settings");
    cx.simulate_window_resize(b.win, size(px(600.), px(400.)));
    assert_eq!(card_as_drawn(cx, b.win), None);
}

#[gpui_kit::test]
fn a_dialog_opening_as_the_window_returns_gives_the_card_back(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    activate(cx, o.win);
    let rail = o.shell.read_with(cx, |s, _| s.rail().clone());
    cx.update_window(o.win, |_, w, cx| rail.focus_handle(cx).focus(w, cx))
        .unwrap();
    cx.simulate_keystrokes(o.win, "down");
    VisualTestContext::from_window(o.win, cx).deactivate_window();
    let _opens = cx
        .update_window(o.win, |_, w, cx| {
            rail.update(cx, |_, cx| {
                cx.observe_window_activation(w, |_, w, cx| {
                    if w.is_window_active() {
                        w.open_dialog(cx, |d, _, _| d.title("Modal"));
                    }
                })
            })
        })
        .unwrap();
    activate(cx, o.win);
    let open = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| w.has_active_dialog(cx))
            .unwrap()
    };
    assert!(open(cx));
    cx.simulate_keystrokes(o.win, "escape");
    assert!(!open(cx));
    let card = crate::support::label_of(cx, o.win, CARD);
    assert_eq!(card.as_deref(), Some("Saved queries"), "the focus moved");
}
