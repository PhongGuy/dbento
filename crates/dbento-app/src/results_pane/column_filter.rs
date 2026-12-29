//! The grid's filter row: which column's field is open and what typing into it does. The typed
//! texts live in the tab model by column name, and one input serves every field.

use std::rc::Rc;

use dbento_core::RelationRef;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::table::{TableDelegate as _, TableSelection};
use gpui_kit::{App, AppContext as _, Context, Entity, Focusable as _, WeakEntity, Window};

use super::{ResultView, ResultsPane, displayed};
use crate::grid::{FieldOpener, data_col};
use crate::result_body::{ResultBody, result_body};
use crate::settings_store;
use crate::tab_model::Discard;

/// A field whose Enter asked for a run, to be opened again on that run's rows.
pub(super) struct FieldReturn {
    /// The table the field belongs to; another may have a column of the same name.
    relation: RelationRef,
    column: String,
    /// The run before the one asked for, and in `Wait::Rows` the run itself.
    run: u64,
    wait: Wait,
}

/// What a `FieldReturn` waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// The answer to the discard question of this id.
    Answer(u64),
    /// The model to announce the run.
    Start,
    /// The tab to start the announced run.
    Announced,
    /// The run's columns.
    Rows,
}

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

    /// Enter in a field: browses with the WHERE bar's text and every field. A text that its
    /// column does not take runs nothing: its field opens and the WHERE bar says why.
    pub fn run_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asked_from = self
            .open_filter_column(cx)
            .filter(|_| self.filter_focused(window, cx))
            .and_then(|col| {
                let stmt = self.table.read(cx).delegate().stmt;
                self.model.read(cx).browse_column(stmt, col)
            })
            .map(str::to_owned);
        let text = self.filter.read(cx).value().to_string();
        let run = self.model.read(cx).run_id();
        self.forget_field();
        let ran = self.model.update(cx, |m, cx| m.apply_filters(&text, cx));
        let m = self.model.read(cx);
        if let Some(bad) = m.bad_draft().filter(|_| !ran).map(str::to_owned) {
            self.open_field_named(&bad, window, cx);
            self.model.update(cx, |m, cx| m.refuse_draft(cx));
            return;
        }
        let question = m
            .discard_question()
            .filter(|q| matches!(q.action, Discard::Filter(..)))
            .map(|q| q.id);
        let wait = match question {
            _ if ran => Wait::Start,
            Some(id) => Wait::Answer(id),
            None => return,
        };
        let relation = m.browse().map(|b| b.target().relation().clone());
        self.field_return = asked_from
            .zip(relation)
            .map(|(column, relation)| FieldReturn {
                relation,
                column,
                run,
                wait,
            });
    }

    /// Opens no field again: the run it waited for was refused.
    pub fn forget_field(&mut self) {
        self.field_return = None;
    }

    /// The discard question was answered with Discard, so the field's run comes now.
    pub(crate) fn expect_field(&mut self) {
        if let Some(back) = &mut self.field_return {
            back.wait = Wait::Start;
        }
    }

    /// The tab has heard of a browse run. One it did not start, and does not hold back for a
    /// table on its way or a value to ask for, will not come.
    pub(super) fn run_announced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(back) = &mut self.field_return
            && back.wait == Wait::Start
        {
            back.wait = Wait::Announced;
            self.return_to_field(window, cx);
        }
    }

    /// Opens the field Enter was pressed in once its run shows the table's columns, unless the
    /// focus went elsewhere. A run that ends without them, another run or another table forgets
    /// the field.
    pub(super) fn return_to_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(back) = &mut self.field_return else {
            return;
        };
        let m = self.model.read(cx);
        let (run, loading) = (m.run_id(), m.target_on_its_way().is_some());
        let waits = match back.wait {
            Wait::Answer(id) => m.discard_question().is_some_and(|q| q.id == id),
            Wait::Start | Wait::Announced if run != back.run => {
                (back.run, back.wait) = (run, Wait::Rows);
                true
            }
            Wait::Start => true,
            Wait::Announced => loading || m.params_ask().is_some(),
            Wait::Rows => run == back.run,
        };
        if !waits {
            return self.forget_field();
        }
        if back.wait != Wait::Rows {
            return;
        }
        if m.browse().map(|b| b.target().relation()) != Some(&back.relation) {
            return self.forget_field();
        }
        let column = back.column.clone();
        if self.named_field(&column, cx).is_some() {
            self.forget_field();
            let free = window.focused(cx).is_none() || self.holds_focus(window, cx);
            if self.shown && free {
                self.open_field_named(&column, window, cx);
            }
        } else if !m.running() && !loading {
            self.forget_field();
        }
    }

    /// Settles the focus also when a palette or dialog opened during a run gives it back: to the
    /// pane's own handle beside a grid drawn since, or to a grid or field drawn no more.
    pub(super) fn settle_on_return(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.on_focus(&self.keys, window, Self::settle_focus).detach();
        cx.on_focus_lost(window, Self::settle_focus).detach();
    }

    /// Tells whether the tab of this pane is the one on screen; no other opens a field or takes
    /// the focus.
    pub fn set_shown(&mut self, shown: bool) {
        self.shown = shown;
    }

    /// Keeps the keys on something drawn. The grid's focus, or a closed field's, waits in the
    /// pane while the run has no columns yet, returns to the grid with them, and goes to the
    /// WHERE bar when no grid comes.
    pub(super) fn settle_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let m = self.model.read(cx);
        // An open field without the focus draws no input, so only a focused one is settled.
        if !self.shown
            || m.pane_closed()
            || self.view() != ResultView::Grid
            || self.filter_focused(window, cx)
            || !self.holds_focus(window, cx)
        {
            return;
        }
        let grid = result_body(m.results(), self.selected) == ResultBody::Grid
            && displayed(m.results(), self.selected).is_some();
        let to = if grid {
            self.table.read(cx).focus_handle(cx)
        } else if m.running() || m.target_on_its_way().is_some() || !self.shows_filter(cx) {
            self.keys.clone()
        } else {
            self.filter.read(cx).focus_handle(cx)
        };
        if !to.is_focused(window) {
            to.focus(window, cx);
        }
    }

    /// Whether the focus is where this pane put it: the grid, the fields' input, open or not, or
    /// the pane's own handle.
    fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.keys.is_focused(window)
            || self.table.read(cx).focus_handle(cx).is_focused(window)
            || (self.filter_field.read(cx).focus_handle(cx)).is_focused(window)
    }

    /// Opens the field of the table column `name` with the caret at the end; nothing when it
    /// cannot show.
    fn open_field_named(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((ix, data)) = self.named_field(name, cx) else {
            return;
        };
        // Enter on the refused field itself leaves the caret where the mistake is.
        if self.open_filter_column(cx) == Some(data) && self.filter_focused(window, cx) {
            self.table.update(cx, |t, cx| t.scroll_to_col(ix, cx));
        } else {
            self.reveal_filter(ix, data, window, cx);
        }
    }

    /// The table and data column whose drawn field filters `name`.
    fn named_field(&self, name: &str, cx: &App) -> Option<(usize, usize)> {
        let table = self.table.read(cx).delegate();
        let model = self.model.read(cx);
        if self.view() != ResultView::Grid || model.pane_closed() || !table.filter_row(cx) {
            return None;
        }
        let mut fields = self.filter_fields(cx).into_iter();
        fields.find(|&(_, data)| model.browse_column(table.stmt, data) == Some(name))
    }

    /// Shows in the open field what the model holds for it, for a text dropped behind it.
    pub(super) fn reset_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stmt = self.table.read(cx).delegate().stmt;
        let Some(text) = self
            .open_filter_column(cx)
            .and_then(|col| self.model.read(cx).field_at(stmt, col))
            .map(|(text, _)| text.to_owned())
        else {
            return;
        };
        // Writing the same text again would move the caret.
        if self.filter_field.read(cx).value() != text.as_str() {
            self.filter_field
                .update(cx, |s, cx| s.set_value(text, window, cx));
        }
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
        // The field may have been scrolled out of view since it opened.
        if let Some(&(ix, _)) = self
            .filter_fields(cx)
            .iter()
            .find(|&&(_, data)| data == col)
        {
            self.table.update(cx, |t, cx| t.scroll_to_col(ix, cx));
        }
        let text = self.filter_field.read(cx).value();
        self.model.update(cx, |m, cx| {
            if let Some(column) = m.browse_column(stmt, col).map(str::to_owned) {
                m.set_column_draft(&column, &text, cx);
            }
        });
    }
}
