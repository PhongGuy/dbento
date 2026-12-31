//! Random steps over a store whose rows are sorted and filtered by jobs that answer late, or
//! never. After each step the rows shown must be those a store sorted in one go shows.
use crate::support;
use dbento_app::results::{Arrange, Arranged, JobId, ResultLedger, ResultStore};
use dbento_core::{CellRef, ColumnInfo, Engine, ResultBatch};
use std::sync::Arc;

/// Few values over many rows, so that ties cross every batch; the first column is declared
/// numeric, which makes its NaN a number.
const TABLE: &str = "CREATE TABLE t(v DOUBLE, w, d INTEGER); \
     WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 8192) \
     INSERT INTO t SELECT \
     CASE x * 7919 % 13 WHEN 0 THEN NULL WHEN 1 THEN 'NaN' WHEN 2 THEN 'inf' ELSE x * 31 % 7 END, \
     CASE x * 104729 % 11 WHEN 0 THEN NULL WHEN 1 THEN x'00ff' WHEN 2 THEN 5 WHEN 3 THEN 'NaN' \
     ELSE 'w' || (x * 17 % 5) END, x * 6151 % 3 FROM r";

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
}

/// What moved the loaded rows, to replay on a fresh store.
#[derive(Clone)]
enum Move {
    Push(ResultBatch),
    Newest(ResultBatch),
    Trim(u64),
}

type Sort = Option<(usize, bool)>;

/// What a job was asked for.
#[derive(Clone, Copy)]
struct Asked {
    id: JobId,
    sort: Sort,
    filter: Option<usize>,
    rows: u64,
}

struct Run {
    columns: Arc<[ColumnInfo]>,
    pool: Vec<ResultBatch>,
    ledger: ResultLedger,
    s: ResultStore,
    moves: Vec<Move>,
    sort: Sort,
    /// The loaded rows the sort must have placed.
    placed: u64,
    /// The digit the shown rows are filtered by.
    filter: Option<usize>,
    asked: Vec<(Asked, Arrange)>,
    done: Vec<(Asked, Arranged)>,
    /// Every loaded row in the order of a store sorted in one go, with its digit.
    oracle: Vec<(u64, usize)>,
}

impl Run {
    /// A batch of 1 to 1,024 rows, small ones more often.
    fn batch(&self, rng: &mut Rng) -> ResultBatch {
        let from = &self.pool[rng.below(self.pool.len())];
        let most = [8, 8, 100, from.len()][rng.below(4)];
        from.clone().skip(from.len() - 1 - rng.below(most))
    }

    fn replay(&mut self) {
        let mut fresh = ResultStore::new(Arc::clone(&self.columns));
        for step in self.moves.iter().cloned() {
            match step {
                Move::Push(b) => fresh.push(b),
                Move::Newest(b) => fresh.push_newest(b),
                Move::Trim(rows) => {
                    fresh.trim_oldest(rows, usize::MAX);
                }
            }
        }
        if let Some((col, descending)) = self.sort {
            fresh.sort_local(col, descending);
        }
        self.oracle = (0..fresh.rows())
            .map(|r| match fresh.cell(r, 2) {
                Some(CellRef::Text(d)) => (fresh.loaded_row(r).unwrap(), d.parse().unwrap()),
                other => panic!("row {r}: {other:?}"),
            })
            .collect();
    }

    /// The loaded rows shown, in order.
    fn shown(&self) -> Vec<u64> {
        (0..self.s.shown())
            .map(|r| self.s.loaded_row(r).unwrap())
            .collect()
    }

    fn check(&self, what: &str) {
        let s = &self.s;
        let searched = s.searched();
        let wanted: Vec<u64> = (self.oracle.iter())
            .filter(|&&(row, d)| row < searched && self.filter.is_none_or(|f| f == d))
            .map(|&(row, _)| row)
            .collect();
        assert!(self.shown() == wanted, "{what}: the shown rows");
        assert_eq!(s.rows(), self.oracle.len() as u64, "{what}");
        assert_eq!(s.local_sort(), self.sort, "{what}");
        assert_eq!(s.is_filtered(), self.filter.is_some(), "{what}");
        // Without its filter a copy shows every row the sort has placed.
        let mut bare = s.snapshot();
        bare.clear_column_filters();
        let placed = self.sort.map_or(s.rows(), |_| self.placed);
        assert_eq!(bare.shown(), placed, "{what}: a placed row stays placed");
        assert!(searched <= placed, "{what}: searched but not placed");
        // A job that only sorts is no filter.
        let mut jobs = (self.asked.iter().map(|a| a.0)).chain(self.done.iter().map(|d| d.0));
        let job = jobs.find(|j| s.awaits(j.id)).and_then(|j| j.filter);
        assert_eq!(s.holds_filter(), self.filter.or(job).is_some(), "{what}");
        let other = job.is_some() && job != self.filter;
        assert_eq!(s.awaits_other_filter(), other, "{what}");
        for row in (0..s.shown()).step_by(s.shown() as usize / 100 + 1) {
            let loaded = s.loaded_row(row).unwrap();
            assert_eq!(s.shown_row(loaded), Some(row), "{what}: found again");
        }
        if searched < s.rows() {
            assert_eq!(s.shown_row(searched), None, "{what}: it waits");
        }
        assert_eq!(self.ledger.total(), s.heap_bytes() as u64, "{what}");
    }

    fn ask(&mut self, job: Option<Arrange>, filter: Option<usize>) {
        if let Some(job) = job {
            let asked = Asked {
                id: job.id(),
                sort: self.sort,
                filter,
                rows: self.s.rows(),
            };
            self.asked.push((asked, job));
        }
    }

    fn run_job(&mut self, ix: usize) {
        let (asked, job) = self.asked.swap_remove(ix);
        let found = job.run();
        assert_eq!(
            found.is_some(),
            self.s.awaits(asked.id),
            "only a stale one stops"
        );
        self.done.extend(found.map(|found| (asked, found)));
    }

    fn land(&mut self, ix: usize, what: &str) {
        let (asked, found) = self.done.swap_remove(ix);
        let wanted = self.s.awaits(asked.id);
        let before = self.shown();
        let walked = self.s.land(found);
        let resorted = wanted && asked.filter.is_some() && asked.sort != self.sort;
        let whole = if resorted { self.s.rows() } else { 0 };
        assert_eq!(walked, whole, "{what}: rows walked");
        if !wanted {
            assert!(self.shown() == before, "{what}: a stale answer");
            return;
        }
        if asked.filter == self.filter {
            let mut after = self.shown().into_iter();
            assert!(
                before.iter().all(|row| after.any(|r| r == *row)),
                "{what}: shown rows keep their order"
            );
        }
        self.filter = asked.filter;
        if asked.filter.is_some() {
            let searched = self.s.searched();
            assert_eq!(searched, asked.rows, "{what}: it searched all it saw");
        }
        if asked.sort == self.sort {
            self.placed = self.placed.max(asked.rows);
        }
    }

    fn step(&mut self, rng: &mut Rng, what: &str) {
        match rng.below(26) {
            0..6 => {
                let batch = self.batch(rng);
                self.moves.push(Move::Push(batch.clone()));
                self.s.push(batch);
                self.replay();
            }
            6..10 => {
                let job = self.s.arrange();
                self.ask(job, self.filter);
            }
            10..14 if !self.asked.is_empty() => {
                let ix = rng.below(self.asked.len());
                self.run_job(ix);
            }
            14..18 if !self.done.is_empty() => {
                let ix = rng.below(self.done.len());
                self.land(ix, what);
            }
            18..21 => {
                // Often the same again, which places rows a job on its way has not seen.
                let again = self.sort.filter(|_| rng.below(2) == 0);
                let (col, descending) = again.unwrap_or((rng.below(2), rng.below(2) == 0));
                self.s.sort_local(col, descending);
                (self.sort, self.placed) = (Some((col, descending)), self.s.rows());
                self.replay();
            }
            21 => {
                self.s.clear_local_sort();
                self.sort = None;
                self.replay();
            }
            22 | 23 => {
                let digit = rng.below(3);
                let text = format!("={digit}");
                self.s.set_column_text(2, &text, Some(Engine::Sqlite));
                let job = self.s.filter_scan();
                self.ask(job, Some(digit));
            }
            24 => {
                self.s.clear_column_filters();
                self.filter = None;
            }
            25 => {
                let rows = self.s.rows();
                if rng.below(2) == 0 {
                    let batch = self.batch(rng);
                    self.moves.push(Move::Newest(batch.clone()));
                    self.s.push_newest(batch);
                } else {
                    let keep = rows - rng.below(rows as usize / 3 + 1) as u64;
                    self.moves.push(Move::Trim(keep));
                    if self.s.trim_oldest(keep, usize::MAX) == 0 {
                        return;
                    }
                }
                (self.sort, self.filter) = (None, None);
                self.replay();
            }
            _ => {}
        }
    }

    /// Lets every job finish, and those they leave to do.
    fn rest(&mut self, what: &str) {
        loop {
            while !self.asked.is_empty() {
                self.run_job(0);
            }
            while !self.done.is_empty() {
                self.land(0, what);
                self.check(what);
            }
            let job = self.s.arrange();
            if job.is_none() {
                break;
            }
            self.ask(job, self.filter);
        }
        assert_eq!(self.s.unsearched(), 0, "{what}: no row waits");
    }
}

#[test]
fn any_mix_of_steps_shows_what_one_sort_would() {
    let (columns, pool) = support::batches_of(TABLE, "SELECT v, w, d FROM t");
    assert_eq!(pool.len(), 8);
    for seed in 1..=60 {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed));
        let ledger = ResultLedger::new();
        let mut run = Run {
            columns: Arc::clone(&columns),
            pool: pool.clone(),
            s: ResultStore::with_ledger(Arc::clone(&columns), &ledger),
            ledger,
            moves: Vec::new(),
            sort: None,
            placed: 0,
            filter: None,
            asked: Vec::new(),
            done: Vec::new(),
            oracle: Vec::new(),
        };
        for step in 0..80 {
            let what = format!("seed {seed}, step {step}");
            run.step(&mut rng, &what);
            run.check(&what);
        }
        run.rest(&format!("seed {seed}, at rest"));
        run.check(&format!("seed {seed}, at rest"));
        // One more arrival leaves a job on its way over the release.
        run.s.push(pool[0].clone());
        let job = run.s.arrange();
        run.s.release_rows();
        assert!(job.is_none_or(|job| job.run().is_none()), "seed {seed}");
        assert_eq!((run.s.shown(), run.s.unsearched()), (0, 0));
        assert_eq!(run.ledger.total(), 0, "seed {seed}");
    }
}
