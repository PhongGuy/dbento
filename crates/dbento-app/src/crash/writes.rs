//! The writes of typed work now queued or running, which a crash waits for.

use std::sync::atomic::{AtomicUsize, Ordering};

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// One such write, from when its job is made until it has landed or will never run.
#[must_use]
#[derive(Debug)]
pub struct InFlight(());

impl InFlight {
    /// Counts one more.
    pub fn start() -> InFlight {
        IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        InFlight(())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many are queued or running.
pub fn in_flight() -> usize {
    IN_FLIGHT.load(Ordering::SeqCst)
}
