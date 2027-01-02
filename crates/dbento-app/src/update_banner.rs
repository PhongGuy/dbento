//! The update banner under the title bar: the offered release, its links, Later and Skip,
//! and Download and restart with its progress, or the armed release with Cancel; an earlier
//! update that was not installed; and the "What's new" dialog over the offered release's notes.

use dbento_core::update::{
    DOWNLOAD_PAGE, RELEASES_URL, ReleaseEntry, ReleaseNotes, plain_text, release_notes_url,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, Div, ElementId, Entity, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, TestSupportExt as _, Window, div, px,
};

use crate::confirm::{DIALOG_WIDTH, dialog_top, enter_closes, footer, frame, title_row};
use crate::scroll::ScrollArea as _;
use crate::shell::Shell;
use crate::theme;
use crate::ui;
use crate::update_failure::{FailedUpdate, TEXT_CAP};
use crate::updates::{self, InstallPhase, NotesState, Updates};

/// The banner while the global updater has an offer or an update that failed earlier; None
/// without either. Its actions sit beside the text; in a narrow window a toast in the top right
/// corner may cover the last.
pub fn banner(shell: &Entity<Shell>, _window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    let updates = updates::global(cx)?;
    let u = updates.read(cx);
    let failure = u
        .failure()
        .map(|f| label("update-failure", failure_text(f), cx.theme().danger));
    let Some(offer) = u.offer().cloned() else {
        return failure.map(|says| failure_row(says, updates, cx));
    };
    let row = banner_row("update-banner", cx).test_support();
    // Armed, the release only waits for the quit, so Cancel is the one thing left to do.
    if u.armed() {
        let says = format!("Dbento {} installs when you quit", offer.version);
        let cancel = ui::secondary(Button::new("update-cancel"))
            .small()
            .label("Cancel")
            .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.disarm(cx)));
        let row = row
            .child(label("update-armed", says, cx.theme().foreground))
            .child(cancel);
        return Some(row.into_any_element());
    }
    let (can_install, phase) = (u.can_install(), u.install_phase().clone());
    let state = match &phase {
        InstallPhase::Downloading { received, total } => {
            // The last byte is followed by the check of the download and, on macOS, unpacking.
            let says = match received.saturating_mul(100).checked_div(*total) {
                Some(100..) => "Preparing the update".to_owned(),
                Some(percent) => format!("Downloading {percent}%"),
                None => "Downloading".to_owned(),
            };
            Some(label("update-progress", says, theme::dim(cx)))
        }
        InstallPhase::Failed(message) => Some(label(
            "update-install-error",
            format!("Update failed: {message}"),
            cx.theme().danger,
        )),
        InstallPhase::Idle => failure,
        InstallPhase::Ready => None,
    };
    let downloading = matches!(phase, InstallPhase::Downloading { .. });
    let whats_new = match u.notes_state() {
        NotesState::Loading | NotesState::Loaded(_) | NotesState::Failed(_) => {
            let updates = updates.clone();
            Some(
                ui::secondary(Button::new("update-whats-new"))
                    .small()
                    .label("What's new")
                    .on_click(move |_, window, cx| whats_new_dialog(updates.clone(), window, cx)),
            )
        }
        NotesState::Unavailable => None,
    };
    let notes = release_notes_url(&offer.version);
    let page = offer.download_page.clone();
    let (later, skip) = (updates.clone(), updates);
    let install = can_install.then(|| {
        let shell = shell.clone();
        Button::new("update-install")
            .small()
            .primary()
            .label("Download and restart")
            .disabled(downloading)
            .on_click(move |_, window, cx| updates::download_and_restart(&shell, window, cx))
    });
    let row = row
        .child(label(
            "update-banner-text",
            format!("Dbento {} is available", offer.version),
            cx.theme().foreground,
        ))
        .children(state)
        .children(whats_new)
        .child(link("update-notes", "Release notes", notes))
        .child(link("update-download-page", "Download page", page))
        .child(
            ui::secondary(Button::new("update-later"))
                .small()
                .label("Later")
                .on_click(move |_, _, cx| later.update(cx, |u, cx| u.later(cx))),
        )
        .child(
            ui::secondary(Button::new("update-skip"))
                .small()
                .label("Skip this version")
                .on_click(move |_, _, cx| skip.update(cx, |u, cx| u.skip(cx))),
        )
        .children(install);
    Some(row.into_any_element())
}

// The failure on a row of its own, for a start that offers nothing.
fn failure_row(says: AnyElement, updates: Entity<Updates>, cx: &App) -> AnyElement {
    let dismiss = ui::secondary(Button::new("update-failure-dismiss"))
        .small()
        .label("Dismiss")
        .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.dismiss_failure(cx)));
    banner_row("update-failure-banner", cx)
        .test_support()
        .child(says)
        .child(link(
            "update-failure-page",
            "Download page",
            DOWNLOAD_PAGE.to_owned(),
        ))
        .child(dismiss)
        .into_any_element()
}

// The record comes from a file any program could have edited, so it is cleaned and cut here.
fn failure_text(failed: &FailedUpdate) -> String {
    let cut = |s: &str| shown(s).chars().take(TEXT_CAP).collect::<String>();
    let version = cut(&failed.version);
    match &failed.reason {
        Some(reason) => format!("Dbento {version} could not be installed: {}", cut(reason)),
        None => format!("Dbento {version} is not installed here. The update did not finish."),
    }
}

/// An empty banner row with a line under it. It centres what it holds; a narrow window wraps that
/// onto more lines instead of clipping it, and a `flex_1` child wraps beside the others instead.
pub(crate) fn banner_row(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    h_flex()
        .id(id)
        .min_h(px(32.))
        .py_1()
        .flex_wrap()
        .flex_none()
        .items_center()
        .gap_2()
        .px_3()
        .border_b_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .text_sm()
}

/// A banner text with its own id, read out by its text.
pub(crate) fn label(id: impl Into<ElementId>, says: String, color: Hsla) -> AnyElement {
    let says = SharedString::from(says);
    // The text may shrink below its one-line width, so a narrow row wraps it.
    div()
        .id(id)
        .min_w_0()
        .flex_shrink(1.)
        .text_color(color)
        .role(Role::Label)
        // AT-SPI names a Label by its value.
        .aria_value(says.clone())
        .aria_label(says.clone())
        .test_support()
        .child(says)
        .into_any_element()
}

fn link(id: &'static str, text: &'static str, url: String) -> Button {
    ui::secondary(Button::new(id))
        .small()
        .label(text)
        .on_click(move |_, _, cx| cx.open_url(&url))
}

/// Opens the "What's new" dialog. It reads the notes every frame, so a dialog opened while
/// they load fills in once they land.
fn whats_new_dialog(updates: Entity<Updates>, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, window, cx| {
            let body: Vec<AnyElement> = match updates.read(cx).notes_state() {
                NotesState::Loading => vec![label(
                    "update-notes-loading",
                    "Loading release notes".to_owned(),
                    theme::dim(cx),
                )],
                NotesState::Failed(_) => vec![label(
                    "update-notes-failed",
                    "Release notes couldn't be loaded".to_owned(),
                    cx.theme().danger,
                )],
                NotesState::Loaded(notes) => notes_body(notes, cx),
                NotesState::Unavailable => Vec::new(),
            };
            let releases = ui::secondary(Button::new("update-notes-releases"))
                .label("Releases page")
                .h(px(32.))
                .on_click(|_, _, cx| cx.open_url(RELEASES_URL));
            let close = ui::secondary(Button::new("update-notes-close"))
                .label("Close")
                .h(px(32.))
                .on_click(|_, window, cx| window.close_dialog(cx));
            enter_closes(frame(dialog, DIALOG_WIDTH, None, cx))
                .margin_top(dialog_top(window))
                .child(
                    v_flex()
                        .id("update-notes-dialog")
                        .aria_label("What's new")
                        .test_support()
                        .child(title_row(None, "What's new", cx))
                        .child(
                            v_flex()
                                .id("update-notes-scroll")
                                .test_support()
                                .max_h(px(360.))
                                .gap_2()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .text_sm()
                                .children(body)
                                .scrolls(ScrollbarAxis::Vertical),
                        )
                        .child(
                            footer(cx)
                                .child(releases)
                                .child(div().flex_1())
                                .child(close),
                        ),
                )
        });
    });
}

// The releases newer than this build, newest first, each with its intro and grouped items;
// items and the issues under them show their number as text, never as a link.
fn notes_body(notes: &ReleaseNotes, cx: &App) -> Vec<AnyElement> {
    let between = notes.between(env!("CARGO_PKG_VERSION"));
    let mut body: Vec<AnyElement> = between
        .releases()
        .iter()
        .enumerate()
        .map(|(r, entry)| release(r, entry, cx))
        .collect();
    if between.older_on_release_page() {
        body.push(label(
            "update-notes-older",
            "Older changes are on the release page".to_owned(),
            theme::dim(cx),
        ));
    }
    body
}

fn release(r: usize, entry: &ReleaseEntry, cx: &App) -> AnyElement {
    let fg = cx.theme().foreground;
    let heading = match entry.date() {
        Some(date) => format!("Dbento {} ({})", shown(entry.version()), shown(date)),
        None => format!("Dbento {}", shown(entry.version())),
    };
    let intro = entry.intro().map(|intro| {
        label(
            SharedString::from(format!("update-notes-intro-{r}")),
            shown(intro),
            theme::dim(cx),
        )
    });
    let groups = entry.groups().iter().enumerate().map(|(g, group)| {
        let items = group.items().iter().enumerate().map(|(i, item)| {
            let issues = item.issues().iter().enumerate().map(|(n, issue)| {
                h_flex().pl_4().child(label(
                    SharedString::from(format!("update-notes-issue-{r}-{g}-{i}-{n}")),
                    bullet(issue.text(), issue.number()),
                    theme::dim(cx),
                ))
            });
            v_flex()
                .gap_1()
                .child(label(
                    SharedString::from(format!("update-notes-item-{r}-{g}-{i}")),
                    bullet(item.text(), item.pr()),
                    fg,
                ))
                .children(issues)
        });
        v_flex()
            .gap_1()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(label(
                SharedString::from(format!("update-notes-group-{r}-{g}")),
                shown(group.title()),
                fg,
            )))
            .children(items)
    });
    v_flex()
        .gap_2()
        .pt_2()
        .child(div().font_weight(FontWeight::SEMIBOLD).child(label(
            SharedString::from(format!("update-notes-release-{r}")),
            heading,
            fg,
        )))
        .children(intro)
        .children(groups)
        .into_any_element()
}

// One line of the list, with its pull request or issue number when it has one.
fn bullet(text: &str, number: Option<u64>) -> String {
    let number = number.map(|n| format!(" (#{n})")).unwrap_or_default();
    format!("\u{2022} {}{number}", shown(text))
}

// Plain text on one line: line and paragraph separators would break it like a newline.
fn shown(s: &str) -> String {
    plain_text(s).replace(['\u{2028}', '\u{2029}'], " ")
}
