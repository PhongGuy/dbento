//! Bringing the cell being edited back into view.

use gpui_kit::component::table::TableState;
use gpui_kit::{Context, px};

use super::ResultsPane;
use crate::grid::ResultsDelegate;

impl ResultsPane {
    /// Typing in an editor scrolled out of view brings its cell back. With part of the cell in
    /// view the columns stay put, since one wider than the grid never fits.
    pub(super) fn show_edited_cell(&self, cx: &mut Context<Self>) {
        let at = self.editing;
        if let Some((row, ix)) = at.and_then(|(row, col)| Some((row, self.table_col(col, cx)?))) {
            self.table.update(cx, |t, cx| {
                t.scroll_to_row(row, cx);
                if !col_in_view(t, ix) {
                    t.scroll_to_col(ix, cx);
                }
            });
        }
    }
}

// Whether any part of table column `ix` shows beside the fixed gutter, column 0. False before
// the first layout.
fn col_in_view(table: &TableState<ResultsDelegate>, ix: usize) -> bool {
    let width = |ix| table.col_width(ix).unwrap_or_default();
    let view = &table.horizontal_scroll_handle;
    let left = (1..ix).fold(view.offset().x, |x, ix| x + width(ix));
    left + width(ix) > px(0.) && left < view.bounds().size.width
}
