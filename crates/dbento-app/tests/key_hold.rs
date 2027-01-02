//! Enter, Space or Escape held down while a dialog opens or closes does nothing more until it is
//! let go. A fresh press counts at once, unless the release before it may have gone unheard.
use crate::query_params::first;
use crate::support::{
    Opened, click_id, label_of, launched, opened, palette_rows, present, wait_real,
};
use async_channel::{Receiver, TryRecvError};
use dbento_app::ai_check::ask_ai_password;
use dbento_app::confirm::{self, Ask, Choice, TextAsk, ask_text, frame};
use dbento_app::export_dialog::{ExportAsk, ask_export};
use dbento_app::palette::Mode;
use dbento_app::params_dialog::{ParamRow, ask_params};
use dbento_app::ssh_prompt::ask_ssh_prompt;
use dbento_app::target_pick::{TargetAsk, pick_target};
use dbento_core::SshPromptRequest;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{EditorState, Textarea, TextareaState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, FocusHandle, InputEvent as _,
    InteractiveElement as _, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ParentElement as _,
    TestAppContext, TestSupportExt as _, VisualTestContext, Window, div, px,
};
use std::rc::Rc;
use std::time::Duration;

/// What the platform says of a repeat: X11 reports it as one more fresh press.
pub(crate) const REPORTED: [bool; 2] = [true, false];
/// Past the kit's wait before a closed dialog hands the focus back.
const FOCUS_BACK: Duration = Duration::from_millis(300);

fn stroke(cx: &TestAppContext, key: &str) -> Keystroke {
    let os = cx.read(|cx| cx.platform_info().os);
    Keystroke::parse_with_os(key, os).unwrap()
}
pub(crate) fn down(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str, is_held: bool) {
    let event = KeyDownEvent {
        keystroke: stroke(cx, key),
        is_held,
        prefer_character_input: false,
    };
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.dispatch_event(event.to_platform_input(), cx);
    })
    .unwrap();
    cx.run_until_parked();
}
pub(crate) fn up(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    let event = KeyUpEvent {
        keystroke: stroke(cx, key),
    };
    cx.update_window(win, |_, w, cx| {
        w.dispatch_event(event.to_platform_input(), cx);
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}
pub(crate) fn tap(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    down(cx, win, key, false);
    up(cx, win, key);
}
/// Three repeats, each with a frame of its own.
pub(crate) fn repeats(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str, reported: bool) {
    for _ in 0..3 {
        down(cx, win, key, reported);
    }
}
fn modifiers(cx: &mut TestAppContext, win: AnyWindowHandle, held: Modifiers) {
    VisualTestContext::from_window(win, cx).simulate_modifiers_change(held);
}
/// Draws the frames a dialog's first focus takes to settle.
pub(crate) fn settle(cx: &mut TestAppContext, win: AnyWindowHandle) {
    for _ in 0..3 {
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}
pub(crate) fn wait(cx: &mut TestAppContext, win: AnyWindowHandle, time: Duration) {
    cx.executor().advance_clock(time);
    settle(cx, win);
}

fn editor(cx: &mut TestAppContext, o: &Opened) -> Entity<EditorState> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone())
}
/// Puts `sql` in the editor, the caret at its start and the focus in it.
pub(crate) fn write(cx: &mut TestAppContext, o: &Opened, sql: &str) -> Entity<EditorState> {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let e = editor(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(sql, w, cx));
        e.update(cx, |e, cx| {
            e.set_selected_range(0..0, cx);
            e.focus(w, cx);
        });
    })
    .unwrap();
    settle(cx, o.win);
    e
}
pub(crate) fn lines(cx: &mut TestAppContext, e: &Entity<EditorState>) -> usize {
    e.read_with(cx, |e, _| e.value().matches('\n').count())
}
fn run_id(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.model(cx).read_with(cx, |m, _| m.run_id())
}

/// Opens the name dialog holding `text`; its Enter sends that.
pub(crate) fn name_dialog(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    text: &str,
) -> Receiver<String> {
    let reply = cx
        .update_window(win, |_, w, cx| ask_name(text, w, cx))
        .unwrap();
    settle(cx, win);
    let open = cx.update_window(win, |_, w, cx| w.has_active_dialog(cx));
    assert!(open.unwrap(), "the name dialog opened");
    reply
}
fn ask_name(text: &str, w: &mut Window, cx: &mut App) -> Receiver<String> {
    let spec = TextAsk {
        title: "Name".into(),
        hint: "A name".into(),
        ok: "Save".into(),
        initial: text.to_owned(),
        check: Rc::new(|_| None),
    };
    ask_text(spec, w, cx)
}
fn question() -> Ask {
    Ask {
        title: "Other".into(),
        detail: None,
        sql: None,
        language: "sql",
        choices: vec![Choice {
            id: "other-yes",
            label: "Yes".into(),
            danger: false,
        }],
        default: 0,
        cancel: 0,
    }
}
pub(crate) const WAITS: Result<String, TryRecvError> = Err(TryRecvError::Empty);

/// The prompt a held key opened stays and runs nothing; a fresh Enter then runs it once.
fn prompt_waits(cx: &mut TestAppContext, o: &Opened, was: u64, what: &str) {
    assert!(present(cx, o.win, "params-dialog"), "{what}: it stays open");
    assert_eq!(run_id(cx, o), was, "{what}: nothing ran");
    tap(cx, o.win, "enter");
    o.idle(cx);
    assert!(!present(cx, o.win, "params-dialog"), "{what}");
    assert_eq!(run_id(cx, o), was + 1, "{what}: a fresh Enter runs once");
    assert_eq!(first(cx, o), Some(Some(String::new())), "{what}");
}

#[gpui_kit::test]
fn a_held_enter_on_the_editors_menu_never_answers_the_parameters(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = opened(cx, "", "", 0);
        write(cx, &o, "SELECT :n AS v");
        let was = run_id(cx, &o);
        tap(cx, o.win, "shift-f10");
        assert!(present(cx, o.win, "editor-menu-run"));
        tap(cx, o.win, "down");
        down(cx, o.win, "enter", false);
        wait_real(cx, "the prompt", |cx| present(cx, o.win, "params-dialog"));
        settle(cx, o.win);
        repeats(cx, o.win, "enter", reported);
        up(cx, o.win, "enter");
        prompt_waits(cx, &o, was, &format!("reported as held: {reported}"));
    }
}

#[gpui_kit::test]
fn a_held_run_key_never_answers_the_parameters(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    let path = files.path().join("keymap.json");
    // Both are bound on every platform, so each one's modifier is tried everywhere.
    let keys = r#"{"query.run_statement": ["ctrl-enter", "super-enter"]}"#;
    std::fs::write(&path, keys).unwrap();
    for (key, held) in [
        ("ctrl-enter", Modifiers::control()),
        ("super-enter", Modifiers::command()),
    ] {
        for reported in REPORTED {
            let o = opened(cx, "", "", 0);
            let problem = cx.update(|cx| dbento_app::keymap::install_user(Some(path.clone()), cx));
            assert_eq!(problem, None);
            write(cx, &o, "SELECT :n AS v");
            let was = run_id(cx, &o);
            modifiers(cx, o.win, held);
            down(cx, o.win, key, false);
            wait_real(cx, "the prompt", |cx| present(cx, o.win, "params-dialog"));
            settle(cx, o.win);
            down(cx, o.win, key, reported);
            modifiers(cx, o.win, Modifiers::default());
            repeats(cx, o.win, "enter", reported);
            up(cx, o.win, "enter");
            prompt_waits(cx, &o, was, &format!("{key}, reported as held: {reported}"));
        }
    }
}

// macOS reports no release of a key pressed with Cmd, so only two seconds without a press tell.
#[gpui_kit::test]
fn a_run_key_whose_release_is_never_told_leaves_enter_alive(cx: &mut TestAppContext) {
    for (gap, left) in [(1999, 0), (2000, 1)] {
        let o = opened(cx, "", "", 0);
        down(cx, o.win, "super-enter", false);
        let reply = name_dialog(cx, o.win, "one");
        wait(cx, o.win, Duration::from_millis(gap));
        down(cx, o.win, "enter", false);
        assert_eq!(reply.len(), left, "{gap} ms");
    }
}

/// The answers a dialog has sent, counted without taking them.
pub(crate) type Sent = Box<dyn Fn() -> usize>;
/// A dialog some work opens late: the element that shows it is open, and how to open it.
pub(crate) type Opener = (&'static str, fn(&mut Window, &mut App) -> Sent);
/// Every dialog whose Enter sends an answer.
const ANSWERED: [Opener; 6] = [
    ("ssh-prompt-field-0", |w, cx| {
        let asked = SshPromptRequest::new("tun", "a@h:22", None, "", "", &[("Code: ", true)]);
        sent(ask_ssh_prompt(&asked.unwrap(), w, cx))
    }),
    ("ai-password-field", |w, cx| {
        sent(ask_ai_password("pg", "reader", w, cx))
    }),
    ("export-dialog", |w, cx| {
        let ask = ExportAsk {
            insert: false,
            initial: dbento_core::export::ExportFormatKind::Csv,
            loaded_rows: 2,
            filtered: false,
            whole: None,
        };
        sent(ask_export(ask, w, cx))
    }),
    ("save-name", |w, cx| sent(ask_name("one", w, cx))),
    ("params-dialog", |w, cx| {
        let row = ParamRow {
            label: ":n".into(),
            prefill: None,
        };
        sent(ask_params(vec![row], w, cx).0)
    }),
    ("confirm-dialog", |w, cx| {
        sent(confirm::ask(question(), w, cx))
    }),
];
/// A dialog that Enter closes with nothing picked.
pub(crate) const CLOSED: Opener = ("target-dialog", |w, cx| {
    let ask = TargetAsk {
        title: "Open".into(),
        preview: None,
        groups: Vec::new(),
        choose: "Choose".into(),
    };
    sent(pick_target(ask, w, cx))
});
fn sent<T: 'static>(reply: Receiver<T>) -> Sent {
    Box::new(move || reply.len())
}
/// Opens `dialog` on top and lets its first focus settle.
pub(crate) fn show(cx: &mut TestAppContext, win: AnyWindowHandle, (id, open): Opener) -> Sent {
    let top = |cx: &mut TestAppContext| {
        cx.update_window(win, |_, w, cx| w.active_dialog(cx))
            .unwrap()
    };
    let under = top(cx);
    let sent = cx.update_window(win, |_, w, cx| open(w, cx)).unwrap();
    settle(cx, win);
    assert_ne!(top(cx), under, "{id} opened");
    sent
}
/// Clicks the title bar, which takes the focus off a dialog's buttons, so the dialog itself gets
/// Enter.
pub(crate) fn off_the_buttons(cx: &mut TestAppContext, win: AnyWindowHandle) {
    let bar = gpui_kit::point(px(300.), px(10.));
    VisualTestContext::from_window(win, cx).simulate_click(bar, Modifiers::default());
    settle(cx, win);
}
pub(crate) fn focus(cx: &mut TestAppContext, win: AnyWindowHandle) -> Option<FocusHandle> {
    cx.update_window(win, |_, w, cx| w.focused(cx)).unwrap()
}

#[gpui_kit::test]
fn a_dialog_that_opens_under_a_held_enter_waits_for_a_fresh_one(cx: &mut TestAppContext) {
    for (id, open) in ANSWERED.into_iter().chain([CLOSED]) {
        for reported in REPORTED {
            let what = format!("{id}, reported as held: {reported}");
            let o = opened(cx, "", "", 0);
            let e = write(cx, &o, "");
            down(cx, o.win, "enter", false);
            repeats(cx, o.win, "enter", reported);
            assert_eq!(lines(cx, &e), 4, "{what}: typed into the editor");
            let sent = show(cx, o.win, (id, open));
            repeats(cx, o.win, "enter", reported);
            up(cx, o.win, "enter");
            assert!(present(cx, o.win, id), "{what}: it stays open");
            assert_eq!(sent(), 0, "{what}");
            tap(cx, o.win, "enter");
            assert!(!present(cx, o.win, id), "{what}: a fresh Enter answers");
            assert_eq!(lines(cx, &e), 4, "{what}");
        }
    }
}

#[gpui_kit::test]
fn a_held_enter_answers_one_of_two_stacked_dialogs(cx: &mut TestAppContext) {
    for motion in [false, true] {
        for reported in REPORTED {
            let what = format!("motion: {motion}, reported as held: {reported}");
            let o = launched(cx, "", "");
            cx.update(|cx| cx.set_reduce_motion(!motion));
            let under = name_dialog(cx, o.win, "under");
            let over = name_dialog(cx, o.win, "over");
            down(cx, o.win, "enter", false);
            assert_eq!(over.try_recv(), Ok("over".into()), "{what}");
            wait(cx, o.win, FOCUS_BACK);
            repeats(cx, o.win, "enter", reported);
            up(cx, o.win, "enter");
            assert_eq!(under.try_recv(), WAITS, "{what}");
            tap(cx, o.win, "enter");
            assert_eq!(under.try_recv(), Ok("under".into()), "{what}");
        }
    }
}

#[gpui_kit::test]
fn a_held_enter_answers_one_of_two_dialogs_in_a_row(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = launched(cx, "", "");
        let one = name_dialog(cx, o.win, "one");
        down(cx, o.win, "enter", false);
        assert_eq!(one.try_recv(), Ok("one".into()));
        let two = name_dialog(cx, o.win, "two");
        repeats(cx, o.win, "enter", reported);
        up(cx, o.win, "enter");
        assert_eq!(two.try_recv(), WAITS, "reported as held: {reported}");
        tap(cx, o.win, "enter");
        assert_eq!(two.try_recv(), Ok("two".into()));
    }
}

#[gpui_kit::test]
fn a_held_escape_closes_one_of_a_stack(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = launched(cx, "", "");
        let under = name_dialog(cx, o.win, "under");
        let over = name_dialog(cx, o.win, "over");
        down(cx, o.win, "escape", false);
        wait(cx, o.win, FOCUS_BACK);
        assert_eq!(over.try_recv(), Err(TryRecvError::Closed));
        repeats(cx, o.win, "escape", reported);
        up(cx, o.win, "escape");
        assert!(present(cx, o.win, "save-name"), "held: {reported}");
        assert_eq!(under.try_recv(), WAITS, "reported as held: {reported}");
        tap(cx, o.win, "escape");
        assert!(!present(cx, o.win, "save-name"), "a fresh one closes it");
    }
}

#[gpui_kit::test]
fn a_held_space_never_clicks_a_button_that_took_the_focus(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = opened(cx, "", "", 0);
        write(cx, &o, "");
        down(cx, o.win, "space", false);
        let reply = cx
            .update_window(o.win, |_, w, cx| confirm::ask(question(), w, cx))
            .unwrap();
        settle(cx, o.win);
        let focused = cx.update_window(o.win, |_, w, _| w.find("other-yes").focused());
        assert_eq!(focused.unwrap(), Some(true));
        repeats(cx, o.win, "space", reported);
        up(cx, o.win, "space");
        assert!(reply.try_recv().is_err(), "reported as held: {reported}");
        assert!(present(cx, o.win, "other-yes"));
        tap(cx, o.win, "space");
        assert_eq!(reply.try_recv(), Ok(0), "a fresh Space clicks it");
    }
}

#[gpui_kit::test]
fn a_dialog_opened_by_a_click_takes_only_a_fresh_enter(cx: &mut TestAppContext) {
    for held in [None, Some(true), Some(false)] {
        let o = opened(cx, "", "", 0);
        o.run(cx, "SELECT 1 AS one");
        o.idle(cx);
        wait_real(cx, "the row", |cx| {
            label_of(cx, o.win, "cell-0-0").as_deref() == Some("1")
        });
        write(cx, &o, "");
        if held.is_some() {
            down(cx, o.win, "enter", false);
        }
        click_id(cx, o.win, "result-export");
        settle(cx, o.win);
        assert!(present(cx, o.win, "export-dialog"));
        if let Some(reported) = held {
            repeats(cx, o.win, "enter", reported);
            up(cx, o.win, "enter");
            assert!(present(cx, o.win, "export-dialog"), "{held:?}");
            assert!(!cx.did_prompt_for_new_path(), "{held:?}");
        }
        tap(cx, o.win, "enter");
        assert!(!present(cx, o.win, "export-dialog"), "{held:?}");
        assert!(cx.did_prompt_for_new_path(), "{held:?}");
        cx.simulate_new_path_selection(|_| None);
    }
}

#[gpui_kit::test]
fn only_a_modifier_keeps_the_hold(cx: &mut TestAppContext) {
    for by in ["modifier", "key", "window"] {
        let o = opened(cx, "", "", 0);
        cx.update_window(o.win, |_, w, _| w.activate_window())
            .unwrap();
        write(cx, &o, "");
        down(cx, o.win, "enter", false);
        let reply = name_dialog(cx, o.win, "one");
        down(cx, o.win, "enter", false);
        assert_eq!(reply.try_recv(), WAITS, "{by}: still held");
        match by {
            "modifier" => {
                modifiers(cx, o.win, Modifiers::shift());
                modifiers(cx, o.win, Modifiers::default());
            }
            "key" => tap(cx, o.win, "left"),
            _ => {
                VisualTestContext::from_window(o.win, cx).deactivate_window();
                cx.update_window(o.win, |_, w, _| w.activate_window())
                    .unwrap();
            }
        }
        settle(cx, o.win);
        down(cx, o.win, "enter", false);
        let kept = by == "modifier";
        assert_eq!(
            reply.try_recv(),
            if kept { WAITS } else { Ok("one".into()) }
        );
    }
}

#[gpui_kit::test]
fn another_keys_release_leaves_the_hold(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write(cx, &o, "");
    down(cx, o.win, "enter", false);
    let reply = name_dialog(cx, o.win, "one");
    up(cx, o.win, "d");
    down(cx, o.win, "enter", false);
    assert_eq!(reply.try_recv(), WAITS);
}

// What had the focus before the dialog is gone, so nothing takes it as the dialog leaves, and the
// release of the press that closed the dialog reaches nobody. Without motion the dialog's own
// focus lasts until the next frame, so there it is dropped by hand.
#[gpui_kit::test]
fn a_release_nothing_saw_is_taken_for_granted_after_two_seconds(cx: &mut TestAppContext) {
    for motion in [false, true] {
        for reported in REPORTED {
            for (gap, typed) in [(1999, 0), (2000, 1)] {
                let what = format!("{gap} ms, motion: {motion}, reported as held: {reported}");
                let o = opened(cx, "", "", 0);
                cx.update(|cx| cx.set_reduce_motion(!motion));
                let e = write(cx, &o, "");
                cx.update_window(o.win, |_, w, cx| cx.focus_handle().focus(w, cx))
                    .unwrap();
                drop(show(cx, o.win, CLOSED));
                off_the_buttons(cx, o.win);
                down(cx, o.win, "enter", false);
                if !motion {
                    cx.update_window(o.win, |_, w, cx| w.blur(cx)).unwrap();
                }
                assert_eq!(focus(cx, o.win), None, "{what}");
                up(cx, o.win, "enter");
                wait(cx, o.win, Duration::from_millis(gap));
                assert!(!present(cx, o.win, CLOSED.0), "{what}");
                cx.update_window(o.win, |_, w, cx| e.update(cx, |e, cx| e.focus(w, cx)))
                    .unwrap();
                down(cx, o.win, "enter", reported);
                assert_eq!(lines(cx, &e), typed, "{what}");
            }
        }
    }
}

// Quick presses, with the clock standing still: every one of these closes lets the release be
// heard.

#[gpui_kit::test]
fn two_escapes_close_two_stacked_dialogs(cx: &mut TestAppContext) {
    for motion in [false, true] {
        let o = launched(cx, "", "");
        cx.update(|cx| cx.set_reduce_motion(!motion));
        let under = name_dialog(cx, o.win, "under");
        let over = name_dialog(cx, o.win, "over");
        tap(cx, o.win, "escape");
        assert_eq!((over.len(), under.len()), (0, 0));
        tap(cx, o.win, "escape");
        let open = cx.update_window(o.win, |_, w, cx| w.has_active_dialog(cx));
        assert!(!open.unwrap(), "motion: {motion}");
    }
}

#[gpui_kit::test]
fn two_enters_answer_two_stacked_dialogs(cx: &mut TestAppContext) {
    for motion in [false, true] {
        let o = launched(cx, "", "");
        cx.update(|cx| cx.set_reduce_motion(!motion));
        let under = name_dialog(cx, o.win, "under");
        let over = name_dialog(cx, o.win, "over");
        tap(cx, o.win, "enter");
        assert_eq!(over.try_recv(), Ok("over".into()), "motion: {motion}");
        assert_eq!(under.try_recv(), WAITS, "motion: {motion}");
        tap(cx, o.win, "enter");
        assert_eq!(under.try_recv(), Ok("under".into()), "motion: {motion}");
    }
}

#[gpui_kit::test]
fn enter_in_the_palette_then_in_the_editor_adds_a_line(cx: &mut TestAppContext) {
    for motion in [false, true] {
        let o = opened(cx, "", "", 0);
        cx.update(|cx| cx.set_reduce_motion(!motion));
        let e = write(cx, &o, "SELECT 1");
        let shell = o.shell.clone();
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_palette(Mode::Commands, w, cx))
        })
        .unwrap();
        settle(cx, o.win);
        cx.update_window(o.win, |_, w, cx| w.input("toggle comment", cx))
            .unwrap();
        wait_real(cx, "the command", |cx| {
            let first = palette_rows(cx, o.win).into_iter().next();
            first.is_some_and(|row| row.to_lowercase().contains("comment"))
        });
        tap(cx, o.win, "enter");
        let text = |cx: &mut TestAppContext| e.read_with(cx, |e, _| e.value().to_string());
        assert_eq!(text(cx), "-- SELECT 1", "motion: {motion}: the command ran");
        tap(cx, o.win, "enter");
        assert_eq!(lines(cx, &e), 1, "motion: {motion}");
    }
}

#[gpui_kit::test]
fn enter_answers_a_dialog_once_and_gives_the_focus_back(cx: &mut TestAppContext) {
    for motion in [false, true] {
        for dialog in ANSWERED {
            let what = format!("{}, motion: {motion}", dialog.0);
            let o = launched(cx, "", "");
            cx.update(|cx| cx.set_reduce_motion(!motion));
            let under = name_dialog(cx, o.win, "under");
            let before = focus(cx, o.win);
            assert!(before.is_some(), "{what}");
            let sent = show(cx, o.win, dialog);
            if matches!(dialog.0, "export-dialog" | "confirm-dialog") {
                off_the_buttons(cx, o.win);
            }
            down(cx, o.win, "enter", false);
            assert_eq!(sent(), 1, "{what}: answered");
            assert_eq!(focus(cx, o.win), before, "{what}: the focus is back");
            up(cx, o.win, "enter");
            assert_eq!(under.try_recv(), WAITS, "{what}: only this one closed");
            tap(cx, o.win, "enter");
            assert_eq!(sent(), 1, "{what}: once");
            assert_eq!(under.try_recv(), Ok("under".into()), "{what}");
        }
    }
}

#[gpui_kit::test]
fn a_dialog_that_came_and_went_between_two_repeats_ends_the_press(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = opened(cx, "", "", 0);
        let e = write(cx, &o, "");
        let back = focus(cx, o.win);
        down(cx, o.win, "enter", false);
        drop(show(cx, o.win, CLOSED));
        cx.update_window(o.win, |_, w, cx| w.close_dialog(cx))
            .unwrap();
        settle(cx, o.win);
        assert_eq!(focus(cx, o.win), back);
        repeats(cx, o.win, "enter", reported);
        assert_eq!(lines(cx, &e), 1, "reported as held: {reported}");
    }
}

// A release that is sure to be told is waited for, however slowly the key repeats.
#[gpui_kit::test]
fn a_slow_first_repeat_is_still_the_held_key(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write(cx, &o, "");
    down(cx, o.win, "enter", false);
    let reply = name_dialog(cx, o.win, "one");
    wait(cx, o.win, Duration::from_secs(3));
    down(cx, o.win, "enter", false);
    assert_eq!(reply.try_recv(), WAITS);
    up(cx, o.win, "enter");
    tap(cx, o.win, "enter");
    assert_eq!(reply.try_recv(), Ok("one".into()));
}

#[gpui_kit::test]
fn held_keys_still_repeat_where_no_dialog_changes(cx: &mut TestAppContext) {
    for reported in REPORTED {
        let o = opened(cx, "", "", 0);
        let e = write(cx, &o, "SELECT 1");
        down(cx, o.win, "right", false);
        repeats(cx, o.win, "right", reported);
        up(cx, o.win, "right");
        assert_eq!(e.read_with(cx, |e, _| e.selected_range()), 4..4);
        down(cx, o.win, "enter", false);
        repeats(cx, o.win, "enter", reported);
        up(cx, o.win, "enter");
        assert_eq!(lines(cx, &e), 4);

        let text = cx
            .update_window(o.win, |_, w, cx| {
                let text = cx.new(|cx| TextareaState::new(w, cx));
                let shown = text.clone();
                w.open_dialog(cx, move |d, _, cx| {
                    let body = div().id("bare").test_support().child(Textarea::new(&shown));
                    frame(d, px(300.), None, cx).child(body)
                });
                text
            })
            .unwrap();
        settle(cx, o.win);
        cx.update_window(o.win, |_, w, cx| text.update(cx, |t, cx| t.focus(w, cx)))
            .unwrap();
        settle(cx, o.win);
        down(cx, o.win, "enter", false);
        repeats(cx, o.win, "enter", reported);
        up(cx, o.win, "enter");
        let typed = text.read_with(cx, |t, _| t.value().matches('\n').count());
        assert_eq!(typed, 4, "reported as held: {reported}");
        assert!(present(cx, o.win, "bare"));
    }
}
