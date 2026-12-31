//! The settings pages, a table of every setting on them, and the search over that table
//! and the keyboard commands. Pure data and matching: no `App`, so the dialog and its tests
//! share one source of truth for what a query finds.

use gpui_kit::SharedString;
use gpui_kit::assets::IconName;

use crate::keymap::plus_keys;
use crate::ui::Icons;

/// One page of the settings sidebar.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsPage {
    /// Theme, density and row colors.
    Appearance,
    /// The interface, editor and grid fonts.
    Fonts,
    /// How result grids load their rows.
    Results,
    /// The keymap file and every command.
    Keyboard,
    /// What an AI client may tune about its own MCP limits.
    Ai,
    /// The update checks and the crash reports.
    Updates,
}

impl SettingsPage {
    /// Every page, in sidebar order.
    pub const ALL: [SettingsPage; 6] = [
        SettingsPage::Appearance,
        SettingsPage::Fonts,
        SettingsPage::Results,
        SettingsPage::Keyboard,
        SettingsPage::Ai,
        SettingsPage::Updates,
    ];

    /// The page's id fragment, as in `settings-nav-{slug}`.
    pub fn slug(self) -> &'static str {
        match self {
            SettingsPage::Appearance => "appearance",
            SettingsPage::Fonts => "fonts",
            SettingsPage::Results => "results",
            SettingsPage::Keyboard => "keyboard",
            SettingsPage::Ai => "ai",
            SettingsPage::Updates => "updates",
        }
    }

    /// The page's name in the sidebar and its header.
    pub fn title(self) -> &'static str {
        match self {
            SettingsPage::Appearance => "Appearance",
            SettingsPage::Fonts => "Fonts",
            SettingsPage::Results => "Results",
            SettingsPage::Keyboard => "Keyboard",
            SettingsPage::Ai => "AI",
            SettingsPage::Updates => "Updates",
        }
    }

    /// One line under the page header.
    pub fn description(self) -> &'static str {
        match self {
            SettingsPage::Appearance => "How Dbento looks: theme, density and row colors.",
            SettingsPage::Fonts => "Typefaces and sizes for the interface, editor and grids.",
            SettingsPage::Results => "How result grids load their rows.",
            SettingsPage::Keyboard => "Every command and the keys bound to it.",
            SettingsPage::Ai => {
                "What an AI client may change about its own MCP limits in this workspace."
            }
            SettingsPage::Updates => "New versions, and what happens after a crash.",
        }
    }

    /// The sidebar icon.
    pub fn icon(self) -> IconName {
        match self {
            SettingsPage::Appearance => Icons::SunMoon,
            SettingsPage::Fonts => Icons::FileText,
            SettingsPage::Results => Icons::Rows3,
            SettingsPage::Keyboard => Icons::Key,
            SettingsPage::Ai => Icons::Bot,
            SettingsPage::Updates => Icons::Download,
        }
    }
}

/// One searchable setting row.
#[non_exhaustive]
#[derive(Debug, PartialEq, Eq)]
pub struct SettingEntry {
    /// The stable id fragment, unique across the table.
    pub key: &'static str,
    /// The page the row lives on.
    pub page: SettingsPage,
    /// The row's name.
    pub label: &'static str,
    /// One line under the name.
    pub description: &'static str,
    /// Extra words that find the row but are not shown.
    pub keywords: &'static [&'static str],
}

/// Every setting row, in the order its page shows them.
pub const ENTRIES: &[SettingEntry] = &[
    SettingEntry {
        key: "theme",
        page: SettingsPage::Appearance,
        label: "Theme",
        description: "Follow the system, or always use dark or light.",
        keywords: &["appearance", "dark", "light", "system", "mode", "color"],
    },
    SettingEntry {
        key: "density",
        page: SettingsPage::Appearance,
        label: "Density",
        description: "Row height and spacing in lists and grids.",
        keywords: &["compact", "spacing", "rows", "padding"],
    },
    SettingEntry {
        key: "color-backgrounds",
        page: SettingsPage::Appearance,
        label: "Folder and connection backgrounds",
        description: "Tint rows in the explorer and search with their color. Off: only the marks and names keep it.",
        keywords: &[
            "color",
            "colour",
            "tint",
            "production",
            "folder",
            "connection",
            "background",
        ],
    },
    SettingEntry {
        key: "ui-font",
        page: SettingsPage::Fonts,
        label: "Interface font",
        description: "Used by menus, panels and dialogs.",
        keywords: &["ui", "family", "size", "typeface"],
    },
    SettingEntry {
        key: "editor-font",
        page: SettingsPage::Fonts,
        label: "Editor font",
        description: "Used by the SQL editor.",
        keywords: &["sql", "monospace", "family", "size", "code"],
    },
    SettingEntry {
        key: "grid-font",
        page: SettingsPage::Fonts,
        label: "Grid font",
        description: "Used by result grids.",
        keywords: &["results", "table", "cells", "family", "size"],
    },
    SettingEntry {
        key: "load-on-scroll",
        page: SettingsPage::Results,
        label: "Load rows on scroll",
        description: "Scrolling to the end of a result loads more rows. Off: only the Fetch buttons load more, and the first rows no longer load on scroll either.",
        keywords: &[
            "infinite", "fetch", "more", "page", "grid", "results", "auto",
        ],
    },
    SettingEntry {
        key: "column-filters",
        page: SettingsPage::Results,
        label: "Filter row",
        description: "A search field under each column name narrows the rows. Hiding the row keeps its filters.",
        keywords: &["search", "find", "column", "header", "grid", "narrow"],
    },
    SettingEntry {
        key: "stream-lifetime",
        page: SettingsPage::Results,
        label: "Close paused results after",
        description: "A paused result keeps its query alive on the server, so it closes after this long. On production connections it closes after 1 min at most.",
        keywords: &[
            "stream", "pause", "paused", "scroll", "lock", "snapshot", "lifetime",
        ],
    },
    SettingEntry {
        key: "results-memory",
        page: SettingsPage::Results,
        label: "Memory for all results",
        description: "When the rows loaded in all tabs together hold this much, rows stop loading by themselves. This counts loaded rows only; the app as a whole uses memory beyond it. Off: no total limit; each result keeps its own budget.",
        keywords: &["memory", "limit", "total", "ram", "gib", "budget", "cap"],
    },
    SettingEntry {
        key: "keymap-file",
        page: SettingsPage::Keyboard,
        label: "Keymap file",
        description: "Change keys in this JSON file, then reload it.",
        keywords: &["shortcuts", "keybindings", "json", "open", "reload", "path"],
    },
    SettingEntry {
        key: "keymap-problems",
        page: SettingsPage::Keyboard,
        label: "Problems",
        description: "What was wrong with the keymap file when it was last read.",
        keywords: &["errors", "warnings", "keymap", "invalid"],
    },
    SettingEntry {
        key: "ai-tuning",
        page: SettingsPage::Ai,
        label: "Let the AI tune its limits",
        description: "Within your ceilings, an AI client may change its own query limits for its session.",
        keywords: &["mcp", "ai", "tune", "limits", "set_limits", "enable"],
    },
    SettingEntry {
        key: "ai-ceilings",
        page: SettingsPage::Ai,
        label: "Ceilings",
        description: "How far the AI may raise each limit.",
        keywords: &[
            "mcp", "limits", "rows", "bytes", "budget", "cell", "max", "ceiling",
        ],
    },
    SettingEntry {
        key: "ai-locks",
        page: SettingsPage::Ai,
        label: "Locks",
        description: "A locked limit stays as it is. The timeout and production connections can only be tightened.",
        keywords: &["mcp", "lock", "timeout", "production", "red", "tighten"],
    },
    SettingEntry {
        key: "ai-log",
        page: SettingsPage::Ai,
        label: "Change log",
        description: "What the AI tried to change, newest first.",
        keywords: &["mcp", "audit", "history", "tuning", "log"],
    },
    SettingEntry {
        key: "ai-reset",
        page: SettingsPage::Ai,
        label: "Reset tuned values",
        description: "Voids every value the AI has tuned in this workspace.",
        keywords: &["mcp", "reset", "limits", "clear"],
    },
    SettingEntry {
        key: "ai-safety",
        page: SettingsPage::Ai,
        label: "Always enforced",
        description: "Read-only sessions, write approval, hidden columns and the AI login cannot be tuned.",
        keywords: &[
            "mcp",
            "safety",
            "read-only",
            "approval",
            "hidden",
            "login",
            "locked",
        ],
    },
    SettingEntry {
        key: "check-updates",
        page: SettingsPage::Updates,
        label: "Check automatically",
        description: "Look for a new version when Dbento starts.",
        keywords: &["updates", "version", "release", "auto"],
    },
    SettingEntry {
        key: "check-now",
        page: SettingsPage::Updates,
        label: "Check now",
        description: "Look for a new version right away.",
        keywords: &["updates", "version", "manual"],
    },
    SettingEntry {
        key: "crash-reports",
        page: SettingsPage::Updates,
        label: "Crash reports",
        description: "After a crash, the next start offers a report you can read. Dbento sends nothing itself.",
        keywords: &["crash", "error", "bug", "privacy"],
    },
];

/// The row in [`ENTRIES`] with this key.
pub fn entry(key: &str) -> Option<&'static SettingEntry> {
    ENTRIES.iter().find(|e| e.key == key)
}

/// A keyboard command as the search sees it.
#[derive(Debug, Clone, Copy)]
pub struct CommandInfo<'a> {
    /// The command id, as in the keymap file.
    pub id: &'a str,
    /// The command's name.
    pub label: &'a str,
    /// The bound keys, in stored form.
    pub keys: &'a [SharedString],
}

/// One search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// A setting row.
    Setting(&'static SettingEntry),
    /// An index into the commands slice given to [`search`].
    Command(usize),
}

/// The results on one page.
#[derive(Debug, PartialEq, Eq)]
pub struct PageHits {
    /// The page.
    pub page: SettingsPage,
    /// Its matches, settings first.
    pub hits: Vec<Hit>,
}

/// None for a blank query; otherwise one [`PageHits`] per page in [`SettingsPage::ALL`]
/// order (hits may be empty), settings in [`ENTRIES`] order before commands in slice order.
/// Every whitespace-separated term must be a case-insensitive substring of the haystack.
/// Commands belong to [`SettingsPage::Keyboard`].
pub fn search(query: &str, commands: &[CommandInfo<'_>]) -> Option<Vec<PageHits>> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return None;
    }
    let matches = |haystack: &str| terms.iter().all(|t| haystack.contains(t.as_str()));

    // Each haystack joins its fields with newlines, so a term never matches across two.
    let mut pages: Vec<PageHits> = SettingsPage::ALL
        .iter()
        .map(|&page| PageHits {
            page,
            hits: Vec::new(),
        })
        .collect();
    for page in &mut pages {
        for e in ENTRIES.iter().filter(|e| e.page == page.page) {
            let mut hay = [e.label, e.description, page.page.title()].join("\n");
            for k in e.keywords {
                hay.push('\n');
                hay.push_str(k);
            }
            if matches(&hay.to_lowercase()) {
                page.hits.push(Hit::Setting(e));
            }
        }
        if page.page == SettingsPage::Keyboard {
            for (i, c) in commands.iter().enumerate() {
                // Keys match as stored, as the chip shows them, and spelled with "+", since
                // the chip draws some keys as glyphs ("Ctrl+⏎") that nobody types.
                let mut hay = [c.label, c.id].join("\n");
                for k in c.keys {
                    for form in [k.to_string(), plus_keys(k), k.replace('-', "+")] {
                        hay.push('\n');
                        hay.push_str(&form);
                    }
                }
                if matches(&hay.to_lowercase()) {
                    page.hits.push(Hit::Command(i));
                }
            }
        }
    }
    Some(pages)
}
