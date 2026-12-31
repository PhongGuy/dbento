//! The icon side bar: what each entry says, its one Tab stop, and a mouse press that leaves
//! the caret alone.
use crate::support::rail::{activate, bar, bounds, focused};
use crate::support::{self, click_id, label_of, opened, present};
use dbento_app::keymap;
use dbento_app::rail::{Entry, Shows, face};
use dbento_app::theme::Appearance;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Role, TestAppContext, point, px};

#[gpui_kit::test]
fn every_entry_tells_its_name_line_and_state(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.show(
        cx,
        Shows {
            open: Some(Entry::History),
            waiting: 3,
            appearance: Appearance::Dark,
        },
    );
    let want = [
        (
            "rail-explorer",
            "Explorer",
            "Find a connection or table by name",
            None,
        ),
        (
            "rail-queries",
            "Saved queries",
            "Open a query saved in this workspace",
            Some(false),
        ),
        (
            "history-toggle",
            "History",
            "Reopen statements you or an AI ran",
            Some(true),
        ),
        (
            "rail-approvals",
            "Approvals",
            "3 waiting. Allow or deny data changes an AI asks for",
            Some(false),
        ),
        (
            "rail-settings",
            "Settings",
            "Change theme, fonts, results, keys and AI",
            None,
        ),
        (
            "rail-appearance",
            "Theme: Dark",
            "Click to cycle system, dark and light",
            None,
        ),
    ];
    cx.update_window(b.win, |_, w, cx| {
        w.render_frame(cx);
        let toolbar = w.find("rail");
        assert_eq!(toolbar.role(), Some(Role::Toolbar));
        assert_eq!(toolbar.label(), Some("Side bar"));
        for (id, name, line, pressed) in want {
            let button = w.find(id);
            assert_eq!(button.role(), Some(Role::Button), "{id}");
            assert_eq!(button.label(), Some(name), "{id}");
            assert_eq!(button.description(), Some(line), "{id}");
            assert_eq!(button.checked(), pressed, "{id}");
            assert_eq!(button.expanded(), None, "{id}");
        }
    })
    .unwrap();
    assert_eq!(
        label_of(cx, b.win, "rail-approvals-badge").as_deref(),
        Some("3")
    );
}

#[gpui_kit::test]
fn the_bar_is_one_tab_stop_that_remembers_its_entry(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    assert!(focused(cx, b.win, "rail-explorer"));
    b.press(cx, "down");
    b.press(cx, "down");
    assert!(focused(cx, b.win, "history-toggle"));
    b.press(cx, "tab");
    assert!(focused(cx, b.win, "after"), "one stop, not six");
    b.press(cx, "shift-tab");
    assert!(focused(cx, b.win, "history-toggle"));
    b.press(cx, "shift-tab");
    assert!(focused(cx, b.win, "before"));
}

#[gpui_kit::test]
fn the_arrows_stop_at_the_ends_and_home_and_end_jump(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    b.press(cx, "up");
    assert!(focused(cx, b.win, "rail-explorer"));
    b.press(cx, "end");
    assert!(focused(cx, b.win, "rail-appearance"));
    b.press(cx, "down");
    assert!(focused(cx, b.win, "rail-appearance"));
    b.press(cx, "up");
    assert!(focused(cx, b.win, "rail-settings"));
    b.press(cx, "up");
    assert!(focused(cx, b.win, "rail-approvals"));
    b.press(cx, "home");
    assert!(focused(cx, b.win, "rail-explorer"));
}

#[gpui_kit::test]
fn enter_and_space_use_the_entry_and_keep_the_focus(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    b.press(cx, "tab");
    b.press(cx, "end");
    b.press(cx, "enter");
    b.press(cx, "space");
    assert_eq!(b.used(cx), [Entry::Theme, Entry::Theme]);
    assert!(focused(cx, b.win, "rail-appearance"));
}

#[gpui_kit::test]
fn a_press_on_the_bar_uses_the_entry_and_moves_no_focus(cx: &mut TestAppContext) {
    let b = bar(cx, 600., 500.);
    assert!(focused(cx, b.win, "before"));
    for entry in Entry::ALL {
        click_id(cx, b.win, entry.id());
        assert!(focused(cx, b.win, "before"), "{entry:?}");
    }
    assert_eq!(b.used(cx), Entry::ALL);
    cx.update_window(b.win, |_, w, cx| {
        w.click_at("rail", point(px(22.), px(250.)), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert!(focused(cx, b.win, "before"), "the empty part too");
    assert_eq!(b.used(cx).len(), 6);
}

#[gpui_kit::test]
fn a_low_bar_scrolls_to_the_entry_the_arrows_reach(cx: &mut TestAppContext) {
    let b = bar(cx, 480., 180.);
    let rail = bounds(cx, b.win, "rail");
    assert!(
        bounds(cx, b.win, "rail-appearance").bottom() > rail.bottom(),
        "the last icon starts out of sight"
    );
    b.press(cx, "tab");
    b.press(cx, "end");
    let last = bounds(cx, b.win, "rail-appearance");
    assert!(
        last.top() >= rail.top() && last.bottom() <= rail.bottom(),
        "{last:?} in {rail:?}"
    );
    b.press(cx, "home");
    let first = bounds(cx, b.win, "rail-explorer");
    assert!(first.top() >= rail.top() && first.bottom() <= rail.bottom());
}

#[gpui_kit::test]
fn a_shortcut_is_the_live_one_or_none(cx: &mut TestAppContext) {
    support::init(cx);
    let keys =
        |cx: &mut TestAppContext| cx.read(|cx| face(Entry::History, &Shows::default(), cx).keys);
    assert_eq!(keys(cx).as_deref(), Some(keymap::HISTORY_KEYS));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("keymap.json");
    std::fs::write(&file, r#"{"view.toggle_history": ["ctrl-alt-y"]}"#).unwrap();
    cx.update(|cx| keymap::install_user(Some(file.clone()), cx));
    assert_eq!(keys(cx).as_deref(), Some("ctrl-alt-y"));
    std::fs::write(&file, r#"{"view.toggle_history": []}"#).unwrap();
    cx.update(keymap::reload);
    assert_eq!(keys(cx), None);
}

#[gpui_kit::test]
fn a_click_on_the_bar_leaves_the_caret_in_the_editor(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    activate(cx, o.win);
    click_id(cx, o.win, "history-toggle");
    assert!(present(cx, o.win, "history-panel"));
    cx.simulate_input(o.win, "zq");
    cx.run_until_parked();
    let sql = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx));
    assert!(sql.contains("zq"), "{sql:?}");
}
