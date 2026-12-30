//! Column filters over a store's loaded rows: the texts, the scan that tests them on another
//! thread, and the rows that passed.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dbento_core::{CellTest, Engine, FilterTextError, ResultBatch, parse_column_filter};

use super::{ResultStore, Window};

/// The most rows and bytes that arrived during a scan and are still tested as it lands, on the
/// main thread; more are scanned again.
const IN_PLACE_ROWS: usize = 20_000;
const IN_PLACE_BYTES: usize = 2 << 20;

/// Words of 64 rows a scan tests between two looks at its stop flag: cells can be megabytes.
const WORDS_PER_LOOK: usize = 4;

/// Every filtering column's index and test, in column order; a row must pass them all.
type Tests = Arc<[(usize, CellTest)]>;

/// One bit per row of a batch, in the batch's own row positions: set when the row passes.
type Bits = Arc<[u64]>;

/// One column's filter text, what it reads as, and the filter the column has.
pub struct ColumnField {
    text: String,
    read: Result<Option<CellTest>, FilterTextError>,
    applied: Option<Applied>,
}

struct Applied {
    text: String,
    test: CellTest,
}

impl ColumnField {
    /// The text as typed.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Why the text filters nothing, when it does not read.
    pub fn error(&self) -> Option<FilterTextError> {
        self.read.as_ref().err().copied()
    }

    /// The text the column filters by, set when a scan is asked for; an error keeps the last
    /// good one.
    pub fn applied(&self) -> Option<&str> {
        self.applied.as_ref().map(|a| a.text.as_str())
    }
}

/// The filter the shown rows follow.
#[derive(Clone)]
pub(super) struct Passed {
    generation: u64,
    tests: Tests,
    /// One entry per batch of the store, in the same order.
    bits: Vec<Bits>,
    /// The loaded row each shown row reads.
    pub(super) order: Vec<u32>,
}

/// The scan the store waits for. Dropping it stops the scan, so replacing or clearing the
/// filter and dropping the store all do.
pub(super) struct Awaited {
    generation: u64,
    tests: Tests,
    stop: Arc<AtomicBool>,
}

impl Drop for Awaited {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A scan another thread may run; it shares the store's batches.
pub struct FilterScan {
    generation: u64,
    stop: Arc<AtomicBool>,
    tests: Tests,
    todo: Vec<Arc<ResultBatch>>,
    done: Vec<(Arc<ResultBatch>, Bits)>,
}

impl FilterScan {
    /// Tests every batch the scan holds; None once the store wants another answer or is gone.
    pub fn run(mut self) -> Option<FilterScan> {
        for batch in std::mem::take(&mut self.todo) {
            let mut bits = Vec::with_capacity(words(&batch));
            for word in 0..words(&batch) {
                if word % WORDS_PER_LOOK == 0 && self.stopped() {
                    return None;
                }
                bits.push(test_word(&batch, &self.tests, word));
            }
            self.done.push((batch, bits.into()));
        }
        (!self.stopped()).then_some(self)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// How many words hold one bit per row of `batch`.
fn words(batch: &ResultBatch) -> usize {
    batch.len().div_ceil(64)
}

/// The bits of rows `64 * word` and up; a column the batch does not have fails its test.
fn test_word(batch: &ResultBatch, tests: &[(usize, CellTest)], word: usize) -> u64 {
    let first = word * 64;
    let passes = |row| {
        tests.iter().all(|(col, test)| {
            *col < batch.column_count()
                && test.passes(batch.cell(row, *col), batch.is_number(row, *col))
        })
    };
    (first..batch.len().min(first + 64))
        .filter(|&row| passes(row))
        .fold(0, |bits, row| bits | 1 << (row - first))
}

fn test_batch(batch: &ResultBatch, tests: &[(usize, CellTest)]) -> Bits {
    (0..words(batch))
        .map(|word| test_word(batch, tests, word))
        .collect()
}

/// Appends the loaded row of every set bit that `window` shows, for a batch of `batch_len` rows
/// whose first shown row is `start`. Only words with a match are looked into.
fn append_passing(
    order: &mut Vec<u32>,
    bits: &[u64],
    batch_len: usize,
    start: u64,
    window: Window,
) {
    let from = order.len();
    for (ix, &word) in bits.iter().enumerate() {
        let mut left = word;
        while left != 0 {
            // The mapping between batch and shown rows is its own inverse.
            let row = window.batch_row(batch_len, ix * 64 + left.trailing_zeros() as usize);
            if row < window.len {
                order.push((start + row as u64) as u32);
            }
            left &= left - 1;
        }
    }
    if window.reversed {
        order[from..].reverse();
    }
}

/// The next scan's name. Unique over all stores, so no answer lands on another run's rows.
fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl ResultStore {
    /// The rows that pass the column filters; every loaded row without one.
    pub fn shown(&self) -> u64 {
        self.passed
            .as_ref()
            .map_or(self.rows, |p| p.order.len() as u64)
    }

    /// Whether the shown rows follow a filter.
    pub fn is_filtered(&self) -> bool {
        self.passed.is_some()
    }

    /// `is_filtered`, or a scan is on its way.
    pub fn holds_filter(&self) -> bool {
        self.is_filtered() || self.awaited.is_some()
    }

    /// Names the filter the shown rows follow; it changes whenever another takes over.
    pub fn filter_mark(&self) -> Option<u64> {
        self.passed.as_ref().map(|p| p.generation)
    }

    /// What column `col`'s field holds; None while it is blank.
    pub fn column_field(&self, col: usize) -> Option<&ColumnField> {
        self.fields.get(&col)
    }

    /// Every column that filters and its applied text, in column order.
    pub fn column_filters(&self) -> impl Iterator<Item = (usize, &str)> {
        self.fields
            .iter()
            .filter_map(|(&col, field)| Some((col, field.applied()?)))
    }

    /// Holds what is typed in column `col` and its error; no shown row changes. Ignored once the
    /// rows were released.
    pub fn set_column_text(&mut self, col: usize, text: &str, engine: Option<Engine>) {
        let Some(column) = self.columns.get(col).filter(|_| !self.released()) else {
            return;
        };
        let read = parse_column_filter(text).and_then(|test| {
            test.map(|test| CellTest::new(&test, column, engine))
                .transpose()
        });
        let applied = self.fields.remove(&col).and_then(|field| field.applied);
        let text = text.to_owned();
        self.fields.insert(
            col,
            ColumnField {
                text,
                read,
                applied,
            },
        );
    }

    /// Applies every text that reads and forgets the blank ones. None when the rows already
    /// follow, or a scan for the same is on its way.
    pub fn filter_scan(&mut self) -> Option<FilterScan> {
        self.fields
            .retain(|_, field| !matches!(field.read, Ok(None)));
        for field in self.fields.values_mut() {
            if let Ok(Some(test)) = &field.read {
                field.applied = Some(Applied {
                    text: field.text.clone(),
                    test: test.clone(),
                });
            }
        }
        let tests: Tests = self
            .fields
            .iter()
            .filter_map(|(&col, field)| Some((col, field.applied.as_ref()?.test.clone())))
            .collect();
        if tests.is_empty() {
            self.drop_filter();
            return None;
        }
        // Back at the filter shown now: a scan for another one is no longer wanted.
        if self.passed.as_ref().is_some_and(|p| p.tests == tests) {
            self.awaited = None;
            return None;
        }
        if self.awaited.as_ref().is_some_and(|a| a.tests == tests) {
            return None;
        }
        let generation = next_generation();
        let stop = Arc::new(AtomicBool::new(false));
        self.awaited = Some(Awaited {
            generation,
            tests: Arc::clone(&tests),
            stop: Arc::clone(&stop),
        });
        Some(FilterScan {
            generation,
            stop,
            tests,
            todo: self.batches.clone(),
            done: Vec::new(),
        })
    }

    /// Empties every field and shows every loaded row again; a scan on its way stops.
    pub fn clear_column_filters(&mut self) {
        self.fields.clear();
        self.drop_filter();
    }

    fn drop_filter(&mut self) {
        self.awaited = None;
        self.passed = None;
        self.settle();
    }

    /// Whether `scan` is the one this store waits for.
    pub fn awaits(&self, scan: &FilterScan) -> bool {
        self.awaited
            .as_ref()
            .is_some_and(|a| a.generation == scan.generation)
    }

    /// Shows the rows `scan` found; one the store does not await is dropped. Some: too much
    /// arrived meanwhile, run it again.
    pub fn land_filter(&mut self, mut scan: FilterScan) -> Option<FilterScan> {
        if !self.awaits(&scan) {
            return None;
        }
        // The scan keeps its batches alive, so an address names one batch only.
        let found: HashMap<_, _> = scan
            .done
            .iter()
            .map(|(batch, bits)| (Arc::as_ptr(batch), bits))
            .collect();
        let missing: Vec<_> = self
            .batches
            .iter()
            .filter(|batch| !found.contains_key(&Arc::as_ptr(batch)))
            .cloned()
            .collect();
        let rows: usize = missing.iter().map(|b| b.len()).sum();
        let bytes: usize = missing.iter().map(|b| b.heap_bytes()).sum();
        if rows > IN_PLACE_ROWS || bytes > IN_PLACE_BYTES {
            scan.todo = missing;
            return Some(scan);
        }
        let bits = self
            .batches
            .iter()
            .map(|batch| match found.get(&Arc::as_ptr(batch)) {
                Some(bits) => Arc::clone(bits),
                None => test_batch(batch, &scan.tests),
            })
            .collect();
        self.awaited = None;
        self.passed = Some(Passed {
            generation: scan.generation,
            tests: scan.tests,
            bits,
            order: Vec::new(),
        });
        self.rebuild_shown();
        self.settle();
        None
    }

    /// Reads the shown rows off the bits again, after the filter or the local sort changed.
    pub(super) fn rebuild_shown(&mut self) {
        let Some(mut passed) = self.passed.take() else {
            return;
        };
        let matches: u32 = passed
            .bits
            .iter()
            .flat_map(|b| b.iter())
            .map(|w| w.count_ones())
            .sum();
        let mut order = Vec::with_capacity(matches as usize);
        if let Some(local) = &self.local {
            order.extend(local.order.iter().copied().filter(|&row| {
                self.batch_of(row.into())
                    .is_some_and(|(ix, r)| passed.bits[ix][r / 64] >> (r % 64) & 1 == 1)
            }));
        } else {
            for (ix, bits) in passed.bits.iter().enumerate() {
                let (len, start) = (self.batches[ix].len(), self.starts[ix]);
                append_passing(&mut order, bits, len, start, self.windows[ix]);
            }
        }
        passed.order = order;
        self.passed = Some(passed);
    }

    /// Tests the batch just pushed by the filter in force and shows its passing rows.
    pub(super) fn filter_pushed(&mut self) {
        let (Some(passed), Some(batch)) = (&mut self.passed, self.batches.last()) else {
            return;
        };
        let bits = test_batch(batch, &passed.tests);
        // Without a local sort the new rows go last; with one they belong anywhere.
        if let (None, Some(&start), Some(&window)) =
            (&self.local, self.starts.last(), self.windows.last())
        {
            append_passing(&mut passed.order, &bits, batch.len(), start, window);
        }
        passed.bits.push(bits);
        if self.local.is_some() {
            self.rebuild_shown();
        }
    }

    /// The heap bytes of the filter in force: its shown order and its bits.
    pub(super) fn filter_bytes(&self) -> usize {
        self.passed.as_ref().map_or(0, |p| {
            let words: usize = p.bits.iter().map(|b| b.len()).sum();
            p.order.capacity() * size_of::<u32>() + words * size_of::<u64>()
        })
    }
}
