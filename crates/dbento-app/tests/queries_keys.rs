//! Ctrl+Shift+O: the panel with the caret in its filter, and where the focus goes afterwards.
use crate::support::rail::{activate, focused, press};
use crate::support::{self, Opened, click_id, opened, present, wait_real};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::keymap::{ToggleSavedQueries, keys_for};
use dbento_app::palette::PaletteCommand;
use dbento_app::persist::load_json;
use dbento_app::rail::{Entry, Shows, face};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};
use std::time::Duration;

const KEYS: &str = "secondary-shift-o";

// The app with the caret in the editor and two saved queries.
fn started(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, "", "", 0);
    activate(cx, o.win);
    let folder = o.fx.dir.path().join("queries/lite");
    std::fs::create_dir_all(&folder).unwrap();
    for (name, sql) in [("a.sql", "SELECT 41"), ("b.sql", "SELECT 42")] {
        std::fs::write(folder.join(name), sql).unwrap();
    }
    o
}
// Lets a closing dialog end and the shell judge the focus in the frames after it.
fn settle(cx: &mut TestAppContext, o: &Opened) {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.executor().advance_clock(Duration::from_millis(400));
    }
    cx.run_until_parked();
}
fn keys(cx: &mut TestAppContext, o: &Opened, key: &str) {
    press(cx, o.win, key);
    settle(cx, o);
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.simulate_input(o.win, text);
    cx.run_until_parked();
}
fn filter(cx: &mut TestAppContext, o: &Opened) -> String {
    o.shell.read_with(cx, |s, cx| {
        let panel = s.queries_panel().unwrap().read(cx);
        panel.filter_state().read(cx).value().to_string()
    })
}
fn editor(cx: &mut TestAppContext, o: &Opened) -> String {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx))
}
fn open(cx: &mut TestAppContext, o: &Opened) -> bool {
    present(cx, o.win, "queries-panel")
}

#[gpui_kit::test]
fn the_key_opens_the_panel_in_its_filter_and_closes_it_from_anywhere(cx: &mut TestAppContext) {
    let o = started(cx);
    keys(cx, &o, KEYS);
    assert!(open(cx, &o));
    type_text(cx, &o, "b");
    assert_eq!(filter(cx, &o), "b");
    keys(cx, &o, KEYS);
    assert!(!open(cx, &o), "from inside");
    type_text(cx, &o, "zq");
    assert!(
        editor(cx, &o).contains("zq"),
        "the editor has the keys again"
    );
    click_id(cx, o.win, "rail-queries");
    assert!(open(cx, &o));
    keys(cx, &o, KEYS);
    assert!(!open(cx, &o), "from the editor");
}

#[gpui_kit::test]
fn escape_twice_goes_back_to_the_editor(cx: &mut TestAppContext) {
    let o = started(cx);
    keys(cx, &o, KEYS);
    type_text(cx, &o, "b");
    keys(cx, &o, "escape");
    assert!(open(cx, &o));
    assert_eq!(filter(cx, &o), "");
    keys(cx, &o, "escape");
    assert!(!open(cx, &o));
    type_text(cx, &o, "zq");
    assert!(editor(cx, &o).contains("zq"));
}

#[gpui_kit::test]
fn closing_gives_the_focus_to_what_had_it_when_that_is_still_drawn(cx: &mut TestAppContext) {
    let o = started(cx);
    let rail = o.shell.read_with(cx, |s, _| s.rail().clone());
    cx.update_window(o.win, |_, w, cx| rail.focus_handle(cx).focus(w, cx))
        .unwrap();
    settle(cx, &o);
    keys(cx, &o, KEYS);
    keys(cx, &o, "escape");
    cx.update_window(o.win, |_, w, cx| {
        assert!(rail.focus_handle(cx).is_focused(w))
    })
    .unwrap();

    // The history search goes with its panel, so the editor takes over from it.
    keys(cx, &o, "secondary-shift-h");
    let search = o.shell.read_with(cx, |s, cx| {
        s.history_panel().unwrap().read(cx).search_state().clone()
    });
    cx.update_window(o.win, |_, w, cx| search.focus_handle(cx).focus(w, cx))
        .unwrap();
    settle(cx, &o);
    keys(cx, &o, KEYS);
    type_text(cx, &o, "b");
    assert_eq!(filter(cx, &o), "b");
    click_id(cx, o.win, "queries-close");
    settle(cx, &o);
    type_text(cx, &o, "zq");
    assert!(editor(cx, &o).contains("zq"));
}

#[gpui_kit::test]
fn another_panel_taking_the_dock_gives_the_focus_back_too(cx: &mut TestAppContext) {
    let o = started(cx);
    keys(cx, &o, KEYS);
    keys(cx, &o, "secondary-shift-h");
    assert!(!open(cx, &o));
    assert!(present(cx, o.win, "history-panel"));
    type_text(cx, &o, "zq");
    assert!(editor(cx, &o).contains("zq"));
}

#[gpui_kit::test]
fn without_a_tab_the_shell_takes_the_focus(cx: &mut TestAppContext) {
    let o = started(cx);
    keys(cx, &o, "secondary-w");
    assert!(o.shell.read_with(cx, |s, _| s.tab().is_none()));
    keys(cx, &o, KEYS);
    keys(cx, &o, "escape");
    assert!(!open(cx, &o));
    keys(cx, &o, KEYS);
    assert!(open(cx, &o), "the window-wide keys still work");
}

#[gpui_kit::test]
fn enter_in_the_filter_opens_the_match_in_the_editor(cx: &mut TestAppContext) {
    let o = started(cx);
    keys(cx, &o, KEYS);
    type_text(cx, &o, "b.sql");
    keys(cx, &o, "enter");
    assert_eq!(editor(cx, &o), "SELECT 42");
    assert!(open(cx, &o), "the panel stays");
    type_text(cx, &o, "zq");
    assert!(editor(cx, &o).contains("zq"));
}

#[gpui_kit::test]
fn the_palette_toggles_both_panels(cx: &mut TestAppContext) {
    let o = started(cx);
    for (label, id) in [
        ("Toggle approvals", "approvals-panel"),
        ("Toggle saved queries", "queries-panel"),
    ] {
        press(cx, o.win, "secondary-shift-p");
        wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
        type_text(cx, &o, label);
        support::palette_pick(cx, o.win, label);
        settle(cx, &o);
        assert!(present(cx, o.win, id), "{label}");
    }
    type_text(cx, &o, "b");
    assert_eq!(filter(cx, &o), "b", "the caret is in the filter");
}

#[gpui_kit::test]
fn the_command_and_the_icon_name_the_same_key(cx: &mut TestAppContext) {
    support::init(cx);
    cx.read(|cx| {
        let keys = keys_for(&ToggleSavedQueries, cx);
        assert_eq!(keys.as_deref(), Some(KEYS));
        assert_eq!(PaletteCommand::ToggleSavedQueries.keys(cx), keys);
        assert_eq!(face(Entry::Queries, &Shows::default(), cx).keys, keys);
        assert_eq!(PaletteCommand::ToggleApprovals.keys(cx), None);
    });
}

#[gpui_kit::test]
fn the_focus_moves_in_the_frames_the_window_draws_itself(cx: &mut TestAppContext) {
    let o = started(cx);
    // Real key strokes and no forced frame, which would hide a redraw nobody asked for.
    let mut typed = |keys: &str, text: &str| {
        cx.simulate_keystrokes(o.win, keys);
        cx.run_until_parked();
        cx.simulate_input(o.win, text);
        cx.run_until_parked();
        (filter(cx, &o), editor(cx, &o))
    };
    assert_eq!(typed(KEYS, "b").0, "b", "opened into the filter");
    assert!(typed("escape escape", "one").1.contains("one"), "Escape");
    assert_eq!(typed(KEYS, "b").0, "b");
    assert!(typed(KEYS, "two").1.contains("two"), "the key again");
    // Closed with "b" in it, the filter still holds that.
    assert_eq!(typed(KEYS, "c").0, "bc");
    let swapped = typed("secondary-shift-h", "three").1;
    assert!(swapped.contains("three"), "another panel");
}

#[gpui_kit::test]
fn a_used_retry_that_goes_leaves_the_focus_in_the_panel(cx: &mut TestAppContext) {
    let o = started(cx);
    let queries = o.fx.dir.path().join("queries");
    let aside = o.fx.dir.path().join("aside");
    std::fs::rename(&queries, &aside).unwrap();
    std::fs::write(&queries, "not a folder").unwrap();
    keys(cx, &o, KEYS);
    keys(cx, &o, "tab");
    assert!(focused(cx, o.win, "queries-retry"));
    std::fs::remove_file(&queries).unwrap();
    std::fs::rename(&aside, &queries).unwrap();
    let before = editor(cx, &o);
    keys(cx, &o, "enter");
    assert!(!present(cx, o.win, "queries-retry"), "the read succeeded");
    type_text(cx, &o, "b");
    assert_eq!(filter(cx, &o), "b");
    assert_eq!(editor(cx, &o), before);
}

#[gpui_kit::test]
fn a_focus_given_back_too_late_stays_in_the_open_panel(cx: &mut TestAppContext) {
    let o = started(cx);
    keys(cx, &o, KEYS);
    let before = editor(cx, &o);
    // As a closing dialog leaves it until its animation ends: nothing has the focus.
    cx.update_window(o.win, |_, w, cx| w.blur(cx)).unwrap();
    settle(cx, &o);
    type_text(cx, &o, "b");
    assert_eq!(filter(cx, &o), "b");
    assert_eq!(editor(cx, &o), before);
}

#[gpui_kit::test]
fn without_a_workspace_the_key_and_the_command_change_nothing(cx: &mut TestAppContext) {
    for open in [false, true] {
        let o = started(cx);
        if open {
            keys(cx, &o, KEYS);
        }
        cx.simulate_keystrokes(o.win, "secondary-k f");
        settle(cx, &o);
        assert!(present(cx, o.win, "welcome-open"));
        let kept = |cx: &mut TestAppContext, by: &str| {
            assert_eq!(o.shell.read_with(cx, |s, _| s.queries_open()), open, "{by}");
            let saved: SavedState = load_json(&AppPaths::in_dir(o.files.path()).state).value;
            assert_eq!(saved.queries_open, open, "{by}, saved");
        };
        keys(cx, &o, KEYS);
        kept(cx, "the key");
        cx.update_window(o.win, |_, w, cx| {
            let command = PaletteCommand::ToggleSavedQueries;
            o.shell
                .update(cx, |s, cx| s.run_palette_command(command, w, cx))
        })
        .unwrap();
        settle(cx, &o);
        kept(cx, "the command");
    }
}
