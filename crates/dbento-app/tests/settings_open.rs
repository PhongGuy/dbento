//! Opening the Settings dialog from its key, the palette and the rail.

use crate::support;
use crate::support::{click_id, label_of, launched, palette_pick, present};
use dbento_app::keymap::{self, OpenSettings, SETTINGS_KEYS};
use dbento_app::palette::{Mode, PaletteCommand};
use dbento_app::settings_dialog::FontTarget;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Focusable as _, Pixels, Role, TestAppContext, px,
    size,
};

fn press(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.press(key, cx)
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_settings_key_and_command_are_in_the_tables(cx: &mut TestAppContext) {
    assert_eq!(SETTINGS_KEYS, "secondary-,");
    assert_eq!(
        cx.update(|cx| keymap::keys_for(&OpenSettings, cx)),
        Some(SETTINGS_KEYS.into())
    );
    assert_eq!(PaletteCommand::OpenSettings.label(), "Open settings");
    assert_eq!(
        cx.update(|cx| PaletteCommand::OpenSettings.keys(cx)),
        Some(SETTINGS_KEYS.into())
    );
    assert!(PaletteCommand::ALL.contains(&PaletteCommand::OpenSettings));
}

#[gpui_kit::test]
fn the_key_opens_settings_on_the_welcome_view_and_escape_closes_it(cx: &mut TestAppContext) {
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let (win, shell) = support::start(cx, support::services(files.path()), None).unwrap();
    cx.run_until_parked();
    press(cx, win, "ctrl-,");
    assert!(present(cx, win, "settings-dialog"));
    press(cx, win, "ctrl-,");
    assert!(
        present(cx, win, "settings-dialog"),
        "a second press keeps the one dialog"
    );
    press(cx, win, "escape");
    assert!(!present(cx, win, "settings-dialog"));
    assert!(shell.read_with(cx, |s, _| s.settings_view().is_none()));
}

#[gpui_kit::test]
fn the_palette_and_the_rail_open_settings(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_palette(Mode::All, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.input("settings", cx))
        .unwrap();
    palette_pick(cx, o.win, "Open settings");
    assert!(present(cx, o.win, "settings-dialog"));
    click_id(cx, o.win, "settings-close");
    assert!(!present(cx, o.win, "settings-dialog"));
    let role = cx
        .update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("rail-settings").role()
        })
        .unwrap();
    assert_eq!(role, Some(Role::Button));
    assert_eq!(
        label_of(cx, o.win, "rail-settings").as_deref(),
        Some("Settings")
    );
    click_id(cx, o.win, "rail-settings");
    assert!(present(cx, o.win, "settings-dialog"));
}

#[gpui_kit::test]
fn the_dialog_theme_switches_the_window_and_keeps_the_fonts(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    click_id(cx, o.win, "rail-settings");
    let store = cx
        .update(|cx| dbento_app::settings_store::store(cx))
        .unwrap();
    store.update(cx, |s, cx| s.change(cx, |v| v.ui_font.size = 15));
    cx.run_until_parked();
    for (id, want) in [
        ("settings-theme-light", ThemeMode::Light),
        ("settings-theme-dark", ThemeMode::Dark),
    ] {
        click_id(cx, o.win, id);
        let (mode, size) = cx.update(|cx| {
            let t = Theme::global(cx);
            (t.mode, t.font_size)
        });
        assert_eq!((mode, size), (want, px(15.)), "{id}");
    }
}

#[gpui_kit::test]
fn escape_in_the_font_picker_closes_only_the_list(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    click_id(cx, o.win, "rail-settings");
    click_id(cx, o.win, "settings-nav-fonts");
    click_id(cx, o.win, "settings-ui-font-family");
    assert!(present(cx, o.win, "settings-ui-font-search"));
    press(cx, o.win, "escape");
    assert!(
        !present(cx, o.win, "settings-ui-font-search"),
        "the list closed"
    );
    assert!(present(cx, o.win, "settings-dialog"), "the dialog stayed");
    press(cx, o.win, "escape");
    assert!(!present(cx, o.win, "settings-dialog"));
}

#[gpui_kit::test]
fn settings_wait_while_another_dialog_is_open(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    click_id(cx, o.win, "connection-new");
    assert!(present(cx, o.win, "conn-name"));
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_settings(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!present(cx, o.win, "settings-dialog"));
    assert!(
        present(cx, o.win, "conn-name"),
        "the open dialog is left alone"
    );
}

// Enter in a size field commits the clamped value in place; the dialog stays open. Enter
// with focus elsewhere in the dialog still confirms and closes it.
#[gpui_kit::test]
fn enter_in_a_size_field_clamps_in_place_and_keeps_the_dialog(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    click_id(cx, o.win, "rail-settings");
    click_id(cx, o.win, "settings-nav-fonts");
    let view = o
        .shell
        .read_with(cx, |s, _| s.settings_view().unwrap().clone());
    let input = view.read_with(cx, |v, _| v.size_input(FontTarget::Ui).clone());
    cx.update_window(o.win, |_, w, cx| input.update(cx, |s, cx| s.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
    press(cx, o.win, "ctrl-a");
    cx.update_window(o.win, |_, w, cx| w.input("99", cx))
        .unwrap();
    cx.run_until_parked();
    press(cx, o.win, "enter");
    assert!(present(cx, o.win, "settings-dialog"), "the dialog stayed");
    assert_eq!(input.read_with(cx, |s, _| s.value().to_string()), "16");
    let focus = view.read_with(cx, |v, cx| v.focus_handle(cx));
    cx.update_window(o.win, |_, w, cx| focus.focus(w, cx))
        .unwrap();
    cx.run_until_parked();
    press(cx, o.win, "enter");
    assert!(!present(cx, o.win, "settings-dialog"));
}

fn bounds_of(cx: &mut TestAppContext, win: AnyWindowHandle, id: &str) -> Bounds<Pixels> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.find(gpui_kit::SharedString::from(id.to_owned())).bounds()
    })
    .unwrap()
}

fn resize(cx: &mut TestAppContext, win: AnyWindowHandle, w: f32, h: f32) {
    cx.simulate_window_resize(win, size(px(w), px(h)));
    for _ in 0..3 {
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
fn the_dialog_fits_the_window_and_holds_its_height(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    for (w, h, min_w, max_w) in [
        (1280., 800., 860., 880.),
        (700., 600., 620., 652.),
        (480., 320., 400., 464.),
    ] {
        resize(cx, o.win, w, h);
        if !present(cx, o.win, "settings-dialog") {
            click_id(cx, o.win, "rail-settings");
        }
        resize(cx, o.win, w, h);
        let dialog = bounds_of(cx, o.win, "settings-dialog");
        let width = f32::from(dialog.size.width);
        assert!((min_w..=max_w).contains(&width), "{w}x{h}: width {width}");
        let close = bounds_of(cx, o.win, "settings-close");
        assert!(
            f32::from(close.bottom()) <= h,
            "{w}x{h}: Close at {close:?}"
        );
        assert!(f32::from(dialog.top()) >= 0., "{w}x{h}: top {dialog:?}");
        let body = f32::from(bounds_of(cx, o.win, "settings-body").size.height);
        click_id(cx, o.win, "settings-nav-keyboard");
        let keyboard = f32::from(bounds_of(cx, o.win, "settings-body").size.height);
        assert!(
            (body - keyboard).abs() < 0.5,
            "{w}x{h}: {body} vs {keyboard}"
        );
        click_id(cx, o.win, "settings-nav-appearance");
    }
}

#[gpui_kit::test]
fn typing_after_open_searches_and_escape_clears_then_closes(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    press(cx, o.win, "ctrl-,");
    cx.update_window(o.win, |_, w, cx| w.input("density", cx))
        .unwrap();
    cx.run_until_parked();
    let view = o
        .shell
        .read_with(cx, |s, _| s.settings_view().unwrap().clone());
    assert_eq!(view.read_with(cx, |v, cx| v.query(cx)), "density");
    assert!(!present(cx, o.win, "settings-row-theme"));
    press(cx, o.win, "escape");
    assert_eq!(view.read_with(cx, |v, cx| v.query(cx)), "");
    assert!(
        present(cx, o.win, "settings-dialog"),
        "the first Escape only clears"
    );
    press(cx, o.win, "escape");
    assert!(!present(cx, o.win, "settings-dialog"));
}
