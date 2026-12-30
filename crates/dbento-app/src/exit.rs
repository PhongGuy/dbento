//! How the app ends: live ProxyCommands are stopped when a panic is about to take the
//! process down, and SIGTERM, SIGHUP and SIGINT quit the app with a bounded wait, so no
//! stalled tunnel outlives it.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use gpui_kit::App;

/// How long after the first signal the app may take to quit before it is stopped anyway.
pub const BACKSTOP: Duration = Duration::from_secs(3);

/// How long after the first signal a second one still leaves the quit time to write what was
/// typed. A logout sends SIGTERM and SIGHUP together, so a second signal is not impatience.
pub const SECOND_GRACE: Duration = Duration::from_millis(1500);

/// The exit code the first signal asked for, 0 until one arrives.
static SIGNALLED: AtomicI32 = AtomicI32::new(0);

/// Whether the quit has written what was typed, or run out of time for it.
static KEPT: AtomicBool = AtomicBool::new(false);

/// 128 plus the first signal's number once one arrived, else `None` (always `None` off Unix).
pub fn signalled() -> Option<i32> {
    match SIGNALLED.load(Ordering::SeqCst) {
        0 => None,
        code => Some(code),
    }
}

/// Watches SIGTERM, SIGHUP and SIGINT on its own thread; registered before this returns.
/// A TERM and a HUP that come together count as the TERM. The first signal records its code, then
/// calls `request_quit`. [`BACKSTOP`] after it, or on a second signal, `stop_proxies()` runs and
/// the app exits with the first signal's code; before [`work_kept`] a second signal only cuts the
/// wait to [`SECOND_GRACE`] after the first.
#[cfg(unix)]
pub fn watch_signals(request_quit: impl Fn() + Send + 'static) -> std::io::Result<()> {
    unix::watch(request_quit)
}

/// Records that what was typed is written, or was given its time: from here on a second
/// signal ends the app at once.
pub fn work_kept() {
    KEPT.store(true, Ordering::SeqCst);
}

/// The quit a signal asks for, on its way to the app.
pub struct QuitRequests(#[cfg(unix)] async_channel::Receiver<()>);

/// Starts [`watch_signals`] with a quit as its request, before there is an app to quit; a
/// failure is logged and leaves the signals alone. Off Unix nothing is watched.
pub fn quit_on_signals() -> QuitRequests {
    #[cfg(unix)]
    {
        let (ask, asked) = async_channel::bounded::<()>(1);
        if let Err(e) = watch_signals(move || {
            let _ = ask.try_send(());
        }) {
            eprintln!("dbento: cannot watch for signals: {e}");
        }
        QuitRequests(asked)
    }
    #[cfg(not(unix))]
    QuitRequests()
}

impl QuitRequests {
    /// Quits `cx` once a signal asked for it, one that came before this call included.
    pub fn serve(self, cx: &App) {
        #[cfg(unix)]
        cx.spawn(async move |cx| {
            if self.0.recv().await.is_ok() {
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        #[cfg(not(unix))]
        let _ = cx;
    }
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
    use std::future::poll_fn;
    use std::io;
    use std::panic::PanicHookInfo;
    use std::sync::OnceLock;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::task::{Context, Poll};
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    use tokio::signal::unix::{SignalKind, signal};
    use tokio::time::{Instant, timeout};

    use super::{BACKSTOP, KEPT, SECOND_GRACE, SIGNALLED};

    /// The thread whose panic ends the app; the first install wins.
    static MAIN: OnceLock<ThreadId> = OnceLock::new();

    /// The text Rust panics with before it aborts out of a function that cannot unwind.
    const CANNOT_UNWIND: &str = "panic in a function that cannot unwind";

    /// How long after a HUP a TERM still counts as sent with it.
    const TOGETHER: Duration = Duration::from_millis(50);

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
                    let first = first_signal(
                        |cx| term.poll_recv(cx),
                        |cx| hup.poll_recv(cx),
                        |cx| int.poll_recv(cx),
                    );
                    let Some(First { kind, at, pair }) = first.await else {
                        return;
                    };
                    // The code is recorded before the quit is asked for, so the quit path
                    // can read it; the first signal's code is never replaced.
                    let code = 128 + kind.as_raw_value();
                    let _ = SIGNALLED.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
                    // The backstop counts from the signal, so a slow quit request cannot delay it.
                    let mut until = at + if pair { SECOND_GRACE } else { BACKSTOP };
                    request_quit();
                    // A clean quit ends the process before this loop does.
                    loop {
                        tokio::select! {
                            Some(()) = term.recv() => {}
                            Some(()) = hup.recv() => {}
                            Some(()) = int.recv() => {}
                            () = tokio::time::sleep_until(until) => break,
                        }
                        if KEPT.load(Ordering::SeqCst) {
                            break;
                        }
                        until = at + SECOND_GRACE;
                    }
                    dbento_core::stop_proxies();
                    std::process::exit(super::signalled().unwrap_or(code))
                });
            })?;
        outcome
            .recv()
            .map_err(|_| io::Error::other("the signal thread ended before registering"))?
    }

    /// The signal that ends the app.
    struct First {
        kind: SignalKind,
        /// When the first signal came.
        at: Instant,
        /// Whether a second one was taken with it.
        pair: bool,
    }

    /// Waits for the first signal, each asked for through its `poll_recv`. A logout sends TERM
    /// and HUP together and they may be seen in either order, so the pair counts as TERM.
    async fn first_signal(
        mut term: impl FnMut(&mut Context<'_>) -> Poll<Option<()>>,
        mut hup: impl FnMut(&mut Context<'_>) -> Poll<Option<()>>,
        mut int: impl FnMut(&mut Context<'_>) -> Poll<Option<()>>,
    ) -> Option<First> {
        let kind = tokio::select! {
            biased;
            Some(()) = poll_fn(&mut term) => SignalKind::terminate(),
            Some(()) = poll_fn(&mut hup) => SignalKind::hangup(),
            Some(()) = poll_fn(&mut int) => SignalKind::interrupt(),
            else => return None,
        };
        let at = Instant::now();
        let pair = kind == SignalKind::hangup()
            && matches!(timeout(TOGETHER, poll_fn(term)).await, Ok(Some(())));
        let kind = if pair { SignalKind::terminate() } else { kind };
        Some(First { kind, at, pair })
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

    #[cfg(test)]
    mod tests {
        use super::*;

        // A signal that comes at poll number `n`, or never.
        fn comes(n: Option<u32>) -> impl FnMut(&mut Context<'_>) -> Poll<Option<()>> {
            let mut polls = 0;
            move |cx| {
                polls += 1;
                if n.is_some_and(|n| polls >= n) {
                    return Poll::Ready(Some(()));
                }
                if n.is_some() {
                    cx.waker().wake_by_ref();
                }
                Poll::Pending
            }
        }
        fn first(term: Option<u32>, hup: Option<u32>, int: Option<u32>) -> (SignalKind, bool) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let first = runtime.block_on(first_signal(comes(term), comes(hup), comes(int)));
            let first = first.unwrap();
            (first.kind, first.pair)
        }

        #[test]
        fn a_term_and_a_hup_together_count_as_the_term_in_either_order() {
            let term = SignalKind::terminate();
            assert_eq!(first(Some(1), Some(1), None), (term, false));
            assert_eq!(first(Some(1), Some(3), None), (term, false));
            assert_eq!(
                first(Some(3), Some(1), None),
                (term, true),
                "the hup is seen first"
            );
        }

        #[test]
        fn a_signal_on_its_own_keeps_its_kind() {
            assert_eq!(first(Some(1), None, None).0, SignalKind::terminate());
            assert_eq!(first(None, Some(1), None), (SignalKind::hangup(), false));
            assert_eq!(first(None, None, Some(1)), (SignalKind::interrupt(), false));
        }
    }
}
