//! Column filters over a result's loaded rows: which results take them, the rest before they
//! apply, and the scan's round trip. A child module, so it reads `TabModel`'s private state.

use std::time::Duration;

use gpui_kit::{AppContext as _, Context, Task};

use super::TabModel;
use crate::results::FilterScan;

/// How long typing rests before it filters the loaded rows.
pub const FILTER_DEBOUNCE: Duration = Duration::from_millis(150);

/// Typed text of one result that waits for its rest to end; dropping it calls that off.
pub(super) struct Resting {
    stmt: usize,
    _timer: Task<()>,
}

impl TabModel {
    // Whether the loaded rows of result `stmt` may be filtered. A browse asks the database, a
    // table on its way brings other rows, and staged edits are keyed by the row's position.
    fn takes_loaded(&self, stmt: usize) -> bool {
        self.open_result(stmt).is_some_and(|r| {
            r.plan.is_none() && !r.store.released() && !r.store.columns().is_empty()
        }) && self.message_view.is_none()
            && self.unstarted.is_none()
            && self.target_on_its_way().is_none()
            && (stmt != 0 || !self.browse_result() && self.edits.is_empty())
    }

    /// Holds `text` for data column `col` of result `stmt` and (re)starts the rest. False, with
    /// nothing held, where loaded rows take no filter.
    pub fn type_loaded(
        &mut self,
        stmt: usize,
        col: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.takes_loaded(stmt) || col >= self.results[stmt].store.columns().len() {
            return false;
        }
        // The user went on to another result, so the first need not wait any longer.
        if let Some(other) = self.resting.as_ref().map(|r| r.stmt).filter(|&s| s != stmt) {
            self.apply_loaded(other, cx);
        }
        let result = &mut self.results[stmt];
        result.store.set_column_text(col, text, result.engine);
        let run = self.run_id;
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FILTER_DEBOUNCE).await;
            // A closed tab has nothing left to filter.
            let _ = this.update(cx, |m, cx| {
                if m.run_id == run {
                    m.apply_loaded(stmt, cx);
                }
            });
        });
        self.resting = Some(Resting {
            stmt,
            _timer: timer,
        });
        cx.notify();
        true
    }

    /// Filters by what is typed now rather than after the rest.
    pub fn apply_loaded(&mut self, stmt: usize, cx: &mut Context<Self>) {
        self.end_rest(stmt);
        // Edits or a table may have come during the rest.
        if !self.takes_loaded(stmt) {
            return;
        }
        if let Some(scan) = self.results[stmt].store.filter_scan() {
            self.scan_loaded(scan, cx);
        }
        cx.notify();
    }

    /// Empties every column field of result `stmt` and shows all its loaded rows again.
    pub fn clear_loaded_filters(&mut self, stmt: usize, cx: &mut Context<Self>) {
        self.end_rest(stmt);
        if let Some(result) = self.results.get_mut(stmt) {
            result.store.clear_column_filters();
            cx.notify();
        }
    }

    fn end_rest(&mut self, stmt: usize) {
        self.resting.take_if(|r| r.stmt == stmt);
    }

    // Tests the rows off the main thread and lands the answer on the store that waits for it,
    // wherever that is by then; without one it is dropped.
    fn scan_loaded(&mut self, scan: FilterScan, cx: &mut Context<Self>) {
        let answer = cx.background_spawn(async move { scan.run() });
        cx.spawn(async move |this, cx| {
            let Some(scan) = answer.await else { return };
            let _ = this.update(cx, |m, cx| {
                let mut stores = m.results.iter_mut().map(|r| &mut r.store);
                let Some(store) = stores.find(|s| s.awaits(&scan)) else {
                    return;
                };
                if let Some(again) = store.land_filter(scan) {
                    m.scan_loaded(again, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // Whether the rows staged edits would name by position are filtered, or about to be.
    pub(super) fn first_holds_filter(&self) -> bool {
        self.results.first().is_some_and(|r| r.store.holds_filter())
    }
}
