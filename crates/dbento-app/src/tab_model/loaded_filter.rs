//! Column filters over a result's loaded rows: which results take them, the rest before they
//! apply, and the scan's round trip. A child module, so it reads `TabModel`'s private state.

use std::time::Duration;

use dbento_core::{CellTest, ColumnInfo, Engine, FilterTimes};
use gpui_kit::{AppContext as _, Context, Task};

use super::{Discard, StatementResult, TabModel};
use crate::results::FilterScan;

/// How long typing rests before it filters the loaded rows.
pub const FILTER_DEBOUNCE: Duration = Duration::from_millis(150);

/// Typed text of one result that waits for its rest to end, and then for a table on its way;
/// dropping it calls that off.
pub(super) struct Resting {
    stmt: usize,
    /// The rest is over and only the table or an open editor holds the text back.
    over: bool,
    _timer: Task<()>,
}

/// What the field over a loaded `column` searches, and the texts it takes.
pub fn filter_hint(column: &ColumnInfo, engine: Option<Engine>) -> String {
    const ONLY: &str = "Searches the loaded rows only.";
    let takes = CellTest::accepts(column, engine);
    if !takes.values {
        return format!("{ONLY} Use null or !null.");
    }
    let equals = CellTest::plain_equals(column, engine);
    let plain = if equals && !takes.orders {
        "A plain true or false finds the cells equal to it."
    } else if equals {
        "A plain value finds the cells equal to it."
    } else if CellTest::plain_number_equals(column, engine) {
        "Plain text finds the cells that contain it, a plain number the cells equal to it."
    } else {
        "Plain text finds the cells that contain it."
    };
    let signs = if takes.orders {
        "= != > >= < <="
    } else {
        "= !="
    };
    let (value, times) = match takes.times {
        FilterTimes::Date => ("a date", ""),
        FilterTimes::Stamp => (
            "a date or a date and time",
            " A date alone means its midnight.",
        ),
        FilterTimes::Utc => (
            "a date or a date and time",
            " A date alone means its midnight. A value without an offset is in UTC.",
        ),
        FilterTimes::Text => (
            "a value",
            " Dates compare as text here: =2026-12-28 finds no cell with a time.",
        ),
        FilterTimes::None | _ => ("a value", ""),
    };
    let case = if takes.minds_case {
        " = minds upper and lower case."
    } else {
        ""
    };
    format!(
        "{ONLY} {plain} Or use {signs} and {value}, null, !null. != leaves out NULL.{case}{times}"
    )
}

impl TabModel {
    // Whether the loaded rows of result `stmt` may be filtered. A browse asks the database, a
    // table on its way brings other rows, and staged edits are keyed by the row's position.
    pub(super) fn takes_loaded(&self, stmt: usize) -> bool {
        self.open_result(stmt).is_some_and(|r| {
            r.plan.is_none() && !r.store.released() && !r.store.columns().is_empty()
        }) && self.message_view.is_none()
            && !self.awaits_other_rows()
            && (stmt != 0 || !self.browse_result() && self.edits.is_empty())
    }

    /// The result whose loaded rows data column `col` filters; None where typing asks the
    /// database, or nothing.
    pub(super) fn loaded_column(&self, stmt: usize, col: usize) -> Option<&StatementResult> {
        let result = self.results.get(stmt).filter(|_| self.takes_loaded(stmt))?;
        (col < result.store.columns().len()).then_some(result)
    }

    /// Whether data column `col` has a field: a browsed table's column or any loaded one.
    pub fn has_field(&self, stmt: usize, col: usize) -> bool {
        self.browse_column(stmt, col).is_some() || self.loaded_column(stmt, col).is_some()
    }

    /// The tooltip of column `col`'s field while it has no error; None where typing does not
    /// filter loaded rows.
    pub fn loaded_hint(&self, stmt: usize, col: usize) -> Option<String> {
        let result = self.loaded_column(stmt, col)?;
        Some(filter_hint(&result.store.columns()[col], result.engine))
    }

    /// The text column `col`'s loaded rows are filtered by, which an error leaves in force; None
    /// without one and over a browsed table.
    pub fn loaded_applied(&self, stmt: usize, col: usize) -> Option<&str> {
        let store = &self.loaded_column(stmt, col)?.store;
        store.column_field(col)?.applied()
    }

    // Whether a table asked for, or its run, is about to replace the rows.
    fn awaits_other_rows(&self) -> bool {
        self.unstarted.is_some() || self.target_on_its_way().is_some()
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
        if self.loaded_column(stmt, col).is_none() {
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
            over: false,
            _timer: timer,
        });
        cx.notify();
        true
    }

    /// Filters by what is typed now rather than after the rest; while a table is on its way, once
    /// that is dropped. Under an open editor the text waits for [`Self::enter_loaded`].
    pub fn apply_loaded(&mut self, stmt: usize, cx: &mut Context<Self>) {
        if self.awaits_other_rows() || !self.editors.is_empty() {
            if let Some(resting) = self.resting.as_mut().filter(|r| r.stmt == stmt) {
                resting.over = true;
            }
            return;
        }
        self.end_rest(stmt);
        // Edits may have come during the rest.
        if !self.takes_loaded(stmt) {
            return;
        }
        if let Some(scan) = self.results[stmt].store.filter_scan() {
            self.scan_loaded(scan, cx);
        }
        cx.notify();
    }

    /// Enter in column `col`'s field: applies what is typed, once the user agreed to drop the open
    /// text it is held back for. False when that asks. A mistake in the field asks nothing, since
    /// the text would go for no filter.
    pub fn enter_loaded(&mut self, stmt: usize, col: usize, cx: &mut Context<Self>) -> bool {
        let field = self.field_at(stmt, col);
        let sound = field.filter(|(_, error)| error.is_none());
        if let Some(text) = sound.map(|(text, _)| text.to_owned())
            && self.filter_owed(stmt)
        {
            let action = Discard::FilterLoaded(stmt, col, text);
            if self.typed_over(&action) && !self.ask_discard(action, cx) {
                return false;
            }
        }
        self.apply_loaded(stmt, cx);
        true
    }

    /// Whether a field over the loaded rows of result `stmt` holds a text without a mistake that
    /// does not filter them yet.
    pub fn filter_owed(&self, stmt: usize) -> bool {
        let Some(result) = self.results.get(stmt).filter(|_| self.takes_loaded(stmt)) else {
            return false;
        };
        (0..result.store.columns().len())
            .filter_map(|col| result.store.column_field(col))
            .any(|f| f.error().is_none() && f.text() != f.applied().unwrap_or_default())
    }

    /// Notes that no editor over this tab's rows is open: a view that went with its own open
    /// never said so.
    pub fn forget_editors(&mut self) {
        self.editors.clear();
    }

    // Whether that field's text outlasted its rest and is not applied.
    pub(super) fn field_held(&self, stmt: usize, col: usize) -> bool {
        let over = (self.resting.as_ref()).is_some_and(|r| r.stmt == stmt && r.over);
        let field = self.loaded_column(stmt, col);
        let field = field.and_then(|r| r.store.column_field(col));
        over && field.is_some_and(|f| f.text() != f.applied().unwrap_or_default())
    }

    /// Empties every column field of result `stmt` and shows all its loaded rows again.
    pub fn clear_loaded_filters(&mut self, stmt: usize, cx: &mut Context<Self>) {
        self.end_rest(stmt);
        if let Some(result) = self.results.get_mut(stmt) {
            result.store.clear_column_filters();
            cx.notify();
        }
    }

    // Applies the text that outlasted its rest, unless a table is still on its way.
    pub(super) fn apply_held(&mut self, cx: &mut Context<Self>) {
        if let Some(stmt) = self.resting.as_ref().filter(|r| r.over).map(|r| r.stmt) {
            self.apply_loaded(stmt, cx);
        }
    }

    fn end_rest(&mut self, stmt: usize) {
        self.resting.take_if(|r| r.stmt == stmt);
    }

    /// Searches the rows that arrived under a filter and were not tested yet, each result one
    /// scan at a time; call it wherever rows may have arrived or a scan has landed.
    pub fn search_new(&mut self, cx: &mut Context<Self>) {
        let scans: Vec<_> = (self.results.iter_mut())
            .filter_map(|r| r.store.catch_up())
            .collect();
        for scan in scans {
            self.scan_loaded(scan, cx);
        }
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
                store.land_filter(scan);
                m.search_new(cx);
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
