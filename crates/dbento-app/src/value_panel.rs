//! The value panel: a right-dock view of the grid cell under the cursor, read-only.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    Context, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Styled as _, TestSupportExt as _, Window, div,
};

use crate::shell::panel_box;
use crate::{theme, ui};

/// What the value panel asks of the shell.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValuePanelEvent {
    /// The panel's X was pressed.
    Close,
}

/// The value panel's state; the shell decides whether it is in the dock.
pub struct ValuePanel {
    open: bool,
}

impl EventEmitter<ValuePanelEvent> for ValuePanel {}

impl ValuePanel {
    /// A closed panel with nothing selected.
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self { open: false }
    }

    /// Records whether the panel is in the dock.
    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.open = open;
        cx.notify();
    }

    /// Whether the panel is in the dock.
    pub fn is_open(&self) -> bool {
        self.open
    }
}

impl Render for ValuePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = ui::panel_header("Value", cx).child(
            ui::panel_close("value-panel-close", cx)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ValuePanelEvent::Close))),
        );
        let empty = div()
            .id("value-panel-empty")
            .test_support()
            .px_3()
            .py_2()
            .text_color(theme::dim(cx))
            .child("Select a cell to view its value");
        panel_box(cx)
            .id("value-panel")
            .test_support()
            .flex()
            .flex_col()
            .text_color(cx.theme().sidebar_foreground)
            .child(header)
            .child(empty)
    }
}
