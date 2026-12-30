//! Column filters over a store's loaded rows: the texts, the search a job tests them with on
//! another thread, and the rows that passed.

use std::sync::Arc;

use dbento_core::{CellTest, Engine, FilterTextError, ResultBatch, parse_column_filter};

use super::arrange::{Arrange, JobId, ROWS_PER_LOOK};
use super::{Loaded, LocalSort, ResultStore};

/// Words of 64 rows a search tests between two looks at its stop flag.
const WORDS_PER_LOOK: usize = ROWS_PER_LOOK / 64;

/// Rows of a sort's order a search goes through between two looks; it reads their bits, no cell.
const ORDER_PER_LOOK: usize = 4_096;

/// Every filtering column's index and test, in column order; a row must pass them all.
pub(super) type Tests = Arc<[(usize, CellTest)]>;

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
    /// One entry per batch searched so far, in the store's order; later batches wait for a job.
    /// Under a local sort every searched row is placed too.
    bits: Vec<Bits>,
    /// The loaded row each shown row reads.
    pub(super) order: Arc<Vec<u32>>,
}

impl Passed {
    /// The search that goes on where this filter stopped.
    pub(super) fn catch_up(&self) -> Search {
        Search {
            tests: Arc::clone(&self.tests),
            catches_up: true,
            bits: self.bits.clone(),
            order: Arc::clone(&self.order),
        }
    }
}

/// A filter's work in a job. Before the job ran it holds what the store had found, then what
/// all the job's rows give.
pub(super) struct Search {
    pub(super) tests: Tests,
    /// Whether it goes on where the filter in force stopped searching.
    catches_up: bool,
    /// The bits of the first batches; the search adds the others.
    bits: Vec<Bits>,
    /// The rows that pass, in the order they are shown in.
    order: Arc<Vec<u32>>,
}

impl Search {
    /// Tests every batch without bits and orders the rows that pass, as `sort` has them when there
    /// is one; None once `stopped` says so. `sort` must hold every loaded row.
    pub(super) fn run(
        &mut self,
        loaded: &Loaded,
        sort: Option<&LocalSort>,
        stopped: &mut impl FnMut() -> bool,
    ) -> Option<()> {
        let from = self.bits.len();
        for batch in &loaded.batches[from..] {
            let mut bits = Vec::with_capacity(words(batch));
            for word in 0..words(batch) {
                if word % WORDS_PER_LOOK == 0 && stopped() {
                    return None;
                }
                bits.push(test_word(batch, &self.tests, word));
            }
            self.bits.push(bits.into());
        }
        self.order = Arc::new(match sort {
            Some(sort) => {
                let mut order = Vec::with_capacity(count(&self.bits));
                for rows in sort.order.chunks(ORDER_PER_LOOK) {
                    if stopped() {
                        return None;
                    }
                    passing_sorted(&self.bits, loaded, rows, &mut order);
                }
                order
            }
            None => passing(&self.bits, loaded, from, &self.order),
        });
        Some(())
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

/// `before`, then the loaded rows that pass in the batches from `from` on, in loaded order. Only
/// words with a match are looked into.
fn passing(bits: &[Bits], loaded: &Loaded, from: usize, before: &[u32]) -> Vec<u32> {
    let mut order = Vec::with_capacity(before.len() + count(&bits[from..]));
    order.extend_from_slice(before);
    for (ix, bits) in bits.iter().enumerate().skip(from) {
        let (start, window) = (loaded.starts[ix], loaded.windows[ix]);
        let batch_len = loaded.batches[ix].len();
        let first = order.len();
        for (ix, &word) in bits.iter().enumerate() {
            let mut left = word;
            while left != 0 {
                // The mapping between batch and shown rows is its own inverse.
                let at = ix * 64 + left.trailing_zeros() as usize;
                let row = window.batch_row(batch_len, at);
                if row < window.len {
                    order.push((start + row as u64) as u32);
                }
                left &= left - 1;
            }
        }
        if window.reversed {
            order[first..].reverse();
        }
    }
    order
}

/// Adds the rows of `sorted` that pass to `order`, as they come. It may hold rows of batches
/// without bits, which no search has seen yet.
fn passing_sorted(bits: &[Bits], loaded: &Loaded, sorted: &[u32], order: &mut Vec<u32>) {
    let passes = |row: u32| {
        loaded.batch_of(row.into()).is_some_and(|(ix, at)| {
            (bits.get(ix)).is_some_and(|bits| bits[at / 64] >> (at % 64) & 1 == 1)
        })
    };
    order.extend(sorted.iter().copied().filter(|&row| passes(row)));
}

impl ResultStore {
    /// The rows that pass the column filters, without one those the local sort has placed, and
    /// every loaded row without either.
    pub fn shown(&self) -> u64 {
        self.shown_order()
            .map_or(self.loaded.rows, |order| order.len() as u64)
    }

    /// Whether the shown rows follow a filter.
    pub fn is_filtered(&self) -> bool {
        self.passed.is_some()
    }

    /// `is_filtered`, or a search is on its way.
    pub fn holds_filter(&self) -> bool {
        self.is_filtered() || self.awaited_tests().is_some()
    }

    fn awaited_tests(&self) -> Option<&Tests> {
        self.awaited.as_ref()?.tests.as_ref()
    }

    /// The loaded rows taken into the shown order, from the first on: those the filter in force
    /// has tested, without one those the local sort has placed. Rows that arrive later are not
    /// shown before a job has seen them.
    pub fn searched(&self) -> u64 {
        match (&self.passed, &self.local) {
            (Some(passed), _) => self.loaded.starts.get(passed.bits.len()).copied(),
            (None, Some(local)) => Some(local.placed()),
            (None, None) => None,
        }
        .unwrap_or(self.loaded.rows)
    }

    /// The loaded rows that arrived under a filter or a local sort and wait for a job; 0 without
    /// either.
    pub fn unsearched(&self) -> u64 {
        self.loaded.rows - self.searched()
    }

    /// The waiting rows a filter has not tested, which placing them would not show; 0 without one.
    pub fn untested(&self) -> u64 {
        self.passed.as_ref().map_or(0, |_| self.unsearched())
    }

    /// The waiting rows that show once the local sort has placed them; 0 under a filter, which
    /// has to test them first.
    pub fn unplaced(&self) -> u64 {
        self.unsearched() - self.untested()
    }

    /// Whether a search is on its way that will put another filter in force.
    pub fn awaits_other_filter(&self) -> bool {
        let shown = self.passed.as_ref().map(|p| &p.tests);
        self.awaited_tests()
            .is_some_and(|tests| shown != Some(tests))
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
        let Some(column) = self.loaded.columns.get(col).filter(|_| !self.released()) else {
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
    /// follow, or a search for the same is on its way; what `arrange` gives when only rows that
    /// arrived later are missing. Replaces a job that only sorts and does its work.
    pub fn filter_scan(&mut self) -> Option<Arrange> {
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
        if self.awaited_tests() == Some(&tests) {
            return None;
        }
        // Back at the filter shown now: a search for another one is no longer wanted.
        if self.passed.as_ref().is_some_and(|p| p.tests == tests) {
            self.awaited = None;
            return self.arrange();
        }
        Some(self.await_job(Some(Search {
            tests,
            catches_up: false,
            bits: Vec::new(),
            order: Arc::default(),
        })))
    }

    /// Empties every field and shows every placed row again. A job on its way stops, so rows that
    /// wait for the local sort need `arrange` anew.
    pub fn clear_column_filters(&mut self) {
        self.fields.clear();
        self.drop_filter();
    }

    fn drop_filter(&mut self) {
        self.awaited = None;
        self.passed = None;
        self.settle();
    }

    /// Puts what `search` found in force; a filter that only caught up keeps its mark.
    pub(super) fn pass(&mut self, search: Search, job: JobId) {
        let mark = match &self.passed {
            Some(passed) if search.catches_up => passed.generation,
            Some(_) | None => job.mark(),
        };
        self.passed = Some(Passed {
            generation: mark,
            tests: search.tests,
            bits: search.bits,
            order: search.order,
        });
    }

    /// Reads the shown rows off the bits again after the local sort changed; returns how many
    /// loaded rows that walked. The only such walk outside a job.
    pub(super) fn rebuild_shown(&mut self) -> u64 {
        let Some(mut passed) = self.passed.take() else {
            return 0;
        };
        passed.order = Arc::new(match &self.local {
            Some(local) => {
                let mut order = Vec::with_capacity(count(&passed.bits));
                passing_sorted(&passed.bits, &self.loaded, &local.order, &mut order);
                order
            }
            None => passing(&passed.bits, &self.loaded, 0, &[]),
        });
        self.passed = Some(passed);
        self.loaded.rows
    }

    /// The heap bytes of the filter in force: its shown order and its bits.
    pub(super) fn filter_bytes(&self) -> usize {
        self.passed.as_ref().map_or(0, |p| {
            let words: usize = p.bits.iter().map(|b| b.len()).sum();
            p.order.capacity() * size_of::<u32>() + words * size_of::<u64>()
        })
    }
}
