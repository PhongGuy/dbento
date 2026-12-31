//! The one settings entity: every change applies live and is saved to `settings.json`
//! shortly after, or at once when its window is left. Another window's changes to the file are
//! shown after a save and whenever this window comes to the front.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    App, AppContext, Context, Entity, EventEmitter, Global, Subscription, Task, Window,
};

use crate::crash::{self, writes::InFlight};
use crate::persist::LOCK_WAIT;
use crate::quit_save::{Job, report};
use crate::settings::{self, Settings};
use crate::settings_file::{FromDisk, SettingsFile};
use crate::theme::Appearance;

/// How long a change waits before it is written, so a burst of edits costs one write.
pub const SAVE_DELAY: Duration = Duration::from_millis(500);

// How long after coming to the front the file is read again: the window left just then may
// still be saving at the first look.
const SECOND_LOOK: Duration = Duration::from_millis(300);

/// What the store reports to the shell.
#[derive(Debug, Clone)]
pub enum SettingsEvent {
    /// A write failed; holds the I/O error text. Emitted at most once per session.
    SaveFailed(String),
    /// A save that [`SettingsStore::set_crash_reports`] started failed; holds the I/O error text.
    /// Emitted every time, since the next start would go against what the user chose.
    CrashReportsNotSaved(String),
}

/// The user's settings, owned by one entity installed as a global.
pub struct SettingsStore {
    settings: Settings,
    // None when nothing is ever written, for the reason in `not_saved`.
    file: Option<Arc<SettingsFile>>,
    not_saved: Option<&'static str>,
    // The stamp of the last look at the file that this window shows.
    shown: u64,
    // The last change shown came from another window.
    from_elsewhere: bool,
    pending: Option<Task<()>>,
    second_look: Option<Task<()>>,
    failure_reported: bool,
    startup_warning: Option<String>,
}

impl EventEmitter<SettingsEvent> for SettingsStore {}

impl SettingsStore {
    /// The current settings.
    pub fn get(&self) -> &Settings {
        &self.settings
    }

    /// Applies `f`, notifies (the install observer then calls settings::apply), saves what it
    /// changed SAVE_DELAY later.
    pub fn change(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Settings)) {
        let before = self.settings.clone();
        f(&mut self.settings);
        if let Some(file) = &self.file {
            file.changed(&before, &self.settings);
        }
        self.save_later(cx);
    }

    /// Turns crash reports on or off. The crash hook is told first, before any of the save, which
    /// starts at once in the background: a crash inside the save delay would lose the choice. A
    /// failure emits CrashReportsNotSaved, every time.
    pub fn set_crash_reports(&mut self, on: bool, cx: &mut Context<Self>) {
        crash::set_enabled(on);
        self.change(cx, |s| s.crash_reports = on);
        self.pending = None;
        self.save(cx, |_, error, cx| {
            cx.emit(SettingsEvent::CrashReportsNotSaved(error));
        });
    }

    /// Every known field to its default; unknown fields kept; saved like a change, over what
    /// another window set too.
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.settings.reset_known();
        if let Some(file) = &self.file {
            file.reset(&self.settings);
        }
        self.save_later(cx);
    }

    fn save_later(&mut self, cx: &mut Context<Self>) {
        self.from_elsewhere = false;
        if self.file.is_some() {
            let timer = cx.background_executor().timer(SAVE_DELAY);
            // Replacing the task cancels the previous countdown, so a burst costs one write.
            self.pending = Some(cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |s, cx| s.save(cx, Self::report));
            }));
        }
        cx.notify();
    }

    /// Cancels the waiting save and starts it now, in the background; nothing when every change
    /// is saved or the store is not writable. A failure emits SaveFailed (once).
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        self.pending = None;
        self.save(cx, Self::report);
    }

    // Detached, so a change made meanwhile starts its countdown without losing this outcome.
    // `failed` tells the error.
    fn save(
        &self,
        cx: &mut Context<Self>,
        failed: impl FnOnce(&mut Self, String, &mut Context<Self>) + 'static,
    ) {
        let Some(file) = self.file.clone().filter(|f| !f.settled()) else {
            return;
        };
        // Counted from here on, so a crash waits for the save.
        let in_flight = InFlight::start();
        let job = cx.background_spawn(async move {
            let _in_flight = in_flight;
            file.save()
        });
        cx.spawn(async move |this, cx| {
            let saved = job.await;
            let _ = this.update(cx, |s, cx| match saved {
                Ok(Some(read)) => s.show(read, cx),
                Ok(None) => {}
                Err(e) => failed(s, e.to_string(), cx),
            });
        })
        .detach();
    }

    /// Shows what another window saved, read in the background; skipped while a change made here
    /// waits, whose save does it. A file that is missing or broken changes nothing.
    pub fn reread(&self, cx: &mut Context<Self>) {
        let Some(file) = self.file.clone().filter(|f| f.settled()) else {
            return;
        };
        let job = cx.background_spawn(async move { file.reread() });
        cx.spawn(async move |this, cx| {
            if let Some(read) = job.await {
                let _ = this.update(cx, |s, cx| s.show(read, cx));
            }
        })
        .detach();
    }

    // Takes over the file's settings, which is no change of this window's, unless they are older
    // than what it shows.
    fn show(&mut self, read: FromDisk, cx: &mut Context<Self>) {
        let current = self.file.as_ref().is_some_and(|f| f.is_current(&read));
        if !current || read.stamp <= self.shown {
            return;
        }
        self.shown = read.stamp;
        if self.settings != read.settings {
            self.settings = read.settings;
            self.from_elsewhere = true;
            cx.notify();
        }
    }

    /// Whether the settings last changed because another window saved them, not by a change here.
    pub fn changed_elsewhere(&self) -> bool {
        self.from_elsewhere
    }

    // Reads the file now and once more a moment later.
    fn came_to_front(&mut self, cx: &mut Context<Self>) {
        self.reread(cx);
        let timer = cx.background_executor().timer(SECOND_LOOK);
        self.second_look = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |s, cx| s.reread(cx));
        }));
    }

    /// Some("not saved: no config folder") without a path; Some("not saved: settings.json
    /// could not be read") when not writable.
    pub fn not_saved(&self) -> Option<&'static str> {
        self.not_saved
    }

    /// The load's recovered message, once.
    pub fn take_startup_warning(&mut self) -> Option<String> {
        self.startup_warning.take()
    }

    fn report(&mut self, error: String, cx: &mut Context<Self>) {
        if !self.failure_reported {
            self.failure_reported = true;
            cx.emit(SettingsEvent::SaveFailed(error));
        }
    }
}

// The installed store and the subscriptions that live as long as the app.
struct Installed {
    store: Entity<SettingsStore>,
    _subscriptions: [Subscription; 2],
}
impl Global for Installed {}

/// Loads `path` (None: in memory) with `seed`, sets the global, applies, observes, and registers
/// `cx.on_app_quit` stopping live proxies; `quit_save` saves what waits then. A second call
/// returns the installed store unchanged.
pub fn install(path: Option<PathBuf>, seed: Appearance, cx: &mut App) -> Entity<SettingsStore> {
    install_with_wait(path, seed, LOCK_WAIT, cx)
}

/// As `install`, with saves that wait up to `wait` for another process that writes the file.
pub fn install_with_wait(
    path: Option<PathBuf>,
    seed: Appearance,
    wait: Duration,
    cx: &mut App,
) -> Entity<SettingsStore> {
    if let Some(store) = store(cx) {
        return store;
    }
    let (settings, not_saved, startup_warning) = match &path {
        Some(path) => {
            let load = settings::load(path, seed);
            let unread = "not saved: settings.json could not be read";
            (
                load.settings,
                (!load.writable).then_some(unread),
                load.recovered,
            )
        }
        None => {
            let mut settings = Settings::default();
            settings.appearance = seed;
            (settings, Some("not saved: no config folder"), None)
        }
    };
    let file = path
        .filter(|_| not_saved.is_none())
        .map(|path| Arc::new(SettingsFile::new(path, settings.clone(), wait)));
    let store = cx.new(|_| SettingsStore {
        settings,
        file,
        not_saved,
        shown: 0,
        from_elsewhere: false,
        pending: None,
        second_look: None,
        failure_reported: false,
        startup_warning,
    });
    let apply = |store: &Entity<SettingsStore>, cx: &mut App| {
        let current = store.read(cx).get().clone();
        settings::apply(&current, cx);
    };
    apply(&store, cx);
    let observe = cx.observe(&store, move |s, cx| apply(&s, cx));
    let quit = cx.on_app_quit(|_| {
        // The app is exiting, so blocking briefly here to stop live ProxyCommands is fine.
        dbento_core::stop_proxies();
        async {}
    });
    cx.set_global(Installed {
        store: store.clone(),
        _subscriptions: [observe, quit],
    });
    store
}

/// The installed store, else `install(None, seed, cx)`.
pub fn ensure(seed: Appearance, cx: &mut App) -> Entity<SettingsStore> {
    install(None, seed, cx)
}

/// The installed store, if any.
pub fn store(cx: &App) -> Option<Entity<SettingsStore>> {
    cx.try_global::<Installed>().map(|i| i.store.clone())
}

/// Has the installed store reread the file whenever `window` comes to the front, and save a
/// waiting change at once when it is left, so the window switched to can read it.
pub fn follow_front<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Subscription {
    cx.observe_window_activation(window, |_, window, cx| {
        let front = window.is_window_active();
        if let Some(store) = store(cx) {
            store.update(cx, |s, cx| match front {
                true => s.came_to_front(cx),
                false => s.flush(cx),
            });
        }
    })
}

/// The write a quit owes the settings: whatever is not saved yet, a save under way that fails
/// included. None when every change is saved.
pub(crate) fn quit_job(cx: &App) -> Option<Job> {
    let file = store(cx)?.read(cx).file.clone()?;
    (!file.settled()).then(|| -> Job {
        Box::new(move || {
            if let Err(e) = file.save() {
                report(&format!("cannot save settings.json: {e}"));
            }
        })
    })
}
