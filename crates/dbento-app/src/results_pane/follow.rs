//! Where the grid's rows went when others landed among them, so what the user picked follows its
//! row instead of staying at a position.

use gpui_kit::UniformListScrollHandle;
use gpui_kit::component::table::TableSelection;

use crate::grid::GridSelection;
use crate::results::ResultStore;

/// Maps table rows from the order the grid last showed to the one `store` shows now.
pub struct Followed<'a> {
    /// The loaded row each shown row read then; None while the rows showed as they came.
    pub seen: Option<&'a [u32]>,
    /// The store, under the sort and filter that `seen` followed.
    pub store: &'a ResultStore,
    /// The inserted rows pinned above the loaded ones, which stay where they are.
    pub inserted: usize,
}

impl Followed<'_> {
    /// The table row that now shows what `row` showed; None when it is gone.
    pub fn row(&self, row: usize) -> Option<usize> {
        let Some(shown) = row.checked_sub(self.inserted) else {
            return Some(row);
        };
        let loaded = match self.seen {
            Some(order) => (*order.get(shown)?).into(),
            None => shown as u64,
        };
        let now = self.store.shown_row(loaded)?;
        Some(now as usize + self.inserted)
    }

    /// `sel` on the same row; a column stays, and a row that is gone leaves nothing selected.
    pub fn selection(&self, sel: TableSelection) -> TableSelection {
        match sel {
            TableSelection::Row(row) => self.row(row).map(TableSelection::Row),
            TableSelection::Cell(row, col) => {
                self.row(row).map(|row| TableSelection::Cell(row, col))
            }
            TableSelection::None | TableSelection::Column(_) => Some(sel),
        }
        .unwrap_or(TableSelection::None)
    }

    /// `range` between the same two rows; None when either is gone.
    pub fn range(&self, range: &GridSelection) -> Option<GridSelection> {
        range.map_rows(|row| self.row(row))
    }

    /// How far to move the vertical offset `y` so that table row `pinned`, or else the first row in
    /// view, stays where it is on screen. 0 at the top, where new rows are to be seen.
    pub fn scroll_shift(&self, y: f32, pitch: f32, pinned: Option<usize>) -> f32 {
        if y >= 0. || pitch <= 0. {
            return 0.;
        }
        // Half a pixel in, since rounding can leave a row's worth of nothing above the first one.
        let row = pinned.unwrap_or(((0.5 - y) / pitch) as usize);
        self.row(row)
            .map_or(0., |now| (row as f32 - now as f32) * pitch)
    }
}

/// The height of one row, from the last layout of `list`, which held `drawn` rows; None before the
/// first one.
pub fn row_pitch(list: &UniformListScrollHandle, drawn: usize) -> Option<f32> {
    // The list tells its viewport and its whole height, whatever the names of the fields say.
    let size = list.0.borrow().last_item_size?;
    (drawn > 0).then(|| f32::from(size.contents.height) / drawn as f32)
}
