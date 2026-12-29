//! Ctrl-C handling: the first press cancels the running statement, a later one exits.
//! On Unix, SIGTERM and SIGHUP stop live ProxyCommands and exit at once with 128 plus the
//! signal number. Both exits first remove an `--output` temp file in flight.

use std::io;
use std::sync::{Arc, Mutex};

#[cfg(feature = "team")]
use dbento_core::CancelFlag;
use dbento_core::CancelHandle;
use tokio::sync::watch;

/// What one Ctrl-C press does.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Press {
    Cancel,
    Exit,
}

/// The effect of a press after `before` earlier presses.
pub(crate) fn press(before: u32) -> Press {
    if before == 0 {
        Press::Cancel
    } else {
        Press::Exit
    }
}

/// What a press runs to stop the work at hand.
type Stop = Box<dyn Fn() + Send>;

/// Whether the run was interrupted; cloning shares the same state.
#[derive(Clone)]
pub(crate) struct Interrupt {
    stopped: watch::Receiver<bool>,
    /// How a press stops the work; empty until there is any.
    target: Arc<Mutex<Option<Stop>>>,
}

impl Interrupt {
    /// Takes over Ctrl-C, and on Unix SIGTERM and SIGHUP, for the rest of the process. The
    /// handlers are registered before this returns, so no early signal reaches the default
    /// handler, which would kill the process and leave its ProxyCommands running.
    /// It listens on its own thread and runtime, so a blocked write cannot delay an exit.
    /// Install it before connecting, then [`Interrupt::arm`] it with the session's handle.
    pub(crate) fn install() -> io::Result<Interrupt> {
        let (tx, rx) = watch::channel(false);
        let target: Arc<Mutex<Option<Stop>>> = Arc::default();
        let armed = Arc::clone(&target);
        let (registered, outcome) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("dbento-ctrl-c".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => return drop(registered.send(Err(e))),
                };
                let _entered = runtime.enter();
                #[cfg(unix)]
                let signals = (|| {
                    use tokio::signal::unix::{SignalKind, signal};
                    Ok::<_, io::Error>((
                        signal(SignalKind::interrupt())?,
                        signal(SignalKind::terminate())?,
                        signal(SignalKind::hangup())?,
                    ))
                })();
                #[cfg(windows)]
                let signals = tokio::signal::windows::ctrl_c();
                let mut signals = match signals {
                    Ok(signals) => signals,
                    Err(e) => return drop(registered.send(Err(e))),
                };
                let _ = registered.send(Ok(()));
                runtime.block_on(async move {
                    let mut before = 0u32;
                    loop {
                        // TERM and HUP end the process from here; stderr may already be gone
                        // after a hangup, so nothing is printed on that path.
                        #[cfg(unix)]
                        {
                            let (int, term, hup) = &mut signals;
                            tokio::select! {
                                Some(()) = int.recv() => {}
                                Some(()) = term.recv() => stop_and_exit(crate::Exit::Terminated),
                                Some(()) = hup.recv() => stop_and_exit(crate::Exit::Hangup),
                                else => break,
                            }
                        }
                        #[cfg(windows)]
                        if signals.recv().await.is_none() {
                            break;
                        }
                        match press(before) {
                            Press::Cancel => {
                                tx.send_replace(true);
                                if let Some(stop) = lock(&armed).as_ref() {
                                    stop();
                                }
                                eprintln!("stopping; press Ctrl-C again to exit now");
                            }
                            Press::Exit => {
                                dbento_core::stop_proxies();
                                crate::output_file::remove_pending();
                                std::process::exit(1)
                            }
                        }
                        before = before.saturating_add(1);
                    }
                });
            })?;
        outcome
            .recv()
            .map_err(|_| io::Error::other("the Ctrl-C thread ended before registering"))??;
        Ok(Interrupt {
            stopped: rx,
            target,
        })
    }

    /// Makes later presses cancel through `cancel`. A press before this only marks the
    /// run stopped, which the statement loop checks before it starts anything.
    pub(crate) fn arm(&self, cancel: CancelHandle) {
        // The statement loop may see the mark and cancel first; the two are still one stop.
        *lock(&self.target) = Some(Box::new(move || cancel.cancel_unless_stopping()));
    }

    /// Makes a press set `flag`, at once if there was one already.
    #[cfg(feature = "team")]
    pub(crate) fn arm_flag(&self, flag: CancelFlag) {
        let set = flag.clone();
        *lock(&self.target) = Some(Box::new(move || set.cancel()));
        // A press just before the line above found nothing to stop.
        if self.stopped() {
            flag.cancel();
        }
    }

    /// One whose press is `press` turning true, for a test that decides when it happens.
    #[cfg(all(test, feature = "libsql"))]
    pub(crate) fn pressed_by(press: watch::Receiver<bool>) -> Interrupt {
        Interrupt {
            stopped: press,
            target: Arc::default(),
        }
    }

    /// True once the first press happened.
    pub(crate) fn stopped(&self) -> bool {
        *self.stopped.borrow()
    }

    /// Returns once the first press happened, at once if it already did.
    pub(crate) async fn wait(&self) {
        let mut rx = self.stopped.clone();
        if rx.wait_for(|s| *s).await.is_err() {
            // The handler is gone, so no press can come any more.
            std::future::pending::<()>().await;
        }
    }
}

/// The exit code a TERM or HUP asked for, 0 until one arrives.
#[cfg(unix)]
static SIGNALLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The code a TERM or HUP asked for. Stopping the proxies can fail the command on the main
/// thread first, so `main` returns this code instead of its own when it is set.
#[cfg(unix)]
pub(crate) fn signalled() -> Option<u8> {
    match SIGNALLED.load(std::sync::atomic::Ordering::SeqCst) {
        0 => None,
        code => Some(code),
    }
}

/// Stops live ProxyCommands, then exits as a shell reports death by that signal. The code is
/// recorded first, so whichever thread ends the process reports it.
#[cfg(unix)]
fn stop_and_exit(code: crate::Exit) -> ! {
    SIGNALLED.store(code as u8, std::sync::atomic::Ordering::SeqCst);
    dbento_core::stop_proxies();
    crate::output_file::remove_pending();
    std::process::exit(i32::from(code as u8))
}

/// A poisoned lock still holds a usable handle; a press must never panic over it.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_press_cancels_and_any_later_press_exits() {
        assert_eq!(press(0), Press::Cancel);
        assert_eq!(press(1), Press::Exit);
        assert_eq!(press(7), Press::Exit);
    }
}
