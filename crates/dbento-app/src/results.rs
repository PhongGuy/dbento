//! A statement's result rows, kept as the batches core delivered them.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use dbento_core::{CellRef, ColumnInfo, DocumentRef, ResultBatch};

use crate::grid::{cell_display, is_numeric};
use crate::runner::StatementEnd;

mod row_filter;
use row_filter::{Awaited, Passed};
pub use row_filter::{ColumnField, FilterScan};

/// Rows past which auto-load pauses. Set where frame time and memory stay in budget at 500k
/// wide rows; see the load-on-scroll ceiling research note.
pub const AUTO_LOAD_ROWS: u64 = 500_000;

/// Which of a result's own auto-load limits holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnLimit {
    /// The result holds the auto-load row ceiling it carries, or more.
    Rows(u64),
    /// The result holds half its memory budget, or more.
    Memory,
}

/// The limit of its own that stops a result of `rows` rows and `heap` batch bytes from loading
/// by itself, given the row `auto_load_rows` ceiling and the result's memory `budget`; the
/// ceiling is checked first.
pub fn own_pause(rows: u64, heap: u64, auto_load_rows: u64, budget: u64) -> Option<OwnLimit> {
    if rows >= auto_load_rows {
        Some(OwnLimit::Rows(auto_load_rows))
    } else if heap.saturating_mul(2) >= budget {
        Some(OwnLimit::Memory)
    } else {
        None
    }
}

/// Process-wide sum of the heap bytes held by every result store charged to it, and the cap
/// that sum is held to. Clones share both.
#[derive(Clone)]
pub struct ResultLedger(Arc<LedgerState>);

struct LedgerState {
    held: AtomicU64,
    /// `NO_CAP` when off.
    cap: AtomicU64,
}

/// Stands for "no cap": a total no ledger can reach.
const NO_CAP: u64 = u64::MAX;

impl Default for ResultLedger {
    fn default() -> Self {
        ResultLedger(Arc::new(LedgerState {
            held: AtomicU64::new(0),
            cap: AtomicU64::new(NO_CAP),
        }))
    }
}

impl ResultLedger {
    /// A ledger holding nothing, with no cap.
    pub fn new() -> ResultLedger {
        ResultLedger::default()
    }

    /// The bytes charged now by every live store on this ledger.
    pub fn total(&self) -> u64 {
        self.0.held.load(AtomicOrdering::Relaxed)
    }

    /// Sets the cap for every clone of this ledger; None turns it off, the default.
    pub fn set_cap(&self, cap: Option<u64>) {
        self.0
            .cap
            .store(cap.unwrap_or(NO_CAP), AtomicOrdering::Relaxed);
    }

    /// The bytes every store together may hold; None when off.
    pub fn cap(&self) -> Option<u64> {
        Some(self.0.cap.load(AtomicOrdering::Relaxed)).filter(|&cap| cap != NO_CAP)
    }

    /// Whether the total has reached the cap; never without one.
    pub fn is_full(&self) -> bool {
        self.cap().is_some_and(|cap| self.total() >= cap)
    }

    // Relaxed suffices: neither value orders anything else, and a release saturates at zero so a
    // miscount can never wrap to a huge total.
    fn add(&self, bytes: u64) {
        self.0.held.fetch_add(bytes, AtomicOrdering::Relaxed);
    }

    fn release(&self, bytes: u64) {
        let _ = self
            .0
            .held
            .try_update(AtomicOrdering::Relaxed, AtomicOrdering::Relaxed, |t| {
                Some(t.saturating_sub(bytes))
            });
    }
}

/// One statement's columns and rows. Batches are kept exactly as they arrive, so nothing is
/// converted on receipt; a cell is located by binary search over the batch start rows. They
/// are shared, so a `snapshot` costs no row copies.
pub struct ResultStore {
    columns: Arc<[ColumnInfo]>,
    batches: Vec<Arc<ResultBatch>>,
    /// Which rows of each batch are shown, so growth at the top and a trimmed bottom never copy rows.
    windows: Vec<Window>,
    starts: Vec<u64>,
    rows: u64,
    heap_bytes: usize,
    sample_chars: Vec<usize>,
    end: Option<StatementEnd>,
    /// While locally sorted: the data column, descending, and the loaded row each shown row reads.
    local: Option<LocalSort>,
    /// The filter fields by column index, since names can repeat; blank ones may linger until
    /// the next scan is asked for.
    fields: BTreeMap<usize, ColumnField>,
    /// While filtered: which rows pass, and the loaded row each shown row reads.
    passed: Option<Passed>,
    awaited: Option<Awaited>,
    ledger: ResultLedger,
    /// What this store has charged to `ledger`; `settle` moves it to `heap_bytes()`.
    charged: usize,
    /// Once its rows were released: how many it had been sent, late ones included.
    released: Option<u64>,
}

/// A batch's shown rows: its first `len` in order, or its last `len` newest first when
/// `reversed`. Shrinking `len` hides shown rows from the bottom either way.
#[derive(Clone, Copy)]
struct Window {
    len: usize,
    reversed: bool,
}

impl Window {
    /// The batch row that shown row `r` of a batch holding `batch_len` rows reads.
    fn batch_row(self, batch_len: usize, r: usize) -> usize {
        if self.reversed { batch_len - 1 - r } else { r }
    }
}

#[derive(Clone)]
struct LocalSort {
    col: usize,
    descending: bool,
    /// Shared with the scan that filters it on another thread.
    order: Arc<Vec<u32>>,
}

impl LocalSort {
    /// The data column and whether it runs descending, which name the order.
    fn by(&self) -> (usize, bool) {
        (self.col, self.descending)
    }
}

impl ResultStore {
    /// An empty store for a result with `columns`, on a ledger of its own.
    pub fn new(columns: Arc<[ColumnInfo]>) -> Self {
        ResultStore::with_ledger(columns, &ResultLedger::new())
    }

    /// An empty store for a result with `columns` whose bytes are charged to `ledger`.
    pub fn with_ledger(columns: Arc<[ColumnInfo]>, ledger: &ResultLedger) -> Self {
        ResultStore {
            columns,
            batches: Vec::new(),
            windows: Vec::new(),
            starts: Vec::new(),
            rows: 0,
            heap_bytes: 0,
            sample_chars: Vec::new(),
            end: None,
            local: None,
            fields: BTreeMap::new(),
            passed: None,
            awaited: None,
            ledger: ledger.clone(),
            charged: 0,
            released: None,
        }
    }

    /// The total of the ledger this store is charged to.
    pub fn ledger_total(&self) -> u64 {
        self.ledger.total()
    }

    /// Moves the ledger by however much `heap_bytes()` changed since the last charge; every
    /// mutator that can change it ends here.
    fn settle(&mut self) {
        let now = self.heap_bytes();
        if now > self.charged {
            self.ledger.add((now - self.charged) as u64);
        } else {
            self.ledger.release((self.charged - now) as u64);
        }
        self.charged = now;
    }

    /// Appends `batch`; an empty batch is ignored so every kept batch owns at least one row, and
    /// after `release_rows` one is only counted. Under a column filter its rows stay hidden until
    /// a scan by `catch_up` has landed.
    pub fn push(&mut self, batch: ResultBatch) {
        if batch.is_empty() {
            return;
        }
        if let Some(sent) = &mut self.released {
            *sent += batch.len() as u64;
            return;
        }
        self.sample_first(&batch);
        let first = self.rows;
        self.starts.push(self.rows);
        self.rows += batch.len() as u64;
        self.heap_bytes += batch.heap_bytes();
        self.windows.push(Window {
            len: batch.len(),
            reversed: false,
        });
        self.batches.push(Arc::new(batch));
        // A sorted store merges the new rows into its order: they are sorted alone, then
        // interleaved in one pass, with earlier rows first on a tie.
        if let Some(mut local) = self.local.take() {
            let (col, descending) = (local.col, local.descending);
            let typed = self.typed_numeric(col);
            let mut fresh = self
                .sorted_keys(first..self.rows, col, descending)
                .into_iter()
                .peekable();
            let mut merged = Vec::with_capacity(local.order.len() + fresh.len());
            for &row in local.order.iter() {
                let key = self.key(row.into(), col, typed);
                while let Some((_, next)) =
                    fresh.next_if(|(k, _)| compare(k, &key, descending).is_lt())
                {
                    merged.push(next);
                }
                merged.push(row);
            }
            merged.extend(fresh.map(|(_, row)| row));
            local.order = Arc::new(merged);
            self.local = Some(local);
        }
        self.settle();
    }

    /// Puts `batch`, whose rows run oldest first, above every shown row, newest on top.
    /// Clears a local sort and the column filters. An empty batch is ignored.
    pub fn push_newest(&mut self, batch: ResultBatch) {
        if batch.is_empty() {
            return;
        }
        self.sample_first(&batch);
        self.local = None;
        self.clear_column_filters();
        self.rows += batch.len() as u64;
        self.heap_bytes += batch.heap_bytes();
        self.windows.insert(
            0,
            Window {
                len: batch.len(),
                reversed: true,
            },
        );
        self.batches.insert(0, Arc::new(batch));
        self.restart();
        self.settle();
    }

    /// Drops shown rows from the bottom until at most `max_rows` remain and the kept batch
    /// heap is at most `max_bytes`; the top batch is never dropped whole, so the heap may
    /// stay over `max_bytes` by that one batch. Returns the rows dropped; clears a local sort
    /// and the column filters when it drops any.
    pub fn trim_oldest(&mut self, max_rows: u64, max_bytes: usize) -> u64 {
        let before = self.rows;
        // Bytes go first, in whole batches, since a shrunk window keeps its batch's memory.
        while self.heap_bytes > max_bytes && self.batches.len() > 1 {
            self.drop_bottom();
        }
        // Then rows: a bottom batch that fits inside the excess goes whole, else it is cut.
        while self.rows > max_rows {
            let excess = self.rows - max_rows;
            let Some(last) = self.windows.last_mut() else {
                break;
            };
            if last.len as u64 <= excess && self.batches.len() > 1 {
                self.drop_bottom();
            } else {
                let cut = excess.min(last.len as u64);
                last.len -= cut as usize;
                self.rows -= cut;
                break;
            }
        }
        let dropped = before - self.rows;
        if dropped > 0 {
            self.local = None;
            self.clear_column_filters();
        }
        self.settle();
        dropped
    }

    /// Forgets the bottom batch and its shown rows.
    fn drop_bottom(&mut self) {
        if let (Some(batch), Some(window)) = (self.batches.pop(), self.windows.pop()) {
            self.starts.pop();
            self.rows -= window.len as u64;
            self.heap_bytes -= batch.heap_bytes();
        }
    }

    /// Recomputes every batch's first shown row from the windows.
    fn restart(&mut self) {
        let mut next = 0;
        self.starts = self
            .windows
            .iter()
            .map(|w| {
                let start = next;
                next += w.len as u64;
                start
            })
            .collect();
    }

    /// Samples column widths from `batch` when the store is empty: only the first batch is
    /// sampled, once, so column widths never cost a render scan.
    fn sample_first(&mut self, batch: &ResultBatch) {
        if !self.batches.is_empty() {
            return;
        }
        self.sample_chars = (0..batch.column_count())
            .map(|col| {
                (0..batch.len())
                    .map(|row| cell_display(batch.cell(row, col)).0.chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();
    }

    /// Reorders every reader of `cell` by data column `col`: numbers before other text, text
    /// before bytes, NULL last ascending; descending reverses it. Ties keep loaded order.
    pub fn sort_local(&mut self, col: usize, descending: bool) {
        let order = self
            .sorted_keys(0..self.rows, col, descending)
            .into_iter()
            .map(|(_, row)| row)
            .collect::<Vec<_>>();
        self.local = Some(LocalSort {
            col,
            descending,
            order: Arc::new(order),
        });
        self.rebuild_shown();
        self.settle();
    }

    /// Restores loaded order.
    pub fn clear_local_sort(&mut self) {
        self.local = None;
        self.rebuild_shown();
        self.settle();
    }

    /// (data column, descending) while sorted.
    pub fn local_sort(&self) -> Option<(usize, bool)> {
        self.local.as_ref().map(LocalSort::by)
    }

    /// Loaded rows `rows` with their keys in sort order; each key is computed once.
    fn sorted_keys(
        &self,
        rows: std::ops::Range<u64>,
        col: usize,
        descending: bool,
    ) -> Vec<(SortKey<'_>, u32)> {
        let typed = self.typed_numeric(col);
        let mut keyed: Vec<_> = rows
            .map(|row| (self.key(row, col, typed), row as u32))
            .collect();
        keyed.sort_by(|a, b| compare(&a.0, &b.0, descending));
        keyed
    }

    /// Whether column `col` is declared numeric, as `grid::is_numeric` judges its type.
    fn typed_numeric(&self, col: usize) -> bool {
        self.columns
            .get(col)
            .is_some_and(|c| is_numeric(c.type_name(), c.pg_type_oid()))
    }

    /// Loaded row `row`'s sort key in column `col`. A typed numeric column, or a cell the driver
    /// stored as a number, renders infinities and NaN as words that are still numbers.
    fn key(&self, row: u64, col: usize, typed: bool) -> SortKey<'_> {
        let located = self.locate(row, col);
        let number = typed || located.is_some_and(|(b, r)| b.is_number(r, col));
        sort_key(located.map(|(b, r)| b.cell(r, col)), number)
    }

    /// The result's columns.
    pub fn columns(&self) -> &[ColumnInfo] {
        &self.columns
    }

    /// The number of rows received so far.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The heap bytes owned by the kept batches, any local sort order and any column
    /// filter; 0 for a new store.
    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes
            + self
                .local
                .as_ref()
                .map_or(0, |l| l.order.capacity() * size_of::<u32>())
            + self.filter_bytes()
    }

    /// The widest `grid::cell_display` text of column `col` in the first non-empty batch, in
    /// chars; None before any row arrives. Computed once, in `push`, so reading it is O(1).
    pub fn sample_chars(&self, col: usize) -> Option<usize> {
        self.sample_chars.get(col).copied()
    }

    /// The widest `cell_display` text of column `col` over every loaded row, in chars.
    pub fn max_chars(&self, col: usize) -> usize {
        self.batches
            .iter()
            .zip(&self.windows)
            .filter(|(b, _)| col < b.column_count())
            .flat_map(|(b, w)| (0..w.len).map(move |r| b.cell(w.batch_row(b.len(), r), col)))
            .map(|cell| cell_display(cell).0.chars().count())
            .max()
            .unwrap_or(0)
    }

    /// The cell at shown row `row`, `col`, or `None` when either is out of range.
    pub fn cell(&self, row: u64, col: usize) -> Option<CellRef<'_>> {
        if col >= self.columns.len() {
            return None;
        }
        self.loaded_cell(self.loaded_row(row)?, col)
    }

    /// The stored document of shown row `row`, following a local sort and the column filters;
    /// None for SQL engines or past the shown rows.
    pub fn document(&self, row: u64) -> Option<DocumentRef<'_>> {
        let (ix, r) = self.batch_of(self.loaded_row(row)?)?;
        self.batches[ix].document(r)
    }

    /// Whether the cell at `row`, `col` was stored as a number, as `ResultBatch::is_number` says;
    /// false when either is out of range.
    pub fn is_number(&self, row: u64, col: usize) -> bool {
        self.loaded_row(row)
            .and_then(|row| self.locate(row, col))
            .is_some_and(|(batch, r)| batch.is_number(r, col))
    }

    /// The loaded row that shown row `row` reads under any column filter and local sort; None
    /// past the shown rows.
    pub(crate) fn loaded_row(&self, row: u64) -> Option<u64> {
        if row >= self.shown() {
            return None;
        }
        // The filter's order already follows the local sort.
        let order = match (&self.passed, &self.local) {
            (Some(passed), _) => &passed.order,
            (None, Some(local)) => &local.order,
            (None, None) => return Some(row),
        };
        order.get(row as usize).copied().map(u64::from)
    }

    /// The cell at loaded row `row`, ignoring any local sort and filter.
    fn loaded_cell(&self, row: u64, col: usize) -> Option<CellRef<'_>> {
        self.locate(row, col).map(|(batch, r)| batch.cell(r, col))
    }

    /// The batch holding loaded row `row` and the row's index in it, when it has column `col`.
    fn locate(&self, row: u64, col: usize) -> Option<(&ResultBatch, usize)> {
        if col >= self.columns.len() {
            return None;
        }
        let (ix, r) = self.batch_of(row)?;
        let batch: &ResultBatch = &self.batches[ix];
        (col < batch.column_count()).then_some((batch, r))
    }

    /// The index of the batch holding loaded row `row` and the batch row it reads.
    fn batch_of(&self, row: u64) -> Option<(usize, usize)> {
        if row >= self.rows {
            return None;
        }
        // The batch holding `row` is the last one starting at or before it.
        let ix = self.starts.partition_point(|&start| start <= row) - 1;
        let batch_len = self.batches[ix].len();
        Some((
            ix,
            self.windows[ix].batch_row(batch_len, (row - self.starts[ix]) as usize),
        ))
    }

    /// The rows loaded so far, in the current local order and under the column filters in
    /// force, as a store another thread may own; it shares the batches, and later pushes, sorts
    /// or filters leave it as it was. How the statement ended and the filters' texts are not
    /// carried over. It is charged to a fresh ledger of its own, so it never counts against the
    /// shared total.
    pub fn snapshot(&self) -> ResultStore {
        let mut copy = ResultStore {
            columns: Arc::clone(&self.columns),
            batches: self.batches.clone(),
            windows: self.windows.clone(),
            starts: self.starts.clone(),
            rows: self.rows,
            heap_bytes: self.heap_bytes,
            sample_chars: self.sample_chars.clone(),
            end: None,
            local: self.local.clone(),
            // A text can be ahead of the rows while a scan is on its way.
            fields: BTreeMap::new(),
            passed: self.passed.clone(),
            awaited: None,
            ledger: ResultLedger::new(),
            charged: 0,
            released: None,
        };
        copy.settle();
        copy
    }

    /// Drops every row, the local sort and the column filters for good, gives their bytes back
    /// to the ledger and keeps none of the rows still to come; the columns and the end stay.
    pub fn release_rows(&mut self) {
        self.released.get_or_insert(self.rows);
        self.batches = Vec::new();
        self.windows = Vec::new();
        self.starts = Vec::new();
        self.local = None;
        self.fields.clear();
        self.passed = None;
        self.awaited = None;
        self.rows = 0;
        self.heap_bytes = 0;
        self.settle();
    }

    /// Whether `release_rows` dropped this store's rows.
    pub fn released(&self) -> bool {
        self.released.is_some()
    }

    /// The rows loaded, or once they were released, the rows it had been sent.
    pub fn received(&self) -> u64 {
        self.released.unwrap_or(self.rows)
    }

    /// Records how the statement ended.
    pub fn finish(&mut self, end: StatementEnd) {
        self.end = Some(end);
    }

    /// Clears the end, so rows can be appended again.
    pub fn reopen(&mut self) {
        self.end = None;
    }

    /// How the statement ended, once it has.
    pub fn end(&self) -> Option<&StatementEnd> {
        self.end.as_ref()
    }
}

impl Drop for ResultStore {
    /// Releases whatever this store still has charged.
    fn drop(&mut self) {
        self.ledger.release(self.charged as u64);
    }
}

/// A cell's place in the local sort order; variants rank in declaration order.
#[derive(PartialEq, PartialOrd)]
enum SortKey<'a> {
    Number(f64),
    Text(&'a str),
    Bytes(&'a [u8]),
    Null,
}

/// `number` says the cell is known numeric, so its "inf" or "NaN" is a number too; otherwise only
/// text with a digit counts, since `f64::parse` also takes those words in any case.
fn sort_key(cell: Option<CellRef<'_>>, number: bool) -> SortKey<'_> {
    match cell {
        Some(CellRef::Text(t)) if number || t.bytes().any(|c| c.is_ascii_digit()) => {
            t.parse::<f64>().map_or(SortKey::Text(t), SortKey::Number)
        }
        Some(CellRef::Text(t)) => SortKey::Text(t),
        Some(CellRef::Bytes(b)) => SortKey::Bytes(b),
        _ => SortKey::Null,
    }
}

fn compare(a: &SortKey<'_>, b: &SortKey<'_>, descending: bool) -> Ordering {
    let ord = match (a, b) {
        (SortKey::Number(x), SortKey::Number(y)) => x.total_cmp(y),
        _ => a.partial_cmp(b).unwrap_or(Ordering::Equal),
    };
    if descending { ord.reverse() } else { ord }
}
