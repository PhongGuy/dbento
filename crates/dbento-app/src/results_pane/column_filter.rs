//! The grid's filter row: which column's field is open and what typing into it does. The typed
//! texts live in the tab model by column name, and one input serves every field.

use std::rc::Rc;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::table::{TableDelegate as _, TableSelection};
use gpui_kit::{App, AppContext as _, Context, Entity, Focusable as _, WeakEntity, Window};

use super::ResultsPane;
use crate::grid::{FieldOpener, data_col};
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

    /// Opens the field of the selected column, else the first one there is, and shows the filter
    /// row when it is hidden. Nothing on a result without filters.
    pub(super) fn find_in_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = match self.selection(cx) {
            TableSelection::Cell(_, col) | TableSelection::Column(col) => data_col(col),
            TableSelection::None | TableSelection::Row(_) => None,
        };
        let fields = self.filter_fields(cx);
        let Some(&(ix, data)) = fields
            .iter()
            .find(|&&(_, data)| Some(data) == selected)
            .or(fields.first())
        else {
            return;
        };
        if let Some(store) = settings_store::store(cx)
            && !store.read(cx).get().column_filters
        {
            store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = true));
        }
        self.reveal_filter(ix, data, window, cx);
    }

    /// Opens the field right of the open one, or left of it; at the last one it stays.
    pub(super) fn step_filter(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields = self.filter_fields(cx);
        let open = self.open_filter_column(cx);
        let Some(at) = fields.iter().position(|&(_, data)| Some(data) == open) else {
            return;
        };
        let to = if forward {
            Some(at + 1)
        } else {
            at.checked_sub(1)
        };
        if let Some(&(ix, data)) = to.and_then(|to| fields.get(to)) {
            self.reveal_filter(ix, data, window, cx);
        }
    }

    /// Puts the applied text back into the open field and its draft; a field that holds it
    /// already closes.
    pub(super) fn revert_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stmt = self.table.read(cx).delegate().stmt;
        let model = self.model.read(cx);
        let Some(column) = self
            .open_filter_column(cx)
            .and_then(|col| model.browse_column(stmt, col))
            .map(str::to_owned)
        else {
            return self.close_filter_field(window, cx);
        };
        let applied = model.applied_text(&column).to_owned();
        if self.filter_field.read(cx).value() == applied.as_str() {
            return self.close_filter_field(window, cx);
        }
        // Setting the input's value reports no change, so the draft is put back beside it.
        self.model
            .update(cx, |m, cx| m.set_column_draft(&column, &applied, cx));
        self.filter_field
            .update(cx, |s, cx| s.set_value(applied, window, cx));
    }

    /// The shown columns that have a field, left to right, as table and data column.
    fn filter_fields(&self, cx: &App) -> Vec<(usize, usize)> {
        let table = self.table.read(cx).delegate();
        let model = self.model.read(cx);
        (1..table.columns_count(cx))
            .filter_map(|ix| Some((ix, table.data(ix, cx)?)))
            .filter(|&(_, data)| model.browse_column(table.stmt, data).is_some())
            .collect()
    }

    // An undrawn field gets no keys, so the column is scrolled into view as its field opens.
    fn reveal_filter(
        &mut self,
        ix: usize,
        data: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.table.update(cx, |t, cx| t.scroll_to_col(ix, cx));
        self.open_column_filter(data, window, cx);
    }

    /// Whether typing goes to a filter field or to its right-click menu.
    pub(super) fn filter_focused(&self, window: &Window, cx: &App) -> bool {
        self.open_filter_column(cx).is_some()
            && (self.filter_field.read(cx)).has_selection_focus(window, cx)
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
