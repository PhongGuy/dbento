//! The macOS shell command from the app's side: running the install or removal off the main
//! thread and showing what came of it.

use std::path::PathBuf;

use gpui_kit::{App, Global, Window};

/// Where the running app and the user's home are. Present only where the app may manage the
/// shell command: main sets it on macOS, tests set it on a temp folder.
pub struct ShellLinkPaths {
    /// The running app's canonical executable.
    pub exe: PathBuf,
    /// The user's home folder, when the system names one.
    pub home: Option<PathBuf>,
}

impl Global for ShellLinkPaths {}

/// What to do with the shell command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellLinkAction {
    /// Link the bundled CLI into the home folder.
    Install,
    /// Take that link away.
    Remove,
}

/// Whether this app may manage the shell command.
pub fn available(cx: &App) -> bool {
    cx.has_global::<ShellLinkPaths>()
}

/// Runs `action` in the background, then shows its result in a dialog over `window`. Does
/// nothing without [`ShellLinkPaths`], and nothing on Windows.
pub fn run(action: ShellLinkAction, window: &mut Window, cx: &mut App) {
    #[cfg(unix)]
    unix::run(action, window, cx);
    #[cfg(not(unix))]
    let _ = (action, window, cx);
}

#[cfg(unix)]
mod unix {
    use std::cell::Cell;
    use std::path::Path;
    use std::rc::Rc;

    use dbento_core::shell_link::{
        InstallLinkError, Installed, PATH_LINE, RemoveLinkError, Removed, install, link_path,
        remove,
    };
    use gpui_kit::base::actions::Confirm;
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    use gpui_kit::component::scroll::ScrollbarAxis;
    use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{
        App, AppContext as _, ClipboardItem, InteractiveElement as _, IntoElement,
        ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
        TestSupportExt as _, Window, div, px,
    };

    use super::{ShellLinkAction, ShellLinkPaths};
    use crate::confirm::{
        ChoiceStyle, DIALOG_WIDTH, capped, capped_top, enter_closes, footer, frame, title_row,
        with_keys,
    };
    use crate::scroll::ScrollArea as _;
    use crate::{theme, ui};

    /// What leads into the boxed PATH line after an install.
    const PATH_HINT: &str = "If your terminal does not find dbento, add this line to your \
        shell's startup file and open a new terminal:";

    /// What the dialog says.
    #[derive(Clone)]
    struct Report {
        title: &'static str,
        detail: SharedString,
        /// Whether to offer the PATH line, which only helps once a link is in place.
        path_line: bool,
    }

    pub(super) fn run(action: ShellLinkAction, window: &mut Window, cx: &mut App) {
        let Some(paths) = cx.try_global::<ShellLinkPaths>() else {
            return;
        };
        let (exe, home) = (paths.exe.clone(), paths.home.clone());
        let job = cx.background_spawn(async move {
            match action {
                ShellLinkAction::Install => installed(&exe, home.as_deref()),
                ShellLinkAction::Remove => removed(home.as_deref()),
            }
        });
        window
            .spawn(cx, async move |cx| {
                let report = job.await;
                // A window closed meanwhile has nobody left to tell.
                let _ = cx.update(|window, cx| show(report, window, cx));
            })
            .detach();
    }

    fn installed(exe: &Path, home: Option<&Path>) -> Report {
        let done = home
            .ok_or(InstallLinkError::NoHome)
            .and_then(|home| Ok((link_path(home), install(exe, home)?)));
        let (link, done) = match done {
            Ok(done) => done,
            Err(e) => {
                return Report {
                    title: "Shell command not installed",
                    detail: e.to_string().into(),
                    path_line: false,
                };
            }
        };
        // Core links the CLI that sits beside the app's own executable in the bundle.
        let (link, cli) = (link.display(), exe.with_file_name("dbento"));
        let cli = cli.display();
        let says = match done {
            Installed::Created => format!("{link} now runs {cli}."),
            Installed::AlreadyLinked => format!("{link} already runs {cli}."),
            Installed::Repointed { previous } => {
                format!("{link} now runs {cli} instead of {}.", previous.display())
            }
            _ => format!("{link} runs {cli}."),
        };
        Report {
            title: "Shell command installed",
            detail: format!("{says} {PATH_HINT}").into(),
            path_line: true,
        }
    }

    fn removed(home: Option<&Path>) -> Report {
        let done = home
            .ok_or(RemoveLinkError::NoHome)
            .and_then(|home| Ok((link_path(home), remove(home)?)));
        let (title, detail) = match done {
            Ok((link, Removed::NotInstalled)) => (
                "No shell command to remove",
                format!("There is no {}.", link.display()),
            ),
            Ok((link, Removed::Removed { .. })) => (
                "Shell command removed",
                format!("Removed {}. The app is unchanged.", link.display()),
            ),
            Ok((link, _)) => (
                "Shell command removed",
                format!("{} is no longer installed.", link.display()),
            ),
            Err(e) => ("Shell command not removed", e.to_string()),
        };
        Report {
            title,
            detail: detail.into(),
            path_line: false,
        }
    }

    /// Opens the result dialog: `shell-link-dialog`, `shell-link-title` and `shell-link-detail`
    /// labelled with their text, `shell-link-path` with `shell-link-copy` when the report
    /// offers the PATH line, and `shell-link-close`. Enter and Escape close it.
    fn show(report: Report, window: &mut Window, cx: &mut App) {
        // Close takes the first focus once the first frame holding it is drawn.
        let (close_focus, focused) = (cx.focus_handle(), Rc::new(Cell::new(false)));
        window.open_dialog(cx, move |dialog, window, cx| {
            if !focused.replace(true) {
                let handle = close_focus.clone();
                window.defer(cx, move |window, cx| handle.focus(window, cx));
            }
            let room = crate::shell::content_size(window).width - px(32.);
            let frame = enter_closes(frame(dialog, DIALOG_WIDTH.min(room), None, cx));
            let (report, close_focus) = (report.clone(), close_focus.clone());
            capped(frame, capped_top(window), window, move |column, _, cx| {
                let close = with_keys(
                    ui::secondary(ui::accessibility_id(
                        Button::new("shell-link-close"),
                        "shell-link-close",
                    ))
                    .label("Close")
                    .h(px(32.))
                    .track_focus(&close_focus),
                    Some("Esc"),
                    ChoiceStyle::Neutral,
                    cx,
                )
                .on_click(|_, window, cx| window.close_dialog(cx));
                column.child(
                    v_flex()
                        .id("shell-link-dialog")
                        .aria_label(report.title)
                        .test_support()
                        .flex_1()
                        .min_h_0()
                        .child(
                            div()
                                .id("shell-link-title")
                                .aria_label(report.title)
                                .test_support()
                                .flex_none()
                                .child(title_row(None, report.title, cx)),
                        )
                        .child(
                            v_flex()
                                .id("shell-link-body")
                                .test_support()
                                .flex_1()
                                .min_h_0()
                                .gap_3()
                                .px_4()
                                .pt_2()
                                .pb_4()
                                .child(
                                    div()
                                        .id("shell-link-detail")
                                        .aria_label(report.detail.clone())
                                        .test_support()
                                        .flex_none()
                                        .text_sm()
                                        .text_color(theme::dim(cx))
                                        .whitespace_normal()
                                        .child(report.detail.clone()),
                                )
                                .when(report.path_line, |el| el.child(path_line(cx)))
                                .scrolls(ScrollbarAxis::Vertical),
                        )
                        .child(footer(cx).child(div().flex_1()).child(close)),
                )
            })
        });
    }

    fn copy_path_line(cx: &mut App) {
        cx.write_to_clipboard(ClipboardItem::new_string(PATH_LINE.to_owned()));
    }

    /// The boxed PATH line over a button that copies it.
    fn path_line(cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        v_flex()
            .flex_none()
            .gap_1()
            .child(
                div()
                    .id("shell-link-path")
                    .aria_label(PATH_LINE)
                    .test_support()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme::editor_fill(cx))
                    .font_family(theme.mono_font_family.clone())
                    .text_size(theme.mono_font_size)
                    .child(PATH_LINE),
            )
            .child(
                h_flex().child(div().flex_1()).child(
                    ui::accessibility_id(Button::new("shell-link-copy"), "shell-link-copy")
                        .ghost()
                        .xsmall()
                        .label("Copy")
                        .on_click(|_, _, cx| copy_path_line(cx))
                        // The dialog binds Enter to Confirm, which would close it instead.
                        .on_action(|_: &Confirm, _, cx| copy_path_line(cx)),
                ),
            )
    }
}
