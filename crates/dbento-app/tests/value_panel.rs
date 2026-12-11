//! The value panel: its dock slot, toggles, following the cursor, views and image lifetime.
use crate::support;
use crate::support::{Opened, click_id, opened, palette_pick, palette_rows, present, wait_real};
use dbento_app::app::{AppPaths, SavedState, start};
use dbento_app::launch::Target;
use dbento_app::palette::Mode;
use dbento_app::persist::{load_json, save_json};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

const T: &str = "CREATE TABLE b(id INTEGER PRIMARY KEY, note TEXT); INSERT INTO b VALUES (1, 'n');";

fn saved(o: &Opened) -> SavedState {
    load_json(&AppPaths::in_dir(o.files.path()).state).value
}
fn docks(cx: &mut TestAppContext, o: &Opened) -> [bool; 5] {
    o.shell.read_with(cx, |s, _| {
        [
            s.history_open(),
            s.inspector_open(),
            s.approvals_open(),
            s.definition_open(),
            s.value_panel_open(),
        ]
    })
}

#[gpui_kit::test]
fn the_value_panel_shares_the_dock_slot(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    assert_eq!(docks(cx, &o), [false, false, false, false, true]);
    assert!(present(cx, o.win, "value-panel"));
    assert!(present(cx, o.win, "value-panel-empty"));
    let s = saved(&o);
    assert!(s.value_panel_open && !s.inspector_open && !s.history_open);
    o.shell.update(cx, |s, cx| s.toggle_inspector(cx));
    assert_eq!(docks(cx, &o), [false, true, false, false, false]);
    assert!(!present(cx, o.win, "value-panel"));
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o.shell.update(cx, |s, cx| s.toggle_history(cx));
    assert_eq!(docks(cx, &o), [true, false, false, false, false]);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o.shell.update(cx, |s, cx| s.toggle_approvals(cx));
    cx.run_until_parked();
    assert_eq!(docks(cx, &o), [false, false, true, false, false]);
    assert!(
        !saved(&o).value_panel_open,
        "the approvals dock is never saved"
    );
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    assert_eq!(docks(cx, &o), [false; 5]);
}

#[gpui_kit::test]
fn the_value_panel_closes_from_its_own_x(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    click_id(cx, o.win, "value-panel-close");
    assert!(!o.shell.read_with(cx, |s, _| s.value_panel_open()));
    assert!(!present(cx, o.win, "value-panel"));
    assert!(!saved(&o).value_panel_open);
}

/// The app started on an empty fixture with `state` as its saved state; the folders it
/// returns must live as long as the window.
fn start_with(
    cx: &mut TestAppContext,
    state: &SavedState,
) -> (gpui_kit::AnyWindowHandle, support::Fx, tempfile::TempDir) {
    support::init(cx);
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    save_json(&AppPaths::in_dir(files.path()).state, state).unwrap();
    let (win, _) = cx
        .update(|cx| {
            start(
                support::services(files.path()),
                Some(Target::Workspace(fx.dir.path().into())),
                cx,
            )
        })
        .unwrap();
    (win, fx, files)
}

#[gpui_kit::test]
fn an_open_value_panel_comes_back_open(cx: &mut TestAppContext) {
    let (win, _fx, _files) = start_with(
        cx,
        &SavedState {
            value_panel_open: true,
            ..SavedState::default()
        },
    );
    assert!(present(cx, win, "value-panel"));
    assert!(present(cx, win, "value-panel-empty"));
}

#[gpui_kit::test]
fn a_saved_inspector_wins_over_a_saved_value_panel(cx: &mut TestAppContext) {
    let both = SavedState {
        inspector_open: true,
        value_panel_open: true,
        ..SavedState::default()
    };
    let (win, _fx, _files) = start_with(cx, &both);
    assert!(present(cx, win, "inspector-panel"));
    assert!(!present(cx, win, "value-panel"));
}

#[test]
fn an_older_state_file_opens_with_the_panel_closed() {
    let s: SavedState = serde_json::from_str(r#"{"inspector_open": true}"#).unwrap();
    assert!(s.inspector_open && !s.value_panel_open);
}

#[gpui_kit::test]
fn ctrl_shift_j_toggles_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-j", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(o.shell.read_with(cx, |s, _| s.value_panel_open()));
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-j", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!o.shell.read_with(cx, |s, _| s.value_panel_open()));
}

#[gpui_kit::test]
fn the_palette_toggles_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_palette(Mode::Commands, w, cx))
    })
    .unwrap();
    cx.update_window(o.win, |_, w, cx| w.input("value panel", cx))
        .unwrap();
    wait_real(cx, "the command row", |cx| {
        palette_rows(cx, o.win)
            .iter()
            .any(|r| r == "Toggle value panel")
    });
    palette_pick(cx, o.win, "Toggle value panel");
    assert!(o.shell.read_with(cx, |s, _| s.value_panel_open()));
}

#[gpui_kit::test]
fn the_inspector_header_opens_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_inspector(cx));
    assert!(present(cx, o.win, "inspector-value-panel"));
    click_id(cx, o.win, "inspector-value-panel");
    assert!(
        o.shell
            .read_with(cx, |s, _| s.value_panel_open() && !s.inspector_open())
    );
}
