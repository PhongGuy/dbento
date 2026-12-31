//! The side bar in a window of its own, between two other Tab stops, with a cover that takes
//! the pointer the way a menu over the bar does.
use dbento_app::rail::card::HOVER_DELAY;
use dbento_app::rail::{Entry, Rail, Shows, Used};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Context, ElementId, Entity, FocusHandle,
    InputEvent as _, InteractiveElement as _, IntoElement, MouseMoveEvent, ParentElement as _,
    Pixels, PlatformInput, Point, Render, Styled as _, Subscription, TestAppContext,
    TestSupportExt as _, Window, div, px, size,
};
use std::time::Duration;

pub struct Host {
    pub rail: Entity<Rail>,
    pub used: Vec<Entry>,
    pub cover: bool,
    before: FocusHandle,
    after: FocusHandle,
    _used: Subscription,
}
impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let stop = |id: &'static str, focus: &FocusHandle| {
            div()
                .id(id)
                .test_support()
                .track_focus(&focus.clone().tab_stop(true))
                .h(px(20.))
                .w_full()
        };
        let cover = div().id("cover").absolute().inset_0().occlude();
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(stop("before", &self.before))
            .child(div().flex_1().min_h_0().flex().child(self.rail.clone()))
            .child(stop("after", &self.after))
            .children(self.cover.then_some(cover))
    }
}

/// The bar in an active `w` by `h` window, the focus on the stop before it.
pub struct Bar {
    pub win: AnyWindowHandle,
    pub host: Entity<Host>,
    pub rail: Entity<Rail>,
}
pub fn bar(cx: &mut TestAppContext, w: f32, h: f32) -> Bar {
    super::init(cx);
    let (win, host) = super::open_window(cx, Default::default(), |window, cx| {
        let rail = cx.new(|cx| Rail::new(window, cx));
        let (before, after) = (cx.focus_handle(), cx.focus_handle());
        before.focus(window, cx);
        cx.new(|cx| Host {
            _used: cx.subscribe(&rail, |host: &mut Host, _, used: &Used, _| {
                host.used.push(used.0)
            }),
            rail,
            used: Vec::new(),
            cover: false,
            before,
            after,
        })
    })
    .unwrap();
    let rail = host.read_with(cx, |h, _| h.rail.clone());
    cx.simulate_window_resize(win, size(px(w), px(h)));
    activate(cx, win);
    Bar { win, host, rail }
}
impl Bar {
    pub fn show(&self, cx: &mut TestAppContext, shows: Shows) {
        self.rail.update(cx, |r, cx| r.show(shows, cx));
        cx.run_until_parked();
    }
    pub fn used(&self, cx: &mut TestAppContext) -> Vec<Entry> {
        self.host.read_with(cx, |h, _| h.used.clone())
    }
    pub fn press(&self, cx: &mut TestAppContext, key: &str) {
        press(cx, self.win, key);
    }
}

/// Makes the window active; an inactive one tells no view that the focus reached it.
pub fn activate(cx: &mut TestAppContext, win: AnyWindowHandle) {
    cx.update_window(win, |_, w, _| w.activate_window())
        .unwrap();
    cx.run_until_parked();
}
/// A whole key press, release included, which a focused button needs.
pub fn press(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    cx.update_window(win, |_, w, cx| w.press(key, cx)).unwrap();
    cx.run_until_parked();
}
/// Where `id` is drawn in the next frame.
pub fn bounds(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Bounds<Pixels> {
    let id = id.into();
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).bounds()
    })
    .unwrap()
}
pub fn focused(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).focused() == Some(true)
    })
    .unwrap()
}

pub fn send(cx: &mut TestAppContext, win: AnyWindowHandle, event: PlatformInput) {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.dispatch_event(event, cx);
    })
    .unwrap();
    cx.run_until_parked();
}
/// Moves the pointer to `at` with no button held.
pub fn move_to(cx: &mut TestAppContext, win: AnyWindowHandle, at: Point<Pixels>) {
    let event = MouseMoveEvent {
        position: at,
        pressed_button: None,
        modifiers: Default::default(),
    };
    send(cx, win, event.to_platform_input());
}
pub fn pass(cx: &mut TestAppContext, time: Duration) {
    cx.executor().advance_clock(time);
    cx.run_until_parked();
}

pub const CARD: &str = "rail-card";
impl Bar {
    /// The name on the card, when one shows.
    pub fn card(&self, cx: &mut TestAppContext) -> Option<String> {
        super::label_of(cx, self.win, CARD)
    }
    /// Moves the pointer onto the icon `id`.
    pub fn rest_on(&self, cx: &mut TestAppContext, id: &'static str) {
        let at = bounds(cx, self.win, id).center();
        move_to(cx, self.win, at);
    }
    /// Rests on `id` until its card is up.
    pub fn hovered(&self, cx: &mut TestAppContext, id: &'static str) {
        self.rest_on(cx, id);
        pass(cx, HOVER_DELAY);
        assert!(self.card(cx).is_some(), "{id} shows its card");
    }
}
/// The card's name in the frame the window drew by itself. The other helpers force a frame,
/// which hides a redraw that was never asked for.
pub fn card_as_drawn(cx: &mut TestAppContext, win: AnyWindowHandle) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, _| {
        w.try_find(CARD).and_then(|e| e.label().map(str::to_owned))
    })
    .unwrap()
}
