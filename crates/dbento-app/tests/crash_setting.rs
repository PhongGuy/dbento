//! The switch for crash reports: on by default, saved at once, and told to the crash hook.
use std::path::Path;

use crate::support::crash_child::{Folders, child, until};
use crate::support::{self, click_id};
use dbento_app::app::AppPaths;
use dbento_app::settings::Settings;
use dbento_app::settings_dialog::SettingsView;
use dbento_app::settings_index::{Hit, SettingsPage, entry, search};
use dbento_app::theme::Appearance;
use dbento_app::{crash, settings_store};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext, WindowOptions};

#[test]
fn the_setting_is_on_until_the_file_says_no() {
    assert!(Settings::default().crash_reports);
    let parse = |text: &str| serde_json::from_str::<Settings>(text).unwrap();
    assert!(parse("{}").crash_reports);
    let off = parse(r#"{"crash_reports":false}"#);
    assert!(!off.crash_reports);
    let json = serde_json::to_value(off).unwrap();
    assert_eq!(json["crash_reports"], serde_json::json!(false));
}

#[test]
fn a_search_for_crash_finds_the_switch() {
    let pages = search("crash", &[]).expect("searches");
    let hits: Vec<_> = pages.into_iter().flat_map(|p| p.hits).collect();
    assert_eq!(hits, [Hit::Setting(entry("crash-reports").unwrap())]);
    assert_eq!(entry("crash-reports").unwrap().page, SettingsPage::Updates);
}

/// The settings on the page of the switch, over the settings file in `dir`.
fn page(cx: &mut TestAppContext, dir: &Path) -> AnyWindowHandle {
    support::init(cx);
    let path = AppPaths::in_dir(dir).settings;
    cx.update(|cx| settings_store::install(Some(path), Appearance::System, cx));
    let (win, _) = support::open_window(cx, WindowOptions::default(), |w, cx| {
        cx.new(|cx| SettingsView::new(w, cx))
    })
    .unwrap();
    click_id(cx, win, "settings-nav-updates");
    win
}
fn saved(dir: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(AppPaths::in_dir(dir).settings).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json["crash_reports"].as_bool()
}

// Clicks the switch and waits for the file to say `on`. The clock stands still, so no save delay
// can end: only a save that the click itself started can land.
fn click_and_wait_for(cx: &mut TestAppContext, win: AnyWindowHandle, dir: &Path, on: bool) {
    click_id(cx, win, "settings-crash-reports");
    until("the save of the click", || {
        cx.run_until_parked();
        saved(dir) == Some(on)
    });
}

#[gpui_kit::test]
fn the_switch_saves_at_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let win = page(cx, dir.path());
    assert_eq!(
        support::label_of(cx, win, "settings-crash-reports").as_deref(),
        Some("Crash reports")
    );
    assert_eq!(saved(dir.path()), None, "nothing is saved before a click");
    click_and_wait_for(cx, win, dir.path(), false);
    click_and_wait_for(cx, win, dir.path(), true);
}

#[gpui_kit::test]
fn child_that_turns_it_off(cx: &mut TestAppContext) {
    let Some((_, paths)) = child("child_that_turns_it_off") else {
        return;
    };
    // On a page whose file cannot be read, so nothing is saved.
    std::fs::create_dir_all(&paths.settings).unwrap();
    assert!(crash::enabled());
    let win = page(cx, paths.settings.parent().unwrap());
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.click("settings-crash-reports", cx);
        // The settings are applied only after this update, and a crash may come before.
        assert!(!crash::enabled(), "the click itself tells the hook");
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!crash::enabled(), "it holds for this run");
    assert!(support::present(cx, win, "settings-not-saved"));
}

// In a process of its own, since what the hook is told is the whole process's.
#[test]
fn the_hook_is_told_even_when_the_settings_cannot_be_saved() {
    let f = Folders::new();
    let ended = f.run("crash_setting", "child_that_turns_it_off");
    assert!(ended.status.success(), "{}", ended.out);
}

#[gpui_kit::test]
fn child_that_follows_another_window(cx: &mut TestAppContext) {
    let Some((_, paths)) = child("child_that_follows_another_window") else {
        return;
    };
    page(cx, paths.settings.parent().unwrap());
    assert!(crash::enabled());
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    // What the other window's save leaves; a file without the key means on.
    for (text, on) in [(r#"{"crash_reports":false}"#, false), ("{}", true)] {
        std::fs::write(&paths.settings, text).unwrap();
        store.update(cx, |s, cx| s.reread(cx));
        until("the other window's choice", || {
            cx.run_until_parked();
            crash::enabled() == on
        });
    }
}

#[test]
fn the_hook_follows_what_another_window_saved() {
    let f = Folders::new();
    let ended = f.run("crash_setting", "child_that_follows_another_window");
    assert!(ended.status.success(), "{}", ended.out);
}
