//! The shared scroll wrapper: the area keeps its place in its parent, scrolls on its axis and
//! draws the kit's bar over itself.
use crate::support;
use dbento_app::scroll::{ScrollArea as _, scroll_list};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Div, ElementId,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, ScrollDelta,
    ScrollHandle, StatefulInteractiveElement as _, Styled as _, TestAppContext,
    TestSupportExt as _, UniformListScrollHandle, Window, div, point, px, uniform_list,
};
use std::ops::Range;

/// A window whose whole content is what `build` returns, rebuilt every frame.
struct Probe(Box<dyn Fn() -> AnyElement>);

impl Render for Probe {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child((self.0)())
    }
}

fn open(cx: &mut TestAppContext, build: impl Fn() -> AnyElement + 'static) -> AnyWindowHandle {
    support::init(cx);
    let (win, _) = support::open_window(cx, Default::default(), move |_, cx| {
        cx.new(|_| Probe(Box::new(build)))
    })
    .unwrap();
    cx.run_until_parked();
    win
}

pub(crate) fn bounds(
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

/// A wheel over the centre of `id`; negative `dy` brings lower content up.
pub(crate) fn wheel(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
    dx: f32,
    dy: f32,
) {
    let id = id.into();
    cx.update_window(win, |_, w, cx| {
        w.scroll(id, ScrollDelta::Pixels(point(px(dx), px(dy))), cx)
    })
    .unwrap();
    cx.run_until_parked();
}

/// A click at `x`, `y` from the top-left corner of `id`.
pub(crate) fn click_at(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
    x: Pixels,
    y: Pixels,
) {
    let id = id.into();
    cx.update_window(win, |_, w, cx| w.click_at(id, point(x, y), cx))
        .unwrap();
    cx.run_until_parked();
}

fn row(id: &'static str, h: f32) -> impl IntoElement + use<> {
    div().id(id).test_support().h(px(h)).flex_shrink_0()
}

fn plain(h: f32) -> Div {
    div().h(px(h)).flex_shrink_0()
}

#[gpui_kit::test]
fn a_capped_area_scrolls_to_its_last_row(cx: &mut TestAppContext) {
    let win = open(cx, || {
        h_flex()
            .w(px(100.))
            .child(
                v_flex()
                    .w_full()
                    .child(plain(20.))
                    .child(
                        v_flex()
                            .id("area")
                            .test_support()
                            .max_h(px(100.))
                            .child(row("first", 50.))
                            .children((0..4).map(|_| plain(50.)))
                            .child(row("last", 50.))
                            .scrolls(ScrollbarAxis::Vertical),
                    )
                    .child(row("below", 20.)),
            )
            .into_any_element()
    });
    let top = bounds(cx, win, "first").top();
    assert_eq!(
        bounds(cx, win, "below").top() - top,
        px(100.),
        "stops at its maximum"
    );
    wheel(cx, win, "area", 0., -40.);
    assert_eq!(bounds(cx, win, "first").top() - top, px(-40.));
    wheel(cx, win, "area", 0., -1000.);
    assert_eq!(
        bounds(cx, win, "last").bottom() - top,
        px(100.),
        "the last row ends at the edge"
    );
}

#[gpui_kit::test]
fn a_flex_item_area_shrinks_below_its_content(cx: &mut TestAppContext) {
    let win = open(cx, || {
        v_flex()
            .id("column")
            .test_support()
            .w(px(100.))
            .h(px(100.))
            .child(row("header", 20.))
            .child(
                v_flex()
                    .id("area")
                    .test_support()
                    .flex_1()
                    .child(row("first", 50.))
                    .children((0..5).map(|_| plain(50.)))
                    .scrolls(ScrollbarAxis::Vertical),
            )
            .child(row("footer", 20.))
            .into_any_element()
    });
    let column = bounds(cx, win, "column");
    assert_eq!(bounds(cx, win, "header").top(), column.top());
    assert_eq!(bounds(cx, win, "footer").top() - column.top(), px(80.));
    let first = bounds(cx, win, "first").top();
    wheel(cx, win, "area", 0., -50.);
    assert_eq!(bounds(cx, win, "first").top() - first, px(-50.));
}

#[gpui_kit::test]
fn an_auto_height_parent_takes_the_content_height(cx: &mut TestAppContext) {
    // As a dialog: the panel's height follows its body, and the body scrolls.
    let win = open(cx, || {
        div()
            .size_full()
            .child(
                v_flex()
                    .id("panel")
                    .test_support()
                    .w(px(200.))
                    .child(
                        v_flex().flex_1().overflow_hidden().child(
                            div().flex_1().overflow_hidden().child(
                                v_flex()
                                    .id("area")
                                    .test_support()
                                    .size_full()
                                    .child(plain(50.))
                                    .child(plain(50.))
                                    .scrolls(ScrollbarAxis::Vertical),
                            ),
                        ),
                    )
                    .child(row("footer", 10.)),
            )
            .into_any_element()
    });
    let panel = bounds(cx, win, "panel").top();
    assert_eq!(bounds(cx, win, "footer").top() - panel, px(100.));
}

#[gpui_kit::test]
fn a_capped_area_keeps_its_content_height(cx: &mut TestAppContext) {
    // A short area under a cap in a tall column stays as tall as its content.
    let win = open(cx, || {
        v_flex()
            .w(px(100.))
            .h(px(300.))
            .child(
                div()
                    .id("area")
                    .test_support()
                    .flex_none()
                    .max_h(px(96.))
                    .child(row("only", 20.))
                    .scrolls(ScrollbarAxis::Vertical),
            )
            .child(row("below", 10.))
            .into_any_element()
    });
    assert_eq!(bounds(cx, win, "area").size.height, px(20.));
    let only = bounds(cx, win, "only").top();
    assert_eq!(bounds(cx, win, "below").top() - only, px(20.));
}

#[gpui_kit::test]
fn a_fixed_height_area_scrolls(cx: &mut TestAppContext) {
    let win = open(cx, || {
        v_flex()
            .w(px(100.))
            .child(
                v_flex()
                    .id("area")
                    .test_support()
                    .flex_none()
                    .h(px(40.))
                    .child(row("first", 20.))
                    .child(plain(20.))
                    .child(plain(20.))
                    .scrolls(ScrollbarAxis::Vertical),
            )
            .child(row("below", 10.))
            .into_any_element()
    });
    let area = bounds(cx, win, "area");
    assert_eq!(bounds(cx, win, "below").top() - area.top(), px(40.));
    let first = bounds(cx, win, "first").top();
    wheel(cx, win, "area", 0., -20.);
    assert_eq!(bounds(cx, win, "first").top() - first, px(-20.));
}

#[gpui_kit::test]
fn a_both_axes_area_scrolls_both_ways(cx: &mut TestAppContext) {
    let win = open(cx, || {
        v_flex()
            .w(px(200.))
            .child(
                div()
                    .id("area")
                    .test_support()
                    .max_h(px(100.))
                    .child(
                        v_flex()
                            .w(px(400.))
                            .child(row("first", 50.))
                            .children((0..3).map(|_| plain(50.))),
                    )
                    .scrolls(ScrollbarAxis::Both),
            )
            .into_any_element()
    });
    // gpui keeps only the dominant axis of a diagonal wheel event, so each
    // axis gets its own event.
    let first = bounds(cx, win, "first");
    wheel(cx, win, "area", -30., 0.);
    wheel(cx, win, "area", 0., -30.);
    let moved = bounds(cx, win, "first");
    assert_eq!(moved.left() - first.left(), px(-30.));
    assert_eq!(moved.top() - first.top(), px(-30.));
}

#[gpui_kit::test]
fn the_bar_answers_a_click_on_its_track(cx: &mut TestAppContext) {
    let win = open(cx, || {
        v_flex()
            .id("area")
            .test_support()
            .w(px(100.))
            .h(px(100.))
            .child(row("first", 50.))
            .children((0..9).map(|_| plain(50.)))
            .scrolls(ScrollbarAxis::Vertical)
            .into_any_element()
    });
    let top = bounds(cx, win, "first").top();
    // A scroll shows the bar for a while in every mode, so the track takes the click.
    wheel(cx, win, "area", 0., -40.);
    click_at(cx, win, "area", px(94.), px(94.));
    let moved = bounds(cx, win, "first").top() - top;
    assert!(
        moved < px(-300.),
        "a click low on the track moved the rows {moved:?}"
    );
}

#[gpui_kit::test]
fn scrolls_with_drives_the_callers_handle(cx: &mut TestAppContext) {
    let handle = ScrollHandle::new();
    let h = handle.clone();
    let win = open(cx, move || {
        v_flex()
            .id("area")
            .test_support()
            .w(px(100.))
            .h(px(100.))
            .children((0..6).map(|_| plain(50.)))
            .scrolls_with(ScrollbarAxis::Vertical, &h)
            .into_any_element()
    });
    wheel(cx, win, "area", 0., -40.);
    assert_eq!(handle.offset().y, px(-40.));
}

#[gpui_kit::test]
fn scroll_list_keeps_the_list_in_place_and_scrolling(cx: &mut TestAppContext) {
    let handle = UniformListScrollHandle::new();
    let h = handle.clone();
    let win = open(cx, move || {
        let list = uniform_list(
            "list",
            100,
            |range: Range<usize>, _: &mut Window, _: &mut App| {
                range
                    .map(|ix| div().id(("item", ix)).test_support().h(px(20.)))
                    .collect::<Vec<_>>()
            },
        )
        .w(px(100.))
        .h(px(100.));
        v_flex()
            .child(scroll_list(list, &h))
            .child(row("below", 10.))
            .into_any_element()
    });
    let list = bounds(cx, win, "list");
    assert_eq!(list.size.height, px(100.));
    assert_eq!(bounds(cx, win, "below").top() - list.top(), px(100.));
    let item = bounds(cx, win, ("item", 2usize)).top();
    assert_eq!(item - list.top(), px(40.));
    wheel(cx, win, "list", 0., -10.);
    assert_eq!(bounds(cx, win, ("item", 2usize)).top() - item, px(-10.));
}

/// An outer area of 100 px holding a 60 px inner area, each with 240 px more to scroll.
/// `wrap` makes each an area that scrolls through its handle.
fn nested(
    outer: &ScrollHandle,
    inner: &ScrollHandle,
    wrap: fn(Div, &'static str, &ScrollHandle) -> AnyElement,
) -> AnyElement {
    let inner_area = v_flex()
        .w_full()
        .h(px(60.))
        .flex_shrink_0()
        .children((0..6).map(|_| plain(50.)));
    let outer_area = v_flex()
        .w(px(100.))
        .h(px(100.))
        .child(plain(30.))
        .child(wrap(inner_area, "inner", inner))
        .child(plain(250.));
    wrap(outer_area, "outer", outer)
}

#[gpui_kit::test]
fn a_wheel_over_an_inner_area_leaves_the_outer_one_still(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (o, i) = (outer.clone(), inner.clone());
    let win = open(cx, move || {
        nested(&o, &i, |area, id, handle| {
            area.id(id)
                .test_support()
                .scrolls_with(ScrollbarAxis::Vertical, handle)
                .into_any_element()
        })
    });
    wheel(cx, win, "inner", 0., -40.);
    assert_eq!(inner.offset().y, px(-40.), "the inner area scrolls");
    assert_eq!(outer.offset().y, px(0.), "the outer area stays");
    wheel(cx, win, "inner", 0., -1000.);
    assert_eq!(
        inner.offset().y,
        px(-240.),
        "the inner area reaches its end"
    );
    wheel(cx, win, "inner", 0., -40.);
    assert_eq!(
        outer.offset().y,
        px(-40.),
        "at its end the wheel goes on to the outer area"
    );
}

// Plain GPUI scroll containers hand every wheel event to each one under the pointer: this pins
// the behaviour the wrapper improves on, so a GPUI that changes it shows up here.
#[gpui_kit::test]
fn plain_nested_scroll_containers_both_take_the_wheel(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (o, i) = (outer.clone(), inner.clone());
    let win = open(cx, move || {
        nested(&o, &i, |area, id, handle| {
            area.id(id)
                .test_support()
                .track_scroll(handle)
                .overflow_y_scroll()
                .into_any_element()
        })
    });
    wheel(cx, win, "inner", 0., -40.);
    assert_eq!(inner.offset().y, px(-40.));
    assert_eq!(outer.offset().y, px(-40.));
}
