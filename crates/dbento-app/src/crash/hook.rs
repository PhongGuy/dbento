//! What runs between a fatal panic and the end of the process. The panicking thread may hold any
//! lock, so it only hands over what it knows; a helper that owns its files writes the report, and
//! a watchdog ends a process whose hook is stuck.

use std::backtrace::Backtrace;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant, SystemTime};

use dbento_core::crash::{Earlier, Place, Report, ThreadKind, frames, write};

use super::{enabled, files, writes};
use crate::app::AppPaths;
use crate::file_lock;
use crate::persist::read_json;
use crate::settings::Settings;

/// How long a fatal panic waits for the report, the proxies and the writes in flight.
pub const HOOK_WAIT: Duration = Duration::from_millis(1800);
/// How long the hook may run before the process is aborted.
pub const HOOK_LIMIT: Duration = Duration::from_secs(2);
/// How long a quit waits for its run's files to be removed.
const QUIT_WAIT: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(5);

/// The texts std panics with when it aborts the process afterwards, whatever thread it is on.
/// MSVC code never sends the second.
const ABORTS: [&str; 2] = ["panic in a function that cannot unwind", IN_CLEANUP];
/// The one after a panic that came while its thread was unwinding from another.
/// MSVC code never sends it, so the hook cannot tell there that the second panic was fatal.
const IN_CLEANUP: &str = "panic in a destructor during cleanup";

/// The thread whose panic ends the app; the first install wins.
static MAIN: OnceLock<ThreadId> = OnceLock::new();
/// Whether there was a fatal panic: the first one owns the only report.
static CLAIMED: AtomicBool = AtomicBool::new(false);
/// Whether the helper has nothing left to write.
static SETTLED: AtomicBool = AtomicBool::new(false);
/// Whether a wait ran out, so a disk that hangs costs one wait and not one per panic.
static GAVE_UP: AtomicBool = AtomicBool::new(false);
/// The newest panic the app survived. Only ever tried, never waited for.
static SURVIVED: Mutex<Option<Survived>> = Mutex::new(None);
static HELPER: OnceLock<SyncSender<Message>> = OnceLock::new();
static WATCHDOG: OnceLock<SyncSender<Running>> = OnceLock::new();

struct Survived {
    id: ThreadId,
    place: Place,
    at: Instant,
    stack: Backtrace,
    // The same thread's panic before this one, which it may still be unwinding from.
    before: Option<Box<Survived>>,
}

/// The hook of one fatal panic: when it began, and whether it has returned.
struct Running {
    since: Instant,
    returned: Arc<AtomicBool>,
}

enum Message {
    Crash {
        thread: ThreadKind,
        place: Place,
        // With how long before the crash it was.
        earlier: Option<(Survived, Duration)>,
    },
    Stack(Backtrace),
    Quit(SyncSender<()>),
}

/// Records the calling thread as the main one, starts the helper over `paths` and the watchdog,
/// and sets the hook. Without `paths` no report is written.
pub(crate) fn install(paths: Option<&AppPaths>) {
    MAIN.get_or_init(|| thread::current().id());
    if let Some(paths) = paths {
        let (dir, settings) = (paths.crashes.clone(), paths.settings.clone());
        // Room for all a crash sends, so the hook never waits to send.
        let (send, inbox) = sync_channel(4);
        let helper = thread::Builder::new()
            .name("dbento-crash".into())
            .spawn(move || help(dir, settings, inbox));
        if helper.is_ok() {
            let _ = HELPER.set(send);
        }
    }
    // More than ever panic at once; one that finds it full goes unwatched.
    let (send, hooks) = sync_channel(64);
    let watchdog = thread::Builder::new()
        .name("dbento-watchdog".into())
        .spawn(move || watch(hooks));
    if watchdog.is_ok() {
        let _ = WATCHDOG.set(send);
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| on_panic(info, &previous)));
}

/// Removes this run's report and lock, waiting briefly; nothing without an installed hook. The
/// report of a background thread stays, as the app can quit while that thread has yet to abort.
/// Says whether the helper got to it within the wait.
pub fn quit() -> bool {
    let Some(helper) = HELPER.get() else {
        return false;
    };
    let (reply, done) = sync_channel(1);
    helper.try_send(Message::Quit(reply)).is_ok() && done.recv_timeout(QUIT_WAIT).is_ok()
}

fn on_panic(info: &PanicHookInfo<'_>, previous: &dyn Fn(&PanicHookInfo<'_>)) {
    let start = Instant::now();
    let id = thread::current().id();
    let thread = if MAIN.get() == Some(&id) {
        ThreadKind::Main
    } else {
        ThreadKind::Background
    };
    let text = info.payload_as_str();
    let place = || {
        info.location().map_or_else(
            || Place::new("", 0, 0),
            |l| Place::new(l.file(), l.line(), l.column()),
        )
    };
    if thread == ThreadKind::Background && !text.is_some_and(|t| ABORTS.contains(&t)) {
        survive(Survived {
            id,
            place: place(),
            at: start,
            stack: Backtrace::force_capture(),
            before: None,
        });
        return previous(info);
    }
    let returned = Arc::new(AtomicBool::new(false));
    if let Some(watchdog) = WATCHDOG.get() {
        let _ = watchdog.try_send(Running {
            since: start,
            returned: Arc::clone(&returned),
        });
    }
    let tell = |message| {
        if let Some(helper) = HELPER.get() {
            let _ = helper.try_send(message);
        }
    };
    let first = !CLAIMED.swap(true, Ordering::SeqCst);
    if first {
        let earlier = cause(id, text == Some(IN_CLEANUP)).map(|e| {
            let age = start.saturating_duration_since(e.at);
            (e, age)
        });
        tell(Message::Crash {
            thread,
            place: place(),
            earlier,
        });
    }
    let stopped = crate::exit::start_proxy_stop();
    // It prints, and with a reader that never reads it prints forever.
    previous(info);
    if first {
        tell(Message::Stack(Backtrace::force_capture()));
    }
    let saved = || {
        GAVE_UP.load(Ordering::SeqCst)
            || (HELPER.get().is_none() || SETTLED.load(Ordering::SeqCst))
                && writes::in_flight() == 0
    };
    while !(stopped.load(Ordering::SeqCst) && saved()) {
        if start.elapsed() >= HOOK_WAIT {
            GAVE_UP.store(true, Ordering::SeqCst);
            break;
        }
        thread::sleep(POLL);
    }
    // Still watched, so an exit that hangs is cut short too.
    if thread == ThreadKind::Main
        && let Some(end) = crate::exit::main_panic_end()
    {
        end();
    }
    returned.store(true, Ordering::SeqCst);
}

// Keeps `new` as the newest panic the app survived, and the one before it when that was the same
// thread's. What it replaces is dropped after the lock.
fn survive(mut new: Survived) {
    let Ok(mut slot) = SURVIVED.try_lock() else {
        return;
    };
    let mut older = slot.take();
    let mut oldest = None;
    if let Some(o) = &mut older
        && o.id == new.id
    {
        oldest = o.before.take();
        new.before = older.take().map(Box::new);
    }
    *slot = Some(new);
    drop(slot);
    drop((older, oldest));
}

// The survived panic that says most of a fatal one on thread `id`. `in_cleanup` means the newest
// came while that thread was unwinding, so the one before it is where the trouble began.
fn cause(id: ThreadId, in_cleanup: bool) -> Option<Survived> {
    let mut newest = SURVIVED.try_lock().ok()?.take()?;
    if in_cleanup
        && newest.id == id
        && let Some(before) = newest.before.take()
    {
        return Some(*before);
    }
    Some(newest)
}

// Aborts the process when the hook of a fatal panic runs longer than `HOOK_LIMIT`. They come in
// the order they began, so each gets its whole time and no more.
fn watch(hooks: Receiver<Running>) {
    for hook in hooks {
        thread::sleep(HOOK_LIMIT.saturating_sub(hook.since.elapsed()));
        if !hook.returned.load(Ordering::SeqCst) {
            std::process::abort();
        }
    }
}

// Says that nothing more will be written, however the helper ends.
struct Settle;
impl Drop for Settle {
    fn drop(&mut self) {
        SETTLED.store(true, Ordering::SeqCst);
    }
}

/// The report without its stacks, and the earlier panic with how long before it was.
struct Seen {
    report: Report,
    earlier: Option<(Survived, Duration)>,
}

impl Seen {
    // Whole as it is: finding the names is slow, and waits for the hook to have printed.
    fn places(&self) -> Report {
        let report = self.report.clone();
        match &self.earlier {
            Some((e, age)) => {
                report.with_earlier(Earlier::new(ThreadKind::Background, e.place.clone(), *age))
            }
            None => report,
        }
    }

    fn with_stacks(self, stack: &Backtrace) -> Report {
        let report = self.report.with_stack(frames(&stack.to_string()));
        match self.earlier {
            Some((e, age)) => {
                let stack = frames(&e.stack.to_string());
                report.with_earlier(
                    Earlier::new(ThreadKind::Background, e.place, age).with_stack(stack),
                )
            }
            None => report,
        }
    }
}

// The helper. It takes no lock but its run's, and prints nothing, since stderr may be stuck. It
// ends only on a quit or without a report to write, so the lock lasts as long as the process.
fn help(dir: PathBuf, settings: PathBuf, inbox: Receiver<Message>) {
    let _settle = Settle;
    let run = files::new_run();
    let Ok(Some(lock)) = file_lock::try_take(&files::lock_path(&dir, &run)) else {
        return;
    };
    files::prune(&dir, SystemTime::now());
    let mut keep = false;
    let mut seen = None;
    for message in inbox {
        match message {
            Message::Crash {
                thread,
                place,
                earlier,
            } => {
                if !(enabled() && allowed(&settings)) {
                    return files::remove(&dir, &run, lock);
                }
                keep = thread == ThreadKind::Background;
                let crash = Seen {
                    report: Report::new(thread, place),
                    earlier,
                };
                let _ = write(&dir, &run, &crash.places());
                seen = Some(crash);
            }
            Message::Stack(stack) => {
                if let Some(crash) = seen.take() {
                    let _ = write(&dir, &run, &crash.with_stacks(&stack));
                }
                SETTLED.store(true, Ordering::SeqCst);
            }
            // That thread's hook may still wait for a write. A main thread that quits survived.
            Message::Quit(reply) if keep => {
                let _ = reply.send(());
            }
            Message::Quit(reply) => {
                files::remove(&dir, &run, lock);
                let _ = reply.send(());
                return;
            }
        }
    }
}

// What the settings file says now, as another window may have turned the reports off. No file and
// no key mean on; a file that cannot be read may say no.
fn allowed(settings: &Path) -> bool {
    matches!(read_json::<Settings>(settings), Ok(Some(s)) if s.crash_reports)
}
