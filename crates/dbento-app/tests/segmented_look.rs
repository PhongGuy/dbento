//! A segmented control marks its choice by fill alone and rings it only after keyboard use.
use crate::support;
use dbento_app::ui::{segment_colors, shows_focus_ring};
use gpui_kit::TestAppContext;

#[test]
fn the_ring_needs_focus_and_the_keyboard() {
    assert!(shows_focus_ring(true, true));
    assert!(!shows_focus_ring(true, false), "a click shows no ring");
    assert!(!shows_focus_ring(false, true));
    assert!(!shows_focus_ring(false, false));
}

#[gpui_kit::test]
fn the_selected_segment_is_filled_not_outlined(cx: &mut TestAppContext) {
    support::init(cx);
    let (on, off) = cx.update(|cx| (segment_colors(true, cx), segment_colors(false, cx)));
    assert_eq!(on.border, on.fill, "no outline on the selected segment");
    assert_ne!(on.fill, off.fill, "selected still stands out");
}
