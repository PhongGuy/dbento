//! What a start offers of the crashes before it: one row with the newest report, to copy, to
//! dismiss, or to never see again, and the dialog that shows all of it before a browser opens.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use dbento_core::crash::Report;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, Entity, FontFeatures, Global,
    InteractiveElement as _, IntoElement as _, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div,
    px,
};

use super::files::{self, Claimed};
use crate::confirm::{
    ChoiceStyle, DIALOG_WIDTH, capped, capped_top, enter_closes, footer, frame, title_row,
    with_keys,
};
use crate::quit_save::Job;
use crate::scroll::ScrollArea as _;
use crate::settings_store::SettingsStore;
use crate::theme;
use crate::ui::{self, Notice, NoticeKind};
use crate::update_banner::{banner_row, label};

/// What the row says: a report is all that is known of the crash.
pub const CRASHED: &str = "Dbento crashed earlier. A report is ready.";

/// What the dialog says of its Open GitHub button.
pub const SENDS: &str = "Your browser sends this text to GitHub to fill in the form. \
    Nothing is posted until you submit it.";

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

    // The row stays here and after the browser, since the paste or the browser may yet fail.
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
    let (report, copy) = (notice.clone(), notice.clone());
    let (dismiss, never) = (notice.clone(), notice);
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
        .child(
            button("crash-report", "Report on GitHub")
                .on_click(move |_, window, cx| show_report(&report, window, cx)),
        )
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

/// What the dialog shows and hands over, made once as it opens: it stays right after the files
/// or the row are gone.
#[derive(Clone)]
struct Shown {
    text: SharedString,
    link: String,
    cut: Option<String>,
}

impl Shown {
    fn of(report: &Report) -> Shown {
        let cut = match report.lines_cut() {
            0 => None,
            1 => Some("1 stack line did not fit in the link. Copy details has it.".to_owned()),
            n => Some(format!(
                "{n} stack lines did not fit in the link. Copy details has them all."
            )),
        };
        Shown {
            text: report.text().into(),
            link: report.issue_url(),
            cut,
        }
    }
}

/// Opens the dialog with the whole report. Only its Open GitHub button opens the browser; that
/// and Copy details remove the files, while Cancel and Escape leave them.
fn show_report(notice: &Entity<CrashNotice>, window: &mut Window, cx: &mut App) {
    let Some(shown) = notice.read(cx).report().map(Shown::of) else {
        return;
    };
    let notice = notice.clone();
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            let frame = enter_closes(frame(dialog, DIALOG_WIDTH, None, cx));
            let (shown, notice) = (shown.clone(), notice.clone());
            capped(frame, capped_top(window), window, move |column, _, cx| {
                column.child(report_view(&shown, &notice, cx))
            })
        });
    });
}

fn report_view(shown: &Shown, notice: &Entity<CrashNotice>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let text = div()
        .id("crash-dialog-text")
        .role(Role::Label)
        // AT-SPI names a Label by its value.
        .aria_value(shown.text.clone())
        .aria_label(shown.text.clone())
        .test_support()
        .w_full()
        .font_family(theme.mono_font_family.clone())
        // The text as it is copied and sent: a ligature draws `<<` or `::` as something else.
        .font_features(FontFeatures::disable_ligatures())
        .text_size(theme.mono_font_size)
        .child(shown.text.clone());
    let says = label("crash-dialog-sends", SENDS.to_owned(), theme::dim(cx));
    let cut = shown
        .cut
        .clone()
        .map(|cut| label("crash-dialog-cut", cut, theme.foreground));
    v_flex()
        .id("crash-dialog")
        .aria_label("Crash report")
        .test_support()
        .flex_1()
        .min_h_0()
        .child(title_row(None, "Crash report", cx).flex_none())
        .child(
            v_flex()
                .flex_1()
                .min_h_0()
                .gap_2()
                .px_4()
                .py_2()
                .text_sm()
                .child(div().flex_none().child(says))
                .child(
                    div()
                        .id("crash-dialog-scroll")
                        .test_support()
                        .flex_1()
                        .min_h_0()
                        .max_h(px(360.))
                        .p_2()
                        // Clear of the bar, which lies over the text.
                        .pr_4()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme::code_edge(cx))
                        .bg(theme::editor_fill(cx))
                        .child(text)
                        .scrolls(ScrollbarAxis::Vertical)
                        .always_shown(),
                )
                .children(cut.map(|cut| div().flex_none().child(cut))),
        )
        .child(report_buttons(shown, notice, cx))
        .into_any_element()
}

fn report_buttons(shown: &Shown, notice: &Entity<CrashNotice>, cx: &App) -> Div {
    let (copied, copier) = (shown.text.clone(), notice.clone());
    let copy = ui::secondary(Button::new("crash-dialog-copy"))
        .label("Copy details")
        .h(px(32.))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copied.to_string()));
            copier.update(cx, |n, cx| n.remove_files(cx));
        });
    let cancel = with_keys(
        ui::secondary(Button::new("crash-dialog-cancel"))
            .label("Cancel")
            .h(px(32.)),
        Some("Esc"),
        ChoiceStyle::Neutral,
        cx,
    )
    .on_click(|_, window, cx| window.close_dialog(cx));
    let (link, opener) = (shown.link.clone(), notice.clone());
    let open = Button::new("crash-dialog-open")
        .primary()
        .label("Open GitHub")
        .h(px(32.))
        .on_click(move |_, window, cx| {
            cx.open_url(&link);
            opener.update(cx, |n, cx| n.remove_files(cx));
            window.close_dialog(cx);
        });
    footer(cx)
        .child(copy)
        .child(div().flex_1())
        .child(cancel)
        .child(open)
}
