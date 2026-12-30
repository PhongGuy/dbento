//! Undo and redo of the staged edits, for the pane and the inspector over its tab, and what an
//! open field that holds them back is called.

use dbento_core::display_key;
use gpui_kit::{App, Context, Entity, Focusable as _, Window};

use super::ResultsPane;
use crate::grid::data_col;
use crate::record_form::{OpenField, RecordForm};
use crate::staged::GridRow;
use crate::ui;

/// What an open editor's text waits for.
#[derive(Clone, Copy)]
enum Holds {
    /// Only for being staged.
    Stages,
    /// For a correction.
    Wrong,
    /// For its row, which is marked for deletion.
    Deleted,
}

impl ResultsPane {
    /// Steps the staged edits back, or forward when `redo`. While a cell or field editor is
    /// open the step waits, as it could change the value being edited, and a notice says so
    /// unless the keys are in that editor.
    pub fn step_history(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.step_held(redo, cx) {
            // A focused editor passes the key on once its own typing is all undone. That field
            // is in plain sight, so one press too many needs no warning.
            if !self.typing(window, cx) {
                let kind = ui::NoticeKind::Warning;
                ui::notice(window, cx, ui::Notice { text, kind });
            }
            return;
        }
        self.model
            .update(cx, |m, cx| if redo { m.redo(cx) } else { m.undo(cx) });
    }

    /// Closes the cell editor, staging its text when `stage`; the keys go to the grid only when
    /// they were in that editor.
    pub(super) fn close_cell(&mut self, stage: bool, window: &mut Window, cx: &mut Context<Self>) {
        let keys = window.focused(cx);
        let own = self.cell_editor.read(cx).focus_handle(cx);
        self.finish_edit(stage, false, window, cx);
        if let Some(keys) = keys.filter(|keys| *keys != own) {
            keys.focus(window, cx);
        }
    }

    // The open cell when its changed text cannot be staged, as after an edit of the SQL.
    pub(super) fn held_cell(&self, cx: &Context<Self>) -> Option<OpenField> {
        let (row, col) = self.editing?;
        let data = data_col(col)?;
        let text = self.cell_editor.read(cx).value();
        let name = self.cell_opened.0.clone();
        let m = self.model.read(cx);
        (text != self.cell_opened.1 && m.cell_text_at(m.grid_row(row), data).is_none())
            .then(|| OpenField::new(cx.entity_id(), (0, row, data), name, text))
    }

    /// The column of the first open cell or field whose text cannot be staged, as shown.
    pub(super) fn held_column(&self, cx: &Context<Self>) -> Option<String> {
        let form = |form: Entity<RecordForm>| form.read(cx).held_name(cx).map(str::to_owned);
        (self.held_cell(cx).map(|open| open.name)).or_else(|| self.forms().find_map(form))
    }

    /// Closes the cell editor and every form's open field unstaged and without a notice: the
    /// user agreed to lose their text.
    pub fn discard_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_cell(false, window, cx);
        for form in self.forms().collect::<Vec<_>>() {
            form.update(cx, |f, cx| f.finish_edit(false, window, cx));
        }
    }

    // Tells the model whether new rows would take an open cell with them.
    pub(super) fn note_cell(&self, open: bool, cx: &mut Context<Self>) {
        let pane = cx.entity_id();
        self.model.update(cx, |m, _| m.note_editor(pane, open));
    }

    /// Why the next step waits: the open field's column, how many more are open, and what to do
    /// with them, which goes by the first one's text. None with no step to take or no field open.
    pub(super) fn step_held(&self, redo: bool, cx: &App) -> Option<String> {
        let m = self.model.read(cx);
        let step = if redo { m.can_redo() } else { m.can_undo() };
        let open = if step {
            self.open_columns(cx)
        } else {
            Vec::new()
        };
        let ((first, holds), rest) = open.split_first()?;
        let verb = if redo { "Redo" } else { "Undo" };
        let stages = &match holds {
            Holds::Deleted => {
                let (more, them) = match rest.len() {
                    0 => (String::new(), "it"),
                    n => (format!(" {n} more fields are open."), "each"),
                };
                return Some(format!(
                    "{verb} waits for the open field \"{first}\", whose row is marked for \
                     deletion.{more} Press Escape in {them} or use Revert row first."
                ));
            }
            Holds::Stages => true,
            Holds::Wrong => false,
        };
        // Enter types a line break in some fields, so no key is named.
        let act = if *stages { "Stage" } else { "Correct" };
        Some(match rest.len() {
            0 => {
                let it = if *stages { "it" } else { "its text" };
                format!(
                    "{verb} waits for the open field \"{first}\". {act} {it} or press Escape in \
                     it first."
                )
            }
            n => {
                let them = if *stages { "them" } else { "their text" };
                format!(
                    "{verb} waits for the open field \"{first}\" and {n} more. {act} {them} or \
                     press Escape in them first."
                )
            }
        })
    }

    // Whether the keys are in an open cell or field editor.
    fn typing(&self, window: &Window, cx: &App) -> bool {
        let cell = self.editing.is_some()
            && self
                .cell_editor
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
        cell || self.forms().any(|form| {
            let form = form.read(cx);
            form.editing().is_some() && form.editor().read(cx).focus_handle(cx).is_focused(window)
        })
    }

    // The column of the open cell editor, then of each form's open field, as names to show, each
    // with what its text waits for.
    fn open_columns(&self, cx: &App) -> Vec<(String, Holds)> {
        // The cell editor only ever opens on the browse result, which is result 0.
        let cell = self
            .editing
            .and_then(|(row, col)| Some((row, data_col(col)?)));
        // A cell takes any text, unless its row is to go.
        let cell = cell.map(|(row, col)| {
            let m = self.model.read(cx);
            let deleted = matches!(m.grid_row(row), GridRow::Loaded(r) if m.edits().is_deleted(r));
            let holds = if deleted {
                Holds::Deleted
            } else {
                Holds::Stages
            };
            (0, col, holds)
        });
        let fields = self.forms().filter_map(|form| {
            let form = form.read(cx);
            let holds = match form.stages(cx) {
                true => Holds::Stages,
                false if form.held_by_deletion(cx) => Holds::Deleted,
                false => Holds::Wrong,
            };
            form.editing().map(|col| (form.shown().0, col, holds))
        });
        let results = self.model.read(cx).results();
        (cell.into_iter().chain(fields))
            .map(|(stmt, col, holds)| {
                let columns = results.get(stmt).map(|r| r.store.columns());
                let name = columns.and_then(|c| c.get(col)).map(|c| c.name());
                // A field whose column is gone still holds the step, so it goes by number.
                let name = name.map_or_else(|| format!("column {}", col + 1), display_key);
                (name, holds)
            })
            .collect()
    }
}
