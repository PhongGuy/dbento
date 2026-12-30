//! Undo and redo of the staged edits, for the pane and the inspector over its tab, and what an
//! open field that holds them back is called.

use dbento_core::display_key;
use gpui_kit::{App, Context, Focusable as _, Window};

use super::ResultsPane;
use crate::grid::data_col;
use crate::ui;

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
        let ((first, stages), rest) = open.split_first()?;
        // Enter types a line break in some fields, so no key is named.
        let act = if *stages { "Stage" } else { "Correct" };
        let verb = if redo { "Redo" } else { "Undo" };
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
    // with whether its text could be staged.
    fn open_columns(&self, cx: &App) -> Vec<(String, bool)> {
        // The cell editor only ever opens on the browse result, which is result 0.
        let cell = self.editing.and_then(|(_, col)| data_col(col));
        // A cell takes any text.
        let cell = cell.map(|col| (0, col, true));
        let fields = self.forms().filter_map(|form| {
            let form = form.read(cx);
            form.editing()
                .map(|col| (form.shown().0, col, form.stages(cx)))
        });
        let results = self.model.read(cx).results();
        (cell.into_iter().chain(fields))
            .map(|(stmt, col, stages)| {
                let columns = results.get(stmt).map(|r| r.store.columns());
                let name = columns.and_then(|c| c.get(col)).map(|c| c.name());
                // A field whose column is gone still holds the step, so it goes by number.
                let name = name.map_or_else(|| format!("column {}", col + 1), display_key);
                (name, stages)
            })
            .collect()
    }
}
