//! Settings changed in real processes at once, each a child of this test binary.
use crate::draft_processes::wait_for;
use crate::exit_stop::{child_dir, finish, spawn_child_of};
use crate::support;
use dbento_app::app::AppPaths;
use dbento_app::settings::{Density, Settings};
use dbento_app::settings_store::{self, SAVE_DELAY};
use dbento_app::theme::Appearance;
use gpui_kit::TestAppContext;
use std::time::Duration;

const CHANGES: u8 = 9;

/// As the child test `name`, starts on the shared file, then saves one change after another once
/// told to go.
fn change_often(cx: &mut TestAppContext, name: &str, change: impl Fn(&mut Settings, u8)) {
    let Some(dir) = child_dir(name) else {
        return;
    };
    support::init(cx);
    let path = AppPaths::in_dir(&dir).settings;
    let store = cx.update(|cx| settings_store::install(Some(path), Appearance::System, cx));
    std::fs::write(dir.join(format!("up-{name}")), "").unwrap();
    wait_for("the start", || dir.join("go").exists());
    for n in 1..=CHANGES {
        store.update(cx, |s, cx| s.change(cx, |s| change(s, n)));
        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        // Room for the other child, which gives up on a lock it never gets.
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui_kit::test]
fn child_that_changes_the_grid_font(cx: &mut TestAppContext) {
    change_often(cx, "child_that_changes_the_grid_font", |s, n| {
        s.grid_font.size = 10 + n;
        s.density = Density::Compact;
    });
}

#[gpui_kit::test]
fn child_that_changes_the_editor_font(cx: &mut TestAppContext) {
    change_often(cx, "child_that_changes_the_editor_font", |s, n| {
        s.editor_font.size = 10 + n;
        s.load_on_scroll = false;
    });
}

#[test]
fn two_processes_that_change_different_settings_keep_both() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/run")).unwrap();
    let path = AppPaths::in_dir(dir.path()).settings;
    std::fs::write(&path, r#"{"ui_font":{"weight":600}}"#).unwrap();
    let names = [
        "child_that_changes_the_grid_font",
        "child_that_changes_the_editor_font",
    ];
    let mut children = names.map(|n| spawn_child_of("settings_processes", n, dir.path()));
    wait_for("the children", || {
        (names.iter()).all(|n| dir.path().join(format!("up-{n}")).exists())
    });
    std::fs::write(dir.path().join("go"), "").unwrap();
    for child in &mut children {
        let (status, out) = finish(child, Duration::from_secs(100));
        assert!(status.success() && out.contains("1 passed"), "{out}");
    }
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let size = u64::from(10 + CHANGES);
    assert_eq!(
        saved,
        serde_json::json!({
            "ui_font": { "weight": 600 },
            "grid_font": { "size": size },
            "density": "compact",
            "editor_font": { "size": size },
            "load_on_scroll": false,
        })
    );
}
