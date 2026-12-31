use crate::support;
use crate::support::{click_id, label_of, present};
use dbento_app::app::AppPaths;
use dbento_app::settings::{Density, Settings};
use dbento_app::settings_dialog::{
    FontTarget, SettingsView, SettingsViewEvent, family_list, filter_families, is_installed,
};
use dbento_app::settings_index::{ENTRIES, SettingsPage};
use dbento_app::settings_store::{self, SAVE_DELAY, SettingsStore};
use dbento_app::theme::Appearance;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Role, TestAppContext, VisualTestContext,
    WindowBounds, WindowOptions, point, px, size,
};
use std::rc::Rc;
use std::time::Duration;

struct D {
    files: tempfile::TempDir,
    win: AnyWindowHandle,
    view: Entity<SettingsView>,
    store: Entity<SettingsStore>,
}
fn dialog_over(cx: &mut TestAppContext, with_path: bool, seed_file: Option<&str>) -> D {
    // support::init runs theme::install, which registers the bundled Inter and JetBrains Mono.
    support::init(cx);
    let files = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(files.path()).settings;
    if let Some(text) = seed_file {
        std::fs::write(&path, text).unwrap();
    }
    let store =
        cx.update(|cx| settings_store::install(with_path.then_some(path), Appearance::System, cx));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.), px(0.)),
            size(px(640.), px(1000.)),
        ))),
        ..Default::default()
    };
    let (win, view) =
        support::open_window(cx, options, |w, cx| cx.new(|cx| SettingsView::new(w, cx))).unwrap();
    D {
        files,
        win,
        view,
        store,
    }
}
fn dialog(cx: &mut TestAppContext) -> D {
    dialog_over(cx, true, None)
}
fn get(cx: &mut TestAppContext, d: &D) -> Settings {
    d.store.read_with(cx, |s, _| s.get().clone())
}
fn focus_size(cx: &mut TestAppContext, d: &D, t: FontTarget) {
    let input = d.view.read_with(cx, |v, _| v.size_input(t).clone());
    cx.update_window(d.win, |_, w, cx| input.update(cx, |s, cx| s.focus(w, cx)))
        .unwrap();
    cx.run_until_parked();
}
fn press(cx: &mut TestAppContext, d: &D, key: &str) {
    cx.update_window(d.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}
fn type_text(cx: &mut TestAppContext, d: &D, text: &str) {
    cx.update_window(d.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
fn size_text(cx: &mut TestAppContext, d: &D, t: FontTarget) -> String {
    d.view
        .read_with(cx, |v, cx| v.size_input(t).read(cx).value().to_string())
}

#[test]
fn the_bundled_families_come_first_and_search_ignores_case() {
    let list = family_list(&[
        "Zeta".into(),
        "Inter".into(),
        "Alpha".into(),
        "Alpha".into(),
    ]);
    assert_eq!(list, ["Inter", "JetBrains Mono", "Alpha", "Zeta"]);
    assert_eq!(filter_families(&list, ""), list);
    assert_eq!(filter_families(&list, "AL"), ["Alpha"]);
    assert_eq!(filter_families(&list, "mono"), ["JetBrains Mono"]);
    assert!(is_installed("Inter", &[]) && is_installed("Zeta", &["Zeta".into()]));
    assert!(!is_installed("Nope", &["Zeta".into()]));
}

#[gpui_kit::test]
fn every_control_carries_its_id_role_and_label(cx: &mut TestAppContext) {
    let d = dialog(cx);
    let role_of = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(d.win, |_, w, cx| {
            w.render_frame(cx);
            w.try_find(id).unwrap_or_else(|| panic!("no {id}")).role()
        })
        .unwrap()
    };
    let appearance_ids = [
        "settings-dialog",
        "settings-theme-system",
        "settings-theme-dark",
        "settings-theme-light",
        "settings-density-default",
        "settings-density-compact",
        "settings-reset",
        "settings-close",
    ];
    for id in appearance_ids {
        let role = role_of(cx, id);
        assert!(
            role.is_some_and(|r| r != Role::GenericContainer),
            "{id}: {role:?}"
        );
    }
    click_id(cx, d.win, "settings-nav-fonts");
    click_id(cx, d.win, "settings-ui-font-family");
    let ids = [
        "settings-dialog",
        "settings-ui-font-family",
        "settings-editor-font-family",
        "settings-grid-font-family",
        "settings-ui-font-search",
        "settings-ui-font-option-0",
        "settings-ui-font-size",
        "settings-editor-font-size",
        "settings-grid-font-size",
        "settings-reset",
        "settings-close",
    ];
    for id in ids {
        let role = role_of(cx, id);
        assert!(
            role.is_some_and(|r| r != Role::GenericContainer),
            "{id}: {role:?}"
        );
    }
    assert_eq!(
        label_of(cx, d.win, "settings-dialog").as_deref(),
        Some("Settings")
    );
    assert_eq!(
        label_of(cx, d.win, "settings-editor-font-family").as_deref(),
        Some("Editor font family: JetBrains Mono")
    );
    assert_eq!(
        label_of(cx, d.win, "settings-grid-font-size").as_deref(),
        Some("Grid font size")
    );
    assert!(!present(cx, d.win, "settings-not-saved"));
}

#[gpui_kit::test]
fn theme_and_density_segments_change_the_store_and_the_file(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-theme-dark");
    click_id(cx, d.win, "settings-density-compact");
    let s = get(cx, &d);
    assert_eq!(
        (s.appearance, s.density),
        (Appearance::Dark, Density::Compact)
    );
    let selected = cx
        .update_window(d.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("settings-density-compact").selected()
        })
        .unwrap();
    assert_eq!(selected, Some(true));
    wait_save(cx);
    let text = std::fs::read_to_string(AppPaths::in_dir(d.files.path()).settings).unwrap();
    assert!(
        text.contains("\"compact\"") && text.contains("\"dark\""),
        "{text}"
    );
}

#[gpui_kit::test]
fn the_family_picker_searches_and_picks(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    click_id(cx, d.win, "settings-ui-font-family");
    assert_eq!(
        d.view.read_with(cx, |v, _| v.open_picker()),
        Some(FontTarget::Ui)
    );
    assert_eq!(
        label_of(cx, d.win, "settings-ui-font-option-0").as_deref(),
        Some("Inter"),
        "bundled first"
    );
    type_text(cx, &d, "jetb");
    assert_eq!(
        label_of(cx, d.win, "settings-ui-font-option-0").as_deref(),
        Some("JetBrains Mono")
    );
    click_id(cx, d.win, "settings-ui-font-option-0");
    assert_eq!(get(cx, &d).ui_font.family, "JetBrains Mono");
    assert!(
        !present(cx, d.win, "settings-ui-font-search"),
        "a pick closes the list"
    );
    assert_eq!(
        label_of(cx, d.win, "settings-ui-font-family").as_deref(),
        Some("UI font family: JetBrains Mono")
    );
}

#[gpui_kit::test]
fn a_typed_size_out_of_range_is_clamped(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    focus_size(cx, &d, FontTarget::Ui);
    press(cx, &d, "ctrl-a");
    type_text(cx, &d, "40");
    assert_eq!(get(cx, &d).ui_font.size, 16, "UI stops at 16");
    press(cx, &d, "enter");
    assert_eq!(
        size_text(cx, &d, FontTarget::Ui),
        "16",
        "Enter shows the clamped value"
    );
    focus_size(cx, &d, FontTarget::Grid);
    press(cx, &d, "ctrl-a");
    type_text(cx, &d, "9");
    assert_eq!(get(cx, &d).grid_font.size, 10, "grid starts at 10");
    press(cx, &d, "enter");
    assert_eq!(size_text(cx, &d, FontTarget::Grid), "10");
}

#[gpui_kit::test]
fn the_step_buttons_change_a_size_within_its_range(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    let step = |cx: &mut TestAppContext, field: &'static str, button: &'static str| {
        cx.update_window(d.win, |_, w, cx| {
            w.render_frame(cx);
            w.within(field).click(button, cx)
        })
        .unwrap();
        cx.run_until_parked();
    };
    step(cx, "settings-grid-font-size", "increment");
    assert_eq!(
        (
            get(cx, &d).grid_font.size,
            size_text(cx, &d, FontTarget::Grid)
        ),
        (13, "13".to_owned())
    );
    for _ in 0..5 {
        step(cx, "settings-ui-font-size", "increment");
    }
    assert_eq!(get(cx, &d).ui_font.size, 16, "UI stops at 16");
    assert_eq!(
        size_text(cx, &d, FontTarget::Ui),
        "16",
        "the field stops at 16 too"
    );
    step(cx, "settings-editor-font-size", "decrement");
    assert_eq!(get(cx, &d).editor_font.size, 11);
}

#[gpui_kit::test]
fn up_and_down_step_a_focused_size(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    focus_size(cx, &d, FontTarget::Grid);
    press(cx, &d, "up");
    assert_eq!(get(cx, &d).grid_font.size, 13);
    press(cx, &d, "down");
    press(cx, &d, "down");
    assert_eq!(
        (
            get(cx, &d).grid_font.size,
            size_text(cx, &d, FontTarget::Grid)
        ),
        (11, "11".to_owned())
    );
}

#[gpui_kit::test]
fn up_and_down_stop_at_the_ends_of_the_range(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    focus_size(cx, &d, FontTarget::Ui);
    for _ in 0..6 {
        press(cx, &d, "up");
    }
    assert_eq!(
        (size_text(cx, &d, FontTarget::Ui), get(cx, &d).ui_font.size),
        ("16".to_owned(), 16),
        "Up stops at 16"
    );
    for _ in 0..6 {
        press(cx, &d, "down");
    }
    assert_eq!(
        (size_text(cx, &d, FontTarget::Ui), get(cx, &d).ui_font.size),
        ("12".to_owned(), 12),
        "Down stops at 12"
    );
}

#[gpui_kit::test]
fn typing_a_size_applies_and_is_not_rewritten_midway(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    focus_size(cx, &d, FontTarget::Ui);
    press(cx, &d, "ctrl-a");
    type_text(cx, &d, "1");
    assert_eq!(
        size_text(cx, &d, FontTarget::Ui),
        "1",
        "a partial value stays as typed"
    );
    type_text(cx, &d, "5");
    assert_eq!(
        (size_text(cx, &d, FontTarget::Ui), get(cx, &d).ui_font.size),
        ("15".to_owned(), 15)
    );
}

#[gpui_kit::test]
fn an_outside_change_shows_in_the_dialog(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    d.store.update(cx, |s, cx| {
        s.change(cx, |v| {
            v.grid_font.size = 18;
            v.editor_font.family = "No Such Font 9".into();
        })
    });
    cx.run_until_parked();
    assert_eq!(size_text(cx, &d, FontTarget::Grid), "18");
    assert_eq!(
        label_of(cx, d.win, "settings-font-not-installed-editor").as_deref(),
        Some("not installed")
    );
    assert!(!present(cx, d.win, "settings-font-not-installed-ui"));
}

#[gpui_kit::test]
fn reset_and_close(cx: &mut TestAppContext) {
    let d = dialog_over(
        cx,
        true,
        Some(r#"{"future":1,"density":"compact","grid_font":{"size":16}}"#),
    );
    click_id(cx, d.win, "settings-nav-fonts");
    let closes = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = Rc::clone(&closes);
    cx.update(|cx| {
        cx.subscribe(&d.view, move |_, e: &SettingsViewEvent, _| match e {
            SettingsViewEvent::Close => seen.set(seen.get() + 1),
        })
        .detach()
    });
    click_id(cx, d.win, "settings-reset");
    let s = get(cx, &d);
    assert_eq!((s.density, s.grid_font.size), (Density::Default, 12));
    assert_eq!(s.extra().get("future"), Some(&serde_json::json!(1)));
    assert_eq!(size_text(cx, &d, FontTarget::Grid), "12");
    click_id(cx, d.win, "settings-close");
    assert_eq!(closes.get(), 1);
}

#[gpui_kit::test]
fn an_unsaved_session_says_so(cx: &mut TestAppContext) {
    let d = dialog_over(cx, false, None);
    assert_eq!(
        label_of(cx, d.win, "settings-not-saved").as_deref(),
        Some("not saved: no config folder")
    );
}

fn selected_of(cx: &mut TestAppContext, d: &D, id: &'static str) -> Option<bool> {
    cx.run_until_parked();
    cx.update_window(d.win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).and_then(|e| e.selected())
    })
    .unwrap()
}
fn width_of(cx: &mut TestAppContext, d: &D, id: &'static str) -> f32 {
    cx.run_until_parked();
    cx.update_window(d.win, |_, w, cx| {
        w.render_frame(cx);
        f32::from(w.find(id).bounds().size.width)
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_dialog_opens_on_appearance_and_the_sidebar_switches_pages(cx: &mut TestAppContext) {
    let d = dialog(cx);
    assert_eq!(selected_of(cx, &d, "settings-nav-appearance"), Some(true));
    assert!(present(cx, d.win, "settings-page-appearance"));
    assert!(present(cx, d.win, "settings-row-theme"));
    assert!(
        !present(cx, d.win, "settings-row-ui-font"),
        "one page at a time"
    );
    click_id(cx, d.win, "settings-nav-fonts");
    assert_eq!(d.view.read_with(cx, |v, _| v.page()), SettingsPage::Fonts);
    assert_eq!(selected_of(cx, &d, "settings-nav-fonts"), Some(true));
    assert_eq!(selected_of(cx, &d, "settings-nav-appearance"), Some(false));
    assert!(present(cx, d.win, "settings-row-ui-font"));
    assert!(!present(cx, d.win, "settings-row-theme"));
    assert!(present(cx, d.win, "settings-reset") && present(cx, d.win, "settings-close"));
}

#[gpui_kit::test]
fn every_table_row_renders_on_its_page(cx: &mut TestAppContext) {
    let d = dialog(cx);
    for page in SettingsPage::ALL {
        d.view.update(cx, |v, cx| v.set_page(page, cx));
        assert!(present(cx, d.win, format!("settings-page-{}", page.slug())));
        for e in ENTRIES.iter().filter(|e| e.page == page) {
            assert!(
                present(cx, d.win, format!("settings-row-{}", e.key)),
                "{}",
                e.key
            );
        }
    }
}

#[gpui_kit::test]
fn arrow_keys_move_through_the_page_list(cx: &mut TestAppContext) {
    let d = dialog(cx);
    cx.update_window(d.win, |_, w, cx| {
        d.view.update(cx, |v, cx| v.focus_nav(w, cx))
    })
    .unwrap();
    let page = |cx: &mut TestAppContext| d.view.read_with(cx, |v, _| v.page());
    press(cx, &d, "down");
    assert_eq!(page(cx), SettingsPage::Fonts);
    press(cx, &d, "end");
    assert_eq!(page(cx), SettingsPage::Updates);
    press(cx, &d, "down");
    assert_eq!(page(cx), SettingsPage::Updates, "no wrap");
    press(cx, &d, "home");
    assert_eq!(page(cx), SettingsPage::Appearance);
}

#[gpui_kit::test]
fn the_sidebar_narrows_in_a_small_window(cx: &mut TestAppContext) {
    let d = dialog(cx); // 640 px wide
    assert!((width_of(cx, &d, "settings-sidebar") - 148.).abs() < 0.5);
    cx.simulate_window_resize(d.win, size(px(1000.), px(1000.)));
    assert!((width_of(cx, &d, "settings-sidebar") - 184.).abs() < 0.5);
}

fn query(cx: &mut TestAppContext, d: &D) -> String {
    d.view.read_with(cx, |v, cx| v.query(cx))
}
fn set_query(cx: &mut TestAppContext, d: &D, text: &str) {
    let view = d.view.clone();
    cx.update_window(d.win, |_, w, cx| {
        view.update(cx, |v, cx| v.set_query(text, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_query_shows_the_matching_live_rows_across_pages(cx: &mut TestAppContext) {
    let d = dialog(cx);
    set_query(cx, &d, "font");
    for key in ["ui-font", "editor-font", "grid-font"] {
        assert!(present(cx, d.win, format!("settings-row-{key}")), "{key}");
    }
    assert!(!present(cx, d.win, "settings-row-theme"));
    assert!(
        !present(cx, d.win, "settings-page-appearance"),
        "results replace the page"
    );
    assert_eq!(
        label_of(cx, d.win, "settings-nav-fonts-count").as_deref(),
        Some("3")
    );
    assert!(!present(cx, d.win, "settings-nav-appearance-count"));
    click_id(cx, d.win, "settings-ui-font-family");
    assert_eq!(
        d.view.read_with(cx, |v, _| v.open_picker()),
        Some(FontTarget::Ui)
    );
}

#[gpui_kit::test]
fn a_value_changes_from_the_results(cx: &mut TestAppContext) {
    let d = dialog(cx);
    set_query(cx, &d, "density");
    click_id(cx, d.win, "settings-density-compact");
    assert_eq!(get(cx, &d).density, Density::Compact);
}

#[gpui_kit::test]
fn a_keyboard_command_is_found_by_name(cx: &mut TestAppContext) {
    let d = dialog(cx);
    let n = cx
        .update(|cx| dbento_app::keymap::commands(cx))
        .iter()
        .position(|(id, _, _)| *id == "app.open_settings")
        .expect("the command exists");
    set_query(cx, &d, "open settings");
    assert!(present(cx, d.win, "settings-page-keyboard"));
    assert!(present(cx, d.win, format!("settings-keymap-command-{n}")));
}

#[gpui_kit::test]
fn no_match_says_so_and_clear_search_brings_the_page_back(cx: &mut TestAppContext) {
    let d = dialog(cx);
    set_query(cx, &d, "zzqqxx");
    assert!(present(cx, d.win, "settings-search-empty"));
    click_id(cx, d.win, "settings-search-empty-clear");
    assert_eq!(query(cx, &d), "");
    assert!(present(cx, d.win, "settings-page-appearance"));
}

#[gpui_kit::test]
fn the_clear_button_and_a_page_click_end_the_search(cx: &mut TestAppContext) {
    let d = dialog(cx);
    assert!(
        !present(cx, d.win, "settings-search-clear"),
        "no text, no clear button"
    );
    set_query(cx, &d, "theme");
    click_id(cx, d.win, "settings-search-clear");
    assert_eq!(query(cx, &d), "");
    set_query(cx, &d, "font");
    click_id(cx, d.win, "settings-nav-updates");
    assert_eq!(query(cx, &d), "");
    assert_eq!(d.view.read_with(cx, |v, _| v.page()), SettingsPage::Updates);
    assert!(present(cx, d.win, "settings-row-check-now"));
}

#[gpui_kit::test]
fn escape_clears_the_query_and_the_font_list_keeps_it(cx: &mut TestAppContext) {
    let d = dialog(cx);
    cx.update_window(d.win, |_, w, cx| {
        d.view.update(cx, |v, cx| v.focus_search(w, cx))
    })
    .unwrap();
    type_text(cx, &d, "theme");
    assert_eq!(query(cx, &d), "theme");
    press(cx, &d, "enter");
    assert_eq!(query(cx, &d), "theme", "Enter does nothing here");
    press(cx, &d, "escape");
    assert_eq!(query(cx, &d), "");
    set_query(cx, &d, "font");
    click_id(cx, d.win, "settings-ui-font-family");
    press(cx, &d, "escape");
    assert_eq!(d.view.read_with(cx, |v, _| v.open_picker()), None);
    assert_eq!(query(cx, &d), "font", "the list's Escape leaves the query");
}

#[gpui_kit::test]
fn the_results_page_turns_load_on_scroll_off_and_on(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-results");
    assert_eq!(d.view.read_with(cx, |v, _| v.page()), SettingsPage::Results);
    assert!(present(cx, d.win, "settings-row-load-on-scroll"));
    assert!(get(cx, &d).load_on_scroll, "on by default");
    click_id(cx, d.win, "settings-load-on-scroll");
    assert!(!get(cx, &d).load_on_scroll);
    click_id(cx, d.win, "settings-load-on-scroll");
    assert!(get(cx, &d).load_on_scroll);
}

#[gpui_kit::test]
fn the_results_page_switches_the_filter_row(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-results");
    assert!(present(cx, d.win, "settings-row-column-filters"));
    assert!(get(cx, &d).column_filters, "on by default");
    click_id(cx, d.win, "settings-column-filters");
    assert!(!get(cx, &d).column_filters);
    click_id(cx, d.win, "settings-column-filters");
    assert!(get(cx, &d).column_filters);
}

#[gpui_kit::test]
fn search_finds_load_on_scroll(cx: &mut TestAppContext) {
    let d = dialog(cx);
    set_query(cx, &d, "scroll");
    assert!(present(cx, d.win, "settings-row-load-on-scroll"));
    assert!(present(cx, d.win, "settings-row-stream-lifetime"));
    assert_eq!(
        label_of(cx, d.win, "settings-nav-results-count").as_deref(),
        Some("2")
    );
}

#[gpui_kit::test]
fn the_results_page_sets_how_long_paused_results_stay_open(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-results");
    assert!(present(cx, d.win, "settings-row-stream-lifetime"));
    for id in [
        "settings-stream-lifetime-1",
        "settings-stream-lifetime-2",
        "settings-stream-lifetime-5",
        "settings-stream-lifetime-10",
        "settings-stream-lifetime-30",
        "settings-stream-lifetime-never",
    ] {
        assert!(present(cx, d.win, id), "{id}");
    }
    assert_eq!(
        selected_of(cx, &d, "settings-stream-lifetime-2"),
        Some(true),
        "2 min by default"
    );
    assert_eq!(
        label_of(cx, d.win, "settings-stream-lifetime-never").as_deref(),
        Some("Never")
    );
    click_id(cx, d.win, "settings-stream-lifetime-5");
    assert_eq!(get(cx, &d).stream_lifetime_minutes, 5);
    click_id(cx, d.win, "settings-stream-lifetime-never");
    assert_eq!(get(cx, &d).stream_lifetime_minutes, 0);
}

#[gpui_kit::test]
fn a_hand_edited_lifetime_shows_as_its_own_choice(cx: &mut TestAppContext) {
    let d = dialog_over(cx, true, Some(r#"{"stream_lifetime_minutes":7}"#));
    click_id(cx, d.win, "settings-nav-results");
    assert_eq!(
        label_of(cx, d.win, "settings-stream-lifetime-7").as_deref(),
        Some("7 min")
    );
    assert_eq!(
        selected_of(cx, &d, "settings-stream-lifetime-7"),
        Some(true)
    );
    click_id(cx, d.win, "settings-stream-lifetime-5");
    assert_eq!(get(cx, &d).stream_lifetime_minutes, 5);
    assert!(
        !present(cx, d.win, "settings-stream-lifetime-7"),
        "the extra choice goes once another is picked"
    );
}

#[gpui_kit::test]
fn search_finds_the_stream_lifetime_by_its_lock_words(cx: &mut TestAppContext) {
    let d = dialog(cx);
    set_query(cx, &d, "snapshot");
    assert!(present(cx, d.win, "settings-row-stream-lifetime"));
    assert!(!present(cx, d.win, "settings-row-load-on-scroll"));
}

#[gpui_kit::test]
fn the_results_page_sets_the_memory_for_all_results(cx: &mut TestAppContext) {
    let d = dialog(cx);
    click_id(cx, d.win, "settings-nav-results");
    assert!(present(cx, d.win, "settings-row-results-memory"));
    for id in [
        "settings-results-memory-1",
        "settings-results-memory-2",
        "settings-results-memory-4",
        "settings-results-memory-8",
        "settings-results-memory-16",
        "settings-results-memory-off",
    ] {
        assert!(present(cx, d.win, id), "{id}");
    }
    assert_eq!(
        selected_of(cx, &d, "settings-results-memory-1"),
        Some(true),
        "1 GiB by default"
    );
    assert_eq!(
        label_of(cx, d.win, "settings-results-memory-off").as_deref(),
        Some("Off")
    );
    click_id(cx, d.win, "settings-results-memory-8");
    assert_eq!(get(cx, &d).results_memory_gib, 8);
    click_id(cx, d.win, "settings-results-memory-off");
    assert_eq!(get(cx, &d).results_memory_gib, 0);
}

#[gpui_kit::test]
fn the_backgrounds_checkbox_changes_the_setting(cx: &mut TestAppContext) {
    let d = dialog(cx);
    assert!(get(cx, &d).color_backgrounds);
    click_id(cx, d.win, "settings-color-backgrounds");
    assert!(!get(cx, &d).color_backgrounds);
    click_id(cx, d.win, "settings-color-backgrounds");
    assert!(get(cx, &d).color_backgrounds);
}

fn wait_save(cx: &mut TestAppContext) {
    cx.executor()
        .advance_clock(SAVE_DELAY + Duration::from_millis(1));
    cx.run_until_parked();
}

/// Saves `text` as another window would, and has this one look at the file.
fn elsewhere(cx: &mut TestAppContext, d: &D, text: &str) {
    std::fs::write(AppPaths::in_dir(d.files.path()).settings, text).unwrap();
    d.store.update(cx, |s, cx| s.reread(cx));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn another_windows_change_never_refills_a_size_being_typed(cx: &mut TestAppContext) {
    let d = dialog_over(cx, true, Some("{}"));
    click_id(cx, d.win, "settings-nav-fonts");
    focus_size(cx, &d, FontTarget::Ui);
    press(cx, &d, "ctrl-a");
    press(cx, &d, "backspace");
    assert_eq!(size_text(cx, &d, FontTarget::Ui), "");
    elsewhere(cx, &d, r#"{"ui_font":{"size":14},"grid_font":{"size":18}}"#);
    assert_eq!(size_text(cx, &d, FontTarget::Ui), "", "emptied");
    assert_eq!(size_text(cx, &d, FontTarget::Grid), "18", "not in use");
    type_text(cx, &d, "1");
    wait_save(cx);
    elsewhere(cx, &d, r#"{"ui_font":{"size":14}}"#);
    assert_eq!(size_text(cx, &d, FontTarget::Ui), "1", "half typed");
    type_text(cx, &d, "5");
    assert_eq!(get(cx, &d).ui_font.size, 15);
    wait_save(cx);
    // Typed out and saved, it follows the file again, as an unused field does.
    elsewhere(cx, &d, r#"{"ui_font":{"size":13}}"#);
    assert_eq!(size_text(cx, &d, FontTarget::Ui), "13");
}

#[gpui_kit::test]
fn a_half_typed_size_never_undoes_another_windows_when_it_is_left(cx: &mut TestAppContext) {
    let d = dialog_over(cx, true, Some("{}"));
    let activate = |cx: &mut TestAppContext| {
        cx.update_window(d.win, |_, w, _| w.activate_window())
            .unwrap();
        cx.run_until_parked();
    };
    // Only a window in front hears that a field was left.
    activate(cx);
    click_id(cx, d.win, "settings-nav-fonts");
    let path = AppPaths::in_dir(d.files.path()).settings;
    let theirs = r#"{"ui_font":{"size":16}}"#;
    let half_typed = |cx: &mut TestAppContext| {
        focus_size(cx, &d, FontTarget::Ui);
        press(cx, &d, "ctrl-a");
        type_text(cx, &d, "1");
        wait_save(cx);
        elsewhere(cx, &d, theirs);
        assert_eq!(size_text(cx, &d, FontTarget::Ui), "1");
    };
    for other_field in [true, false] {
        half_typed(cx);
        if other_field {
            focus_size(cx, &d, FontTarget::Grid);
        } else {
            VisualTestContext::from_window(d.win, cx).deactivate_window();
            cx.run_until_parked();
        }
        wait_save(cx);
        assert_eq!(size_text(cx, &d, FontTarget::Ui), "16");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs, "unwritten");
        activate(cx);
    }
    // Typed out, the same size is a choice.
    half_typed(cx);
    type_text(cx, &d, "2");
    wait_save(cx);
    assert_eq!(get(cx, &d).ui_font.size, 12);
    assert!(std::fs::read_to_string(&path).unwrap().contains("12"));
}

#[gpui_kit::test]
fn a_reset_refills_a_size_being_typed(cx: &mut TestAppContext) {
    let d = dialog_over(cx, true, Some(r#"{"ui_font":{"size":15}}"#));
    click_id(cx, d.win, "settings-nav-fonts");
    focus_size(cx, &d, FontTarget::Ui);
    press(cx, &d, "ctrl-a");
    press(cx, &d, "backspace");
    assert_eq!(size_text(cx, &d, FontTarget::Ui), "");
    d.store.update(cx, |s, cx| s.reset(cx));
    cx.run_until_parked();
    assert_eq!(size_text(cx, &d, FontTarget::Ui), "13");
}
