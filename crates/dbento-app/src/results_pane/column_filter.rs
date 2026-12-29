//! The grid's filter row: which column's field is open and what typing into it does. The typed
//! texts live in the tab model by column name, and one input serves every field.

use std::rc::Rc;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{App, AppContext as _, Context, Entity, Focusable as _, WeakEntity, Window};

use super::ResultsPane;
use crate::grid::FieldOpener;
use crate::settings_store;

impl ResultsPane {
    /// The fields' shared input, wired to the drafts and to the setting that hides the row.
    pub(super) fn new_filter_field(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let input = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe(&input, |this, _, e: &InputEvent, cx| match e {
            InputEvent::Change => this.filter_typed(cx),
            InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
        })
        .detach();
        if let Some(store) = settings_store::store(cx) {
            cx.observe_in(&store, window, |this, _, window, cx| {
                if !this.table.read(cx).delegate().filter_row(cx) {
                    this.close_filter_field(window, cx);
                }
                cx.notify();
            })
            .detach();
        }
        input
    }

    /// Opens a field from a mouse handler inside the table.
    pub(super) fn field_opener(pane: WeakEntity<ResultsPane>) -> FieldOpener {
        Rc::new(move |col, window, cx| {
            let _ = pane.update(cx, |p, cx| p.open_column_filter(col, window, cx));
        })
    }

    /// The data column whose filter field is open.
    pub fn open_filter_column(&self, cx: &App) -> Option<usize> {
        self.table.read(cx).delegate().filter.as_ref()?.open
    }

    /// The input of the open filter field.
    pub fn column_filter_input(&self) -> &Entity<InputState> {
        &self.filter_field
    }

    /// Opens data column `col`'s field on its text and focuses it; nothing where the column has
    /// no field.
    pub fn open_column_filter(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let stmt = self.table.read(cx).delegate().stmt;
        let m = self.model.read(cx);
        let Some(text) = m.field_at(stmt, col).map(|(text, _)| text.to_owned()) else {
            return;
        };
        let hint = if m.field_equals(stmt, col) {
            "equals"
        } else {
            "contains"
        };
        self.set_filter_open(Some(col), cx);
        self.filter_field.update(cx, |s, cx| {
            s.set_placeholder(hint, window, cx);
            s.set_value(text, window, cx);
            s.focus(window, cx);
        });
    }

    /// Whether typing goes to a filter field.
    pub(super) fn filter_focused(&self, window: &Window, cx: &App) -> bool {
        self.open_filter_column(cx).is_some()
            && (self.filter_field.read(cx).focus_handle(cx)).is_focused(window)
    }

    /// Closes the field, whose text stays a draft. The grid takes a focus the field had, unless
    /// the last close hid the pane: then the editor has the keys.
    pub(super) fn close_filter_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_filter_column(cx).is_none() {
            return;
        }
        let focused = self.filter_focused(window, cx);
        self.set_filter_open(None, cx);
        if focused && !self.model.read(cx).pane_closed() {
            self.table.read(cx).focus_handle(cx).focus(window, cx);
        }
    }

    fn set_filter_open(&mut self, col: Option<usize>, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            if let Some(filter) = &mut t.delegate_mut().filter {
                filter.open = col;
            }
            cx.notify();
        });
        cx.notify();
    }

    // Typing only fills the draft: the database is asked on Enter.
    fn filter_typed(&mut self, cx: &mut Context<Self>) {
        let stmt = self.table.read(cx).delegate().stmt;
        let Some(col) = self.open_filter_column(cx) else {
            return;
        };
        let text = self.filter_field.read(cx).value();
        self.model.update(cx, |m, cx| {
            if let Some(column) = m.browse_column(stmt, col).map(str::to_owned) {
                m.set_column_draft(&column, &text, cx);
            }
        });
    }
}
