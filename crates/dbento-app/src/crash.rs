//! What Dbento keeps of a crash, how a later start offers it, and what it does as one happens.

use std::sync::atomic::{AtomicBool, Ordering};

pub mod files;
pub mod hook;
pub mod notice;
#[cfg(feature = "crash-test")]
pub mod on_purpose;
pub mod writes;

// Kept outside the app's state, since a panic hook on any thread must be able to read it.
static ENABLED: AtomicBool = AtomicBool::new(true);

/// Says whether a crash may leave a report; the applied settings call this.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Whether a crash may leave a report; true until [`set_enabled`] says otherwise.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}
