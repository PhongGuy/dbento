//! The job that puts rows which arrived into the shown order on another thread: it sorts them into
//! the local sort's order, tests them against the column filters, and orders the rows that pass.

use std::cmp::Ordering as Order;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::row_filter::{Search, Tests};
use super::{Loaded, LocalSort, ResultStore, compare};

/// Rows a job reads between two looks at its stop flag: cells can be megabytes.
pub(super) const ROWS_PER_LOOK: usize = 256;

/// Names one job. Unique over all stores, so no answer lands on another run's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobId(u64);

impl JobId {
    fn next() -> JobId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        JobId(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The number a filter this job puts in force is known by.
    pub(super) fn mark(self) -> u64 {
        self.0
    }
}

/// The job the store waits for. Dropping it stops the job, so replacing or clearing the filter,
/// sorting anew and dropping the store all do.
pub(super) struct Awaited {
    id: JobId,
    /// The filter it tests; None when it only sorts.
    pub(super) tests: Option<Tests>,
    stop: Arc<AtomicBool>,
}

impl Drop for Awaited {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A job another thread may run; it shares the store's batches.
pub struct Arrange {
    id: JobId,
    stop: Arc<AtomicBool>,
    loaded: Loaded,
    /// The local sort to follow; its order covers the first loaded rows only.
    sort: Option<LocalSort>,
    search: Option<Search>,
}

/// What an [`Arrange`] found, complete, so that landing it walks no row.
pub struct Arranged {
    pub(super) id: JobId,
    pub(super) sort: Option<LocalSort>,
    pub(super) search: Option<Search>,
}

impl Arrange {
    /// The job's name, which its answer keeps.
    pub fn id(&self) -> JobId {
        self.id
    }

    /// Orders every row the job holds; None once the store wants another answer or is gone.
    pub fn run(self) -> Option<Arranged> {
        self.run_watched(|| ())
    }

    /// `run` that calls `look` right before each look at the stop flag, which comes at least
    /// every 256 rows whose cells it reads.
    pub fn run_watched(mut self, mut look: impl FnMut()) -> Option<Arranged> {
        let stop = &self.stop;
        let mut stopped = || {
            look();
            stop.load(Ordering::Relaxed)
        };
        if let Some(sort) = self.sort.as_mut().filter(|s| s.placed() < self.loaded.rows) {
            sort.order = Arc::new(self.loaded.place(sort, &mut stopped)?);
        }
        if let Some(search) = &mut self.search {
            search.run(&self.loaded, self.sort.as_ref(), &mut stopped)?;
        }
        (!self.stop.load(Ordering::Relaxed)).then_some(Arranged {
            id: self.id,
            sort: self.sort,
            search: self.search,
        })
    }
}

impl Arranged {
    /// The name of the job that found this.
    pub fn id(&self) -> JobId {
        self.id
    }
}

impl LocalSort {
    /// How many loaded rows the order holds, from the first on.
    pub(super) fn placed(&self) -> u64 {
        self.order.len() as u64
    }
}

impl Loaded {
    /// The order of `sort` grown to every loaded row, earlier rows first on a tie; None once
    /// `stopped` says so. Only the new rows are walked: each finds its place by search.
    pub(super) fn place(
        &self,
        sort: &LocalSort,
        stopped: &mut impl FnMut() -> bool,
    ) -> Option<Vec<u32>> {
        let (old, col, descending) = (&sort.order[..], sort.col, sort.descending);
        let typed = self.typed_numeric(col);
        let mut fresh = Vec::with_capacity((self.rows - sort.placed()) as usize);
        for row in sort.placed()..self.rows {
            if fresh.len() % ROWS_PER_LOOK == 0 && stopped() {
                return None;
            }
            fresh.push((self.key(row, col, typed), row as u32));
        }
        fresh.sort_by(|a, b| compare(&a.0, &b.0, descending));
        let mut order = Vec::with_capacity(old.len() + fresh.len());
        let mut at = 0;
        for (ix, (key, row)) in fresh.iter().enumerate() {
            if ix % ROWS_PER_LOOK == 0 && stopped() {
                return None;
            }
            // The old rows it goes below: those that sort before it, and those it ties with.
            let below = |&old: &u32| {
                compare(&self.key(old.into(), col, typed), key, descending) != Order::Greater
            };
            let next = at + gallop(&old[at..], below);
            order.extend_from_slice(&old[at..next]);
            order.push(*row);
            at = next;
        }
        order.extend_from_slice(&old[at..]);
        Some(order)
    }
}

/// `partition_point` that looks near the start first, so a short run costs few looks.
fn gallop<T>(items: &[T], holds: impl Fn(&T) -> bool) -> usize {
    let mut end = 1;
    while end <= items.len() && holds(&items[end - 1]) {
        end *= 2;
    }
    let from = end / 2;
    from + items[from..items.len().min(end)].partition_point(holds)
}

impl ResultStore {
    /// The job that puts the rows which arrived since the last one in their place, under the sort
    /// and the filter in force. None when every row has its place, and while the store awaits
    /// another job: one runs at a time.
    pub fn arrange(&mut self) -> Option<Arrange> {
        if self.awaited.is_some() || self.unsearched() == 0 {
            return None;
        }
        let search = self.passed.as_ref().map(|passed| passed.catch_up());
        Some(self.await_job(search))
    }

    /// Awaits a job that sorts in every waiting row and does `search`.
    pub(super) fn await_job(&mut self, search: Option<Search>) -> Arrange {
        let (id, stop) = (JobId::next(), Arc::new(AtomicBool::new(false)));
        self.awaited = Some(Awaited {
            id,
            tests: search.as_ref().map(|s| Arc::clone(&s.tests)),
            stop: Arc::clone(&stop),
        });
        Arrange {
            id,
            stop,
            loaded: self.loaded.clone(),
            sort: self.local.clone(),
            search,
        }
    }

    /// Whether `job` is the one this store waits for.
    pub fn awaits(&self, job: JobId) -> bool {
        self.awaited.as_ref().is_some_and(|a| a.id == job)
    }

    /// Shows the rows as `found` puts them; an answer the store does not await is dropped. Rows
    /// that arrived meanwhile wait for the next `arrange`. Returns how many loaded rows it walked:
    /// 0 unless another local sort came during the job.
    pub fn land(&mut self, found: Arranged) -> u64 {
        if !self.awaits(found.id) {
            return 0;
        }
        self.awaited = None;
        // Batches only join at the end while a job is awaited, so its rows are still the first.
        let resorted = self.local_sort() != found.sort.as_ref().map(LocalSort::by);
        if !resorted
            && let (Some(local), Some(sort)) = (&mut self.local, found.sort)
            && sort.placed() > local.placed()
        {
            // A sort asked for during the job may have placed more rows than it saw.
            *local = sort;
        }
        let mut walked = 0;
        if let Some(search) = found.search {
            self.pass(search, found.id);
            if resorted {
                walked = self.rebuild_shown();
            }
        }
        self.settle();
        walked
    }

    /// Puts every loaded row into the local sort's order now, on this thread; for a snapshot read
    /// away from the window. Rows a filter has not tested stay hidden.
    pub fn place_waiting(&mut self) {
        let rows = self.loaded.rows;
        if let Some(local) = self.local.as_mut().filter(|l| l.placed() < rows)
            && let Some(order) = self.loaded.place(local, &mut || false)
        {
            local.order = Arc::new(order);
            self.settle();
        }
    }

    /// The shown row that reads loaded row `loaded`, the inverse of [`Self::loaded_row`]; None
    /// while that row is hidden or waits. Found by search, so it walks no row.
    pub fn shown_row(&self, loaded: u64) -> Option<u64> {
        if loaded >= self.loaded.rows {
            return None;
        }
        let Some(order) = self.shown_order() else {
            return Some(loaded);
        };
        let found = match &self.local {
            Some(local) => {
                let typed = self.loaded.typed_numeric(local.col);
                let key = |row| self.loaded.key(row, local.col, typed);
                let wanted = key(loaded);
                order.binary_search_by(|&row| {
                    // Ties keep loaded order whichever way the sort runs.
                    compare(&key(row.into()), &wanted, local.descending)
                        .then(u64::from(row).cmp(&loaded))
                })
            }
            None => order.binary_search_by_key(&loaded, |&row| row.into()),
        };
        found.ok().map(|row| row as u64)
    }
}
