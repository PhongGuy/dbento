//! When to hand freed result memory back to the OS: a pure, clock-injected debounce over falls
//! of the results ledger. The shell feeds it falls, polls it, and runs the trim it asks for.

use std::time::{Duration, Instant};

/// Freed bytes worth a trim: below this the allocator's free pages are not worth a call.
pub const TRIM_AT: u64 = 32 << 20;

/// Quiet time after the latest fall, so back-to-back closes share one trim.
pub const TRIM_QUIET: Duration = Duration::from_secs(1);

/// Accumulates ledger falls since the last trim and says when one is due; one trim at a time.
#[derive(Debug, Clone, Default)]
pub struct Trimmer {
    freed: u64,
    last_fall: Option<Instant>,
    in_flight: bool,
}

impl Trimmer {
    /// A trimmer with nothing freed.
    pub fn new() -> Trimmer {
        Trimmer::default()
    }

    /// The ledger fell by `bytes` at `now`; the quiet time restarts.
    pub fn on_ledger_fall(&mut self, bytes: u64, now: Instant) {
        self.freed = self.freed.saturating_add(bytes);
        self.last_fall = Some(now);
    }

    /// When the next trim is due, if one will be: enough freed, and none in flight.
    pub fn due(&self) -> Option<Instant> {
        if self.in_flight || self.freed < TRIM_AT {
            return None;
        }
        self.last_fall.map(|at| at + TRIM_QUIET)
    }

    /// True when the caller should trim now; the trim then counts as in flight until
    /// [`Trimmer::finished`], and the freed bytes start over.
    pub fn poll(&mut self, now: Instant) -> bool {
        if self.due().is_none_or(|due| now < due) {
            return false;
        }
        self.in_flight = true;
        self.freed = 0;
        self.last_fall = None;
        true
    }

    /// The trim [`Trimmer::poll`] asked for has finished.
    pub fn finished(&mut self) {
        self.in_flight = false;
    }

    /// No trim is in flight and none will come of what was freed so far.
    pub fn is_idle(&self) -> bool {
        !self.in_flight && self.due().is_none()
    }
}
