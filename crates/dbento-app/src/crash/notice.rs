//! What a start offers of the crashes before it: one row with the newest report, to copy, to
//! dismiss, or to never see again.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use dbento_core::crash::Report;
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, Global, IntoElement as _,
    ParentElement as _, Role, StatefulInteractiveElement as _, Subscription, TestSupportExt as _,
    Window,
};

use super::files::{self, Claimed};
use crate::quit_save::Job;
use crate::settings_store::SettingsStore;
use crate::ui::{self, Notice, NoticeKind};
use crate::update_banner::{banner_row, label};

/// What the row says: a report is all that is known of the crash.
pub const CRASHED: &str = "Dbento crashed earlier. A report is ready.";

/// The reports earlier runs left, while their row shows.
pub struct CrashNotice {
    settings: Entity<SettingsStore>,
    // Kept in memory, so it can be copied again once its file is gone.
    report: Option<Report>,
    claimed: Vec<Claimed>,
    removal: Option<Removal>,
    _settings_changes: Subscription,
}

/// The files of a dealt-with report on their way out. The job and a quit may both take it on:
/// whoever comes second waits for the first and finds nothing left.
#[derive(Clone)]
struct Removal(Arc<Mutex<Vec<Claimed>>>);

impl Removal {
    fn run(self) {
        let mut files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        files.drain(..).for_each(Claimed::remove);
    }
}

struct Installed(Entity<CrashNotice>);
impl Global for Installed {}

/// Looks in the background for the reports in `dir` and offers the newest, or removes them all
/// while `settings` has crash reports off. A second call does nothing.
pub fn install(dir: PathBuf, settings: &Entity<SettingsStore>, cx: &mut App) {
    if cx.has_global::<Installed>() {
        return;
    }
    let notice = cx.new(|cx| {
        let claim = cx.background_spawn(async move { files::claim(&dir) });
        cx.spawn(async move |this, cx| {
            let claimed = claim.await;
            let _ = this.update(cx, |n: &mut CrashNotice, cx| n.found(claimed, cx));
        })
        .detach();
        CrashNotice {
            settings: settings.clone(),
            report: None,
            claimed: Vec::new(),
            removal: None,
            _settings_changes: cx.observe(settings, |n, _, cx| n.follow_settings(cx)),
        }
    });
    cx.set_global(Installed(notice));
}

/// The installed notice, if any.
pub fn global(cx: &App) -> Option<Entity<CrashNotice>> {
    cx.try_global::<Installed>().map(|i| i.0.clone())
}

/// What a quit owes the reports that were dealt with: their files gone, or the next start would
/// offer them again. None when there were none.
pub(crate) fn quit_job(cx: &App) -> Option<Job> {
    let removal = global(cx)?.read(cx).removal.clone()?;
    Some(Box::new(move || removal.run()))
}

impl CrashNotice {
    /// The newest report, while the row shows.
    pub fn report(&self) -> Option<&Report> {
        self.report.as_ref()
    }

    /// Takes the row down and removes every report it stood for.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.report = None;
        self.remove_files(cx);
        cx.notify();
    }

    fn found(&mut self, claimed: Vec<Claimed>, cx: &mut Context<Self>) {
        self.report = claimed.first().map(|c| c.report().clone());
        self.claimed = claimed;
        self.follow_settings(cx);
        cx.notify();
    }

    // Off means that no report is kept, whichever switch or window turned them off.
    fn follow_settings(&mut self, cx: &mut Context<Self>) {
        let on = self.settings.read(cx).get().crash_reports;
        if !on && self.report.is_some() {
            self.dismiss(cx);
        }
    }

    // Off the main thread, as the disk may be slow.
    fn remove_files(&mut self, cx: &App) {
        let claimed = std::mem::take(&mut self.claimed);
        if !claimed.is_empty() {
            let removal = Removal(Arc::new(Mutex::new(claimed)));
            self.removal = Some(removal.clone());
            cx.background_spawn(async move { removal.run() }).detach();
        }
    }

    // The row stays, since the paste may yet fail.
    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(report) = &self.report {
            cx.write_to_clipboard(ClipboardItem::new_string(report.text()));
            self.remove_files(cx);
        }
    }

    // The settings' change takes the row down.
    fn never(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let not_saved = self.settings.update(cx, |s, cx| {
            s.set_crash_reports(false, cx);
            s.not_saved()
        });
        if let Some(not_saved) = not_saved {
            let text = format!("Crash reports are off, but this is {not_saved}");
            let kind = NoticeKind::Warning;
            ui::notice(window, cx, Notice { text, kind });
        }
    }
}

/// The row that offers the report; None without one.
pub fn banner(cx: &App) -> Option<AnyElement> {
    let notice = global(cx)?;
    notice.read(cx).report()?;
    let (copy, dismiss, never) = (notice.clone(), notice.clone(), notice);
    let button =
        |id: &'static str, text: &'static str| ui::secondary(Button::new(id)).small().label(text);
    let row = banner_row("crash-banner", cx)
        .role(Role::Status)
        .aria_label(CRASHED)
        .test_support()
        .child(label(
            "crash-banner-text",
            CRASHED.to_owned(),
            cx.theme().foreground,
        ))
        .child(button("crash-report", "Report on GitHub"))
        .child(
            button("crash-copy", "Copy details")
                .on_click(move |_, _, cx| copy.update(cx, |n, cx| n.copy(cx))),
        )
        .child(
            button("crash-dismiss", "Dismiss")
                .on_click(move |_, _, cx| dismiss.update(cx, |n, cx| n.dismiss(cx))),
        )
        .child(
            button("crash-never", "Don't show again")
                .on_click(move |_, window, cx| never.update(cx, |n, cx| n.never(window, cx))),
        );
    Some(row.into_any_element())
}
