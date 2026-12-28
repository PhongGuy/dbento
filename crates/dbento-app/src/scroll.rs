//! The result grid's scrollbar on every other scroll area.
//!
//! The caller's element stays the scrolling container, keeping its id, role, handle and
//! children. A frame around it takes the element's outer layout and carries the kit's overlay
//! bar, which takes no room, so nothing shifts when the bar shows. As in the grid, a wheel goes
//! to the innermost area that can still scroll its way and only then on to the areas around it.

use std::mem;
use std::rc::Rc;

use gpui_kit::base::ScrollBounce;
use gpui_kit::component::StyledExt as _;
use gpui_kit::component::scroll::{
    ScrollableElement as _, Scrollbar, ScrollbarAxis, ScrollbarMode,
};
use gpui_kit::{
    App, Div, ElementId, InteractiveElement, IntoElement, Length, ParentElement as _, RenderOnce,
    ScrollHandle, Stateful, StatefulInteractiveElement, StyleRefinement, Styled,
    TestSupportExt as _, UniformList, UniformListScrollHandle, ViewElement, Window, div, px,
};

/// Makes an element with an id a scroll area that draws the result grid's scrollbar.
///
/// Call it last, after the element's styles and children, and without setting the element's
/// own overflow: the wrapper sets it on the scrolled axis.
pub trait ScrollArea: StatefulInteractiveElement + Styled + IntoElement + 'static {
    /// Scrolls on `axis`, keeping the offset in element state under the element's id.
    fn scrolls(self, axis: ScrollbarAxis) -> Scrolled<Self> {
        Scrolled {
            area: self,
            axis,
            handle: None,
            always: false,
        }
    }

    /// Scrolls on `axis` through `handle`, for a view that also moves the offset itself.
    fn scrolls_with(self, axis: ScrollbarAxis, handle: &ScrollHandle) -> Scrolled<Self> {
        Scrolled {
            area: self,
            axis,
            handle: Some(handle.clone()),
            always: false,
        }
    }
}

impl<E: StatefulInteractiveElement + Styled + IntoElement + 'static> ScrollArea for E {}

/// A scroll area and its bar, laid out when it renders.
pub struct Scrolled<E> {
    area: E,
    axis: ScrollbarAxis,
    handle: Option<ScrollHandle>,
    always: bool,
}

impl<E> Scrolled<E> {
    /// Keeps the bar in view whenever the content overflows, for an area whose reader must not
    /// miss that there is more.
    pub fn always_shown(mut self) -> Self {
        self.always = true;
        self
    }
}

impl<E: ScrollArea> RenderOnce for Scrolled<E> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            mut area,
            axis,
            handle,
            always,
        } = self;
        let id = area_id(&mut area);
        let handle = handle.unwrap_or_else(|| {
            window
                .use_keyed_state((id.clone(), "scroll-handle"), cx, |_, _| {
                    ScrollHandle::new()
                })
                .read(cx)
                .clone()
        });
        let outer = take_outer_layout(area.style(), axis);
        let area = area.size_full().track_scroll(&handle);
        let area = match axis {
            ScrollbarAxis::Vertical => area.overflow_y_scroll(),
            ScrollbarAxis::Horizontal => area.overflow_x_scroll(),
            ScrollbarAxis::Both => area.overflow_scroll(),
        };
        let area = ScrollBounce::new((id.clone(), "scroll-bounce"), &handle, area);
        let framed = frame(id.clone(), &outer, axis).child(area);
        if !always {
            return framed.scrollbar(&handle, axis);
        }
        // The kit's helper takes no mode, so this is its layer with the mode set. The thumb takes
        // the edge colour, since the usual one is too faint to say that there is more.
        let edge = crate::theme::code_edge(cx);
        Scrollbar::bind_scroll_parent(framed, Rc::new(handle.clone()), axis).child(
            div().absolute().inset_0().child(
                Scrollbar::new(&handle)
                    .id((id, "scrollbar"))
                    .axis(axis)
                    .viewport_from_layout()
                    .mode(ScrollbarMode::Always)
                    .styles(|styles| {
                        styles
                            .thumb(|thumb| thumb.bg(edge))
                            .thumb_hover(|thumb| thumb.bg(edge))
                            .thumb_active(|thumb| thumb.bg(edge))
                    }),
            ),
        )
    }
}

impl<E: ScrollArea> IntoElement for Scrolled<E> {
    type Element = ViewElement<Self>;

    fn into_element(self) -> Self::Element {
        ViewElement::new(self)
    }
}

/// Wraps a uniform list so it draws the same bar. The list is tracked by `handle` and
/// observed for tests here, so callers do neither.
pub fn scroll_list(mut list: UniformList, handle: &UniformListScrollHandle) -> Stateful<Div> {
    let id = area_id(&mut list);
    let outer = take_outer_layout(list.style(), ScrollbarAxis::Vertical);
    let list = list.size_full().track_scroll(handle).test_support();
    frame(id.clone(), &outer, ScrollbarAxis::Vertical)
        .child(ScrollBounce::new((id, "scroll-bounce"), handle, list))
        .vertical_scrollbar(handle)
}

// Stateful elements and uniform lists always carry an id; the fallback only keeps this total.
fn area_id(area: &mut impl InteractiveElement) -> ElementId {
    area.interactivity()
        .element_id
        .clone()
        .unwrap_or_else(|| "scroll-area".into())
}

// The frame sits in the parent where the element did: it takes the element's size, limits,
// margin and flex item settings, and the element fills the frame instead. The wheel layer
// clips to the element's bounds, so the frame also draws the element's outer shadow, with
// the element's corners, beneath it.
fn take_outer_layout(style: &mut StyleRefinement, axis: ScrollbarAxis) -> StyleRefinement {
    let (inset, drop): (Vec<_>, Vec<_>) = style
        .box_shadow
        .take()
        .unwrap_or_default()
        .into_iter()
        .partition(|shadow| shadow.inset);
    style.box_shadow = (!inset.is_empty()).then_some(inset);
    let mut outer = StyleRefinement {
        box_shadow: (!drop.is_empty()).then_some(drop),
        corner_radii: style.corner_radii.clone(),
        size: mem::take(&mut style.size),
        min_size: mem::take(&mut style.min_size),
        max_size: mem::take(&mut style.max_size),
        margin: mem::take(&mut style.margin),
        flex_grow: style.flex_grow.take(),
        flex_shrink: style.flex_shrink.take(),
        flex_basis: style.flex_basis.take(),
        align_self: style.align_self.take(),
        ..Default::default()
    };
    // A flex item keeps its content size as a floor unless it clips or sets a minimum. A zero
    // minimum lets the frame shrink as the scroll container did, without clipping what it holds.
    let zero = || Some(Length::from(px(0.)));
    if axis.has_vertical() && outer.min_size.height.is_none() {
        outer.min_size.height = zero();
    }
    if axis.has_horizontal() && outer.min_size.width.is_none() {
        outer.min_size.width = zero();
    }
    outer
}

fn frame(id: ElementId, outer: &StyleRefinement, axis: ScrollbarAxis) -> Stateful<Div> {
    let frame = div()
        .id((id, "scroll-frame"))
        .relative()
        .flex()
        .refine_style(outer);
    match axis {
        ScrollbarAxis::Horizontal => frame.flex_row(),
        ScrollbarAxis::Vertical | ScrollbarAxis::Both => frame.flex_col(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frame_draws_the_areas_outer_shadow() {
        let mut area = div().rounded(px(6.)).shadow_md();
        let outer = take_outer_layout(area.style(), ScrollbarAxis::Vertical);
        assert!(area.style().box_shadow.is_none(), "the area's shadow moves");
        assert!(outer.box_shadow.as_ref().is_some_and(|s| !s.is_empty()));
        assert_eq!(outer.corner_radii, area.style().corner_radii);
    }
}
