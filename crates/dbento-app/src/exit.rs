//! How the app ends: live ProxyCommands are stopped when a panic is about to take the
//! process down, and SIGTERM, SIGHUP and SIGINT quit the app with a bounded wait, so no
//! stalled tunnel outlives it.

use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// How long after the first signal the app may take to quit before it is stopped anyway.
pub const BACKSTOP: Duration = Duration::from_secs(3);

/// The exit code the first signal asked for, 0 until one arrives.
static SIGNALLED: AtomicI32 = AtomicI32::new(0);

/// 128 plus the first signal's number once one arrived, else `None` (always `None` off Unix).
pub fn signalled() -> Option<i32> {
    match SIGNALLED.load(Ordering::SeqCst) {
        0 => None,
        code => Some(code),
    }
}

/// Watches SIGTERM, SIGHUP and SIGINT on its own thread; registered before this returns.
/// The first signal records its code, then calls `request_quit`. A second signal, or
/// [`BACKSTOP`] after the first, runs `stop_proxies()` and exits with the first signal's code.
#[cfg(unix)]
pub fn watch_signals(request_quit: impl Fn() + Send + 'static) -> std::io::Result<()> {
    unix::watch(request_quit)
}

/// Installs a panic hook that chains the previous one (which runs first) and, for a fatal
/// panic only, stops ProxyCommands on a helper thread, waiting for it at most 2 s. The
/// calling thread is recorded as the main thread. A no-op off Unix.
pub fn stop_proxies_on_fatal_panic() {
    #[cfg(unix)]
    unix::install();
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::panic::PanicHookInfo;
    use std::sync::OnceLock;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    use tokio::signal::unix::{SignalKind, signal};

    use super::{BACKSTOP, SIGNALLED};

    /// The thread whose panic ends the app; the first install wins.
    static MAIN: OnceLock<ThreadId> = OnceLock::new();

    /// The text Rust panics with before it aborts out of a function that cannot unwind.
    const CANNOT_UNWIND: &str = "panic in a function that cannot unwind";

    /// How long a fatal panic waits for the stop before letting the process go.
    const STOP_WAIT: Duration = Duration::from_secs(2);

    /// Registers the three handlers on a dedicated thread and runtime, so a busy or
    /// blocked main thread cannot delay the backstop. Nothing on this thread prints:
    /// stderr may be gone after a hangup.
    pub(super) fn watch(request_quit: impl Fn() + Send + 'static) -> io::Result<()> {
        let (registered, outcome) = mpsc::channel();
        thread::Builder::new()
            .name("dbento-signals".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => return drop(registered.send(Err(e))),
                };
                let _entered = runtime.enter();
                let signals = (|| {
                    Ok::<_, io::Error>((
                        signal(SignalKind::terminate())?,
                        signal(SignalKind::hangup())?,
                        signal(SignalKind::interrupt())?,
                    ))
                })();
                let (mut term, mut hup, mut int) = match signals {
                    Ok(signals) => signals,
                    Err(e) => return drop(registered.send(Err(e))),
                };
                let _ = registered.send(Ok(()));
                runtime.block_on(async move {
                    let kind = tokio::select! {
                        Some(()) = term.recv() => SignalKind::terminate(),
                        Some(()) = hup.recv() => SignalKind::hangup(),
                        Some(()) = int.recv() => SignalKind::interrupt(),
                        else => return,
                    };
                    // The code is recorded before the quit is asked for, so the quit path
                    // can read it; the first signal's code is never replaced.
                    let code = 128 + kind.as_raw_value();
                    let _ = SIGNALLED.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
                    // The backstop counts from the signal, so a slow quit request cannot delay it.
                    let backstop = tokio::time::Instant::now() + BACKSTOP;
                    request_quit();
                    // A clean quit ends the process before either of these fires.
                    tokio::select! {
                        Some(()) = term.recv() => {}
                        Some(()) = hup.recv() => {}
                        Some(()) = int.recv() => {}
                        () = tokio::time::sleep_until(backstop) => {}
                    }
                    dbento_core::stop_proxies();
                    std::process::exit(super::signalled().unwrap_or(code))
                });
            })?;
        outcome
            .recv()
            .map_err(|_| io::Error::other("the signal thread ended before registering"))?
    }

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
