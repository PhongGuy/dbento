//! How the app ends: live ProxyCommands are stopped when a panic is about to take the
//! process down, so no stalled tunnel outlives the app.

/// Installs a panic hook that chains the previous one (which runs first) and, for a fatal
/// panic only, stops ProxyCommands on a helper thread, waiting for it at most 2 s. The
/// calling thread is recorded as the main thread. A no-op off Unix.
pub fn stop_proxies_on_fatal_panic() {
    #[cfg(unix)]
    unix::install();
}

#[cfg(unix)]
mod unix {
    use std::panic::PanicHookInfo;
    use std::sync::OnceLock;
    use std::sync::mpsc;
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    /// The thread whose panic ends the app; the first install wins.
    static MAIN: OnceLock<ThreadId> = OnceLock::new();

    /// The text Rust panics with before it aborts out of a function that cannot unwind.
    const CANNOT_UNWIND: &str = "panic in a function that cannot unwind";

    /// How long a fatal panic waits for the stop before letting the process go.
    const STOP_WAIT: Duration = Duration::from_secs(2);

    pub(super) fn install() {
        MAIN.get_or_init(|| thread::current().id());
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            if fatal(info) {
                stop_bounded();
            }
        }));
    }

    /// A panic on the main thread ends the app, and one that cannot unwind aborts it;
    /// any other panic is caught by its thread or task and the app carries on.
    fn fatal(info: &PanicHookInfo<'_>) -> bool {
        MAIN.get() == Some(&thread::current().id())
            || info
                .payload_as_str()
                .is_some_and(|text| text.contains(CANNOT_UNWIND))
    }

    /// The stop runs on its own thread so a registry lock held by the panicking thread
    /// costs at most the wait, never a hang.
    fn stop_bounded() {
        let (done, finished) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("dbento-panic-stop".into())
            .spawn(move || {
                dbento_core::stop_proxies();
                let _ = done.send(());
            });
        if spawned.is_ok() {
            let _ = finished.recv_timeout(STOP_WAIT);
        }
    }
}
