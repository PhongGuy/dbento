//! Where the grid's rows went when others landed among them, so what the user picked follows its
//! row instead of staying at a position.

use std::sync::Arc;

use gpui_kit::component::table::TableSelection;
use gpui_kit::{App, Context, Point, UniformListScrollHandle, Window, px};

use super::{ResultView, ResultsPane, filter_mark};
use crate::grid::GridSelection;
use crate::grid_menu::GridTarget;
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

/// What fixes which row each table row shows, save for rows that land: the run, the result, its
/// local sort, its filter and how many rows are inserted.
type RowLayout = (u64, usize, Option<(usize, bool)>, Option<u64>, usize);

/// The shown rows as the pane last took note of them.
#[derive(Default)]
pub(super) struct Seen {
    layout: RowLayout,
    /// The loaded row each shown row read; None while they showed as they came.
    order: Option<Arc<Vec<u32>>>,
}

/// Where a context menu opened, on which loaded row, and the row layout it saw.
#[derive(Clone, Copy)]
pub(super) struct MenuTarget {
    pub(super) grid: GridTarget,
    loaded: Option<u64>,
    layout: RowLayout,
}

impl ResultsPane {
    fn row_layout(&self, cx: &App) -> RowLayout {
        let stmt = self.table.read(cx).delegate().stmt;
        let m = self.model.read(cx);
        let sort = (m.results().get(stmt)).and_then(|r| r.store.local_sort());
        let inserted = m.edits().inserted();
        (m.run_id(), stmt, sort, filter_mark(m, stmt), inserted)
    }

    /// The inserted rows above the loaded ones of the shown result.
    fn pinned_rows(&self, cx: &App) -> usize {
        match self.table.read(cx).delegate().stmt {
            0 => self.model.read(cx).edits().inserted(),
            _ => 0,
        }
    }

    /// Takes the rows as they are shown now for those the pane's rows are positions among.
    pub(super) fn note_rows(&mut self, cx: &App) {
        let store = self.table.read(cx).delegate().store(cx);
        self.seen = Seen {
            layout: self.row_layout(cx),
            order: store.and_then(|s| s.shown_order().cloned()),
        };
    }

    /// The way from the rows noted last to those shown now; None when no row landed since, or when
    /// a new run, sort or filter shows other rows, which `sync` answers by dropping what was picked.
    fn landed<'a>(&'a self, cx: &'a App) -> Option<Followed<'a>> {
        let store = self.table.read(cx).delegate().store(cx)?;
        let (seen, now) = (self.seen.order.as_ref()?, store.shown_order()?);
        let moved = !Arc::ptr_eq(seen, now) && self.seen.layout == self.row_layout(cx);
        moved.then(|| Followed {
            seen: Some(seen),
            store,
            inserted: self.pinned_rows(cx),
        })
    }

    /// Where table row `row` of the pane is by now. The model tells the panels beside the grid of a
    /// landing too, and they may ask before the pane was told.
    pub(super) fn now_at(&self, row: usize, cx: &App) -> Option<usize> {
        self.landed(cx).map_or(Some(row), |to| to.row(row))
    }

    /// The loaded row that table row `row` of the pane shows; None for an inserted one.
    pub(super) fn loaded_at(&self, row: usize, cx: &App) -> Option<u64> {
        let shown = row.checked_sub(self.pinned_rows(cx))?;
        match &self.seen.order {
            Some(order) => order.get(shown).copied().map(u64::from),
            None => Some(shown as u64),
        }
    }

    /// A menu opened on `grid`.
    pub(super) fn menu_on(&self, grid: GridTarget, cx: &App) -> MenuTarget {
        let loaded = match grid {
            GridTarget::Cell(row, _) => self.loaded_at(row, cx),
            GridTarget::Header(_) | GridTarget::Field | GridTarget::Below => None,
        };
        MenuTarget {
            grid,
            loaded,
            layout: self.row_layout(cx),
        }
    }

    /// Where what `target` was opened on is now; None when other rows are shown.
    pub(super) fn menu_now_on(&self, target: MenuTarget, cx: &App) -> Option<GridTarget> {
        if self.row_layout(cx) != target.layout {
            return None;
        }
        match (target.grid, target.loaded) {
            (GridTarget::Cell(_, col), Some(loaded)) => {
                let store = self.table.read(cx).delegate().store(cx)?;
                let row = store.shown_row(loaded)? as usize + self.pinned_rows(cx);
                Some(GridTarget::Cell(row, col))
            }
            (grid, _) => Some(grid),
        }
    }

    /// Moves all the pane holds by position along with its row when others landed: the selection,
    /// the range, an open menu, the record view and the rows in view.
    pub(super) fn follow_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(to) = self.landed(cx) else {
            return;
        };
        let table = self.table.read(cx);
        let grid = table.delegate();
        let before = table.selection();
        let selection = to.selection(before);
        let range = grid.range.as_ref().and_then(|range| to.range(range));
        let pin = (grid.menu_cell).and_then(|(row, col)| Some((to.row(row)?, col)));
        let (target, menu_row) = match self.menu_target.get() {
            GridTarget::Cell(row, col) => {
                let now = to.row(row);
                let target = now.map_or(GridTarget::Below, |row| GridTarget::Cell(row, col));
                (target, self.grid_popup.is_some().then_some(row))
            }
            other @ (GridTarget::Header(_) | GridTarget::Field | GridTarget::Below) => {
                (other, None)
            }
        };
        let (stmt, row) = self.record.read(cx).shown();
        let record = to.row(row).filter(|_| self.view == ResultView::Record);
        let list = table.vertical_scroll_handle.clone();
        // A scroll to a row that still waits for the next frame.
        let asked = list.0.borrow().deferred_scroll_to_item;
        let asked = asked.and_then(|scroll| to.row(scroll.item_index));
        let Point { x, y } = self.scroll_handle.offset();
        let shift = row_pitch(&list, self.drawn.get())
            .map_or(0., |pitch| to.scroll_shift(f32::from(y), pitch, menu_row));

        self.note_rows(cx);
        self.menu_target.set(target);
        // The text Down left for would have shown other rows, so it was called off.
        self.left_to = None;
        if selection != before {
            self.followed = Some(selection);
        }
        self.table.update(cx, |t, cx| {
            t.delegate_mut().range = range;
            t.delegate_mut().menu_cell = pin;
            if selection != before {
                t.set_selection(selection, cx);
            }
            cx.notify();
        });
        if let Some(row) = record {
            self.record
                .update(cx, |f, cx| f.show(stmt, row, window, cx));
        }
        if let (Some(row), Some(scroll)) = (asked, &mut list.0.borrow_mut().deferred_scroll_to_item)
        {
            scroll.item_index = row;
        }
        if shift != 0. {
            let y = f32::from(y) + shift;
            self.scroll_handle.set_offset(Point { x, y: px(y) });
            self.wheel.borrow_mut().shift(shift);
            self.model.update(cx, |m, _| m.hold_auto_load(y));
        }
    }
}
