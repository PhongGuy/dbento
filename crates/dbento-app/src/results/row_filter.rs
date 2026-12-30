//! Column filters over a store's loaded rows: the texts, the scan that tests them on another
//! thread, and the rows that passed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dbento_core::{CellTest, Engine, FilterTextError, ResultBatch, parse_column_filter};

use super::{ResultStore, Window};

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
    /// One entry per batch searched so far, in the store's order; later batches wait for a scan.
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

/// Where a batch's rows are among the loaded ones.
#[derive(Clone, Copy)]
struct Place {
    /// The loaded row its first shown row is.
    start: u64,
    /// The rows it holds, shown or not.
    len: usize,
    window: Window,
}

/// A scan another thread may run; it shares the store's batches. It also puts the rows that pass
/// in the order they are shown in, so that landing walks none.
pub struct FilterScan {
    generation: u64,
    stop: Arc<AtomicBool>,
    tests: Tests,
    /// Whether it goes on where the filter in force stopped searching.
    catches_up: bool,
    todo: Vec<Arc<ResultBatch>>,
    /// The bits of every batch before `todo`, then those the scan adds.
    bits: Vec<Bits>,
    /// How many of `bits` the store had.
    from: usize,
    places: Vec<Place>,
    /// The local sort the scan follows, as `local_sort` names it, and its order.
    sort: Option<((usize, bool), Arc<Vec<u32>>)>,
    /// Every shown row under a sort; without one those of the new batches.
    order: Vec<u32>,
}

impl FilterScan {
    /// Tests every batch the scan holds and orders the rows that pass; None once the store wants
    /// another answer or is gone.
    pub fn run(self) -> Option<FilterScan> {
        self.run_watched(|| ())
    }

    /// `run` that calls `look` right before each look at the stop flag, which comes at least
    /// every 256 rows.
    pub fn run_watched(mut self, mut look: impl FnMut()) -> Option<FilterScan> {
        for batch in std::mem::take(&mut self.todo) {
            let mut bits = Vec::with_capacity(words(&batch));
            for word in 0..words(&batch) {
                if word % WORDS_PER_LOOK == 0 {
                    look();
                    if self.stopped() {
                        return None;
                    }
                }
                bits.push(test_word(&batch, &self.tests, word));
            }
            self.bits.push(bits.into());
        }
        self.order = match &self.sort {
            Some((_, sorted)) => passing_sorted(&self.bits, &self.places, sorted),
            None => passing(&self.bits, &self.places, self.from),
        };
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

/// How many rows the bits of `batches` let pass.
fn count(batches: &[Bits]) -> usize {
    let words = batches.iter().flat_map(|bits| bits.iter());
    words.map(|word| word.count_ones() as usize).sum()
}

/// The loaded rows that pass in the batches from `from` on, in loaded order. Only words with a
/// match are looked into.
fn passing(bits: &[Bits], places: &[Place], from: usize) -> Vec<u32> {
    let mut order = Vec::with_capacity(count(&bits[from..]));
    for (bits, place) in bits.iter().zip(places).skip(from) {
        let first = order.len();
        for (ix, &word) in bits.iter().enumerate() {
            let mut left = word;
            while left != 0 {
                // The mapping between batch and shown rows is its own inverse.
                let at = ix * 64 + left.trailing_zeros() as usize;
                let row = place.window.batch_row(place.len, at);
                if row < place.window.len {
                    order.push((place.start + row as u64) as u32);
                }
                left &= left - 1;
            }
        }
        if place.window.reversed {
            order[first..].reverse();
        }
    }
    order
}

/// The rows of `sorted` that pass, in its order. It may hold rows of batches without bits, which
/// no scan has seen yet.
fn passing_sorted(bits: &[Bits], places: &[Place], sorted: &[u32]) -> Vec<u32> {
    let passes = |row: u32| {
        // The batch holding `row` is the last one starting at or before it.
        let ix = places.partition_point(|p| p.start <= u64::from(row)) - 1;
        let place = places[ix];
        let at = (u64::from(row) - place.start) as usize;
        let at = place.window.batch_row(place.len, at);
        (bits.get(ix)).is_some_and(|bits| bits[at / 64] >> (at % 64) & 1 == 1)
    };
    let mut order = Vec::with_capacity(count(bits));
    order.extend(sorted.iter().copied().filter(|&row| passes(row)));
    order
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

    /// The loaded rows the filter in force has tested, from the first on; every loaded row
    /// without one. Rows that arrive later are not shown before a scan has seen them.
    pub fn searched(&self) -> u64 {
        let next = self.passed.as_ref().map(|p| p.bits.len());
        next.and_then(|ix| self.starts.get(ix).copied())
            .unwrap_or(self.rows)
    }

    /// The loaded rows that arrived under the filter and wait for a scan; 0 without one.
    pub fn unsearched(&self) -> u64 {
        self.rows - self.searched()
    }

    /// Whether a scan is on its way that will put another filter in force.
    pub fn awaits_other_filter(&self) -> bool {
        let shown = self.passed.as_ref().map(|p| &p.tests);
        (self.awaited.as_ref()).is_some_and(|a| shown != Some(&a.tests))
    }

    /// Names the filter the shown rows follow; it changes whenever another takes over, not when
    /// the same one has searched more rows.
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
    /// follow, or a scan for the same is on its way; what `catch_up` gives when only rows that
    /// arrived later are missing.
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
        if self.awaited.as_ref().is_some_and(|a| a.tests == tests) {
            return None;
        }
        // Back at the filter shown now: a scan for another one is no longer wanted.
        if self.passed.as_ref().is_some_and(|p| p.tests == tests) {
            self.awaited = None;
            return self.catch_up();
        }
        Some(self.await_scan(tests, 0, false))
    }

    /// The scan of the rows that arrived since the filter in force last searched. None without
    /// such rows or a filter, and while the store awaits another scan: one runs at a time.
    pub fn catch_up(&mut self) -> Option<FilterScan> {
        let passed = self.passed.as_ref().filter(|_| self.awaited.is_none())?;
        let (tests, from) = (Arc::clone(&passed.tests), passed.bits.len());
        (from < self.batches.len()).then(|| self.await_scan(tests, from, true))
    }

    /// Awaits a scan by `tests` of the batches from `from` on.
    fn await_scan(&mut self, tests: Tests, from: usize, catches_up: bool) -> FilterScan {
        let generation = next_generation();
        let stop = Arc::new(AtomicBool::new(false));
        self.awaited = Some(Awaited {
            generation,
            tests: Arc::clone(&tests),
            stop: Arc::clone(&stop),
        });
        FilterScan {
            generation,
            stop,
            tests,
            catches_up,
            todo: self.batches[from..].to_vec(),
            bits: match &self.passed {
                Some(passed) if catches_up => passed.bits.clone(),
                Some(_) | None => Vec::new(),
            },
            from,
            places: self.places(),
            sort: (self.local.as_ref()).map(|l| ((l.col, l.descending), Arc::clone(&l.order))),
            order: Vec::new(),
        }
    }

    fn places(&self) -> Vec<Place> {
        (self.batches.iter().zip(&self.starts).zip(&self.windows))
            .map(|((batch, &start), &window)| Place {
                start,
                len: batch.len(),
                window,
            })
            .collect()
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

    /// Shows the rows `scan` found; one the store does not await is dropped. Rows that arrived
    /// meanwhile wait for `catch_up`. Returns what `rebuild_shown` walked: 0 unless another local
    /// sort came during the scan. No other work is counted.
    pub fn land_filter(&mut self, scan: FilterScan) -> u64 {
        if !self.awaits(&scan) {
            return 0;
        }
        self.awaited = None;
        // While a filter holds, batches only join at the end, and one sorted in keeps the order
        // of the rows before it: the scan's bits and order still fit.
        let resorted = self.local_sort() != scan.sort.as_ref().map(|&(sort, _)| sort);
        let sorted = scan.sort.is_some();
        match &mut self.passed {
            Some(passed) if scan.catches_up => {
                passed.bits = scan.bits;
                if sorted {
                    passed.order = scan.order;
                } else {
                    passed.order.extend(scan.order);
                }
            }
            Some(_) | None => {
                self.passed = Some(Passed {
                    generation: scan.generation,
                    tests: scan.tests,
                    bits: scan.bits,
                    order: scan.order,
                });
            }
        }
        let walked = if resorted { self.rebuild_shown() } else { 0 };
        self.settle();
        walked
    }

    /// Reads the shown rows off the bits again after the local sort changed; returns how many
    /// loaded rows that walked. The only such walk outside a scan.
    pub(super) fn rebuild_shown(&mut self) -> u64 {
        let Some(mut passed) = self.passed.take() else {
            return 0;
        };
        let places = self.places();
        passed.order = match &self.local {
            Some(local) => passing_sorted(&passed.bits, &places, &local.order),
            None => passing(&passed.bits, &places, 0),
        };
        self.passed = Some(passed);
        self.rows
    }

    /// The heap bytes of the filter in force: its shown order and its bits.
    pub(super) fn filter_bytes(&self) -> usize {
        self.passed.as_ref().map_or(0, |p| {
            let words: usize = p.bits.iter().map(|b| b.len()).sum();
            p.order.capacity() * size_of::<u32>() + words * size_of::<u64>()
        })
    }
}
