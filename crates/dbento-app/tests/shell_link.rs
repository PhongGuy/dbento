//! The shell command's job and dialog, on a temp home and a temp bundle.
use crate::scroll_layout::wheel;
use crate::support::{self, Started, click_id, label_of, present, started, wait_real};
use dbento_app::palette::{Mode, PaletteCommand};
use dbento_app::shell_link::{self, ShellLinkAction, ShellLinkPaths};
use dbento_core::shell_link::{PATH_LINE, link_path};
use gpui_kit::base::actions::Confirm;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Pixels, SharedString, TestAppContext, px, size,
};
use std::path::{Path, PathBuf};

pub struct Link {
    pub s: Started,
    pub root: PathBuf,
    _dir: tempfile::TempDir,
}
impl Link {
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn cli(&self) -> PathBuf {
        self.root.join("Dbento.app/Contents/MacOS/dbento")
    }
}
/// The app with the shell command available, on a bundle and a home of its own.
pub fn linkable(cx: &mut TestAppContext) -> Link {
    linkable_in(cx, "")
}
/// [`linkable`] with the bundle and the home under `folder`.
fn linkable_in(cx: &mut TestAppContext, folder: &str) -> Link {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join(folder);
    let macos = root.join("Dbento.app/Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::create_dir(root.join("home")).unwrap();
    std::fs::write(macos.join("dbento"), b"cli").unwrap();
    let s = started(cx, support::TREE);
    let paths = ShellLinkPaths {
        exe: macos.join("dbento-app"),
        home: Some(root.join("home")),
    };
    cx.update(|cx| cx.set_global(paths));
    Link { s, root, _dir: dir }
}
fn run(cx: &mut TestAppContext, win: AnyWindowHandle, action: ShellLinkAction) {
    cx.update_window(win, |_, w, cx| shell_link::run(action, w, cx))
        .unwrap();
    wait_real(cx, "the shell command dialog", |cx| {
        present(cx, win, "shell-link-dialog")
    });
}
fn close(cx: &mut TestAppContext, win: AnyWindowHandle) {
    click_id(cx, win, "shell-link-close");
    cx.run_until_parked();
    assert!(
        !present(cx, win, "shell-link-dialog"),
        "Close left the dialog open"
    );
}
fn title(cx: &mut TestAppContext, win: AnyWindowHandle) -> String {
    label_of(cx, win, "shell-link-title").unwrap()
}
fn detail(cx: &mut TestAppContext, win: AnyWindowHandle) -> String {
    label_of(cx, win, "shell-link-detail").unwrap()
}
fn bounds_of(cx: &mut TestAppContext, win: AnyWindowHandle, id: &str) -> Bounds<Pixels> {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.find(SharedString::from(id.to_owned())).bounds()
    })
    .unwrap()
}
fn copied(cx: &mut TestAppContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|c| c.text())
}
fn shown(path: &Path) -> String {
    path.display().to_string()
}

#[gpui_kit::test]
fn installing_links_the_cli_and_offers_the_path_line(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    run(cx, win, ShellLinkAction::Install);
    let link = link_path(&l.home());
    assert_eq!(std::fs::read_link(&link).unwrap(), l.cli());
    assert_eq!(title(cx, win), "Shell command installed");
    let text = detail(cx, win);
    assert!(
        text.contains(&shown(&link)) && text.contains(&shown(&l.cli())),
        "{text}"
    );
    assert_eq!(
        label_of(cx, win, "shell-link-path").as_deref(),
        Some(PATH_LINE)
    );
    click_id(cx, win, "shell-link-copy");
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some(PATH_LINE)
    );
    assert!(
        present(cx, win, "shell-link-dialog"),
        "Copy closed the dialog"
    );
    close(cx, win);

    // A second install still shows the line: the app cannot know the terminal's PATH.
    run(cx, win, ShellLinkAction::Install);
    assert!(detail(cx, win).contains("already runs"));
    assert!(present(cx, win, "shell-link-path"));
}

#[gpui_kit::test]
fn repointing_names_the_old_target(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let link = link_path(&l.home());
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    let old = "/Applications/Old.app/Contents/MacOS/dbento";
    std::os::unix::fs::symlink(old, &link).unwrap();
    // The test's umask may leave the folder group-writable, which the install refuses.
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(
        link.parent().unwrap(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    run(cx, l.s.win, ShellLinkAction::Install);
    assert!(detail(cx, l.s.win).contains(&format!("instead of {old}.")));
}

#[gpui_kit::test]
fn removing_reports_both_ways_without_the_path_line(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    run(cx, win, ShellLinkAction::Remove);
    assert_eq!(title(cx, win), "No shell command to remove");
    close(cx, win);
    run(cx, win, ShellLinkAction::Install);
    close(cx, win);
    run(cx, win, ShellLinkAction::Remove);
    assert_eq!(title(cx, win), "Shell command removed");
    assert!(link_path(&l.home()).symlink_metadata().is_err());
    assert!(!present(cx, win, "shell-link-path"));
    assert!(!present(cx, win, "shell-link-copy"));
}

#[gpui_kit::test]
fn a_foreign_file_is_refused_with_its_path(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    run(cx, win, ShellLinkAction::Install);
    close(cx, win);
    let link = link_path(&l.home());
    std::fs::remove_file(&link).unwrap();
    std::fs::write(&link, b"mine").unwrap();
    for (action, want) in [
        (ShellLinkAction::Install, "Shell command not installed"),
        (ShellLinkAction::Remove, "Shell command not removed"),
    ] {
        run(cx, win, action);
        assert_eq!(title(cx, win), want);
        assert!(detail(cx, win).contains(&shown(&link)));
        assert!(!present(cx, win, "shell-link-path"));
        close(cx, win);
    }
    assert_eq!(std::fs::read(&link).unwrap(), b"mine");
}

#[gpui_kit::test]
fn a_missing_home_is_reported(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let exe = l.root.join("Dbento.app/Contents/MacOS/dbento-app");
    cx.update(|cx| cx.set_global(ShellLinkPaths { exe, home: None }));
    for action in [ShellLinkAction::Install, ShellLinkAction::Remove] {
        run(cx, l.s.win, action);
        assert_eq!(detail(cx, l.s.win), "no home folder was found");
        close(cx, l.s.win);
    }
}

#[gpui_kit::test]
fn without_the_paths_nothing_runs(cx: &mut TestAppContext) {
    let s = started(cx, support::TREE);
    assert!(
        !cx.update(|cx| shell_link::available(cx)),
        "only main sets the paths"
    );
    cx.update_window(s.win, |_, w, cx| {
        shell_link::run(ShellLinkAction::Install, w, cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!present(cx, s.win, "shell-link-dialog"));
}

#[gpui_kit::test]
fn the_dialog_fits_a_small_window(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    for (w, h) in [(1280., 800.), (480., 320.)] {
        cx.simulate_window_resize(win, size(px(w), px(h)));
        cx.run_until_parked();
        run(cx, win, ShellLinkAction::Install);
        let dialog = bounds_of(cx, win, "shell-link-dialog");
        let line = bounds_of(cx, win, "shell-link-path");
        let close_button = bounds_of(cx, win, "shell-link-close");
        assert!(
            dialog.left() >= px(0.) && dialog.right() <= px(w),
            "{w}x{h}: {dialog:?}"
        );
        assert!(
            dialog.top() >= px(0.) && dialog.bottom() <= px(h),
            "{w}x{h}: {dialog:?}"
        );
        assert!(
            line.left() >= dialog.left() && line.right() <= dialog.right(),
            "{w}x{h}: {line:?}"
        );
        assert!(
            close_button.bottom() <= dialog.bottom(),
            "{w}x{h}: {close_button:?}"
        );
        close(cx, win);
    }
}

#[gpui_kit::test]
fn a_long_path_in_a_small_window_scrolls_to_the_path_line(cx: &mut TestAppContext) {
    let l = linkable_in(cx, &"long-folder-name-".repeat(12));
    let win = l.s.win;
    cx.simulate_window_resize(win, size(px(480.), px(320.)));
    cx.run_until_parked();
    run(cx, win, ShellLinkAction::Install);
    wheel(cx, win, "shell-link-body", 0., -5000.);
    let body = bounds_of(cx, win, "shell-link-body");
    let line = bounds_of(cx, win, "shell-link-path");
    assert!(
        line.top() >= body.top() && line.bottom() <= body.bottom(),
        "{line:?} outside {body:?}"
    );
    click_id(cx, win, "shell-link-copy");
    assert_eq!(copied(cx).as_deref(), Some(PATH_LINE));
}

#[gpui_kit::test]
fn enter_on_copy_copies_and_keeps_the_dialog(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    run(cx, win, ShellLinkAction::Install);
    let focused = cx
        .update_window(win, |_, w, cx| {
            w.render_frame(cx);
            w.press("tab", cx);
            w.render_frame(cx);
            w.find("shell-link-copy").focused()
        })
        .unwrap();
    assert_eq!(focused, Some(true), "Tab did not reach Copy");
    cx.update_window(win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(copied(cx).as_deref(), Some(PATH_LINE));
    assert!(
        present(cx, win, "shell-link-dialog"),
        "Enter on Copy closed the dialog"
    );
}

#[gpui_kit::test]
fn close_holds_the_first_focus_and_enter_and_escape_close(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    for key in ["enter", "escape"] {
        run(cx, win, ShellLinkAction::Install);
        let focused = cx
            .update_window(win, |_, w, cx| {
                w.render_frame(cx);
                w.find("shell-link-close").focused()
            })
            .unwrap();
        assert_eq!(focused, Some(true), "before {key}");
        cx.update_window(win, |_, w, cx| w.press(key, cx)).unwrap();
        assert!(!present(cx, win, "shell-link-dialog"), "{key} left it open");
    }
}

// Its Close has the first focus and its Copy claims Enter, so the kit's fallback action is sent
// as it is for an Enter that neither takes.
#[gpui_kit::test]
fn an_enter_no_button_takes_closes_the_shell_command_dialog(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let win = l.s.win;
    run(cx, win, ShellLinkAction::Install);
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("shell-link-close").focused(), Some(true));
        w.dispatch_action(Box::new(Confirm { secondary: false }), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!present(cx, win, "shell-link-dialog"));
}

fn open_commands(cx: &mut TestAppContext, s: &Started, text: &str) {
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| sh.open_palette(Mode::Commands, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(s.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_palette_installs_and_removes(cx: &mut TestAppContext) {
    let l = linkable(cx);
    let link = link_path(&l.home());
    open_commands(cx, &l.s, "shell command");
    support::palette_pick(cx, l.s.win, "Install dbento shell command");
    wait_real(cx, "the link", |cx| {
        present(cx, l.s.win, "shell-link-dialog")
    });
    assert_eq!(std::fs::read_link(&link).unwrap(), l.cli());
    close(cx, l.s.win);
    open_commands(cx, &l.s, "shell command");
    support::palette_pick(cx, l.s.win, "Remove dbento shell command");
    wait_real(cx, "the removal", |cx| {
        present(cx, l.s.win, "shell-link-dialog")
    });
    assert!(link.symlink_metadata().is_err());
}

#[gpui_kit::test]
fn an_app_without_the_paths_offers_and_runs_nothing(cx: &mut TestAppContext) {
    let s = started(cx, support::TREE);
    open_commands(cx, &s, "shell command");
    let rows = support::palette_rows(cx, s.win);
    assert!(
        rows.iter().all(|r| !r.contains("shell command")),
        "{rows:?}"
    );
    cx.update_window(s.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    cx.run_until_parked();
    let shell = s.shell.clone();
    for cmd in [
        PaletteCommand::InstallShellCommand,
        PaletteCommand::RemoveShellCommand,
    ] {
        cx.update_window(s.win, |_, w, cx| {
            shell.update(cx, |sh, cx| sh.run_palette_command(cmd, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!present(cx, s.win, "shell-link-dialog"), "{cmd:?}");
    }
}
