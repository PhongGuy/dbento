//! What becomes of a limit that is typed or on its way when the AI page goes: leaving saves it,
//! Escape takes it back, and a quit finishes it.
use crate::key_hold::off_the_buttons;
use crate::settings_ai::{field, mine, open_ai, policy};
use crate::settings_ai_stale::{CHANGED, TOML, error, focus, outside, rows, text};
use crate::support::crash_child::until;
use crate::support::{Started, click_id, present, started};
use dbento_app::app::AppPaths;
use dbento_app::quit_save::SESSION_LIMIT;
use dbento_app::settings_dialog::SettingsView;
use dbento_app::settings_index::SettingsPage;
use dbento_app::settings_store;
use dbento_core::Limit;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Entity, FocusHandle, Modifiers, TestAppContext, VisualTestContext, Window,
    point, px,
};
use serde_json::json;
use std::time::{Duration, Instant};

/// Replaces what the field of `limit` holds by typing, without Enter.
fn type_over(
    cx: &mut TestAppContext,
    s: &Started,
    view: &Entity<SettingsView>,
    limit: Limit,
    text: &str,
) {
    focus(cx, s, view, limit);
    in_window(cx, s, |w, cx| w.press("ctrl-a", cx));
    in_window(cx, s, |w, cx| w.input(text, cx));
}
fn in_window(
    cx: &mut TestAppContext,
    s: &Started,
    f: impl FnOnce(&mut Window, &mut gpui_kit::App),
) {
    cx.update_window(s.win, |_, w, cx| f(w, cx)).unwrap();
}
fn held_focus(cx: &mut TestAppContext, s: &Started) -> FocusHandle {
    crate::key_hold::focus(cx, s.win).expect("something has the focus")
}
/// A page over a file that allows 3000 rows, with `typed` in that field and not committed.
fn typed(cx: &mut TestAppContext, typed: &str) -> (Started, Entity<SettingsView>) {
    let s = started(cx, TOML);
    outside(&s, rows(3000));
    let view = open_ai(cx, &s);
    type_over(cx, &s, &view, Limit::MaxRows, typed);
    assert!(text(&s).contains("3000"), "not committed yet");
    (s, view)
}
fn max_rows(s: &Started) -> u64 {
    mine(s)["limits"]["max_rows"]["ceiling"].as_u64().unwrap()
}
fn cell_cut_locked(s: &Started) -> bool {
    mine(s)["limits"]["cell_cut"]["locked"] == true
}
/// Quits. Edits of every test in this process take turns, so those of another can use up the time
/// a quit waits; only then are this one's, which go on without it, waited for until `landed`.
fn quit(cx: &mut TestAppContext, landed: impl Fn() -> bool) {
    let start = Instant::now();
    cx.quit();
    if start.elapsed() >= SESSION_LIMIT {
        until("the edits a quit left behind", landed);
    }
}

#[gpui_kit::test]
fn close_saves_a_typed_limit(cx: &mut TestAppContext) {
    let (s, view) = typed(cx, "1200");
    drop(view);
    click_id(cx, s.win, "settings-close");
    assert!(!present(cx, s.win, "settings-dialog"));
    assert_eq!(max_rows(&s), 1200);
}

#[gpui_kit::test]
fn enter_on_the_dialog_saves_a_typed_limit_and_lets_it_open_again(cx: &mut TestAppContext) {
    let (s, view) = typed(cx, "1200");
    // A click on the title bar gives the focus to the dialog itself.
    let field = held_focus(cx, &s);
    off_the_buttons(cx, s.win);
    let own = held_focus(cx, &s);
    assert_ne!(own, field);
    type_over(cx, &s, &view, Limit::MaxRows, "1300");
    drop(view);
    // In one update, so no blur saves the limit before Enter closes the dialog.
    in_window(cx, &s, |w, cx| {
        own.focus(w, cx);
        w.press("enter", cx);
    });
    cx.run_until_parked();
    assert!(!present(cx, s.win, "settings-dialog"));
    assert_eq!(max_rows(&s), 1300);
    open_ai(cx, &s);
    assert!(present(cx, s.win, "settings-dialog"));
}

#[gpui_kit::test]
fn a_click_outside_saves_a_typed_limit(cx: &mut TestAppContext) {
    let (s, view) = typed(cx, "1200");
    drop(view);
    let mut window = VisualTestContext::from_window(s.win, cx);
    let bottom = window.update(|w, _| w.viewport_size().height);
    window.simulate_click(point(px(4.), bottom - px(4.)), Modifiers::default());
    assert!(!present(cx, s.win, "settings-dialog"));
    assert_eq!(max_rows(&s), 1200);
}

#[gpui_kit::test]
fn another_page_saves_a_typed_limit(cx: &mut TestAppContext) {
    let (s, _view) = typed(cx, "1200");
    click_id(cx, s.win, "settings-nav-fonts");
    assert_eq!(max_rows(&s), 1200);
    // A command can switch the page of a dialog that is already open.
    let (s, _view) = typed(cx, "1300");
    let shell = s.shell.clone();
    in_window(cx, &s, |w, cx| {
        shell.update(cx, |s, cx| s.open_settings_on(SettingsPage::Results, w, cx))
    });
    cx.run_until_parked();
    assert_eq!(max_rows(&s), 1300);
}

#[gpui_kit::test]
fn escape_takes_a_typed_limit_back(cx: &mut TestAppContext) {
    // With motion the page is still drawn, without its focus, while the dialog leaves.
    for still in [true, false] {
        for wanted in ["5000", "1200"] {
            let (s, view) = typed(cx, wanted);
            drop(view);
            cx.update(|cx| cx.set_reduce_motion(still));
            let before = text(&s);
            in_window(cx, &s, |w, cx| w.press("escape", cx));
            for _ in 0..4 {
                cx.run_until_parked();
                in_window(cx, &s, |w, cx| w.render_frame(cx));
                cx.executor().advance_clock(Duration::from_millis(500));
            }
            assert!(!present(cx, s.win, "settings-dialog"));
            assert_eq!(text(&s), before, "typed {wanted}, still: {still}");
        }
    }
}

#[gpui_kit::test]
fn a_save_that_returns_leaves_newer_typing_alone(cx: &mut TestAppContext) {
    let (s, view) = typed(cx, "1500");
    // The next number is begun before the save of the first returns.
    in_window(cx, &s, |w, cx| w.press("enter", cx));
    in_window(cx, &s, |w, cx| w.press("ctrl-a", cx));
    in_window(cx, &s, |w, cx| w.input("12", cx));
    cx.run_until_parked();
    assert_eq!(max_rows(&s), 1500, "the first is saved");
    assert_eq!(field(cx, &view, Limit::MaxRows), "12");
    in_window(cx, &s, |w, cx| w.press("end", cx));
    in_window(cx, &s, |w, cx| w.input("00", cx));
    in_window(cx, &s, |w, cx| w.press("enter", cx));
    cx.run_until_parked();
    assert_eq!(max_rows(&s), 1200);
}

#[gpui_kit::test]
fn a_refusal_elsewhere_keeps_typing_and_still_checks_it(cx: &mut TestAppContext) {
    let (s, view) = typed(cx, "2000");
    // The switch is refused, since the page never showed this cell cut.
    let tuned = json!({"limits": {
        "max_rows": {"ceiling": 1000}, "cell_cut": {"ceiling": 9216}}});
    let before = outside(&s, tuned);
    let input = view.read_with(cx, |v, _| v.ai_ceiling_input(Limit::MaxRows).unwrap());
    in_window(cx, &s, |w, cx| {
        w.render_frame(cx);
        w.click("settings-ai-enabled", cx);
        input.update(cx, |st, cx| st.focus(w, cx));
    });
    cx.run_until_parked();
    assert!(error(cx, &s).starts_with(CHANGED));
    assert_eq!(field(cx, &view, Limit::MaxRows), "2000", "typed since");
    assert_eq!(field(cx, &view, Limit::CellCut), "9", "not typed in");
    // It was typed over 3000, so it may not loosen the 1000 it never showed.
    in_window(cx, &s, |w, cx| w.press("enter", cx));
    cx.run_until_parked();
    assert_eq!(text(&s), before);
    assert_eq!(field(cx, &view, Limit::MaxRows), "1000");
}

#[gpui_kit::test]
fn two_quick_clicks_on_a_box_end_where_it_began(cx: &mut TestAppContext) {
    let s = started(cx, TOML);
    let lock = json!({"limits": {"max_rows": {"locked": true}}});
    outside(&s, lock);
    open_ai(cx, &s);
    for id in ["settings-ai-lock-max_rows", "settings-ai-enabled"] {
        in_window(cx, &s, |w, cx| {
            for _ in 0..2 {
                w.render_frame(cx);
                w.click(id, cx);
            }
        });
        cx.run_until_parked();
    }
    assert_eq!(mine(&s)["limits"]["max_rows"]["locked"], true);
    assert_eq!(mine(&s)["enabled"], false);
}

#[gpui_kit::test]
fn a_quit_finishes_the_edits_on_their_way(cx: &mut TestAppContext) {
    let (s, _view) = typed(cx, "1200");
    in_window(cx, &s, |w, cx| {
        w.render_frame(cx);
        w.click("settings-ai-lock-cell_cut", cx);
    });
    quit(cx, || cell_cut_locked(&s) && max_rows(&s) == 1200);
    assert!(cell_cut_locked(&s), "clicked");
    assert_eq!(max_rows(&s), 1200, "typed");
}

#[gpui_kit::test]
fn closing_the_window_saves_a_typed_limit(cx: &mut TestAppContext) {
    let (s, _view) = typed(cx, "1200");
    let shell = s.shell.clone();
    in_window(cx, &s, |w, cx| {
        shell.update(cx, |s, cx| s.request_close(w, cx));
    });
    quit(cx, || max_rows(&s) == 1200);
    assert_eq!(max_rows(&s), 1200);
}

#[gpui_kit::test]
fn a_quit_never_writes_a_limit_without_the_lock(cx: &mut TestAppContext) {
    let (s, _view) = typed(cx, "1200");
    let before = text(&s);
    let held = std::fs::File::create(policy(&s).with_file_name("ai_policy.json.lock")).unwrap();
    held.lock().unwrap();
    let start = Instant::now();
    cx.quit();
    assert!(start.elapsed() < Duration::from_secs(5), "the quit's limit");
    assert_eq!(text(&s), before);
}

// The window is still open, as when a session ends, which leaves no time to wait for the lock.
#[gpui_kit::test]
fn a_held_ai_lock_never_costs_a_quit_the_settings(cx: &mut TestAppContext) {
    let (s, _view) = typed(cx, "1200");
    let before = text(&s);
    let held = std::fs::File::create(policy(&s).with_file_name("ai_policy.json.lock")).unwrap();
    held.lock().unwrap();
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 15));
    cx.quit();
    let saved = std::fs::read_to_string(AppPaths::in_dir(s.files.path()).settings);
    assert!(saved.is_ok_and(|s| s.contains("15")), "the setting is lost");
    assert_eq!(text(&s), before, "no limit without the lock");
}

#[gpui_kit::test]
fn a_quit_right_after_close_finishes_the_edit(cx: &mut TestAppContext) {
    let (s, view) = typed(cx, "1200");
    drop(view);
    in_window(cx, &s, |w, cx| {
        w.render_frame(cx);
        w.click("settings-close", cx);
    });
    quit(cx, || max_rows(&s) == 1200);
    assert_eq!(max_rows(&s), 1200);
}
