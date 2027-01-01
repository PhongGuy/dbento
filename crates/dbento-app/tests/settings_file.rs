use dbento_app::runner::DEFAULT_STREAM_LIFE;
use dbento_app::settings::{
    DEFAULT_RESULTS_MEMORY_GIB, Density, FontChoice, Settings, load, results_memory_choices,
    results_memory_label, stream_lifetime_choices, stream_lifetime_label,
};
use dbento_app::theme::Appearance;
use serde_json::json;
use std::path::{Path, PathBuf};

fn font(family: &str, size: u8) -> FontChoice {
    FontChoice {
        family: family.into(),
        size,
    }
}
fn file(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("settings.json");
    std::fs::write(&path, text).unwrap();
    path
}

#[test]
fn the_defaults_are_the_bundled_fonts_and_system() {
    let s = Settings::default();
    assert_eq!(s.appearance, Appearance::System);
    assert_eq!(s.ui_font, font("Inter", 13));
    assert_eq!(s.editor_font, font("JetBrains Mono", 12));
    assert_eq!(s.grid_font, font("JetBrains Mono", 12));
    assert_eq!(s.density, Density::Default);
    assert!(s.color_backgrounds);
    assert!(s.load_on_scroll);
    assert!(s.extra().is_empty());
    assert_eq!(
        serde_json::to_value(&s).unwrap(),
        json!({
            "appearance": "system",
            "ui_font": { "family": "Inter", "size": 13 },
            "editor_font": { "family": "JetBrains Mono", "size": 12 },
            "grid_font": { "family": "JetBrains Mono", "size": 12 },
            "density": "default",
            "color_backgrounds": true,
            "check_for_updates": true,
            "crash_reports": true,
            "load_on_scroll": true,
            "column_filters": true,
            "stream_lifetime_minutes": 2,
            "results_memory_gib": DEFAULT_RESULTS_MEMORY_GIB
        })
    );
}

#[test]
fn a_missing_file_takes_the_seed_appearance_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let l = load(&path, Appearance::Dark);
    assert_eq!(l.settings.appearance, Appearance::Dark);
    assert_eq!(l.settings.ui_font, font("Inter", 13));
    assert_eq!((l.recovered, l.writable), (None, true));
    assert!(!path.exists());
}

#[test]
fn an_existing_partial_file_ignores_the_seed() {
    let dir = tempfile::tempdir().unwrap();
    let l = load(
        &file(dir.path(), r#"{"density":"compact"}"#),
        Appearance::Dark,
    );
    assert_eq!(
        l.settings.appearance,
        Appearance::System,
        "the seed is for a missing file only"
    );
    assert_eq!(l.settings.density, Density::Compact);
    assert_eq!(l.settings.grid_font, font("JetBrains Mono", 12));
    assert_eq!((l.recovered, l.writable), (None, true));
}

#[test]
fn a_partial_font_keeps_that_fonts_own_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{"grid_font":{"size":14},"ui_font":{"family":"No Such Font"}}"#;
    let s = load(&file(dir.path(), text), Appearance::System).settings;
    assert_eq!(s.grid_font, font("JetBrains Mono", 14));
    assert_eq!(
        s.ui_font,
        font("No Such Font", 13),
        "any family string is kept"
    );
    assert_eq!(s.editor_font, font("JetBrains Mono", 12));
}

#[test]
fn sizes_out_of_range_are_clamped_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{"ui_font":{"size":40},"editor_font":{"size":2},"grid_font":{"size":300}}"#;
    let l = load(&file(dir.path(), text), Appearance::System);
    assert_eq!(l.recovered, None, "out of range is not an error");
    let s = l.settings;
    assert_eq!(
        (s.ui_font.size, s.editor_font.size, s.grid_font.size),
        (16, 10, 20)
    );
    let s = load(
        &file(dir.path(), r#"{"ui_font":{"size":13.6}}"#),
        Appearance::System,
    )
    .settings;
    assert_eq!(s.ui_font.size, 14, "whole pixels, rounded");
}

#[test]
fn clamped_moves_every_size_into_its_range() {
    let mut s = Settings::default();
    s.ui_font.size = 11;
    s.editor_font.size = 30;
    s.grid_font.size = 9;
    let s = s.clamped();
    assert_eq!(
        (s.ui_font.size, s.editor_font.size, s.grid_font.size),
        (12, 24, 10)
    );
}

#[test]
fn unknown_top_level_fields_survive_a_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{"future":{"a":[1,2]},"density":"compact"}"#;
    let s = load(&file(dir.path(), text), Appearance::System).settings;
    assert_eq!(s.extra().get("future"), Some(&json!({"a":[1,2]})));
    let back = serde_json::to_value(&s).unwrap();
    assert_eq!(back["future"], json!({"a":[1,2]}));
    assert_eq!(back["density"], json!("compact"));
}

#[test]
fn a_wrong_type_sets_the_file_aside_and_uses_defaults() {
    for text in [
        r#"{"density":5}"#,
        r#"{"appearance":"purple"}"#,
        r#"{"ui_font":{"size":"big"}}"#,
        "{",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = file(dir.path(), text);
        let l = load(&path, Appearance::Dark);
        assert_eq!(
            l.settings,
            Settings::default(),
            "{text}: defaults, seed ignored"
        );
        let message = l.recovered.unwrap_or_else(|| panic!("{text}: no message"));
        assert!(message.contains("settings.json.bad"), "{message}");
        assert!(!message.contains(text), "the message never quotes the file");
        assert!(
            !path.exists() && dir.path().join("settings.json.bad").exists(),
            "{text}"
        );
        assert!(l.writable);
    }
}

#[test]
fn an_unreadable_file_is_left_alone_and_not_writable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    std::fs::create_dir(&path).unwrap();
    let l = load(&path, Appearance::Dark);
    assert_eq!(l.settings, Settings::default());
    assert!(l.recovered.is_some());
    assert!(!l.writable);
    assert!(path.is_dir(), "the unreadable entry stays where it is");
}

#[test]
fn load_on_scroll_defaults_on_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let partial = load(
        &file(dir.path(), r#"{"density":"compact"}"#),
        Appearance::System,
    );
    assert!(partial.settings.load_on_scroll);
    let off = load(
        &file(dir.path(), r#"{"load_on_scroll":false}"#),
        Appearance::System,
    )
    .settings;
    assert!(!off.load_on_scroll);
    assert_eq!(
        serde_json::to_value(&off).unwrap()["load_on_scroll"],
        json!(false)
    );
}

#[test]
fn the_filter_row_defaults_on_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let read = |text| load(&file(dir.path(), text), Appearance::System).settings;
    assert!(read(r#"{"density":"compact"}"#).column_filters);
    let off = read(r#"{"column_filters":false}"#);
    assert!(!off.column_filters);
    let saved = serde_json::to_string(&off).unwrap();
    assert!(!read(&saved).column_filters);
}

#[test]
fn the_stream_lifetime_defaults_to_two_minutes_and_clamps_on_load() {
    let s = Settings::default();
    assert_eq!(s.stream_lifetime_minutes, 2);
    assert_eq!(
        s.stream_life(),
        Some(DEFAULT_STREAM_LIFE),
        "the setting and the runner agree"
    );
    let dir = tempfile::tempdir().unwrap();
    let minutes = |text: &str| {
        let l = load(&file(dir.path(), text), Appearance::System);
        assert_eq!(l.recovered, None, "{text} is not an error");
        l.settings.stream_lifetime_minutes
    };
    assert_eq!(minutes("{}"), 2, "missing takes the default");
    assert_eq!(minutes(r#"{"stream_lifetime_minutes":7}"#), 7);
    assert_eq!(minutes(r#"{"stream_lifetime_minutes":0}"#), 0);
    assert_eq!(minutes(r#"{"stream_lifetime_minutes":500}"#), 60);
    assert_eq!(minutes(r#"{"stream_lifetime_minutes":-3}"#), 0);
    assert_eq!(minutes(r#"{"stream_lifetime_minutes":9.6}"#), 10);
    let mut never = Settings::default();
    never.stream_lifetime_minutes = 0;
    assert_eq!(never.stream_life(), None);
    let mut s = Settings::default();
    s.stream_lifetime_minutes = 61;
    assert_eq!(s.clamped().stream_lifetime_minutes, 60);
}

#[test]
fn the_lifetime_choices_add_a_hand_edited_value() {
    assert_eq!(stream_lifetime_choices(5), [1, 2, 5, 10, 30, 0]);
    assert_eq!(stream_lifetime_choices(0), [1, 2, 5, 10, 30, 0]);
    assert_eq!(stream_lifetime_choices(7), [1, 2, 5, 7, 10, 30, 0]);
    assert_eq!(stream_lifetime_choices(60), [1, 2, 5, 10, 30, 60, 0]);
    assert_eq!(stream_lifetime_label(0), "Never");
    assert_eq!(stream_lifetime_label(1), "1 min");
    assert_eq!(stream_lifetime_label(7), "7 min");
}

#[test]
fn the_results_memory_defaults_and_clamps_on_load() {
    let s = Settings::default();
    assert_eq!(s.results_memory_gib, DEFAULT_RESULTS_MEMORY_GIB);
    assert_eq!(
        s.results_memory_cap(),
        Some(u64::from(DEFAULT_RESULTS_MEMORY_GIB) << 30)
    );
    let dir = tempfile::tempdir().unwrap();
    let gib = |text: &str| {
        let l = load(&file(dir.path(), text), Appearance::System);
        assert_eq!(l.recovered, None, "{text} is not an error");
        l.settings.results_memory_gib
    };
    assert_eq!(
        gib("{}"),
        DEFAULT_RESULTS_MEMORY_GIB,
        "missing takes the default"
    );
    assert_eq!(gib(r#"{"results_memory_gib":4}"#), 4);
    assert_eq!(gib(r#"{"results_memory_gib":0}"#), 0);
    assert_eq!(gib(r#"{"results_memory_gib":500}"#), 64);
    assert_eq!(gib(r#"{"results_memory_gib":-3}"#), 0);
    assert_eq!(gib(r#"{"results_memory_gib":5.6}"#), 6);
    let mut off = Settings::default();
    off.results_memory_gib = 0;
    assert_eq!(off.results_memory_cap(), None);
    off.results_memory_gib = 65;
    assert_eq!(off.clamped().results_memory_gib, 64);
    let mut four = Settings::default();
    four.results_memory_gib = 4;
    let back: Settings = serde_json::from_value(serde_json::to_value(&four).unwrap()).unwrap();
    assert_eq!(back.results_memory_gib, 4);
}

#[test]
fn the_results_memory_choices_add_a_hand_edited_value() {
    assert_eq!(results_memory_choices(2), [1, 2, 4, 8, 16, 0]);
    assert_eq!(results_memory_choices(0), [1, 2, 4, 8, 16, 0]);
    assert_eq!(results_memory_choices(3), [1, 2, 3, 4, 8, 16, 0]);
    assert_eq!(results_memory_choices(64), [1, 2, 4, 8, 16, 64, 0]);
    assert_eq!(results_memory_label(0), "Off");
    assert_eq!(results_memory_label(2), "2 GiB");
}

#[test]
fn color_backgrounds_are_on_unless_the_file_turns_them_off() {
    let dir = tempfile::tempdir().unwrap();
    let missing = load(&file(dir.path(), "{}"), Appearance::System).settings;
    assert!(missing.color_backgrounds);
    let off = load(
        &file(dir.path(), r#"{"color_backgrounds":false}"#),
        Appearance::System,
    )
    .settings;
    assert!(!off.color_backgrounds);
    let back = serde_json::to_value(&off).unwrap();
    assert_eq!(back["color_backgrounds"], json!(false));
}
