//! The shortcut recorder: capture through the keystroke interceptor, Escape and Enter,
//! chords, rejections, and writing keymap.json.
use crate::support::label_of;
use crate::support::{self, Opened, click_id, opened, present};
use dbento_app::key_record::Rejection;
use dbento_app::keymap;
use dbento_app::keymap::CloseTab;
use dbento_app::settings_dialog::{RecordSlot, SettingsView};
use dbento_app::settings_index::SettingsPage;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Capslock, Entity, Modifiers, ModifiersChangedEvent, PlatformInput,
    TestAppContext,
};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

struct R {
    o: Opened,
    view: Entity<SettingsView>,
}
fn press(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.press(key, cx)
    })
    .unwrap();
    cx.run_until_parked();
}
/// The app on a SQLite workspace with one tab open, then Settings opened by its key on the
/// Keyboard page, so every command row (and so its recorder) is rendered.
fn rec(cx: &mut TestAppContext) -> R {
    let o = opened(cx, "", "", 0);
    press(cx, &o, "ctrl-,");
    click_id(cx, o.win, "settings-nav-keyboard");
    let view = o
        .shell
        .read_with(cx, |s, _| s.settings_view().cloned())
        .expect("the settings dialog opened");
    R { o, view }
}
fn start(cx: &mut TestAppContext, r: &R, id: &'static str, slot: RecordSlot) {
    let view = r.view.clone();
    cx.update_window(r.o.win, |_, w, cx| {
        view.update(cx, |v, cx| v.start_recording(id, slot, w, cx));
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}
fn captured(cx: &mut TestAppContext, r: &R) -> Option<String> {
    r.view.read_with(cx, |v, _| {
        v.recording()
            .and_then(|rec| rec.captured().map(str::to_owned))
    })
}
fn recording_id(cx: &mut TestAppContext, r: &R) -> Option<&'static str> {
    r.view
        .read_with(cx, |v, _| v.recording().map(|rec| rec.id()))
}
fn path(r: &R) -> PathBuf {
    r.o.files.path().join("keymap.json")
}
fn file(r: &R) -> Option<String> {
    std::fs::read_to_string(path(r)).ok()
}
fn tabs(cx: &mut TestAppContext, r: &R) -> usize {
    r.o.shell.read_with(cx, |s, _| s.tabs().len())
}

#[gpui_kit::test]
fn a_bound_key_while_recording_is_captured_and_runs_nothing(cx: &mut TestAppContext) {
    let r = rec(cx);
    let closes = Rc::new(Cell::new(0));
    let seen = Rc::new(RefCell::new(Vec::<String>::new()));
    let (c, s) = (Rc::clone(&closes), Rc::clone(&seen));
    let _observe = cx.update(|cx| {
        cx.on_action(move |_: &CloseTab, _| c.set(c.get() + 1));
        cx.observe_keystrokes(move |e, _, _| s.borrow_mut().push(e.keystroke.key.clone()))
    });
    let before = tabs(cx, &r);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    assert!(present(cx, r.o.win, "settings-key-tabs.new-recorder"));
    press(cx, &r.o, "ctrl-w");
    assert_eq!(captured(cx, &r).as_deref(), Some("secondary-w"));
    assert_eq!(tabs(cx, &r), before, "Ctrl+W closed no tab");
    assert_eq!(closes.get(), 0, "CloseTab was never dispatched");
    assert!(
        seen.borrow().is_empty(),
        "a stroke got past the recorder: {seen:?}"
    );
    press(cx, &r.o, "ctrl-,");
    assert_eq!(captured(cx, &r).as_deref(), Some("secondary-w secondary-,"));
    assert!(present(cx, r.o.win, "settings-dialog"));
    assert!(file(&r).is_none(), "nothing is written before Enter");
}

#[gpui_kit::test]
fn escape_cancels_and_a_second_escape_closes_the_dialog(cx: &mut TestAppContext) {
    let r = rec(cx);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "enter");
    assert_eq!(
        recording_id(cx, &r),
        Some("tabs.new"),
        "Enter with nothing captured waits"
    );
    press(cx, &r.o, "ctrl-alt-9");
    press(cx, &r.o, "escape");
    assert_eq!(recording_id(cx, &r), None);
    assert!(!present(cx, r.o.win, "settings-key-tabs.new-recorder"));
    assert!(
        present(cx, r.o.win, "settings-dialog"),
        "Escape only cancelled"
    );
    assert!(file(&r).is_none());
    press(cx, &r.o, "escape");
    assert!(!present(cx, r.o.win, "settings-dialog"));
}

#[gpui_kit::test]
fn a_third_stroke_starts_the_chord_over(cx: &mut TestAppContext) {
    let r = rec(cx);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "ctrl-alt-1");
    press(cx, &r.o, "ctrl-alt-2");
    assert_eq!(
        captured(cx, &r).as_deref(),
        Some("secondary-alt-1 secondary-alt-2")
    );
    press(cx, &r.o, "ctrl-alt-3");
    assert_eq!(captured(cx, &r).as_deref(), Some("secondary-alt-3"));
}

#[gpui_kit::test]
fn a_rejected_stroke_keeps_recording_and_types_nothing(cx: &mut TestAppContext) {
    let r = rec(cx);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "ctrl-alt-1");
    for key in ["a", "shift-a", "tab"] {
        press(cx, &r.o, key);
        let (cap, why) = r.view.read_with(cx, |v, _| {
            let rec = v.recording().expect("still recording");
            (rec.captured().map(str::to_owned), rec.rejected())
        });
        assert_eq!(cap.as_deref(), Some("secondary-alt-1"), "{key}");
        assert_eq!(why, Some(Rejection::NeedsModifier), "{key}");
    }
    assert_eq!(
        r.view.read_with(cx, |v, cx| v.query(cx)),
        "",
        "no text reached the search"
    );
    press(cx, &r.o, "f5");
    let why = r
        .view
        .read_with(cx, |v, _| v.recording().unwrap().rejected());
    assert_eq!(why, None);
    assert_eq!(captured(cx, &r).as_deref(), Some("secondary-alt-1 f5"));
}

// `start` renders a frame, so the recorder is on the focus path when the event arrives.
#[gpui_kit::test]
fn a_modifier_alone_captures_nothing_and_shows_as_held(cx: &mut TestAppContext) {
    let r = rec(cx);
    let seen = Rc::new(RefCell::new(Vec::<String>::new()));
    let s = Rc::clone(&seen);
    let _observe = cx.update(|cx| {
        cx.observe_keystrokes(move |e, _, _| s.borrow_mut().push(e.keystroke.key.clone()))
    });
    start(cx, &r, "tabs.new", RecordSlot::Add);
    cx.update_window(r.o.win, |_, w, cx| {
        w.dispatch_event(
            PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                modifiers: Modifiers::control(),
                capslock: Capslock { on: false },
            }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    press(cx, &r.o, "control");
    let (cap, held) = r.view.read_with(cx, |v, _| {
        let rec = v.recording().expect("still recording");
        (rec.captured().map(str::to_owned), rec.held())
    });
    assert_eq!(cap, None);
    assert_eq!(held, Modifiers::control());
    assert_eq!(
        *seen.borrow(),
        ["control"],
        "the modifier stroke passed through to keystroke observers"
    );
}

#[gpui_kit::test]
fn a_stroke_in_another_window_cancels_the_recording(cx: &mut TestAppContext) {
    let r = rec(cx);
    let (other, _) = support::open_window(cx, Default::default(), |_, cx| {
        cx.new(|_| gpui_kit::EmptyView)
    })
    .unwrap();
    let seen = Rc::new(RefCell::new(Vec::<String>::new()));
    let s = Rc::clone(&seen);
    let _observe = cx.update(|cx| {
        cx.observe_keystrokes(move |e, w, _| {
            if w.window_handle() == other {
                s.borrow_mut().push(e.keystroke.key.clone());
            }
        })
    });
    start(cx, &r, "tabs.new", RecordSlot::Add);
    cx.update_window(other, |_, w, cx| w.press("f9", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(recording_id(cx, &r), None);
    assert!(file(&r).is_none());
    assert_eq!(
        *seen.borrow(),
        ["f9"],
        "F9 passed through to the other window"
    );
}

fn search(cx: &mut TestAppContext, r: &R, text: &str) {
    let view = r.view.clone();
    cx.update_window(r.o.win, |_, w, cx| {
        view.update(cx, |v, cx| v.set_query(text, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn json_of(r: &R) -> Value {
    serde_json::from_str(&file(r).expect("keymap.json was written")).unwrap()
}

#[gpui_kit::test]
fn enter_writes_the_entry_and_the_new_key_works(cx: &mut TestAppContext) {
    let r = rec(cx);
    let before = tabs(cx, &r);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "f9");
    press(cx, &r.o, "enter");
    assert_eq!(json_of(&r), json!({"tabs.new": ["secondary-t", "f9"]}));
    assert_eq!(recording_id(cx, &r), None);
    assert_eq!(r.view.read_with(cx, |v, _| v.saved()), Some("tabs.new"));
    let keys = cx
        .update(|cx| keymap::commands(cx))
        .into_iter()
        .find(|(id, _, _)| *id == "tabs.new")
        .unwrap()
        .2;
    assert!(keys.iter().any(|k| k == "f9"), "{keys:?}");
    click_id(cx, r.o.win, "settings-close");
    press(cx, &r.o, "f9");
    assert_eq!(tabs(cx, &r), before + 1, "F9 now opens a tab");
}

#[gpui_kit::test]
fn a_replaced_chip_takes_the_new_key_in_its_place(cx: &mut TestAppContext) {
    let r = rec(cx);
    start(cx, &r, "tabs.close", RecordSlot::Replace(0));
    press(cx, &r.o, "ctrl-alt-w");
    press(cx, &r.o, "enter");
    assert_eq!(json_of(&r), json!({"tabs.close": ["secondary-alt-w"]}));
}

#[gpui_kit::test]
fn a_save_keeps_hand_edits_made_since_the_last_reload(cx: &mut TestAppContext) {
    let r = rec(cx);
    std::fs::write(path(&r), r#"{"nope.z": ["f1"]}"#).unwrap();
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "f9");
    press(cx, &r.o, "enter");
    assert_eq!(
        json_of(&r),
        json!({"nope.z": ["f1"], "tabs.new": ["secondary-t", "f9"]})
    );
}

#[gpui_kit::test]
fn a_broken_file_is_refused_with_a_toast_and_kept(cx: &mut TestAppContext) {
    let r = rec(cx);
    // Written after startup, which would have moved a broken file aside.
    std::fs::write(path(&r), "{nope").unwrap();
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "f9");
    press(cx, &r.o, "enter");
    assert_eq!(std::fs::read(path(&r)).unwrap(), b"{nope");
    assert_eq!(recording_id(cx, &r), None);
    assert_eq!(r.view.read_with(cx, |v, _| v.saved()), None);
    let says = label_of(cx, r.o.win, "notice").expect("a warning toast");
    assert!(
        says.contains("keymap.json") && !says.contains("nope"),
        "{says}"
    );
}

#[gpui_kit::test]
fn a_page_or_query_change_cancels_the_recording(cx: &mut TestAppContext) {
    let r = rec(cx);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    search(cx, &r, "tabs");
    assert_eq!(recording_id(cx, &r), None);
    search(cx, &r, "");
    start(cx, &r, "tabs.new", RecordSlot::Add);
    let view = r.view.clone();
    cx.update(|cx| view.update(cx, |v, cx| v.set_page(SettingsPage::Updates, cx)));
    assert_eq!(recording_id(cx, &r), None);
}

#[gpui_kit::test]
fn closing_mid_recording_leaves_the_settings_key_working(cx: &mut TestAppContext) {
    let r = rec(cx);
    start(cx, &r, "tabs.new", RecordSlot::Add);
    click_id(cx, r.o.win, "settings-close");
    assert!(!present(cx, r.o.win, "settings-dialog"));
    assert_eq!(recording_id(cx, &r), None, "Close cancelled the recording");
    press(cx, &r.o, "ctrl-,");
    assert!(
        present(cx, r.o.win, "settings-dialog"),
        "Ctrl+, opens Settings again"
    );
    assert!(file(&r).is_none());
}

#[gpui_kit::test]
fn a_key_in_use_shows_the_conflict_before_anything_is_written(cx: &mut TestAppContext) {
    let r = rec(cx);
    search(cx, &r, "tabs.new");
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "ctrl-w");
    assert!(present(cx, r.o.win, "settings-key-tabs.new-conflict"));
    let hint = label_of(cx, r.o.win, "settings-key-tabs.new-hint").unwrap();
    assert!(hint.contains("Close tab"), "{hint}");
    assert!(file(&r).is_none());
    click_id(cx, r.o.win, "settings-key-tabs.new-cancel");
    assert_eq!(recording_id(cx, &r), None);
    assert!(file(&r).is_none());
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "ctrl-w");
    click_id(cx, r.o.win, "settings-key-tabs.new-save-anyway");
    assert_eq!(
        json_of(&r),
        json!({"tabs.new": ["secondary-t", "secondary-w"]})
    );
}

#[gpui_kit::test]
fn enter_on_a_conflict_saves_anyway(cx: &mut TestAppContext) {
    let r = rec(cx);
    search(cx, &r, "tabs.new");
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "ctrl-w");
    press(cx, &r.o, "enter");
    assert_eq!(
        json_of(&r),
        json!({"tabs.new": ["secondary-t", "secondary-w"]})
    );
}

#[gpui_kit::test]
fn an_unused_key_for_save_query_shows_no_conflict(cx: &mut TestAppContext) {
    let r = rec(cx);
    search(cx, &r, "query.save");
    start(cx, &r, "query.save", RecordSlot::Add);
    press(cx, &r.o, "ctrl-alt-9");
    assert_eq!(captured(cx, &r).as_deref(), Some("secondary-alt-9"));
    assert!(!present(cx, r.o.win, "settings-key-query.save-conflict"));
    let quiet = r.view.read_with(cx, |v, _| {
        let rec = v.recording().unwrap();
        rec.clashes().is_empty() && !rec.kit_clash()
    });
    assert!(quiet);
}

// The kit binds Ctrl+A (select all) in text fields; the app does not.
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn a_kit_key_names_text_fields_and_lists(cx: &mut TestAppContext) {
    let r = rec(cx);
    search(cx, &r, "tabs.new");
    start(cx, &r, "tabs.new", RecordSlot::Add);
    press(cx, &r.o, "ctrl-a");
    assert!(
        r.view
            .read_with(cx, |v, _| v.recording().unwrap().kit_clash())
    );
    let hint = label_of(cx, r.o.win, "settings-key-tabs.new-hint").unwrap();
    assert!(hint.contains("text fields and lists"), "{hint}");
}
