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

/// What a user reads when a statement is refused because its tree was never read.
pub(crate) const UNCHECKED: &str = "Dbento could not check this statement, so it was not run";

/// Why there is nothing to say about a statement's tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoTree {
    /// The parser rejects the text, so the server most likely will too.
    Unparsable,
    /// No worker could start, or it died or panicked. The text may hold anything.
    Unread,
}

/// Parses `sql` and returns what `read` makes of its tree. It is never retried on the caller's
/// stack, so a caller must treat `Unread` as a statement it knows nothing about.
pub(crate) fn with_pg_tree<T: Send + 'static>(
    sql: &str,
    read: fn(&pg_query::ParseResult) -> T,
) -> Result<T, NoTree> {
    #[cfg(test)]
    if tests::read_must_fail() {
        return Err(NoTree::Unread);
    }
    POOL.with_tree(sql, read)
}

type Job = Box<dyn FnOnce() + Send>;

/// Idle parse threads, the last used on top. libpg_query keeps a thread-local key for every
/// thread that ever parsed, so threads are reused and never retired; since callers block,
/// there are at most as many as callers at once. An idle worker keeps the stack pages its
/// deepest parse touched.
struct Pool {
    idle: Mutex<Vec<Sender<Job>>>,
    spawn: fn() -> Option<Sender<Job>>,
}

impl Pool {
    const fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            spawn: spawn_worker,
        }
    }

    fn with_tree<T: Send + 'static>(
        &self,
        sql: &str,
        read: fn(&pg_query::ParseResult) -> T,
    ) -> Result<T, NoTree> {
        let sql = sql.to_owned();
        self.run(move || {
            #[expect(clippy::disallowed_methods, reason = "this is the PG_STACK thread")]
            let parsed = pg_query::parse(&sql, pg_query::ParserOptions::DEFAULT)
                .map_err(|_| NoTree::Unparsable)?;
            Ok(read(&parsed))
        })
        .unwrap_or(Err(NoTree::Unread))
    }

    /// Runs `job` on an idle worker, or a new one, and waits for it. Everything the job owns is
    /// dropped on the worker before the reply. A worker that dies is not returned to the pool.
    fn run<T: Send + 'static>(&self, job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let idle = self.idle().pop();
        let worker = idle.or_else(self.spawn)?;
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
