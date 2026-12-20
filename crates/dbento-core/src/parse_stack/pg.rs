//! Reads Postgres parse trees on reused threads whose stack fits the deepest tree libpg_query
//! hands over, so nested SQL is read like flat SQL and can never overflow a caller's stack.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Mutex, MutexGuard, PoisonError,
        mpsc::{Sender, channel},
    },
    thread,
};

/// Room for the 10,000 message levels libpg_query hands over at most, at the cost of decoding
/// one level in each build. Only the pages a parse touches take memory.
const PG_STACK: usize = if cfg!(debug_assertions) {
    256 << 20
} else {
    64 << 20
};

static POOL: Pool = Pool::new();

/// Parses `sql` and returns what `read` makes of its tree. None when the text does not parse,
/// a worker cannot start, or `read` panics; it is never retried on the caller's stack.
pub(crate) fn with_pg_tree<T: Send + 'static>(
    sql: &str,
    read: fn(&pg_query::ParseResult) -> T,
) -> Option<T> {
    POOL.with_tree(sql, read)
}

type Job = Box<dyn FnOnce() + Send>;

/// Idle parse threads, the last used on top. libpg_query keeps a thread-local key for every
/// thread that ever parsed, so threads are reused and never retired; since callers block,
/// there are at most as many as callers at once.
struct Pool {
    idle: Mutex<Vec<Sender<Job>>>,
}

impl Pool {
    const fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
        }
    }

    fn with_tree<T: Send + 'static>(
        &self,
        sql: &str,
        read: fn(&pg_query::ParseResult) -> T,
    ) -> Option<T> {
        let sql = sql.to_owned();
        self.run(move || {
            #[expect(clippy::disallowed_methods, reason = "this is the PG_STACK thread")]
            let parsed = pg_query::parse(&sql, pg_query::ParserOptions::DEFAULT).ok()?;
            Some(read(&parsed))
        })
        .flatten()
    }

    /// Runs `job` on an idle worker, or a new one, and waits for it. Everything the job owns is
    /// dropped on the worker before the reply. A worker that dies is not returned to the pool.
    fn run<T: Send + 'static>(&self, job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let idle = self.idle().pop();
        let worker = idle.or_else(spawn_worker)?;
        let (reply, result) = channel();
        let job = move || {
            let done = catch_unwind(AssertUnwindSafe(job)).ok();
            // The caller is always waiting, so the send cannot fail.
            let _ = reply.send(done);
        };
        worker.send(Box::new(job)).ok()?;
        let done = result.recv().ok()?;
        self.idle().push(worker);
        done
    }

    fn idle(&self) -> MutexGuard<'_, Vec<Sender<Job>>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A thread that runs jobs until its sender is dropped; None when the system refuses one.
fn spawn_worker() -> Option<Sender<Job>> {
    let (worker, jobs) = channel::<Job>();
    thread::Builder::new()
        .name("dbento-pg-parse".into())
        .stack_size(PG_STACK)
        .spawn(move || {
            for job in jobs {
                job();
            }
        })
        .ok()?;
    Some(worker)
}

#[cfg(test)]
pub(super) mod tests;
