use dbento_app::settings_index::{CommandInfo, ENTRIES, Hit, SettingsPage, entry, search};
use gpui_kit::SharedString;

fn hits(query: &str, commands: &[CommandInfo<'_>], page: SettingsPage) -> Vec<Hit> {
    search(query, commands)
        .expect("a non-blank query searches")
        .into_iter()
        .find(|p| p.page == page)
        .expect("every page is listed")
        .hits
}
fn setting(key: &str) -> Hit {
    Hit::Setting(entry(key).expect("a known key"))
}

#[test]
fn the_table_has_unique_keys_and_every_page_has_a_row() {
    let mut keys: Vec<_> = ENTRIES.iter().map(|e| e.key).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), ENTRIES.len(), "keys are unique");
    for page in SettingsPage::ALL {
        assert!(ENTRIES.iter().any(|e| e.page == page), "{page:?} has a row");
    }
    let slugs: Vec<_> = SettingsPage::ALL.iter().map(|p| p.slug()).collect();
    assert_eq!(
        slugs,
        [
            "appearance",
            "fonts",
            "results",
            "keyboard",
            "ai",
            "updates"
        ]
    );
}

#[test]
fn a_blank_query_is_not_a_search() {
    assert_eq!(search("", &[]), None);
    assert_eq!(search("   ", &[]), None);
}

#[test]
fn matching_ignores_case_and_lists_every_page() {
    let all = search("THEME", &[]).expect("searches");
    assert_eq!(all.len(), 6, "every page is listed");
    assert_eq!(
        hits("THEME", &[], SettingsPage::Appearance),
        [setting("theme")]
    );
    assert!(hits("THEME", &[], SettingsPage::Fonts).is_empty());
}

#[test]
fn every_term_must_match() {
    assert_eq!(
        hits("editor size", &[], SettingsPage::Fonts),
        [setting("editor-font")]
    );
    assert!(hits("editor zebra", &[], SettingsPage::Fonts).is_empty());
}

#[test]
fn the_page_title_finds_its_rows() {
    assert_eq!(
        hits("fonts", &[], SettingsPage::Fonts),
        [
            setting("ui-font"),
            setting("editor-font"),
            setting("grid-font")
        ]
    );
}

#[test]
fn a_command_is_found_by_label_id_and_keys() {
    let keys: [SharedString; 1] = ["ctrl-enter".into()];
    let commands = [CommandInfo {
        id: "query.run",
        label: "Run query",
        keys: &keys,
    }];
    for q in ["run", "QUERY.RUN", "ctrl-enter"] {
        assert_eq!(
            hits(q, &commands, SettingsPage::Keyboard),
            [Hit::Command(0)],
            "{q}"
        );
    }
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        hits("ctrl+enter", &commands, SettingsPage::Keyboard),
        [Hit::Command(0)]
    );
}

#[test]
fn settings_come_before_commands_and_counts_add_up() {
    let commands = [
        CommandInfo {
            id: "query.run",
            label: "Run query",
            keys: &[],
        },
        CommandInfo {
            id: "app.open_settings",
            label: "Open settings",
            keys: &[],
        },
    ];
    assert_eq!(
        hits("open", &commands, SettingsPage::Keyboard),
        [setting("keymap-file"), Hit::Command(1)]
    );
    let total: usize = search("open", &commands)
        .expect("searches")
        .iter()
        .map(|p| p.hits.len())
        .sum();
    assert_eq!(total, 2, "nothing else says open");
}

#[test]
fn no_match_gives_empty_pages() {
    let all = search("zzqqxx", &[]).expect("searches");
    assert!(all.iter().all(|p| p.hits.is_empty()));
}

#[test]
fn scrolling_words_find_the_load_on_scroll_row() {
    for q in ["load more", "fetch", "infinite"] {
        assert_eq!(
            hits(q, &[], SettingsPage::Results),
            [setting("load-on-scroll")],
            "{q}"
        );
    }
    let e = entry("load-on-scroll").expect("a row");
    assert_eq!(e.label, "Load rows on scroll");
    assert!(e.description.contains("first rows"), "{}", e.description);
    assert_eq!(SettingsPage::Results.title(), "Results");
}

#[test]
fn pause_and_lock_words_find_the_stream_lifetime_row() {
    for q in [
        "pause",
        "paused",
        "lock",
        "snapshot",
        "lifetime",
        "stream",
        "close paused",
    ] {
        assert_eq!(
            hits(q, &[], SettingsPage::Results),
            [setting("stream-lifetime")],
            "{q}"
        );
    }
    assert_eq!(
        hits("scroll", &[], SettingsPage::Results),
        [setting("load-on-scroll"), setting("stream-lifetime")]
    );
    assert_eq!(
        hits("results", &[], SettingsPage::Results),
        [
            setting("load-on-scroll"),
            setting("column-filters"),
            setting("stream-lifetime"),
            setting("results-memory")
        ]
    );
    let e = entry("stream-lifetime").expect("a row");
    assert_eq!(e.label, "Close paused results after");
    assert!(e.description.contains("1 min"), "{}", e.description);
}

#[test]
fn memory_words_find_the_results_memory_row() {
    for q in ["memory", "limit", "total", "ram", "gib"] {
        assert_eq!(
            hits(q, &[], SettingsPage::Results),
            [setting("results-memory")],
            "{q}"
        );
    }
    let e = entry("results-memory").expect("a row");
    assert_eq!(e.label, "Memory for all results");
    assert_eq!(e.page, SettingsPage::Results);
}

#[test]
fn colour_words_find_the_backgrounds_row() {
    let row = [setting("color-backgrounds")];
    for q in ["colour", "tint", "production", "folder", "connection back"] {
        assert_eq!(hits(q, &[], SettingsPage::Appearance), row, "{q}");
    }
    let appearance: Vec<_> = (ENTRIES.iter())
        .filter(|e| e.page == SettingsPage::Appearance)
        .map(|e| e.key)
        .collect();
    assert_eq!(appearance, ["theme", "density", "color-backgrounds"]);
}
