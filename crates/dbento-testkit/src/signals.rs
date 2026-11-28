//! On SIGTERM, SIGINT or SIGQUIT the process force-removes the test containers and sshd networks
//! labelled with its pid, then dies by that signal. The cleanup is best effort and bounded: the
//! process dies within the deadline whatever the engine does, and the pid sweep of a later run
//! removes anything it missed.

use std::sync::Once;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use signal_hook::consts::{SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level::emulate_default_handler;

use crate::{labelled, remove, remove_networks};

/// How long the cleanup may hold a signalled process before it dies anyway.
const CLEANUP_DEADLINE: Duration = Duration::from_secs(15);

/// Installs the handler on the first call; later calls do nothing. If it cannot be installed the
/// process keeps the default dispositions, which is reported, not raised.
pub(crate) fn arm() {
    static ARMED: Once = Once::new();
    ARMED.call_once(|| {
        let signals = match Signals::new([SIGTERM, SIGINT, SIGQUIT]) {
            Ok(signals) => signals,
            Err(e) => {
                eprintln!("dbento-testkit: cannot handle termination signals: {e}");
                return;
            }
        };
        let spawned = std::thread::Builder::new()
            .name("dbento-testkit-signals".to_owned())
            .spawn(move || handle(signals));
        if let Err(e) = spawned {
            eprintln!("dbento-testkit: cannot start the signal thread: {e}");
        }
    });
}

/// Waits for the first signal, gives the cleanup until it finishes, a second signal arrives or
/// the deadline passes, and then dies by the first signal.
fn handle(mut signals: Signals) {
    let Some(signal) = signals.forever().next() else {
        return;
    };
    eprintln!("dbento-testkit: got signal {signal}, removing this process's test containers");
    let (done, finished) = mpsc::channel::<()>();
    let worker = std::thread::Builder::new()
        .name("dbento-testkit-cleanup".to_owned())
        .spawn(move || {
            cleanup();
            // The receiver may be gone once the deadline passed; nothing is left to tell.
            let _ = done.send(());
        });
    // A worker that never started dropped the sender, so the wait below ends at once.
    if let Err(e) = worker {
        eprintln!("dbento-testkit: cannot start the cleanup: {e}");
    }
    let deadline = Instant::now() + CLEANUP_DEADLINE;
    while Instant::now() < deadline {
        match finished.recv_timeout(Duration::from_millis(50)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if signals.pending().next().is_some() {
            break;
        }
    }
    // For TERM, INT and QUIT this never returns: it dies by the signal, or aborts if the default
    // action cannot be restored. Only a signal the library does not know returns, with an error.
    if let Err(e) = emulate_default_handler(signal) {
        eprintln!("dbento-testkit: cannot die by signal {signal}: {e}");
    }
    // Defensive: should the call ever return, exit the way a shell reports a signal death.
    std::process::exit(128 + signal);
}

/// Force-removes every container labelled with this pid at once, then this pid's networks, on
/// a runtime of its own since the signal can arrive while no runtime is running.
fn cleanup() {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("dbento-testkit: cannot start the cleanup runtime: {e}");
            return;
        }
    };
    let pid = std::process::id();
    runtime.block_on(async {
        let containers = labelled(&format!("dbento.pid={pid}")).await;
        join_all(containers.iter().map(|(id, _)| remove(id))).await;
        // The containers went first, which frees their networks to be removed.
        remove_networks(|other| other != pid).await;
    });
}
