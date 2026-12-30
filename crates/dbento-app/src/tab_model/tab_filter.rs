//! The filters of a browse: the WHERE text and the column fields' texts, how they are applied, and
//! how they are refused. A child module, so it reads `TabModel`'s private state.

use dbento_core::{Browse, CellTest, ColumnFilter, EditTarget, FilterTextError, check_filter};
use gpui_kit::Context;

use super::{Discard, TabModel, Unstarted};
use crate::ai_settings::clip_error;
use crate::browse::{BrowseEvent, BrowseState, misfits};

/// Why filters were not applied, with the column filters the table did not take, so that
/// whatever clears or replaces the reason takes them along.
pub(super) struct Refusal {
    why: String,
    /// What `why` says of the misfits, and of a refused WHERE text.
    columns: Option<String>,
    filter: Option<String>,
    misfits: Vec<ColumnFilter>,
    /// The misfits are texts still typed in the fields, so the reason goes when they do.
    typed: bool,
}

impl From<String> for Refusal {
    /// A reason that blames no column filter.
    fn from(why: String) -> Self {
        Self {
            why,
            columns: None,
            filter: None,
            misfits: Vec::new(),
            typed: false,
        }
    }
}

impl Refusal {
    pub(super) fn why(&self) -> &str {
        &self.why
    }

    /// Refuses the WHERE text for `reason`, beside the misfits that `before` named.
    fn of_filter(reason: String, before: Option<Self>) -> Self {
        let (columns, misfits) = before
            .filter(|b| !b.misfits.is_empty())
            .map_or_else(Default::default, |b| (b.columns, b.misfits));
        let why = match &columns {
            Some(columns) => format!("{columns}; {reason}"),
            None => reason.clone(),
        };
        Self {
            why,
            columns,
            filter: Some(reason),
            misfits,
            typed: false,
        }
    }

    /// Refuses `columns` when `target` does not take all of them, naming each that it does not.
    pub(super) fn of_misfits(target: &EditTarget, columns: &[ColumnFilter]) -> Result<(), Self> {
        let bad = misfits(target, columns);
        if bad.is_empty() {
            return Ok(());
        }
        let said = |(c, e): &(ColumnFilter, _)| format!("{e} (typed: {})", clip_error(c.text()));
        let why = bad.iter().map(said).collect::<Vec<_>>().join("; ");
        Err(Self {
            columns: Some(why.clone()),
            why,
            filter: None,
            misfits: bad.into_iter().map(|(c, _)| c).collect(),
            typed: false,
        })
    }
}

/// The chip of a table that cannot be edited.
pub(super) fn not_editable_reason(state: &BrowseState) -> Option<String> {
    let reason = state.target().not_editable()?;
    Some(format!("Read-only: {reason}"))
}

/// Whether `browse` picks rows, so that its table may not show without it.
pub(super) fn filtered(browse: &Browse) -> bool {
    browse.filter.is_some() || !browse.columns.is_empty()
}

/// `state` with these filters in place of its own; all of them apply or none.
pub(super) fn refiltered(
    state: &BrowseState,
    filter: &str,
    columns: Vec<ColumnFilter>,
) -> Result<BrowseState, Refusal> {
    Refusal::of_misfits(state.target(), &columns)?;
    state
        .with_filters(filter, columns)
        .map_err(|e| Refusal::from(e.to_string()))
}

impl TabModel {
    /// Browses with the WHERE text `filter` and the applied column filters; typed texts stay. A
    /// deferred browse loads with it now. False without a browse, when refused (`filter_error`
    /// says why), or when staged edits make it ask `Discard::Filter`.
    pub fn apply_filter(&mut self, filter: &str, cx: &mut Context<Self>) -> bool {
        self.browse_with(filter, self.column_filters().to_vec(), cx)
    }

    /// Browses with the WHERE text and what every field holds, as `apply_filter` does; false when
    /// nothing ran. While a field holds a text its column does not take, nothing runs and that
    /// field alone says why.
    pub fn apply_filters(&mut self, filter: &str, cx: &mut Context<Self>) -> bool {
        if self.fence.is_some() {
            return false;
        }
        if self.bad_draft().is_some() {
            // An earlier reason under the WHERE bar would stand beside the field's own.
            self.refusal = None;
            cx.notify();
            return false;
        }
        self.replace_filters(filter, self.typed_filters(), cx)
    }

    /// Browses with exactly these filters, as `apply_filter` does, and forgets every draft once
    /// they run. False when nothing ran; a refusal keeps the drafts.
    pub fn replace_filters(
        &mut self,
        filter: &str,
        columns: Vec<ColumnFilter>,
        cx: &mut Context<Self>,
    ) -> bool {
        let ran = self.browse_with(filter, columns, cx);
        if ran {
            self.drafts.clear();
        }
        ran
    }

    fn browse_with(
        &mut self,
        filter: &str,
        columns: Vec<ColumnFilter>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.fence.is_some() {
            return false;
        }
        // A refused filter is caught before the table is described, so the deferred tab keeps
        // waiting with the error under its filter bar instead of falling back to its text.
        if self.deferred_target.is_some()
            && let Some(e) = self.filter_refusal(filter)
        {
            // The columns the table did not take are still in the way, so both reasons stand.
            let refusal = Refusal::of_filter(e, self.refusal.take());
            self.refuse_filter(filter, refusal, cx);
            return false;
        }
        if let Some((rel, browse)) = self.deferred_target.take() {
            let filter = Some(filter.trim())
                .filter(|f| !f.is_empty())
                .map(str::to_owned);
            let browse = Browse::new(filter, browse.sort).with_columns(columns);
            self.load_target_browse(rel, browse, cx);
            return true;
        }
        let Some(state) = &self.browse else {
            return false;
        };
        match refiltered(state, filter, columns.clone()) {
            Ok(next) => self.guard(Discard::Filter(filter.to_owned(), columns), next, cx),
            Err(refusal) => {
                self.refuse_filter(filter, refusal, cx);
                false
            }
        }
    }

    // Why the connection's engine refuses the WHERE text `filter`, told without the table.
    fn filter_refusal(&self, filter: &str) -> Option<String> {
        let conn = self.spec.workspace.connection(&self.spec.connection)?;
        let refused = check_filter(conn.engine(), filter).err()?;
        Some(refused.to_string())
    }

    // Shows why the filters were not applied, with the WHERE text back in its bar to correct.
    pub(super) fn refuse_filter(&mut self, filter: &str, refusal: Refusal, cx: &mut Context<Self>) {
        self.refusal = Some(refusal);
        // Only the pane shows the reason, so one the last close hid comes back.
        self.pane_closed = false;
        cx.emit(BrowseEvent::Refused(filter.to_owned()));
        cx.notify();
    }

    /// Why the last filters were refused; cleared by the next applied browse state.
    pub fn filter_error(&self) -> Option<&str> {
        self.refusal.as_ref().map(Refusal::why)
    }

    /// How many filters a held tab's table did not take; 0 unless `deferred_target` is set.
    pub fn removable_misfits(&self) -> usize {
        let held = self
            .refusal
            .as_ref()
            .filter(|_| self.deferred_target.is_some());
        held.map_or(0, |r| r.misfits.len())
    }

    /// Takes those filters away and loads the table with the rest, the WHERE text and the sort;
    /// while the WHERE text is refused too, the tab stays held for that alone. False, and nothing
    /// changes, under a fence or when `removable_misfits` is 0.
    pub fn remove_misfits(&mut self, cx: &mut Context<Self>) -> bool {
        if self.fence.is_some() || self.removable_misfits() == 0 {
            return false;
        }
        let misfits = self
            .refusal
            .as_ref()
            .map_or_else(Vec::new, |r| r.misfits.clone());
        self.load_keeping(|c| !misfits.contains(c), cx);
        true
    }

    /// Browses without any column filter, dropping the typed ones too, with the applied WHERE
    /// text. A held tab whose WHERE text is refused as well stays held for that alone, and its
    /// bar is not touched.
    pub fn clear_column_filters(&mut self, cx: &mut Context<Self>) {
        if self.fence.is_some() {
            return;
        }
        if self.deferred_target.is_some() {
            return self.load_keeping(|_| false, cx);
        }
        let filter = self.browse_settings().and_then(|b| b.filter);
        self.replace_filters(&filter.unwrap_or_default(), Vec::new(), cx);
    }

    // Loads the table that waits, with those of its column filters that `keep` picks. A refused
    // WHERE text keeps it waiting instead, since loading would write over what is being corrected.
    fn load_keeping(&mut self, keep: impl Fn(&ColumnFilter) -> bool, cx: &mut Context<Self>) {
        let Some((rel, mut browse)) = self.deferred_target.take() else {
            return;
        };
        browse.columns.retain(keep);
        let told = self.refusal.take().and_then(|r| r.filter);
        let refused = told.or_else(|| self.filter_refusal(browse.filter.as_deref()?));
        let Some(why) = refused else {
            return self.load_target_browse(rel, browse, cx);
        };
        self.deferred_target = Some((rel, browse));
        self.refusal = Some(Refusal::of_filter(why, None));
        // Saves the session without the filters just dropped.
        cx.emit(BrowseEvent::Stayed);
        cx.notify();
    }

    /// The column filters this tab browses with, of the browse, else of the table being loaded,
    /// else of the one waiting for Run.
    pub fn column_filters(&self) -> &[ColumnFilter] {
        if let Some(state) = &self.browse {
            &state.browse().columns
        } else if self.target_pending.is_some() || self.target_landed.is_some() {
            &self.target_browse.columns
        } else {
            (self.deferred_target.as_ref()).map_or(&[], |(_, b)| &b.columns)
        }
    }

    /// The text of the filter applied to `column`; empty without one.
    pub fn applied_text(&self, column: &str) -> &str {
        let applied = self.column_filters().iter().find(|c| c.column() == column);
        applied.map_or("", ColumnFilter::text)
    }

    /// What `column`'s field holds, the typed text or else the applied one, and why the column
    /// does not take it.
    pub fn column_field(&self, column: &str) -> (&str, Option<FilterTextError>) {
        let text = match self.drafts.get(column) {
            Some(draft) => draft,
            None => self.applied_text(column),
        };
        // Every column takes a blank text, and the grid asks for each shown column every frame.
        if text.trim().is_empty() {
            return (text, None);
        }
        let filter = ColumnFilter::new(column, text);
        let refused = self
            .browse
            .as_ref()
            .and_then(|b| b.target().check_column_filter(&filter).err());
        let error = match refused {
            Some(dbento_core::BrowseError::ColumnFilter { reason, .. }) => Some(reason),
            _ => None,
        };
        (text, error)
    }

    /// Holds `text` as typed in `column`'s field, running nothing. The applied text is no draft,
    /// and neither is a text for a column the browsed table does not have.
    pub fn set_column_draft(&mut self, column: &str, text: &str, cx: &mut Context<Self>) {
        let known = (self.browse.as_ref()).is_some_and(|b| b.target().column(column).is_some());
        if known && text != self.applied_text(column) {
            self.drafts.insert(column.to_owned(), text.to_owned());
        } else {
            self.drafts.remove(column);
        }
        self.requote_drafts();
        cx.notify();
    }

    /// Forgets every typed text, and a reason that quotes one.
    pub(super) fn drop_drafts(&mut self) {
        self.drafts.clear();
        self.requote_drafts();
    }

    // Takes the texts that are typed no more out of a `refuse_draft` reason, and the reason with
    // the last of them. It names no new ones: those show in their fields until Enter.
    fn requote_drafts(&mut self) {
        let Some(refusal) = self.refusal.take_if(|r| r.typed) else {
            return;
        };
        let mut misfits = refusal.misfits;
        misfits.retain(|c| self.column_field(c.column()).0 == c.text());
        let left =
            (self.browse.as_ref()).and_then(|b| Refusal::of_misfits(b.target(), &misfits).err());
        self.refusal = left.map(|r| Refusal { typed: true, ..r });
    }

    /// Whether result `stmt` has a filter row: the browse result, or loaded rows that take a
    /// filter.
    pub fn can_filter_columns(&self, stmt: usize) -> bool {
        self.asks_database(stmt) || self.takes_loaded(stmt)
    }

    /// Whether the filter row of result `stmt` is a browsed table's, whose fields ask the database.
    pub fn asks_database(&self, stmt: usize) -> bool {
        stmt == 0 && self.browse_result()
    }

    /// The table column that data column `col` shows; None off a browse and for `ctid` or `rowid`.
    pub fn browse_column(&self, stmt: usize, col: usize) -> Option<&str> {
        if !self.asks_database(stmt) {
            return None;
        }
        let name = self.results.first()?.store.columns().get(col)?.name();
        let column = self.browse.as_ref()?.target().column(name)?;
        Some(column.name())
    }

    /// What that column's field holds and its error; None where the column has no field.
    pub fn field_at(&self, stmt: usize, col: usize) -> Option<(&str, Option<FilterTextError>)> {
        if let Some(column) = self.browse_column(stmt, col) {
            return Some(self.column_field(column));
        }
        let field = self.loaded_column(stmt, col)?.store.column_field(col);
        Some(field.map_or(("", None), |f| (f.text(), f.error())))
    }

    /// Whether that field holds a typed text that is not applied: an emptied one over an applied
    /// filter counts, a blank one over none does not.
    pub fn field_pending(&self, stmt: usize, col: usize) -> bool {
        self.field_held(stmt, col)
            || self.browse_column(stmt, col).is_some_and(|column| {
                let blank_over_none =
                    |t: &String| t.trim().is_empty() && self.applied_text(column).is_empty();
                self.drafts.get(column).is_some_and(|t| !blank_over_none(t))
            })
    }

    /// Whether plain text in that field asks for equality rather than a search.
    pub fn field_equals(&self, stmt: usize, col: usize) -> bool {
        if let Some(r) = self.loaded_column(stmt, col) {
            return CellTest::plain_equals(&r.store.columns()[col], r.engine);
        }
        let target = self.browse.as_ref().map(BrowseState::target);
        let column = self.browse_column(stmt, col);
        (target.zip(column)).is_some_and(|(t, column)| t.filter_equals(column))
    }

    /// The first column, in table order, whose field holds a text it does not take.
    pub fn bad_draft(&self) -> Option<&str> {
        let columns = self.browse.as_ref()?.target().columns();
        (columns.iter().map(|c| c.name())).find(|name| self.column_field(name).1.is_some())
    }

    /// Says under the WHERE bar why typed texts cannot be applied, until they are corrected.
    pub fn refuse_draft(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.browse else {
            return;
        };
        if let Err(refusal) = Refusal::of_misfits(state.target(), &self.typed_filters()) {
            self.refusal = Some(Refusal {
                typed: true,
                ..refusal
            });
            self.pane_closed = false;
            cx.notify();
        }
    }

    // What the fields hold, in table order; a blank field filters nothing. A tab without a browse
    // shows no fields, so there the filters it waits with stand.
    fn typed_filters(&self) -> Vec<ColumnFilter> {
        let Some(state) = &self.browse else {
            return self.column_filters().to_vec();
        };
        let mut typed = Vec::new();
        for column in state.target().columns() {
            let name = column.name();
            match self.drafts.get(name) {
                Some(draft) => typed.push(ColumnFilter::new(name, draft.as_str())),
                None => {
                    let applied = self.column_filters().iter().filter(|c| c.column() == name);
                    typed.extend(applied.cloned());
                }
            }
        }
        typed.retain(|c| !c.text().trim().is_empty());
        typed
    }

    /// The browse the rows drawn belong to, also while a change of it waits for its run to start.
    pub fn started_browse(&self) -> Option<&BrowseState> {
        let before = self.unstarted.as_ref().and_then(|u| u.before.as_ref());
        before.or(self.browse.as_ref())
    }

    /// The run a browse change asked for will not start: the rows drawn get their own browse
    /// back, and the typed texts stay typed. Rows without a browse go instead. Nothing to do
    /// once that run started, or while a table on its way holds it back.
    pub(crate) fn give_up_run(&mut self, cx: &mut Context<Self>) {
        if self.target_on_its_way().is_some() {
            return;
        }
        if self.unstarted.is_none() {
            return;
        }
        if self.restore_browse(cx) {
            cx.emit(BrowseEvent::Stayed);
        }
        cx.notify();
    }

    // Puts back the browse a change replaced, if that change never ran; rows that had none go,
    // since the change did not pick them. True when a browse came back.
    pub(super) fn restore_browse(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(Unstarted { before, mut typed }) = self.unstarted.take() else {
            return false;
        };
        let Some(state) = before else {
            self.forget_results(cx);
            return false;
        };
        self.not_editable = not_editable_reason(&state);
        self.browse = Some(state);
        typed.retain(|column, text| text != self.applied_text(column));
        self.drafts = typed;
        self.apply_held(cx);
        true
    }

    // Drops the questions `next` answers by landing under staged edits: a run of the text before,
    // and a filter or sort of another table. The landing asks its own instead.
    pub(super) fn drop_questions_before(&mut self, next: &BrowseState) {
        let same = (self.browse.as_ref())
            .is_some_and(|b| b.target().relation() == next.target().relation());
        self.drop_questions(|a| match a {
            Discard::Run(..) | Discard::Explain(_) | Discard::Rerun(_) => true,
            Discard::SortLoaded(..) | Discard::FilterLoaded(..) => true,
            Discard::Filter(..) | Discard::Sort(_) | Discard::SetSort(_) => !same,
            Discard::Edit | Discard::Close(_) | Discard::Open(_) => false,
        });
    }

    pub(super) fn drop_questions(&mut self, drops: impl FnOnce(&Discard) -> bool) {
        if self.discard.as_ref().is_some_and(|q| drops(&q.action)) {
            self.discard = None;
        }
    }

    // Drops what was typed or asked for the table before when `next` lands. Of the same table only
    // the draft of a column that is gone goes, since it would refuse every later Enter. Nothing is
    // staged by now, so no question is left to ask.
    pub(super) fn leave_other_table(&mut self, next: &BrowseState) {
        let (target, applied) = (next.target(), &next.browse().columns);
        let same =
            (self.browse.as_ref()).is_some_and(|b| b.target().relation() == target.relation());
        self.discard = None;
        self.drafts.retain(|column, text| {
            let is_applied = |c: &ColumnFilter| c.column() == column && c.text() == text;
            same && target.column(column).is_some() && !applied.iter().any(is_applied)
        });
    }
}
