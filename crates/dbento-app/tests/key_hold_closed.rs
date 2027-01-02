//! A dialog that Enter only closes gives the focus back at once: the next Enter acts where the
//! focus went, and the one that closed it, still held, does nothing more.
use crate::crash_notice::{RUN, report};
use crate::key_hold::{
    CLOSED, REPORTED, WAITS, down, focus, lines, name_dialog, off_the_buttons, repeats, settle,
    show, tap, up, write,
};
use crate::support::{Opened, click_id, init, opened_with, present, wait_real};
use crate::update_banner::offering_notes;
use dbento_app::confirm::{PickAsk, PickTone, ask_retarget, pick};
use dbento_app::crash::notice;
use dbento_app::palette::Mode;
use dbento_app::shell::Shell;
use dbento_app::ssh_prompt::ask_ssh_prompt;
use dbento_app::theme::Appearance;
use dbento_app::{settings_store, updates};
use dbento_core::SshPromptRequest;
use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Modifiers, TestAppContext, VisualTestContext,
    Window, point, px,
};

/// The element that shows a dialog is open, and how to open it.
type Closing = (&'static str, fn(&mut TestAppContext, &Opened));
/// Every dialog that Enter only closes.
const CLOSING: &[Closing] = &[
    // First, as the first app of a test is the one that looks for reports.
    ("crash-dialog", |cx, o| click_id(cx, o.win, "crash-report")),
    (CLOSED.0, |cx, o| drop(show(cx, o.win, CLOSED))),
    ("pick-connection-dialog", |cx, o| {
        let ask = PickAsk {
            tone: PickTone::Plain,
            title: "Open".into(),
            detail: "Where".into(),
            sql: None,
            rows: Vec::new(),
        };
        drop(cx.update_window(o.win, |_, w, cx| pick(ask, w, cx)));
    }),
    ("env-retarget-dialog", |cx, o| {
        drop(cx.update_window(o.win, |_, w, cx| ask_retarget(Vec::new(), w, cx)));
    }),
    ("update-notes-dialog", |cx, o| {
        click_id(cx, o.win, "update-whats-new")
    }),
    ("palette", |cx, o| {
        in_shell(cx, o, |s, w, cx| s.open_palette(Mode::All, w, cx));
    }),
    ("settings-dialog", |cx, o| {
        in_shell(cx, o, |s, w, cx| s.open_settings(w, cx));
    }),
    #[cfg(unix)]
    ("shell-link-dialog", |cx, o| {
        use dbento_app::shell_link::{ShellLinkAction, ShellLinkPaths, run};
        // Without a home the job touches no file and only reports that.
        let (exe, home) = (o.files.path().join("dbento-app"), None);
        cx.update(|cx| cx.set_global(ShellLinkPaths { exe, home }));
        cx.update_window(o.win, |_, w, cx| run(ShellLinkAction::Install, w, cx))
            .unwrap();
    }),
    // Its asker leaves while another dialog is above it, and that one then closes.
    ("ssh-prompt-withdrawn", |cx, o| {
        let asked = SshPromptRequest::new("tun", "a@h:22", None, "", "", &[("Code: ", true)]);
        let reply = cx.update_window(o.win, |_, w, cx| ask_ssh_prompt(&asked.unwrap(), w, cx));
        settle(cx, o.win);
        drop(show(cx, o.win, CLOSED));
        drop(reply);
        settle(cx, o.win);
        cx.update_window(o.win, |_, w, cx| w.close_dialog(cx))
            .unwrap();
    }),
];
fn in_shell(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    cx.update_window(o.win, |_, w, cx| o.shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
}
fn open_dialog(cx: &mut TestAppContext, win: AnyWindowHandle) -> bool {
    cx.update_window(win, |_, w, cx| w.has_active_dialog(cx))
        .unwrap()
}
/// The app with a tab open and a release to offer, or the crash to report that goes before it
/// where `id` is the crash dialog.
fn app(cx: &mut TestAppContext, id: &str, motion: bool) -> Opened {
    let crashed = id == "crash-dialog";
    init(cx);
    cx.update(|cx| {
        settings_store::ensure(Appearance::System, cx);
        updates::install(None, offering_notes(), cx);
    });
    let o = opened_with(cx, "", "", 0, |s| {
        if crashed {
            dbento_core::crash::write(&s.paths.crashes, RUN, &report(3)).unwrap();
        }
    });
    cx.update(|cx| {
        cx.set_reduce_motion(!motion);
        if let Some(notice) = notice::global(cx).filter(|_| !crashed) {
            notice.update(cx, |n, cx| n.dismiss(cx));
        }
    });
    let row = ["update-whats-new", "crash-report"][usize::from(crashed)];
    wait_real(cx, row, |cx| present(cx, o.win, row));
    o
}

#[gpui_kit::test]
fn a_second_enter_acts_where_the_focus_went(cx: &mut TestAppContext) {
    for (id, open) in CLOSING {
        for motion in [false, true] {
            let what = format!("{id}, motion: {motion}");
            let o = app(cx, id, motion);
            let e = write(cx, &o, "");
            let before = focus(cx, o.win);
            open(cx, &o);
            wait_real(cx, id, |cx| present(cx, o.win, *id));
            settle(cx, o.win);
            off_the_buttons(cx, o.win);
            tap(cx, o.win, "enter");
            assert!(!open_dialog(cx, o.win), "{what}: Enter closes it");
            assert_eq!(focus(cx, o.win), before, "{what}: the focus is back");
            assert_eq!(lines(cx, &e), 0, "{what}: that Enter is used up");
            tap(cx, o.win, "enter");
            assert_eq!(lines(cx, &e), 1, "{what}: the next one counts");
        }
    }
}

#[gpui_kit::test]
fn an_enter_held_on_after_closing_does_nothing(cx: &mut TestAppContext) {
    for (id, open) in CLOSING {
        for reported in REPORTED {
            let what = format!("{id}, reported as held: {reported}");
            let o = app(cx, id, false);
            let e = write(cx, &o, "");
            open(cx, &o);
            wait_real(cx, id, |cx| present(cx, o.win, *id));
            settle(cx, o.win);
            off_the_buttons(cx, o.win);
            down(cx, o.win, "enter", false);
            assert!(!open_dialog(cx, o.win), "{what}: Enter closes it");
            repeats(cx, o.win, "enter", reported);
            up(cx, o.win, "enter");
            assert_eq!(lines(cx, &e), 0, "{what}");
            tap(cx, o.win, "enter");
            assert_eq!(lines(cx, &e), 1, "{what}: a fresh one counts");
        }
    }
}

#[gpui_kit::test]
fn an_enter_held_on_closes_one_of_a_stack(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = app(cx, "", false);
        let under = name_dialog(cx, o.win, "under");
        drop(show(cx, o.win, CLOSED));
        off_the_buttons(cx, o.win);
        down(cx, o.win, "enter", false);
        assert!(!present(cx, o.win, CLOSED.0));
        repeats(cx, o.win, "enter", reported);
        up(cx, o.win, "enter");
        assert_eq!(under.try_recv(), WAITS, "reported as held: {reported}");
        tap(cx, o.win, "enter");
        assert_eq!(under.try_recv(), Ok("under".into()));
    }
}

#[gpui_kit::test]
fn settings_closed_any_way_drops_its_recording_and_opens_again(cx: &mut TestAppContext) {
    use dbento_app::settings_dialog::RecordSlot;
    for way in ["enter", "escape", "settings-close", "outside"] {
        let o = app(cx, "", false);
        let view =
            |cx: &mut TestAppContext| o.shell.read_with(cx, |s, _| s.settings_view().cloned());
        in_shell(cx, &o, |s, w, cx| s.open_settings(w, cx));
        settle(cx, o.win);
        click_id(cx, o.win, "settings-nav-keyboard");
        // GPUI reports no blur in an inactive window, and test windows open inactive.
        cx.update_window(o.win, |_, w, _| w.activate_window())
            .unwrap();
        cx.run_until_parked();
        let settings = view(cx).unwrap();
        cx.update_window(o.win, |_, w, cx| {
            settings.update(cx, |v, cx| {
                v.start_recording("tabs.new", RecordSlot::Add, w, cx)
            });
        })
        .unwrap();
        settle(cx, o.win);
        let recording =
            |cx: &mut TestAppContext| settings.read_with(cx, |v, _| v.recording().is_some());
        assert!(recording(cx), "{way}");
        match way {
            // A recording takes every key, so these close Settings once the focus has left it.
            "enter" | "escape" => {
                off_the_buttons(cx, o.win);
                assert!(!recording(cx), "{way}: the focus has left the recorder");
                tap(cx, o.win, way);
            }
            "outside" => {
                let mut window = VisualTestContext::from_window(o.win, cx);
                let bottom = window.update(|w, _| w.viewport_size().height);
                window.simulate_click(point(px(4.), bottom - px(4.)), Modifiers::default());
            }
            button => click_id(cx, o.win, button),
        }
        assert!(!open_dialog(cx, o.win), "{way}: closed");
        assert!(view(cx).is_none(), "{way}: the shell let it go");
        assert!(!recording(cx), "{way}: the recording is cancelled");
        in_shell(cx, &o, |s, w, cx| s.open_settings(w, cx));
        settle(cx, o.win);
        assert!(
            present(cx, o.win, "settings-dialog"),
            "{way}: it opens again"
        );
    }
}
