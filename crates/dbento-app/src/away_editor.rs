//! Keeps the open in-cell editor drawn while its cell is scrolled out of view: the grid draws
//! only the cells in view, and an input that nothing draws gets no keys and loses the focus.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    AvailableSpace, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    TestSupportExt as _, canvas, deferred, div, px, size,
};

/// Tells whether the frame being drawn holds the editor in its cell.
#[derive(Default)]
pub struct AwayEditor {
    // Set by the header and taken by the first row end after it, the header's own: the kit asks
    // for that space in every body row too.
    owed: bool,
    drawn: Rc<Cell<bool>>,
}

impl AwayEditor {
    /// Starts a frame, before any of its cells.
    pub fn start(&mut self) {
        self.owed = true;
        self.drawn.set(false);
    }

    /// What the editor's cell sets once it is placed in the frame. A cell can also be built only
    /// to be measured, which draws nothing.
    pub fn drawn(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.drawn)
    }

    /// `input` clipped to nothing, unless its cell is in the frame; None but once per frame.
    /// Deferred, since the cells are placed after the header this is drawn in.
    pub fn element(&mut self, input: Option<Entity<InputState>>) -> Option<impl IntoElement> {
        let owed = std::mem::take(&mut self.owed);
        let input = input.filter(|_| owed)?;
        let drawn = self.drawn();
        let place = move |bounds: gpui_kit::Bounds<_>, window: &mut _, cx: &mut _| {
            if drawn.get() {
                return None;
            }
            let mut editor = div()
                .id("cell-editor-away")
                .key_context("CellEditor")
                .test_support()
                .size_0()
                .overflow_hidden()
                .child(div().w(px(48.)).child(Input::new(&input).appearance(false)))
                .into_any_element();
            let space = size(AvailableSpace::MinContent, AvailableSpace::MinContent);
            editor.prepaint_as_root(bounds.origin, space, window, cx);
            Some(editor)
        };
        let paint = |_, editor: Option<gpui_kit::AnyElement>, window: &mut _, cx: &mut _| {
            if let Some(mut editor) = editor {
                editor.paint(window, cx);
            }
        };
        Some(deferred(canvas(place, paint).absolute().size_0()))
    }
}
