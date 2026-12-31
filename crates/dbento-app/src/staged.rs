//! The staged edit set of a browse tab and the words the save flow shows.
//!
//! Edits of loaded rows are keyed by the row's index in the loaded browse result; each
//! carries the `RowKey` read from its identity cells when it was first staged. Inserted
//! rows are kept apart, in the order added. GPUI-free.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use dbento_core::{
    ApplyError, CellRef, Change, ChangeOutcome, EditValue, ExecuteError, RelationRef, RowKey,
    SortValue,
};

use crate::record::{ORIGINAL_CAP, display_text, key_text, original_text};

/// Statements the apply prompt shows before counting the rest.
pub const PREVIEW_LINES: usize = 30;

/// Undo steps kept per tab; the oldest is dropped past this.
pub const UNDO_DEPTH: usize = 100;

/// Where a grid row's data lives: a staged inserted row, or a row of the loaded result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GridRow {
    /// Inserted row `n`, in the order added.
    Inserted(usize),
    /// Row `n` of the loaded result.
    Loaded(u64),
}

impl GridRow {
    /// The table row showing this row when `inserted` rows are pinned on top.
    pub fn table_row(self, inserted: usize) -> usize {
        match self {
            GridRow::Inserted(ix) => ix,
            GridRow::Loaded(row) => inserted + row as usize,
        }
    }
}

/// Table row `table_row` when `inserted` rows are pinned on top.
pub fn grid_row(table_row: usize, inserted: usize) -> GridRow {
    if table_row < inserted {
        GridRow::Inserted(table_row)
    } else {
        GridRow::Loaded((table_row - inserted) as u64)
    }
}

/// Cells keyed by data column index: (column name, value).
type Cells = BTreeMap<usize, (String, EditValue)>;

/// The staged change of one loaded row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowEdit {
    /// Cell edits keyed by data column index: (column name, new value).
    Update {
        /// The row's identity at staging time.
        key: RowKey,
        /// The edited cells.
        cells: Cells,
        /// The loaded value of each edited cell in its stored class, keyed as `cells`.
        originals: BTreeMap<usize, (String, SortValue)>,
    },
    /// The row is marked deleted.
    Delete {
        /// The row's identity at staging time.
        key: RowKey,
        /// The loaded columns the delete is guarded by: (column name, loaded value).
        expected: Vec<(String, SortValue)>,
    },
}

/// Staged row edits and the outcome marks of the last rejected save.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedEdits {
    rows: BTreeMap<u64, RowEdit>,
    marks: BTreeMap<u64, String>,
    /// Inserted rows in the order added; an absent cell is DEFAULT.
    new_rows: Vec<Cells>,
    /// Marks of inserted rows, keyed by insert index.
    new_marks: BTreeMap<usize, String>,
    /// Values a conflict reload read per loaded row; they replace the staged guard values.
    baseline: BTreeMap<u64, Vec<(String, SortValue)>>,
    stamp: Ignored<u64>,
    /// One id per inserted row, in `new_rows` order; it stays with its row as others go.
    new_ids: Ignored<Vec<u64>>,
}

/// Bookkeeping `==` ignores, so it never makes two edit sets unequal: the stamp and row ids.
#[derive(Debug, Clone, Copy, Default)]
struct Ignored<T>(T);

impl<T> PartialEq for Ignored<T> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<T> Eq for Ignored<T> {}

// One process-wide counter, so a stamp is unique across tabs and undo snapshots.
static NEXT_STAMP: AtomicU64 = AtomicU64::new(1);

impl StagedEdits {
    /// Moves on every mutating call; equal stamps mean equal edits. Ignored by `==`.
    pub fn stamp(&self) -> u64 {
        self.stamp.0
    }

    // Every mutating method calls this first, whether or not it changes anything.
    fn touch(&mut self) {
        self.stamp = Ignored(NEXT_STAMP.fetch_add(1, Ordering::Relaxed));
    }

    /// The number of staged changes: loaded rows plus inserted rows.
    pub fn len(&self) -> usize {
        self.rows.len() + self.new_rows.len()
    }

    /// True when nothing is staged.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.new_rows.is_empty()
    }

    /// True when a row of either kind carries an outcome mark.
    pub fn has_marks(&self) -> bool {
        !self.marks.is_empty() || !self.new_marks.is_empty()
    }

    /// The number of inserted rows.
    pub fn inserted(&self) -> usize {
        self.new_rows.len()
    }

    /// Inserted row `ix`'s id, unique in the process and kept while its index shifts.
    pub fn new_row_id(&self, ix: usize) -> Option<u64> {
        self.new_ids.0.get(ix).copied()
    }

    /// The current index of the inserted row with id `id`; None once it is gone.
    pub fn new_row_index(&self, id: u64) -> Option<usize> {
        self.new_ids.0.iter().position(|&i| i == id)
    }

    /// Appends an inserted row holding `(data column, column name, value)` cells; its index.
    /// A DEFAULT cell is dropped, since an absent cell is DEFAULT.
    pub fn add_row(&mut self, cells: Vec<(usize, String, EditValue)>) -> usize {
        self.touch();
        let cells = cells
            .into_iter()
            .filter(|(_, _, value)| *value != EditValue::Default)
            .map(|(col, name, value)| (col, (name, value)))
            .collect();
        self.new_rows.push(cells);
        self.new_ids
            .0
            .push(NEXT_STAMP.fetch_add(1, Ordering::Relaxed));
        self.new_rows.len() - 1
    }

    /// An inserted row's staged cell; None for an unset (DEFAULT) cell or no such row.
    pub fn new_cell(&self, ix: usize, col: usize) -> Option<&EditValue> {
        self.new_rows.get(ix)?.get(&col).map(|(_, v)| v)
    }

    /// Sets an inserted cell (DEFAULT removes it); false when there is no such row.
    pub fn stage_new(&mut self, ix: usize, col: usize, column: &str, value: EditValue) -> bool {
        self.touch();
        let Some(cells) = self.new_rows.get_mut(ix) else {
            return false;
        };
        if value == EditValue::Default {
            cells.remove(&col);
        } else {
            cells.insert(col, (column.to_owned(), value));
        }
        true
    }

    /// Removes inserted row `ix`; later rows and their marks move up. False when absent.
    pub fn remove_new(&mut self, ix: usize) -> bool {
        self.touch();
        if ix >= self.new_rows.len() {
            return false;
        }
        self.new_rows.remove(ix);
        if ix < self.new_ids.0.len() {
            self.new_ids.0.remove(ix);
        }
        self.new_marks = std::mem::take(&mut self.new_marks)
            .into_iter()
            .filter(|&(i, _)| i != ix)
            .map(|(i, mark)| (if i > ix { i - 1 } else { i }, mark))
            .collect();
        true
    }

    /// Drops loaded row `row`'s change and mark; false when it had none.
    pub fn revert_row(&mut self, row: u64) -> bool {
        self.touch();
        self.marks.remove(&row);
        self.rows.remove(&row).is_some()
    }

    /// Unstages one cell; drops the row edit and its mark once its last cell goes. False when
    /// not staged.
    pub fn revert_cell(&mut self, row: u64, col: usize) -> bool {
        self.touch();
        let Some(RowEdit::Update {
            cells, originals, ..
        }) = self.rows.get_mut(&row)
        else {
            return false;
        };
        if cells.remove(&col).is_none() {
            return false;
        }
        originals.remove(&col);
        if cells.is_empty() {
            self.revert_row(row);
        }
        true
    }

    /// The outcome mark of an inserted row from the last rejected save.
    pub fn new_mark(&self, ix: usize) -> Option<&str> {
        self.new_marks.get(&ix).map(String::as_str)
    }

    /// Stages `value` for cell `col` of `row`. False (nothing changes) on a deleted row.
    /// A value equal to the original as shown unstages the cell, and the row and its mark once
    /// its last cell goes.
    pub fn stage(
        &mut self,
        row: u64,
        key: RowKey,
        col: usize,
        column: &str,
        original: &SortValue,
        value: EditValue,
    ) -> bool {
        self.touch();
        if sort_cell(original).and_then(edit_value).as_ref() == Some(&value) {
            if let Some(RowEdit::Update {
                cells, originals, ..
            }) = self.rows.get_mut(&row)
            {
                cells.remove(&col);
                originals.remove(&col);
                if cells.is_empty() {
                    self.revert_row(row);
                }
            }
            return !self.is_deleted(row);
        }
        match self.rows.entry(row).or_insert_with(|| RowEdit::Update {
            key,
            cells: BTreeMap::new(),
            originals: BTreeMap::new(),
        }) {
            RowEdit::Update {
                cells, originals, ..
            } => {
                cells.insert(col, (column.to_owned(), value));
                originals.insert(col, (column.to_owned(), original.clone()));
                true
            }
            RowEdit::Delete { .. } => false,
        }
    }

    /// Marks `row` deleted, replacing any cell edits; `expected` holds the loaded columns
    /// the delete is guarded by.
    pub fn delete(&mut self, row: u64, key: RowKey, expected: Vec<(String, SortValue)>) {
        self.touch();
        self.rows.insert(row, RowEdit::Delete { key, expected });
    }

    /// Replaces row `row`'s guard values with what a reload read; kept until `clear`.
    pub fn rebaseline(&mut self, row: u64, values: Vec<(String, SortValue)>) {
        self.touch();
        self.baseline.insert(row, values);
    }

    /// The values a reload read for row `row`, if any.
    pub fn baseline(&self, row: u64) -> Option<&[(String, SortValue)]> {
        self.baseline.get(&row).map(Vec::as_slice)
    }

    // Each guarded (column, loaded value) of `row`, with the reload's value for that column
    // name in place of the staged one when a baseline holds it.
    fn guarded<'a>(
        &self,
        row: u64,
        loaded: impl Iterator<Item = &'a (String, SortValue)>,
    ) -> Vec<(String, SortValue)> {
        let baseline = self.baseline(row).unwrap_or_default();
        loaded
            .map(|(name, value)| {
                let value = baseline
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or(value, |(_, v)| v);
                (name.clone(), value.clone())
            })
            .collect()
    }

    /// The staged value of a cell, if any.
    pub fn cell(&self, row: u64, col: usize) -> Option<&EditValue> {
        match self.rows.get(&row)? {
            RowEdit::Update { cells, .. } => cells.get(&col).map(|(_, v)| v),
            RowEdit::Delete { .. } => None,
        }
    }

    /// The staged change of a row, if any.
    pub fn row(&self, row: u64) -> Option<&RowEdit> {
        self.rows.get(&row)
    }

    /// True when `row` is marked deleted.
    pub fn is_deleted(&self, row: u64) -> bool {
        matches!(self.rows.get(&row), Some(RowEdit::Delete { .. }))
    }

    /// The outcome mark of a row from the last rejected save.
    pub fn mark(&self, row: u64) -> Option<&str> {
        self.marks.get(&row).map(String::as_str)
    }

    /// One change per staged row and the rows: loaded rows in row order (SET and expected
    /// columns in column order), then inserts in the order added (values in column order).
    pub fn changes(&self) -> (Vec<Change>, Vec<GridRow>) {
        let loaded = self.rows.iter().map(|(&row, edit)| {
            let change = match edit {
                RowEdit::Update {
                    key,
                    cells,
                    originals,
                } => Change::Update {
                    key: key.clone(),
                    set: cells.values().cloned().collect(),
                    expected: self.guarded(row, originals.values()),
                },
                RowEdit::Delete { key, expected } => Change::Delete {
                    key: key.clone(),
                    expected: self.guarded(row, expected.iter()),
                },
            };
            (change, GridRow::Loaded(row))
        });
        let inserts = self.new_rows.iter().enumerate().map(|(ix, cells)| {
            let values = cells.values().cloned().collect();
            (Change::Insert { values }, GridRow::Inserted(ix))
        });
        loaded.chain(inserts).unzip()
    }

    /// Replaces every mark: `outcome_text` of outcome i marks `rows[i]`.
    pub fn set_outcomes(&mut self, rows: &[GridRow], outcomes: &[ChangeOutcome]) {
        self.touch();
        self.clear_marks();
        for (&row, outcome) in rows.iter().zip(outcomes) {
            let Some(text) = outcome_text(outcome) else {
                continue;
            };
            match row {
                GridRow::Loaded(row) => self.marks.insert(row, text),
                GridRow::Inserted(ix) => self.new_marks.insert(ix, text),
            };
        }
    }

    /// Drops every outcome mark.
    pub fn clear_marks(&mut self) {
        self.touch();
        self.marks.clear();
        self.new_marks.clear();
    }

    /// Drops every edit, inserted row, mark and baseline.
    pub fn clear(&mut self) {
        self.touch();
        self.rows.clear();
        self.new_rows.clear();
        self.new_ids.0.clear();
        self.baseline.clear();
        self.clear_marks();
    }
}

/// Snapshots of the staged set for undo and redo.
#[derive(Debug, Clone, Default)]
pub struct EditHistory {
    undo: Vec<StagedEdits>,
    redo: Vec<StagedEdits>,
}

impl EditHistory {
    /// Pushes the state before a change, forgets the redo steps, keeps the newest UNDO_DEPTH.
    pub fn record(&mut self, before: StagedEdits) {
        self.redo.clear();
        self.undo.push(before);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
    }

    /// Swaps `edits` with the last undo step, pushing the current one for redo.
    pub fn undo(&mut self, edits: &mut StagedEdits) -> bool {
        let Some(before) = self.undo.pop() else {
            return false;
        };
        self.redo.push(std::mem::replace(edits, before));
        true
    }

    /// Swaps `edits` with the last redo step, pushing the current one for undo.
    pub fn redo(&mut self, edits: &mut StagedEdits) -> bool {
        let Some(after) = self.redo.pop() else {
            return false;
        };
        self.undo.push(std::mem::replace(edits, after));
        true
    }

    /// True when there is a step to undo.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// True when there is a step to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Drops the outcome marks of every step, so a restored step never shows the marks of
    /// a save older than the last one.
    pub fn clear_marks(&mut self) {
        for step in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            step.clear_marks();
        }
    }

    /// Forgets every step.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}

/// The edit value of a loaded cell; None for a kind core adds later.
pub fn edit_value(cell: CellRef<'_>) -> Option<EditValue> {
    match cell {
        CellRef::Null => Some(EditValue::Null),
        CellRef::Text(s) => Some(EditValue::Text(s.to_owned())),
        CellRef::Bytes(b) => Some(EditValue::Bytes(b.to_vec())),
        _ => None,
    }
}

/// The cell an edit value stands for, the inverse of `edit_value`; None for DEFAULT.
pub fn cell_of(value: &EditValue) -> Option<CellRef<'_>> {
    match value {
        EditValue::Null => Some(CellRef::Null),
        EditValue::Text(s) => Some(CellRef::Text(s)),
        EditValue::Bytes(b) => Some(CellRef::Bytes(b)),
        EditValue::Default | _ => None,
    }
}

/// The cell a loaded value shows as, a Number as its Text; None for a kind core adds later.
pub fn sort_cell(value: &SortValue) -> Option<CellRef<'_>> {
    match value {
        SortValue::Null => Some(CellRef::Null),
        SortValue::Text(s) | SortValue::Number(s) => Some(CellRef::Text(s)),
        SortValue::Bytes(b) => Some(CellRef::Bytes(b)),
        _ => None,
    }
}

/// "Was: " and the loaded value as `record::original_text` writes it, capped at `ORIGINAL_CAP`.
pub fn was_text(original: CellRef<'_>) -> String {
    format!("Was: {}", original_text(original, ORIGINAL_CAP))
}

/// What a reload of a conflicting row found for one of its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fresh<'a> {
    /// The database's value now.
    Value(CellRef<'a>),
    /// No row has the key now.
    Gone,
}

/// "now in database: " and the value as `record::original_text` writes it, or "row deleted".
pub fn fresh_text(fresh: Fresh<'_>) -> String {
    match fresh {
        Fresh::Value(cell) => format!("now in database: {}", original_text(cell, ORIGINAL_CAP)),
        Fresh::Gone => "now in database: row deleted".into(),
    }
}

/// `was_text`, then " · " and `fresh_text` once a reload has found the row's current state.
pub fn was_fresh_text(original: CellRef<'_>, fresh: Option<Fresh<'_>>) -> String {
    match fresh {
        Some(fresh) => format!("{} \u{b7} {}", was_text(original), fresh_text(fresh)),
        None => was_text(original),
    }
}

/// The identity cells named in identity order, each `(name, cell, stored as a number)`, a
/// flagged cell keyed as a number; None when one is missing or unsupported.
pub fn row_key(identity: &[String], row: &[(&str, CellRef<'_>, bool)]) -> Option<RowKey> {
    identity
        .iter()
        .map(|name| {
            let (_, cell, number) = row.iter().find(|(n, _, _)| n == name)?;
            Some((name.clone(), key_part(*cell, *number)?))
        })
        .collect::<Option<Vec<_>>>()
        .map(RowKey::typed)
}

/// A loaded cell as a key part, a Number when `number`; None for a kind the editor does not know.
pub fn key_part(cell: CellRef<'_>, number: bool) -> Option<SortValue> {
    edit_value(cell)?;
    Some(SortValue::from_cell(cell, number))
}

/// The row mark for an outcome; None when the change went through or was not sent.
pub fn outcome_text(outcome: &ChangeOutcome) -> Option<String> {
    match outcome {
        ChangeOutcome::Conflict => Some("modified or deleted by someone else".to_owned()),
        ChangeOutcome::Ambiguous(n) => Some(format!("matched {n} rows")),
        ChangeOutcome::Failed(message) => Some(message.clone()),
        ChangeOutcome::Applied(_) | ChangeOutcome::NotAttempted | _ => None,
    }
}

/// The banner for a rejected batch: the first failure wins, then conflicts, then ambiguity.
pub fn rejection_text(outcomes: &[ChangeOutcome]) -> String {
    let count = |want: fn(&ChangeOutcome) -> bool| outcomes.iter().filter(|o| want(o)).count();
    let failed = outcomes.iter().find_map(|o| match o {
        ChangeOutcome::Failed(message) => Some(message.clone()),
        ChangeOutcome::Applied(_)
        | ChangeOutcome::Conflict
        | ChangeOutcome::Ambiguous(_)
        | ChangeOutcome::NotAttempted
        | _ => None,
    });
    let conflicts = count(|o| matches!(o, ChangeOutcome::Conflict));
    let reason = if let Some(message) = failed {
        message
    } else if conflicts > 0 {
        let (rows, verb) = if conflicts == 1 {
            ("row", "was")
        } else {
            ("rows", "were")
        };
        format!("{conflicts} {rows} {verb} modified by someone else")
    } else {
        let ambiguous = count(|o| matches!(o, ChangeOutcome::Ambiguous(_)));
        let changes = if ambiguous == 1 { "change" } else { "changes" };
        format!("{ambiguous} {changes} matched more than one row")
    };
    format!("Nothing was committed: {reason}")
}

/// The banner for a COMMIT that failed: a refusal by the database, an error that leaves the save in
/// doubt, or a lost connection whose outcome is unknown.
pub fn commit_error_text(error: &ApplyError) -> String {
    match error {
        // SQLITE_BUSY and its extended codes: a lock the commit's release could not reach.
        ApplyError::CommitFailed(ExecuteError::Database { code, .. })
            if matches!(code.as_str(), "5" | "261" | "517" | "773") =>
        {
            "Commit failed: another connection still holds the database file (a query or \
             transaction open in another tab, or another program). Nothing was committed."
                .to_owned()
        }
        ApplyError::CommitFailed(e) => {
            format!("Commit failed: {}. Nothing was committed.", said(e))
        }
        ApplyError::CommitUnknown(e) if !e.closes_session() => {
            // An error marked as unconfirmed tells the doubt itself.
            let unknown = match e.write_unconfirmed() {
                true => "",
                false => " Whether the changes were saved is unknown.",
            };
            format!(
                "Commit failed: {}.{unknown} Run the table query again to see what was saved.",
                said(e)
            )
        }
        ApplyError::ReadOnly
        | ApplyError::Connect(_)
        | ApplyError::Session(_)
        | ApplyError::CommitUnknown(_)
        | ApplyError::Rejected { .. }
        | _ => "The connection closed during COMMIT, so whether the changes were saved is \
              unknown. Run the table query again to check."
            .to_owned(),
    }
}

/// The database's own words when it refused, without its code; any other error's text.
fn said(e: &ExecuteError) -> String {
    if let ExecuteError::Database { message, .. }
    | ExecuteError::ReadOnlyViolation { message, .. } = e
    {
        return message.clone();
    }
    e.to_string()
}

/// Kept rows the band lists before it counts the rest.
pub const KEPT_SHOWN: usize = 20;

/// "id = 1 · status: shipped · no longer matches filter": the key, then each changed
/// column as `display_text` writes it with no type.
pub fn kept_label(key: &RowKey, changed: &[(String, EditValue)]) -> String {
    let mut parts = vec![key_text(key.values())];
    parts.extend(
        changed
            .iter()
            .map(|(column, value)| format!("{column}: {}", display_text(value, ""))),
    );
    parts.push("no longer matches filter".to_owned());
    parts.join(" \u{b7} ")
}

/// "and N more" for the kept rows past `KEPT_SHOWN`; None when the band shows them all.
pub fn kept_more(total: usize) -> Option<String> {
    (total > KEPT_SHOWN).then(|| format!("and {} more", total - KEPT_SHOWN))
}

/// "N pending change(s)", counting staged rows.
pub fn pending_label(n: usize) -> String {
    format!("{n} pending {}", if n == 1 { "change" } else { "changes" })
}

/// "Discard N pending change(s)?"
pub fn discard_title(n: usize) -> String {
    format!("Discard {}?", pending_label(n))
}

/// The question's title when only the text of `n` open fields would go.
pub fn discard_fields_title(n: usize) -> String {
    match n {
        1 => "Discard text in an open field?".to_owned(),
        n => format!("Discard text in {n} open fields?"),
    }
}

/// The question's title when only `n` value panel drafts would go.
pub fn discard_drafts_title(n: usize) -> String {
    match n {
        1 => "Discard an unapplied value panel draft?".to_owned(),
        n => format!("Discard {n} unapplied value panel drafts?"),
    }
}

/// The sentence naming the `n` unapplied value panel drafts that `verb` drops; None for none.
pub(crate) fn draft_detail(verb: &str, n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!("{verb} drops an unapplied value panel draft.")),
        n => Some(format!("{verb} drops {n} unapplied value panel drafts.")),
    }
}

/// The most of a column's name in a question.
const QUESTION_NAME_CHARS: usize = 40;

/// The sentence saying that `verb` drops the text of the open fields `names`: the first one's
/// name, cut when long, and how many more there are. None for none.
pub fn field_detail(verb: &str, names: &[&str]) -> Option<String> {
    let (first, rest) = names.split_first()?;
    let first = crate::ui::clip_name(first, QUESTION_NAME_CHARS);
    let more = match rest.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    Some(format!(
        "{verb} drops text in the open field \"{first}\"{more} that cannot be staged."
    ))
}

/// "`verb` drops it." or "drops them.": what the discard question says of `n` pending changes.
pub fn discard_drops(verb: &str, n: usize) -> String {
    format!("{verb} drops {}.", if n == 1 { "it" } else { "them" })
}

/// The notice after a commit: "Committed N change(s) to schema.table". `changes` counts
/// staged rows, as [`pending_label`] does, so the notice repeats the pill's number.
pub fn committed_text(changes: usize, rel: &RelationRef) -> String {
    let noun = if changes == 1 { "change" } else { "changes" };
    format!(
        "Committed {changes} {noun} to {}.{}",
        rel.schema(),
        rel.name()
    )
}

/// The apply prompt's title.
pub fn prompt_title(rel: &RelationRef) -> String {
    format!("Apply changes to {}.{}", rel.schema(), rel.name())
}

/// The apply prompt's detail line.
pub fn prompt_detail(affected: u64) -> String {
    let rows = if affected == 1 { "row" } else { "rows" };
    format!("Affects {affected} {rows}. Locks are held until you choose.")
}

/// The apply prompt's title suffix on a production connection, with its leading space.
pub fn on_production(connection: &str) -> String {
    format!(" on production '{connection}'")
}

/// The first `PREVIEW_LINES` statements of `sql` (one per line), then a count of the rest,
/// with built-in casts shown without their `pg_catalog.` schema. Only the shown text changes.
pub fn preview(sql: &str) -> String {
    let sql = unqualified_casts(sql);
    let lines: Vec<&str> = sql.lines().collect();
    if lines.len() <= PREVIEW_LINES {
        return sql;
    }
    let rest = lines.len() - PREVIEW_LINES;
    let noun = if rest == 1 { "statement" } else { "statements" };
    format!(
        "{}\n-- and {rest} more {noun}",
        lines[..PREVIEW_LINES].join("\n")
    )
}

/// Quoted built-in type names that mean the same type unquoted; `"char"` and `"bit"` do not.
const PLAIN_WHEN_UNQUOTED: [&str; 6] = [
    "varchar",
    "numeric",
    "timestamp",
    "time",
    "interval",
    "json",
];

// Walks `sql` outside its string literals and quoted names, dropping `pg_catalog.` after each
// `::`, and the quotes around a type name that reads the same without them.
fn unqualified_casts(sql: &str) -> String {
    const CAST: &str = "::pg_catalog.";
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        if c == '\'' || c == '"' {
            // A doubled quote stays inside; E'' text doubles both quotes and backslashes.
            let mut end = 1;
            loop {
                match rest[end..].find(c) {
                    Some(at) if rest[end + at + 1..].starts_with(c) => end += at + 2,
                    Some(at) => break end += at + 1,
                    None => break end = rest.len(),
                }
            }
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if let Some(after) = rest.strip_prefix(CAST) {
            out.push_str("::");
            rest = after;
            let plain = PLAIN_WHEN_UNQUOTED.iter().find(|name| {
                after
                    .strip_prefix('"')
                    .and_then(|a| a.strip_prefix(**name))
                    .is_some_and(|a| a.starts_with('"'))
            });
            if let Some(name) = plain {
                out.push_str(name);
                rest = &after[name.len() + 2..];
            }
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}
