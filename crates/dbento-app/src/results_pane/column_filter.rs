//! The grid's filter row: which column's field is open and what typing into it does. The typed
//! texts live in the tab model, and one input serves every field. A browsed table's fields ask the
//! database on Enter; any other result's filter its loaded rows while typing.

use std::rc::Rc;

use dbento_core::RelationRef;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::table::{TableDelegate as _, TableSelection};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, Hsla,
    InteractiveElement as _, IntoElement as _, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, WeakEntity, Window, div,
};

use super::{ResultView, ResultsPane, displayed, filter_mark};
use crate::ai_settings::clip_error;
use crate::grid::{FieldOpener, data_col, still_filtered};
use crate::result_body::{ResultBody, result_body};
use crate::tab_model::Discard;
use crate::{settings_store, ui};

/// A field whose Enter asked for a run, to be opened again on that run's rows.
pub(super) struct FieldReturn {
    /// The table the field belongs to; another may have a column of the same name.
    relation: RelationRef,
    column: String,
    /// The run before the one asked for, and in `Wait::Rows` the run itself.
    run: u64,
    wait: Wait,
}

/// A field over loaded rows whose Enter was refused: its run, result and data column.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RefusedField {
    run: u64,
    stmt: usize,
    col: usize,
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

/// The most of a column's name in the line that a filter waits, which leaves it two lines in a
/// window of 480 px.
const WAITS_NAME_CHARS: usize = 16;

impl ResultsPane {
    /// The fields' shared input, wired to the drafts and to the setting that hides the row.
    pub(super) fn new_filter_field(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let input = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe_in(
            &input,
            window,
            |this, _, e: &InputEvent, window, cx| match e {
                InputEvent::Change => this.filter_typed(window, cx),
                InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
            },
        )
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
    /// column does not take runs nothing: its field opens and the WHERE bar says why. Over loaded
    /// rows it filters them now and asks no database.
    pub fn run_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_focused(window, cx)
            && let Some((stmt, col)) = self.open_loaded_field(cx)
        {
            return self.enter_loaded(stmt, col, cx);
        }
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

    /// Whether the grid is drawn: not the record view, nor an error in the grid's place.
    pub(super) fn draws_grid(&self, cx: &App) -> bool {
        self.view() == ResultView::Grid
            && result_body(self.model.read(cx).results(), self.selected) == ResultBody::Grid
    }

    /// The result and data column of the open field, when it filters loaded rows.
    fn open_loaded_field(&self, cx: &App) -> Option<(usize, usize)> {
        let stmt = self.table.read(cx).delegate().stmt;
        let col = self.open_filter_column(cx)?;
        let m = self.model.read(cx);
        (m.has_field(stmt, col) && !m.asks_database(stmt)).then_some((stmt, col))
    }

    // The field stays open either way: the grid under it is not replaced, and a mistake is
    // corrected where it was made.
    fn enter_loaded(&mut self, stmt: usize, col: usize, cx: &mut Context<Self>) {
        let entered = (self.model).update(cx, |m, cx| m.enter_loaded(stmt, col, cx));
        if !entered {
            return;
        }
        let m = self.model.read(cx);
        let failed = m.field_at(stmt, col).is_some_and(|(_, e)| e.is_some());
        let run = m.run_id();
        self.refused_field = failed.then_some(RefusedField { run, stmt, col });
        if failed {
            self.show_open_field(cx);
        }
        cx.notify();
    }

    // Leaving a field over loaded rows does not wait for the typing to rest.
    fn apply_open_field(&mut self, cx: &mut Context<Self>) {
        if let Some((stmt, _)) = self.open_loaded_field(cx) {
            self.model.update(cx, |m, cx| m.apply_loaded(stmt, cx));
        }
    }

    /// Forgets a refused Enter whose column is hidden, since there is no field to correct.
    pub(super) fn forget_hidden_refusal(&mut self, cx: &App) {
        let stmt = self.table.read(cx).delegate().stmt;
        let hidden = |at: RefusedField| at.stmt == stmt && self.table_col(at.col + 1, cx).is_none();
        if self.refused_field.is_some_and(hidden) {
            self.refused_field = None;
        }
    }

    /// Why Enter was refused in a field over loaded rows, under the WHERE bar's place, for as
    /// long as that field has the error.
    pub(super) fn field_error_line(&self, cx: &App) -> Option<AnyElement> {
        let at = self.refused_field?;
        let table = self.table.read(cx).delegate();
        let m = self.model.read(cx);
        let drawn = self.draws_grid(cx) && table.filter_row(cx);
        if !drawn || (at.run, at.stmt) != (m.run_id(), table.stmt) || m.asks_database(at.stmt) {
            return None;
        }
        let (text, error) = m.field_at(at.stmt, at.col)?;
        let column = m.results().get(at.stmt)?.store.columns().get(at.col)?;
        let mut why = format!(
            "the filter on {}: {} (typed: {})",
            column.name(),
            error?,
            clip_error(text)
        );
        if let Some(applied) = m.loaded_applied(at.stmt, at.col) {
            why.push_str(&still_filtered(applied));
        }
        Some(refusal_strip("column-filter-error", why, None, cx))
    }

    /// That a typed filter waits for open text that cannot be staged, and what ends the wait; in
    /// the place of [`Self::field_error_line`].
    pub(super) fn filter_waits_line(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let table = self.table.read(cx).delegate();
        let drawn = self.draws_grid(cx) && table.filter_row(cx);
        if !drawn || !self.model.read(cx).filter_owed(table.stmt) {
            return None;
        }
        let name = self.held_column(cx)?;
        let name = ui::clip_name(&name, WAITS_NAME_CHARS);
        let why = format!("Press Enter in the filter to drop the text in \"{name}\".");
        let color = cx.theme().foreground;
        Some(strip(
            "column-filter-waits",
            Role::Status,
            why,
            color,
            None,
            cx,
        ))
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
        let equals = m.field_equals(stmt, col);
        let hint = if equals { "equals" } else { "contains" };
        if self.open_filter_column(cx) != Some(col) {
            self.apply_open_field(cx);
        }
        self.left_to = None;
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
        if let Some((stmt, col)) = self.open_loaded_field(cx) {
            return self.revert_loaded(stmt, col, window, cx);
        }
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

    fn revert_loaded(
        &mut self,
        stmt: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let applied = self.model.read(cx).loaded_applied(stmt, col);
        let applied = applied.unwrap_or_default().to_owned();
        if self.filter_field.read(cx).value() == applied.as_str() {
            return self.close_filter_field(window, cx);
        }
        self.model.update(cx, |m, cx| {
            m.type_loaded(stmt, col, &applied, cx);
            m.apply_loaded(stmt, cx);
        });
        self.filter_field
            .update(cx, |s, cx| s.set_value(applied, window, cx));
    }

    /// The shown columns that have a field, left to right, as table and data column.
    fn filter_fields(&self, cx: &App) -> Vec<(usize, usize)> {
        let table = self.table.read(cx).delegate();
        let model = self.model.read(cx);
        (1..table.columns_count(cx))
            .filter_map(|ix| Some((ix, table.data(ix, cx)?)))
            .filter(|&(_, data)| model.has_field(table.stmt, data))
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

    /// Closes the field, whose text stays a draft or, over loaded rows, applies now. The grid
    /// takes a focus the field had, unless the last close hid the pane: then the editor has it.
    pub(super) fn close_filter_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_filter_column(cx).is_none() {
            return;
        }
        let focused = self.filter_focused(window, cx);
        self.apply_open_field(cx);
        self.set_filter_open(None, cx);
        if focused && !self.model.read(cx).pane_closed() {
            self.table.read(cx).focus_handle(cx).focus(window, cx);
        }
    }

    /// Down in a field: closes it and marks a cell of its column in the first row in view, so the
    /// grid's keys have a place to start from.
    pub(super) fn leave_to_grid(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.open_filter_column(cx);
        self.close_filter_field(window, cx);
        let row = self.table.read(cx).visible_range().rows().start;
        if let Some(col) = open.and_then(|data| self.table_col(data + 1, cx)) {
            let marked = self.mark_left(row, col, cx);
            // Only the rows this very text brings are marked again: a filter cleared or changed
            // later leaves the grid where the user scrolled it.
            let m = self.model.read(cx);
            let stmt = self.table.read(cx).delegate().stmt;
            let changes = filter_mark(m, stmt) != self.built_mark
                || (m.results().get(stmt)).is_some_and(|r| r.store.awaits_other_filter());
            self.left_to = marked.filter(|_| changes);
        }
    }

    /// Marks the cell of table column `col` in `row`, or in the last row before it.
    pub(super) fn mark_left(
        &self,
        row: usize,
        col: usize,
        cx: &mut Context<Self>,
    ) -> Option<(usize, usize)> {
        self.table.update(cx, |t, cx| {
            let row = row.min(t.delegate().rows_count(cx).checked_sub(1)?);
            t.set_selected_cell(row, col, cx);
            t.scroll_to_row(row, cx);
            Some((row, col))
        })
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

    // The field may have been scrolled out of view since it opened.
    fn show_open_field(&self, cx: &mut Context<Self>) {
        let open = self.open_filter_column(cx);
        let fields = self.filter_fields(cx);
        if let Some(&(ix, _)) = fields.iter().find(|&&(_, data)| Some(data) == open) {
            self.table.update(cx, |t, cx| t.scroll_to_col(ix, cx));
        }
    }

    // Typing only fills a browsed table's draft: the database is asked on Enter. Loaded rows
    // follow once the typing rests, unless an open editor holds text that cannot be staged: that
    // one would lose its row, so the filter waits for Enter to ask.
    fn filter_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stmt = self.table.read(cx).delegate().stmt;
        let Some(col) = self.open_filter_column(cx) else {
            return;
        };
        self.show_open_field(cx);
        // A reason names the text Enter refused, and that one is no longer typed.
        self.refused_field = None;
        let text = self.filter_field.read(cx).value();
        // Going back to the applied text moves no row.
        let applied = self.model.read(cx).loaded_applied(stmt, col);
        let moves = applied.unwrap_or_default() != text.as_str();
        if moves
            && self.open_loaded_field(cx).is_some()
            && self.settle_editors(window, cx).is_empty()
        {
            self.model.update(cx, |m, _| m.forget_editors());
        }
        self.model.update(cx, |m, cx| {
            if let Some(column) = m.browse_column(stmt, col).map(str::to_owned) {
                m.set_column_draft(&column, &text, cx);
            } else {
                m.type_loaded(stmt, col, &text, cx);
            }
        });
    }
}

/// The line over the grid that says why filters were refused, with `remedy` at its end.
pub(super) fn refusal_strip(
    id: &'static str,
    why: String,
    remedy: Option<Button>,
    cx: &App,
) -> AnyElement {
    strip(id, Role::Alert, why, cx.theme().danger, remedy, cx)
}

// A line over the grid, read by screen readers under the same words.
fn strip(
    id: &'static str,
    role: Role,
    why: String,
    color: Hsla,
    remedy: Option<Button>,
    cx: &App,
) -> AnyElement {
    div()
        .flex()
        .flex_none()
        .items_start()
        .gap_2()
        .px_3()
        .py_0p5()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .id(id)
                .role(role)
                .aria_label(why.clone())
                .test_support()
                // As tall as the button beside it, so a reason of one line is level with its
                // words.
                .flex()
                .flex_1()
                .items_center()
                .min_h(ui::TOOL_HEIGHT)
                .min_w_0()
                .text_xs()
                .text_color(color)
                .child(div().min_w_0().child(why)),
        )
        .children(remedy)
        .into_any_element()
}
