//! Files the operating system asks the app to open, such as a double-click in Finder.
//!
//! The OS callback runs off any `App`, so it only decodes and queues; a wake on the UI thread
//! then drains the newest path into the running window. Start-up reads whatever arrived
//! before the window existed, and attaching drains whatever arrived while it opened.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gpui_kit::{AnyWindowHandle, App, Entity, Global, WeakEntity};

use crate::launch::Target;
use crate::shell::Shell;

/// The absolute local path a `file://` URL names (host empty or `localhost`, percent-decoded
/// UTF-8, no NUL, no raw `?` or `#`); `None` for anything else.
pub fn file_url_path(url: &str) -> Option<PathBuf> {
    // Strict grammar: `file://`, a local authority, then an absolute path. A query or fragment
    // would mean the URL names something other than the file, so a raw `?` or `#` refuses it.
    let (scheme, rest) = url.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") || url.contains(['?', '#']) {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let slash = rest.find('/')?;
    let (host, path) = rest.split_at(slash);
    if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    if decoded.contains('\0') {
        return None;
    }
    let path = PathBuf::from(decoded.as_ref());
    path.is_absolute().then_some(path)
}

/// Paths the operating system asked to open, shared by its callback and the UI thread.
#[derive(Clone, Default)]
pub struct OpenQueue {
    paths: Arc<Mutex<Vec<PathBuf>>>,
}

impl OpenQueue {
    /// An empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    // A panic while holding the lock leaves only a list of paths behind, still usable.
    fn lock(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.paths.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `path` as the newest request.
    pub fn push(&self, path: PathBuf) {
        self.lock().push(path);
    }

    /// Queues the last URL of one callback that decodes to a path, logging the others;
    /// true when one was queued.
    pub fn push_urls(&self, urls: Vec<String>) -> bool {
        let mut latest = None;
        for url in urls {
            match file_url_path(&url) {
                Some(path) => {
                    if let Some(older) = latest.replace(path) {
                        eprintln!("dbento: skipped open request {}", older.display());
                    }
                }
                None => eprintln!("dbento: ignored open request {url}"),
            }
        }
        latest.map(|path| self.push(path)).is_some()
    }

    /// The newest path, emptying the queue; older ones are logged as skipped.
    pub fn take_latest(&self) -> Option<PathBuf> {
        let mut paths = std::mem::take(&mut *self.lock());
        let latest = paths.pop();
        for older in paths {
            eprintln!("dbento: skipped open request {}", older.display());
        }
        latest
    }
}

/// What the window opens on at start: a queued file wins over the command line and the last
/// workspace.
pub fn launch_target(cli: Option<Target>, queued: Option<PathBuf>) -> Option<Target> {
    queued.map(Target::File).or(cli)
}

/// The app's queue and, once start-up built them, the window and shell it feeds.
struct OsOpens {
    queue: OpenQueue,
    shell: Option<(AnyWindowHandle, WeakEntity<Shell>)>,
}
impl Global for OsOpens {}

/// Makes `queue` the app's, for `attach` and `drain`.
pub fn install(queue: OpenQueue, cx: &mut App) {
    cx.set_global(OsOpens { queue, shell: None });
}

/// Names the window and shell `drain` hands paths to, once `start` has built them, then
/// drains any path whose wake came while the window was still opening.
pub fn attach(window: AnyWindowHandle, shell: &Entity<Shell>, cx: &mut App) {
    if let Some(opens) = cx.try_global::<OsOpens>() {
        let queue = opens.queue.clone();
        cx.set_global(OsOpens {
            queue,
            shell: Some((window, shell.downgrade())),
        });
        drain(cx);
    }
}

/// Hands the newest queued path to the attached shell's `open_requested` and activates its
/// window; before `attach` the queue is left for start-up.
pub fn drain(cx: &mut App) {
    let Some(opens) = cx.try_global::<OsOpens>() else {
        return;
    };
    // Before `attach` there is no window yet; start-up reads the queue itself.
    let Some((window, shell)) = opens.shell.clone() else {
        return;
    };
    let Some(shell) = shell.upgrade() else {
        return;
    };
    let Some(path) = opens.queue.take_latest() else {
        return;
    };
    let _ = window.update(cx, |_, window, cx| {
        shell.update(cx, |s, cx| s.open_requested(path, window, cx));
        window.activate_window();
    });
}
