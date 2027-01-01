//! Settings that another Dbento window changes too: each window saves only what was changed in
//! it, onto the file as it is by then, and shows what the other one saved.
use crate::support::{self, opened, present};
use dbento_app::app::AppPaths;
use dbento_app::file_lock::try_take;
use dbento_app::settings::{Density, Settings};
use dbento_app::settings_store::{self, SAVE_DELAY, SettingsEvent, SettingsStore};
use dbento_app::theme::Appearance;
use gpui_kit::component::Theme;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, TestAppContext, VisualTestContext, px,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

struct One {
    dir: tempfile::TempDir,
    store: Entity<SettingsStore>,
}

impl One {
    fn path(&self) -> PathBuf {
        AppPaths::in_dir(self.dir.path()).settings
    }
    fn change(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Settings)) {
        self.store.update(cx, |s, cx| s.change(cx, f));
        cx.run_until_parked();
    }
    fn get(&self, cx: &mut TestAppContext) -> Settings {
        self.store.read_with(cx, |s, _| s.get().clone())
    }
    // What another window's save leaves behind.
    fn elsewhere(&self, text: &str) {
        std::fs::write(self.path(), text).unwrap();
    }
    fn on_disk(&self) -> Value {
        on_disk(&self.path())
    }
}

fn one(cx: &mut TestAppContext, text: Option<&str>) -> One {
    one_from(cx, text, |path, cx| {
        settings_store::install(Some(path), Appearance::System, cx)
    })
}

fn one_from(
    cx: &mut TestAppContext,
    text: Option<&str>,
    install: impl FnOnce(PathBuf, &mut App) -> Entity<SettingsStore>,
) -> One {
    support::init(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(dir.path()).settings;
    if let Some(text) = text {
        std::fs::write(&path, text).unwrap();
    }
    let store = cx.update(|cx| install(path, cx));
    cx.run_until_parked();
    One { dir, store }
}

fn on_disk(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn wait_save(cx: &mut TestAppContext) {
    cx.executor()
        .advance_clock(SAVE_DELAY + Duration::from_millis(1));
    cx.run_until_parked();
}

fn failures(cx: &mut TestAppContext, store: &Entity<SettingsStore>) -> Rc<RefCell<Vec<String>>> {
    let seen = Rc::new(RefCell::default());
    let told: Rc<RefCell<Vec<String>>> = Rc::clone(&seen);
    cx.update(|cx| {
        cx.subscribe(store, move |_, e: &SettingsEvent, _| match e {
            SettingsEvent::SaveFailed(e) => told.borrow_mut().push(e.clone()),
            SettingsEvent::CrashReportsNotSaved(_) => {}
        })
        .detach()
    });
    seen
}

fn leave(cx: &mut TestAppContext, win: AnyWindowHandle) {
    VisualTestContext::from_window(win, cx).deactivate_window();
    cx.run_until_parked();
}

fn reactivate(cx: &mut TestAppContext, win: AnyWindowHandle) {
    leave(cx, win);
    activate(cx, win);
}

fn activate(cx: &mut TestAppContext, win: AnyWindowHandle) {
    cx.update_window(win, |_, w, _| w.activate_window())
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_save_keeps_what_another_window_changed(cx: &mut TestAppContext) {
    let o = one(cx, Some("{}"));
    o.elsewhere(r#"{"density":"compact","ui_font":{"family":"Other"},"load_on_scroll":false}"#);
    o.change(cx, |s| s.ui_font.size = 15);
    wait_save(cx);
    assert_eq!(
        o.on_disk(),
        json!({
            "density": "compact",
            "ui_font": { "family": "Other", "size": 15 },
            "load_on_scroll": false
        }),
        "only the size was changed here"
    );
}

#[gpui_kit::test]
fn unknown_fields_survive_at_every_level(cx: &mut TestAppContext) {
    let text = r#"{"future":{"a":[1,2]},"ui_font":{"size":13,"weight":600,"axes":{"slnt":-4}}}"#;
    let o = one(cx, Some(text));
    o.change(cx, |s| s.ui_font.size = 15);
    wait_save(cx);
    let want = json!({"size":15,"weight":600,"axes":{"slnt":-4}});
    assert_eq!(o.on_disk()["ui_font"], want);
    assert_eq!(o.on_disk()["future"], json!({"a":[1,2]}));
    o.store.update(cx, |s, cx| s.reset(cx));
    wait_save(cx);
    let want = json!({"size":13,"weight":600,"axes":{"slnt":-4},"family":"Inter"});
    assert_eq!(o.on_disk()["ui_font"], want, "a reset keeps them too");
}

#[gpui_kit::test]
fn a_reset_also_resets_what_only_another_window_changed(cx: &mut TestAppContext) {
    let o = one(cx, Some("{}"));
    o.elsewhere(r#"{"density":"compact","grid_font":{"size":18}}"#);
    o.store.update(cx, |s, cx| s.reset(cx));
    wait_save(cx);
    let saved: Settings = serde_json::from_value(o.on_disk()).unwrap();
    assert_eq!(saved, Settings::default());
    assert_eq!(o.on_disk()["density"], json!("default"), "written out");
}

#[gpui_kit::test]
fn the_last_save_of_the_same_key_wins(cx: &mut TestAppContext) {
    let o = one(cx, Some("{}"));
    o.elsewhere(r#"{"density":"compact","grid_font":{"size":18}}"#);
    o.change(cx, |s| s.grid_font.size = 14);
    wait_save(cx);
    assert_eq!(o.on_disk()["grid_font"]["size"], json!(14));
    assert_eq!(o.on_disk()["density"], json!("compact"));
}

#[gpui_kit::test]
fn a_file_that_no_longer_parses_is_left_and_the_change_waits(cx: &mut TestAppContext) {
    for bad in ["{\"density\":", r#"{"density":"purple"}"#, "[]", ""] {
        let mut cx = cx.new_app();
        let cx = &mut cx;
        let o = one(cx, Some("{}"));
        let told = failures(cx, &o.store);
        o.elsewhere(bad);
        for size in [14, 15] {
            o.change(cx, |s| s.ui_font.size = size);
            wait_save(cx);
            assert_eq!(std::fs::read_to_string(o.path()).unwrap(), bad);
        }
        assert!(!o.path().with_file_name("settings.json.bad").exists());
        assert_eq!(told.borrow().len(), 1, "{bad:?}: {told:?}");
        assert!(!told.borrow()[0].contains("purple"), "never quotes it");
        assert_eq!(o.get(cx).ui_font.size, 15, "still in use here");
        // Repaired by hand, it takes the next change and the ones it refused.
        o.elsewhere(r#"{"load_on_scroll":false}"#);
        o.change(cx, |s| s.density = Density::Compact);
        wait_save(cx);
        assert_eq!(
            o.on_disk(),
            json!({"load_on_scroll": false, "ui_font": {"size": 15}, "density": "compact"})
        );
    }
}

#[gpui_kit::test]
fn a_failed_save_never_undoes_a_newer_change(cx: &mut TestAppContext) {
    let o = one(cx, Some("{}"));
    o.elsewhere("{");
    o.change(cx, |s| {
        s.ui_font.size = 14;
        s.grid_font.size = 16;
    });
    wait_save(cx);
    o.elsewhere("{}");
    o.change(cx, |s| s.ui_font.size = 15);
    wait_save(cx);
    assert_eq!(
        o.on_disk(),
        json!({"ui_font": {"size": 15}, "grid_font": {"size": 16}})
    );
}

#[gpui_kit::test]
fn a_deleted_file_is_written_whole_from_this_window(cx: &mut TestAppContext) {
    let o = one(cx, Some(r#"{"future":7,"density":"compact"}"#));
    std::fs::remove_file(o.path()).unwrap();
    o.change(cx, |s| s.ui_font.size = 15);
    wait_save(cx);
    let v = o.on_disk();
    assert_eq!(
        (&v["future"], &v["density"]),
        (&json!(7), &json!("compact"))
    );
    assert_eq!(v["ui_font"], json!({"family": "Inter", "size": 15}));
}

#[gpui_kit::test]
fn a_change_of_nothing_writes_only_a_missing_file(cx: &mut TestAppContext) {
    let o = one(cx, None);
    let nothing = |cx: &mut TestAppContext| {
        o.change(cx, |_| {});
        wait_save(cx);
    };
    nothing(cx);
    assert_eq!(o.on_disk()["density"], json!("default"));
    let theirs = r#"{"density":"compact"}"#;
    o.elsewhere(theirs);
    nothing(cx);
    assert_eq!(std::fs::read_to_string(o.path()).unwrap(), theirs);
}

#[gpui_kit::test]
fn choosing_the_value_already_shown_shows_what_the_file_has(cx: &mut TestAppContext) {
    let o = one(cx, Some("{}"));
    let told = failures(cx, &o.store);
    let theirs = r#"{"density":"compact"}"#;
    o.elsewhere(theirs);
    o.change(cx, |s| s.density = Density::Default);
    wait_save(cx);
    assert_eq!(o.get(cx).density, Density::Compact);
    assert_eq!(std::fs::read_to_string(o.path()).unwrap(), theirs);
    // A broken file gives nothing to show, and nothing was lost to tell of.
    o.elsewhere("{");
    o.change(cx, |s| s.density = Density::Compact);
    wait_save(cx);
    assert_eq!(o.get(cx).density, Density::Compact);
    assert_eq!(std::fs::read_to_string(o.path()).unwrap(), "{");
    assert!(told.borrow().is_empty(), "{told:?}");
}

#[gpui_kit::test]
fn a_window_that_is_left_saves_its_change_at_once(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(files.path()).settings;
    std::fs::write(&path, "{}").unwrap();
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    activate(cx, win);
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 15));
    cx.run_until_parked();
    assert_eq!(on_disk(&path), json!({}), "the delay has not passed");
    leave(cx, win);
    assert_eq!(on_disk(&path), json!({"ui_font": {"size": 15}}));
}

#[gpui_kit::test]
fn a_window_in_front_looks_again_for_a_save_the_other_one_just_began(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(files.path()).settings;
    std::fs::write(&path, "{}").unwrap();
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    reactivate(cx, win);
    std::fs::write(&path, r#"{"ui_font":{"size":15}}"#).unwrap();
    wait_save(cx);
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    assert_eq!(store.read_with(cx, |s, _| s.get().ui_font.size), 15);
}

#[gpui_kit::test]
fn a_window_shows_anothers_change_after_its_own_save(cx: &mut TestAppContext) {
    let o = one(cx, Some("{}"));
    o.elsewhere(r#"{"ui_font":{"size":40},"future":1}"#);
    o.change(cx, |s| s.density = Density::Compact);
    wait_save(cx);
    let s = o.get(cx);
    assert_eq!((s.ui_font.size, s.density), (16, Density::Compact));
    assert_eq!(s.extra().get("future"), Some(&json!(1)));
    assert_eq!(cx.update(|cx| Theme::global(cx).font_size), px(16.));
    assert_eq!(o.on_disk()["ui_font"]["size"], json!(40), "not ours to fix");
    // Taking it over is not a change of this window's, so nothing is saved later.
    o.elsewhere("{}");
    wait_save(cx);
    assert_eq!(o.on_disk(), json!({}));
}

#[gpui_kit::test]
fn a_window_that_comes_to_the_front_shows_anothers_change(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(files.path()).settings;
    std::fs::write(&path, "{}").unwrap();
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    let size = |cx: &mut TestAppContext| store.read_with(cx, |s, _| s.get().ui_font.size);
    let theirs = r#"{"ui_font":{"size":15}}"#;
    std::fs::write(&path, theirs).unwrap();
    reactivate(cx, win);
    assert_eq!(size(cx), 15);
    wait_save(cx);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs, "unwritten");
    // A file that is gone or broken says nothing, and neither is touched.
    for bad in [Some("{"), None] {
        match bad {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        reactivate(cx, win);
        wait_save(cx);
        assert_eq!(size(cx), 15);
        assert!(!present(cx, win, "notice"));
        assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), bad);
    }
}

#[gpui_kit::test]
fn coming_to_the_front_never_undoes_an_unsaved_change(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(files.path()).settings;
    std::fs::write(&path, "{}").unwrap();
    let (win, _) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    // Changed while another window has the front, since leaving this one would save it.
    leave(cx, win);
    std::fs::write(&path, r#"{"ui_font":{"size":16},"density":"compact"}"#).unwrap();
    store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 14));
    activate(cx, win);
    let shown = |cx: &mut TestAppContext| {
        store.read_with(cx, |s, _| (s.get().ui_font.size, s.get().density))
    };
    assert_eq!(shown(cx), (14, Density::Default), "the change still waits");
    wait_save(cx);
    assert_eq!(shown(cx), (14, Density::Compact));
    assert_eq!(on_disk(&path)["ui_font"]["size"], json!(14));
    // The same holds for a change whose save failed.
    std::fs::write(&path, "{").unwrap();
    store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 12));
    wait_save(cx);
    std::fs::write(&path, r#"{"ui_font":{"size":16}}"#).unwrap();
    reactivate(cx, win);
    assert_eq!(shown(cx).0, 12);
}

#[gpui_kit::test]
fn a_held_lock_never_keeps_the_window_waiting(cx: &mut TestAppContext) {
    // Long enough that a loaded machine still tells asking for the lock from waiting for it.
    let wait = Duration::from_secs(3);
    let o = one_from(cx, Some("{}"), |path, cx| {
        settings_store::install_with_wait(Some(path), Appearance::System, wait, cx)
    });
    let lock = o.path().with_file_name("settings.json.lock");
    let _held = try_take(&lock).unwrap().expect("a free lock");
    o.change(cx, |s| s.ui_font.size = 15);
    let start = Instant::now();
    o.store.update(cx, |s, cx| s.flush(cx));
    let took = start.elapsed();
    assert!(took < wait / 2, "{took:?}");
    let start = Instant::now();
    cx.run_until_parked();
    let took = start.elapsed();
    assert!(took >= wait / 2, "asked for it: {took:?}");
    assert_eq!(o.on_disk(), json!({"ui_font": {"size": 15}}), "then wrote");
}

#[gpui_kit::test]
fn a_quit_saves_a_change_that_still_waits(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let path = AppPaths::in_dir(o.files.path()).settings;
    std::fs::write(&path, r#"{"density":"compact"}"#).unwrap();
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 15));
    cx.quit();
    assert_eq!(
        on_disk(&path),
        json!({"density": "compact", "ui_font": {"size": 15}})
    );
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_settings_file_that_hangs_costs_a_quit_its_limit_and_nothing_else(cx: &mut TestAppContext) {
    use dbento_app::quit_save::{CLOSED_LIMIT, SESSION_LIMIT};
    use dbento_app::{app::SavedState, persist::load_json};
    let o = opened(cx, "", "", 0);
    let paths = AppPaths::in_dir(o.files.path());
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 15));
    // Reading a FIFO that nobody writes to blocks for good, as a disk that is gone does.
    let made = std::process::Command::new("mkfifo")
        .arg(&paths.settings)
        .status();
    assert!(made.unwrap().success());
    let start = Instant::now();
    cx.quit();
    let took = start.elapsed();
    // The window is still open, as when a session ends.
    let asked = took >= SESSION_LIMIT - Duration::from_millis(100);
    assert!(asked && took < CLOSED_LIMIT, "{took:?}");
    let state = load_json::<SavedState>(&paths.state).value;
    assert!(state.window.is_some(), "the state goes first");
}
