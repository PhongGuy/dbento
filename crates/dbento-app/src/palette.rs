//! The command palette: query prefixes, the subsequence ranker, the groups of rows it shows,
//! and the dialog view that hosts them.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use dbento_core::{Color, RelationKind, RelationRef, SavedQuery};
use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{Cancel, SelectDown, SelectUp};
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IndexPath, WindowExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, TestSupportExt, Window, div, px, rems,
};

use crate::catalog::CatalogQuery;
use crate::confirm::{enter_closes, frame};
use crate::keymap::{self, chip_keys};
use crate::link::LinkState;
use crate::row_color::{RowLook, name_color, row_look, tint_on};
use crate::schema_tree::{NodeKey, lone_schema};
use crate::settings;
use crate::shell_link;
use crate::sidebar::{Sidebar, color_name};
use crate::theme::{self, CycleAppearance};
use crate::ui::{self, Icons};

/// Which sources a palette query searches, picked by its leading prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No prefix: tables, saved queries, recent tables, connections and commands.
    All,
    /// `>`: commands only.
    Commands,
    /// `#`: saved queries only.
    Queries,
    /// `?`: keyboard shortcuts only.
    Shortcuts,
}

// Each mode's prefix and what the footer says it searches; the one table parsing reads.
const PREFIXES: [(&str, Mode, &str); 3] = [
    (">", Mode::Commands, "commands"),
    ("#", Mode::Queries, "saved queries"),
    ("?", Mode::Shortcuts, "shortcuts"),
];

/// One leading `>`, `#` or `?` picks Commands, Queries or Shortcuts; the rest, trimmed, is the search.
pub fn parse_query(raw: &str) -> (Mode, &str) {
    let raw = raw.trim();
    PREFIXES
        .iter()
        .find_map(|(p, mode, _)| Some((*mode, raw.strip_prefix(p)?.trim())))
        .unwrap_or((Mode::All, raw))
}

/// The footer's prefixes, each with what it searches; empty once a prefix is typed.
pub fn prefix_hints(raw: &str) -> Vec<(&'static str, &'static str)> {
    if parse_query(raw).0 != Mode::All {
        return Vec::new();
    }
    PREFIXES.iter().map(|(p, _, what)| (*p, *what)).collect()
}

/// A row the ranker scores, by its searchable text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The text the query is matched against.
    pub text: String,
}

const MATCH: i64 = 1;
const WORD_START: i64 = 2;
// Larger than WORD_START, so a contiguous run beats the same letters at scattered word starts.
const ADJACENT: i64 = 3;

/// Indices of the candidates whose text holds `query` as a case-insensitive subsequence,
/// best first; an empty query keeps every index in input order.
pub fn rank(query: &str, candidates: &[Candidate]) -> Vec<usize> {
    if query.is_empty() {
        return (0..candidates.len()).collect();
    }
    let query = lower(query);
    let mut scored: Vec<(i64, usize, usize)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let text = lower(&c.text);
            score(&query, &text).map(|s| (s, text.len(), i))
        })
        .collect();
    // Higher score first, then shorter text, then input order.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    scored.into_iter().map(|(_, _, i)| i).collect()
}

fn lower(s: &str) -> Vec<char> {
    s.chars().flat_map(char::to_lowercase).collect()
}

/// The best alignment's score, or `None` when `query` is not a subsequence of `text`.
/// Row `i` of the DP holds, per text position `j`, the best score with query char `i`
/// matched at `j`; each row reads the previous one's diagonal (adjacent) and prefix maximum.
fn score(query: &[char], text: &[char]) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let gain = |j: usize| {
        let start = j == 0 || matches!(text[j - 1], '.' | '_' | '-' | '/' | ' ');
        MATCH + if start { WORD_START } else { 0 }
    };
    let mut prev: Vec<Option<i64>> = (0..text.len())
        .map(|j| (text[j] == query[0]).then(|| gain(j)))
        .collect();
    for &q in &query[1..] {
        let mut row = vec![None; text.len()];
        // Best score in prev over positions strictly before j - 1 (a gap before this match).
        let mut best_before: Option<i64> = None;
        for j in 1..text.len() {
            if j >= 2 {
                best_before = best_before.max(prev[j - 2]);
            }
            if text[j] != q {
                continue;
            }
            let adjacent = prev[j - 1].map(|s| s + ADJACENT);
            row[j] = adjacent.max(best_before).map(|s| s + gain(j));
        }
        prev = row;
    }
    prev.into_iter().flatten().max()
}

/// A relation of one connection's loaded catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    /// The connection's name.
    pub connection: String,
    /// The relation.
    pub rel: RelationRef,
    /// Table, view, or another kind.
    pub kind: RelationKind,
}

impl TableRef {
    fn qualified(&self) -> String {
        format!("{}.{}", self.rel.schema(), self.rel.name())
    }

    // The explorer's naming (`CatalogTree::shown_name`): bare under its connection's lone
    // schema. Ranking keeps the qualified name, so "main.alb" still finds a bare "Album".
    fn shown(&self, src: &Sources) -> String {
        match src.lone_schemas.get(&self.connection) {
            Some(only) if *only == self.rel.schema() => self.rel.name().to_owned(),
            _ => self.qualified(),
        }
    }
}

/// How far a connection's catalog has loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogStatus {
    /// Loaded; its tables are in [`Sources::tables`].
    Ready,
    /// Loading now.
    Loading,
    /// Never asked for; the palette does not connect on its own.
    Idle,
    /// The load failed with this message.
    Failed(String),
}

/// One workspace connection and its catalog's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSource {
    /// The connection's name.
    pub name: String,
    /// Its catalog's status.
    pub status: CatalogStatus,
    /// Its own colour, else its folder's.
    pub color: Option<Color>,
}

/// One saved query file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySource {
    /// Its path, as the workspace lists it.
    pub path: String,
    /// The connection it runs on, if it names one.
    pub connection: Option<String>,
}

/// What the palette searches: loaded tables, saved queries, recent tables (newest first)
/// and every connection in workspace order.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// Every relation of every Ready catalog.
    pub tables: Vec<TableRef>,
    /// Saved queries, as the workspace lists them.
    pub queries: Vec<QuerySource>,
    /// Tables opened this session, newest first.
    pub recent: Vec<TableRef>,
    /// Every connection, in workspace order.
    pub connections: Vec<ConnectionSource>,
    /// The effective shortcut list, as [`keymap::shortcuts`] gives it.
    pub shortcuts: Vec<keymap::Shortcut>,
    /// Connections the user asked to search from a Search or Retry row in this palette.
    pub searched: Vec<String>,
    /// Each connection with exactly one schema, and that schema: its rows drop the prefix.
    pub lone_schemas: BTreeMap<String, String>,
    /// Whether the app may manage the shell command, as [`shell_link::available`] says.
    pub shell_link: bool,
}

impl Sources {
    fn color_of(&self, connection: &str) -> Option<Color> {
        (self.connections.iter())
            .find(|c| c.name == connection)
            .and_then(|c| c.color)
    }
}

/// A command the palette runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    /// Opens a tab.
    NewTab,
    /// Closes the active tab.
    CloseTab,
    /// Saves the active tab's query.
    SaveQuery,
    /// Runs the statement at the caret.
    RunStatement,
    /// Runs the whole editor.
    RunAll,
    /// Formats the statement at the caret.
    FormatSql,
    /// Shows the plan of the statement at the caret.
    Explain,
    /// Shows the plan with ANALYZE timings.
    ExplainAnalyze,
    /// Comments or uncomments the selected lines.
    ToggleComment,
    /// Cancels the active run.
    CancelQuery,
    /// Counts the shown result's rows, or cancels the running count.
    CountRows,
    /// Closes the shown result.
    CloseResult,
    /// Closes every result of the active tab.
    CloseAllResults,
    /// Drops the results of every other query tab.
    CloseOtherResults,
    /// Opens the new connection dialog.
    NewConnection,
    /// Opens the New index dialog on the table selected in the explorer.
    NewIndex,
    /// Re-reads `dbento.toml`.
    ReloadWorkspace,
    /// Asks for a folder and switches to its workspace.
    OpenWorkspace,
    /// Closes the workspace back to the welcome view.
    CloseWorkspace,
    /// Asks, then discards the tabs left closed because their connection is gone.
    DiscardLeftTabs,
    /// Signs in to a team server and clones one of its workspaces.
    JoinTeamWorkspace,
    /// Signs the open team workspace's account out of its server.
    TeamSignOut,
    /// Shows or hides history.
    ToggleHistory,
    /// Shows the saved queries panel with the caret in its filter, or hides it.
    ToggleSavedQueries,
    /// Shows or hides the approvals panel.
    ToggleApprovals,
    /// Shows or hides the row inspector.
    ToggleRowInspector,
    /// Shows or hides the value panel.
    ToggleValuePanel,
    /// Moves to the next appearance: System, Dark, Light.
    CycleAppearance,
    /// Opens the Settings dialog.
    OpenSettings,
    /// Checks for a newer release now.
    CheckForUpdates,
    /// Links the bundled CLI into `~/.local/bin`.
    InstallShellCommand,
    /// Takes that link away.
    RemoveShellCommand,
    /// Switches the palette to the shortcut list.
    KeyboardShortcuts,
}

impl PaletteCommand {
    /// Every command, in the order the Commands group lists them.
    pub const ALL: [PaletteCommand; 33] = [
        Self::NewTab,
        Self::CloseTab,
        Self::SaveQuery,
        Self::RunStatement,
        Self::RunAll,
        Self::FormatSql,
        Self::Explain,
        Self::ExplainAnalyze,
        Self::ToggleComment,
        Self::CancelQuery,
        Self::CountRows,
        Self::CloseResult,
        Self::CloseAllResults,
        Self::CloseOtherResults,
        Self::NewConnection,
        Self::NewIndex,
        Self::ReloadWorkspace,
        Self::OpenWorkspace,
        Self::CloseWorkspace,
        Self::DiscardLeftTabs,
        Self::JoinTeamWorkspace,
        Self::TeamSignOut,
        Self::ToggleHistory,
        Self::ToggleSavedQueries,
        Self::ToggleApprovals,
        Self::ToggleRowInspector,
        Self::ToggleValuePanel,
        Self::CycleAppearance,
        Self::OpenSettings,
        Self::CheckForUpdates,
        Self::InstallShellCommand,
        Self::RemoveShellCommand,
        Self::KeyboardShortcuts,
    ];

    /// Whether it needs an app that may manage the shell command.
    fn manages_shell_link(self) -> bool {
        matches!(self, Self::InstallShellCommand | Self::RemoveShellCommand)
    }

    /// The row's label.
    pub fn label(self) -> &'static str {
        match self {
            Self::NewTab => "New tab",
            Self::CloseTab => "Close tab",
            Self::SaveQuery => "Save query",
            Self::RunStatement => "Run statement",
            Self::RunAll => "Run all",
            Self::FormatSql => "Format SQL",
            Self::Explain => "Explain plan",
            Self::ExplainAnalyze => "Explain analyze",
            Self::ToggleComment => "Toggle line comment",
            Self::CancelQuery => "Cancel query",
            Self::CountRows => "Count rows",
            Self::CloseResult => "Close result",
            Self::CloseAllResults => "Close all results",
            Self::CloseOtherResults => "Close results in other tabs",
            Self::NewConnection => "New connection",
            Self::NewIndex => "New index\u{2026}",
            Self::ReloadWorkspace => "Reload dbento.toml",
            Self::OpenWorkspace => "Open workspace\u{2026}",
            Self::CloseWorkspace => "Close workspace",
            Self::DiscardLeftTabs => "Discard left-closed tabs\u{2026}",
            Self::JoinTeamWorkspace => "Join team workspace\u{2026}",
            Self::TeamSignOut => "Sign out of team server",
            Self::ToggleHistory => "Toggle history",
            Self::ToggleSavedQueries => "Toggle saved queries",
            Self::ToggleApprovals => "Toggle approvals",
            Self::ToggleRowInspector => "Toggle row inspector",
            Self::ToggleValuePanel => crate::keymap::VALUE_PANEL_LABEL,
            Self::CycleAppearance => "Toggle appearance",
            Self::OpenSettings => "Open settings",
            Self::CheckForUpdates => "Check for updates",
            Self::InstallShellCommand => "Install dbento shell command",
            Self::RemoveShellCommand => "Remove dbento shell command",
            Self::KeyboardShortcuts => "Keyboard shortcuts",
        }
    }

    /// The keymap action it stands for; None for `KeyboardShortcuts`, the three that
    /// close results, `NewIndex`, `DiscardLeftTabs`, `ToggleApprovals`, the team commands and
    /// the two shell command ones.
    pub fn action(self) -> Option<Box<dyn Action>> {
        Some(match self {
            Self::NewTab => Box::new(keymap::NewTab),
            Self::CloseTab => Box::new(keymap::CloseTab),
            Self::SaveQuery => Box::new(keymap::SaveQuery),
            Self::RunStatement => Box::new(keymap::RunStatement),
            Self::RunAll => Box::new(keymap::RunAll),
            Self::FormatSql => Box::new(keymap::FormatSql),
            Self::Explain => Box::new(keymap::Explain),
            Self::ExplainAnalyze => Box::new(keymap::ExplainAnalyze),
            Self::ToggleComment => Box::new(keymap::ToggleComment),
            Self::CancelQuery => Box::new(keymap::CancelQuery),
            Self::CountRows => Box::new(keymap::CountRows),
            Self::NewConnection => Box::new(keymap::NewConnection),
            Self::ReloadWorkspace => Box::new(keymap::ReloadWorkspace),
            Self::OpenWorkspace => Box::new(keymap::OpenWorkspace),
            Self::CloseWorkspace => Box::new(keymap::CloseWorkspace),
            Self::ToggleHistory => Box::new(keymap::ToggleHistory),
            Self::ToggleSavedQueries => Box::new(keymap::ToggleSavedQueries),
            Self::ToggleRowInspector => Box::new(keymap::ToggleRowInspector),
            Self::ToggleValuePanel => Box::new(keymap::ToggleValuePanel),
            Self::CycleAppearance => Box::new(CycleAppearance),
            Self::OpenSettings => Box::new(keymap::OpenSettings),
            Self::CheckForUpdates => Box::new(keymap::CheckForUpdates),
            Self::KeyboardShortcuts
            | Self::CloseResult
            | Self::CloseAllResults
            | Self::CloseOtherResults
            | Self::NewIndex
            | Self::DiscardLeftTabs
            | Self::ToggleApprovals
            | Self::JoinTeamWorkspace
            | Self::TeamSignOut
            | Self::InstallShellCommand
            | Self::RemoveShellCommand => return None,
        })
    }

    /// The keys the effective keymap binds to its action.
    pub fn keys(self, cx: &App) -> Option<SharedString> {
        self.action().and_then(|a| keymap::keys_for(a.as_ref(), cx))
    }
}

/// One palette row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A loaded relation.
    Table(TableRef),
    /// A relation opened earlier this session.
    Recent(TableRef),
    /// The saved query at this index of [`Sources::queries`].
    Query(usize),
    /// A connection, by name.
    Connection(String),
    /// Loads the named connection's catalog.
    SearchIn(String),
    /// The named connection's catalog is loading.
    Loading(String),
    /// Retries the connection whose catalog failed.
    Failed {
        /// The connection.
        connection: String,
        /// Why its catalog failed.
        message: String,
    },
    /// A command.
    Command(PaletteCommand),
    /// A keyboard shortcut, shown for reference: one label with every chord bound to it.
    Shortcut {
        /// What the keys do.
        label: &'static str,
        /// Its chords, in table order.
        keys: Vec<SharedString>,
    },
    /// A searched connection whose tables do not match the query; shown, never chosen.
    NoMatch {
        /// The connection.
        connection: String,
        /// The search, prefix dropped.
        query: String,
    },
}

/// How a piece of a row's text is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// In the row's text colour.
    Main,
    /// Muted.
    Dim,
    /// In a muted form of the connection's colour, or dim when it has none.
    Tag,
    /// A separator, drawn as a gap instead of its text.
    Gap,
}

/// A piece of a row's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// The text.
    pub text: String,
    /// How it is drawn.
    pub tone: Tone,
}

impl Part {
    fn new(text: impl Into<String>, tone: Tone) -> Part {
        Part {
            text: text.into(),
            tone,
        }
    }
}

// Every saved query lives under `queries/`, so the row shows the path below it.
fn query_label(path: &str) -> String {
    let path = std::path::Path::new(path);
    path.strip_prefix("queries")
        .unwrap_or(path)
        .display()
        .to_string()
}

impl Entry {
    /// The row's text: a table as "schema.name · connection" ("name · connection" under a
    /// lone schema), a query by its path, a connection or status row by name, a command or
    /// shortcut by its label.
    pub fn label(&self, src: &Sources) -> String {
        self.parts(src).into_iter().map(|p| p.text).collect()
    }

    /// [`label`](Self::label) in pieces, each with the tone it is drawn in.
    pub fn parts(&self, src: &Sources) -> Vec<Part> {
        let main = |text: String| vec![Part::new(text, Tone::Main)];
        let detailed = |text: String, detail: &str, tone| {
            vec![
                Part::new(text, Tone::Main),
                Part::new(" \u{b7} ", Tone::Gap),
                Part::new(detail, tone),
            ]
        };
        match self {
            Self::Table(t) | Self::Recent(t) => detailed(t.shown(src), &t.connection, Tone::Tag),
            Self::Query(i) => {
                let path = (src.queries.get(*i)).map_or(String::new(), |q| query_label(&q.path));
                // Only a coloured connection sets its folder apart from the file's name.
                let folder = (self.color(src))
                    .and_then(|_| path.rfind(std::path::is_separator))
                    .map_or(0, |at| at + 1);
                if folder == 0 {
                    return main(path);
                }
                let (folder, file) = path.split_at(folder);
                vec![Part::new(folder, Tone::Tag), Part::new(file, Tone::Main)]
            }
            Self::Connection(name) => main(name.clone()),
            Self::SearchIn(name) => main(format!("Search tables in {name}")),
            Self::Loading(name) => main(format!("Loading tables in {name}\u{2026}")),
            Self::Failed {
                connection,
                message,
            } => detailed(format!("Retry {connection}"), message, Tone::Dim),
            Self::Command(c) => main(c.label().to_owned()),
            Self::Shortcut { label, .. } => main((*label).to_owned()),
            Self::NoMatch { connection, query } if query.is_empty() => {
                main(format!("No tables in {connection}"))
            }
            Self::NoMatch { connection, query } => {
                main(format!("No tables in {connection} match '{query}'"))
            }
        }
    }

    /// The colour of the connection the row belongs to; None for a command, a shortcut, a query
    /// without a connection and a connection the workspace no longer has.
    pub fn color(&self, src: &Sources) -> Option<Color> {
        let connection = match self {
            Self::Table(t) | Self::Recent(t) => &t.connection,
            Self::Query(i) => src.queries.get(*i)?.connection.as_ref()?,
            Self::Connection(name) | Self::SearchIn(name) | Self::Loading(name) => name,
            Self::Failed { connection, .. } | Self::NoMatch { connection, .. } => connection,
            Self::Command(_) | Self::Shortcut { .. } => return None,
        };
        src.color_of(connection)
    }

    /// Whether the row can be highlighted and confirmed: every row but a no-match message.
    pub fn selectable(&self) -> bool {
        !matches!(self, Self::NoMatch { .. })
    }

    /// The chip keys, one chord per chip: a command's keys or a shortcut's chords; empty otherwise.
    pub fn keys(&self, cx: &App) -> Vec<SharedString> {
        match self {
            Self::Command(c) => c.keys(cx).into_iter().collect(),
            Self::Shortcut { keys, .. } => keys.clone(),
            Self::Table(_)
            | Self::Recent(_)
            | Self::Query(_)
            | Self::Connection(_)
            | Self::SearchIn(_)
            | Self::Loading(_)
            | Self::Failed { .. }
            | Self::NoMatch { .. } => Vec::new(),
        }
    }
}

/// One titled group of rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The group's heading.
    pub title: &'static str,
    /// Its rows, best match first.
    pub entries: Vec<Entry>,
}

const TABLE_CAP: usize = 50;
const QUERY_CAP: usize = 20;
const RECENT_CAP: usize = 20;

/// The groups for `raw` (prefix included), empty groups left out. All mode: "Tables and views"
/// (50, then an [`Entry::NoMatch`] per searched connection without a match), "Saved queries"
/// (20), "Recent tables" (20), "Connections", "Commands", then "Tables not loaded" (one
/// unranked status row per connection not Ready). `#`: "Saved queries" only, `>`:
/// "Commands" only, `?`: "Keyboard shortcuts" only, each uncapped. Tables and recent rank by
/// "schema.name", queries by path, connections by name, commands and shortcuts by label.
/// The shell command's two commands show only with [`Sources::shell_link`].
pub fn sections(src: &Sources, raw: &str) -> Vec<Section> {
    let (mode, query) = parse_query(raw);
    // Rank one group's texts and map the surviving indices back to rows, at most `cap` of them.
    let group = |title, texts: Vec<String>, cap: usize, entry: &dyn Fn(usize) -> Entry| {
        let candidates: Vec<Candidate> = texts.into_iter().map(|text| Candidate { text }).collect();
        let entries = rank(query, &candidates)
            .into_iter()
            .take(cap)
            .map(entry)
            .collect();
        Section { title, entries }
    };
    let tables = |cap| {
        let texts = src.tables.iter().map(TableRef::qualified).collect();
        let mut section = group("Tables and views", texts, cap, &|i| {
            Entry::Table(src.tables[i].clone())
        });
        section.entries.extend(no_match(src, query));
        section
    };
    let queries = |cap| {
        let texts = src.queries.iter().map(|q| q.path.clone()).collect();
        group("Saved queries", texts, cap, &Entry::Query)
    };
    let recent = |cap| {
        let texts = src.recent.iter().map(TableRef::qualified).collect();
        group("Recent tables", texts, cap, &|i| {
            Entry::Recent(src.recent[i].clone())
        })
    };
    let connections = || {
        let texts = src.connections.iter().map(|c| c.name.clone()).collect();
        group("Connections", texts, usize::MAX, &|i| {
            Entry::Connection(src.connections[i].name.clone())
        })
    };
    let commands = || {
        // Filtered once: a ranked index only means its command in this very list.
        let list: Vec<PaletteCommand> = PaletteCommand::ALL
            .into_iter()
            .filter(|c| src.shell_link || !c.manages_shell_link())
            .collect();
        let texts = list.iter().map(|c| c.label().to_owned()).collect();
        group("Commands", texts, usize::MAX, &|i| Entry::Command(list[i]))
    };
    let shortcuts = || {
        // One row per label, so a command bound to several chords shows them side by side.
        let mut list: Vec<(&'static str, Vec<SharedString>)> = Vec::new();
        for s in &src.shortcuts {
            match list.iter_mut().find(|(label, _)| *label == s.label) {
                Some((_, keys)) => keys.push(s.keys.clone()),
                None => list.push((s.label, vec![s.keys.clone()])),
            }
        }
        let texts = list.iter().map(|(label, _)| (*label).to_owned()).collect();
        group("Keyboard shortcuts", texts, usize::MAX, &|i| {
            Entry::Shortcut {
                label: list[i].0,
                keys: list[i].1.clone(),
            }
        })
    };
    let groups = match mode {
        Mode::All => vec![
            tables(TABLE_CAP),
            queries(QUERY_CAP),
            recent(RECENT_CAP),
            connections(),
            commands(),
            not_loaded(src),
        ],
        Mode::Queries => vec![queries(usize::MAX)],
        Mode::Commands => vec![commands()],
        Mode::Shortcuts => vec![shortcuts()],
    };
    groups
        .into_iter()
        .filter(|s| !s.entries.is_empty())
        .collect()
}

/// A message row per searched, Ready connection none of whose tables match `query`.
fn no_match(src: &Sources, query: &str) -> Vec<Entry> {
    let ready = |name: &str| {
        (src.connections.iter()).any(|c| c.name == name && c.status == CatalogStatus::Ready)
    };
    src.searched
        .iter()
        .filter(|name| ready(name))
        .filter(|name| {
            let own: Vec<Candidate> = (src.tables.iter())
                .filter(|t| t.connection == **name)
                .map(|t| Candidate {
                    text: t.qualified(),
                })
                .collect();
            rank(query, &own).is_empty()
        })
        .map(|name| Entry::NoMatch {
            connection: name.clone(),
            query: query.to_owned(),
        })
        .collect()
}

/// One status row per connection whose catalog is not Ready, whatever the query.
fn not_loaded(src: &Sources) -> Section {
    let entries = src
        .connections
        .iter()
        .filter_map(|c| {
            let name = c.name.clone();
            match &c.status {
                CatalogStatus::Ready => None,
                CatalogStatus::Loading => Some(Entry::Loading(name)),
                CatalogStatus::Idle => Some(Entry::SearchIn(name)),
                CatalogStatus::Failed(message) => Some(Entry::Failed {
                    connection: name,
                    message: message.clone(),
                }),
            }
        })
        .collect();
    Section {
        title: "Tables not loaded",
        entries,
    }
}

/// Puts `t` first, dropping an equal entry, and keeps at most 20.
pub fn push_recent(list: &mut Vec<TableRef>, t: TableRef) {
    list.retain(|x| *x != t);
    list.insert(0, t);
    list.truncate(RECENT_CAP);
}

/// What a confirmed row asks the subscriber to do. The subscriber closes the dialog
/// (`close_dialog`) before acting: the palette entity drops with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteEvent {
    /// Browse a table or show a view.
    OpenTable(TableRef),
    /// Open a saved query.
    OpenQuery(SavedQuery),
    /// Open a tab on the named connection.
    OpenConnection(String),
    /// Run a command.
    Run(PaletteCommand),
}

/// What the palette reads, passed by value: `open` runs inside the shell's own update, so it
/// never reads the `Shell` entity.
pub struct PaletteInit {
    /// The explorer, whose catalog lists the connections, children included, and their tables.
    pub sidebar: Entity<Sidebar>,
    /// The saved queries, read when the palette opened.
    pub queries: Vec<SavedQuery>,
    /// Some saved queries could not be read, so an empty list is not one without queries.
    pub incomplete: bool,
    /// Tables opened this session, newest first.
    pub recent: Vec<TableRef>,
}

/// The view inside the dialog: root element `palette`, a kit `Command` (filterable off) over
/// [`sections`], each row `("palette-row", n)` labelled [`Entry::label`] with a chip
/// `("palette-keys", n)`, `n` counting rows across groups in display order.
pub struct Palette {
    state: Entity<CommandState>,
    init: PaletteInit,
    // Connections whose catalog the palette loads: open ones at open time, plus those asked for.
    wanted: HashSet<String>,
    // Connections asked for from a Search or Retry row, in the order asked.
    searched: Vec<String>,
    // The labels of the last rendered rows, by group, to tell when rows change; None for a
    // row that can never take the highlight.
    shown: Vec<Vec<Option<String>>>,
    // The query those rows were rendered for.
    shown_query: SharedString,
    // While rows changed under a pointer that has not moved since, the row that keeps the
    // highlight: the kit hover-selects whatever row lands under a resting pointer.
    pinned: Option<String>,
    // The row the pointer rests on, whose hover the pin turned back.
    under: Option<IndexPath>,
    // The user moved the highlight by key or pointer under the current query; until then
    // changed rows hand the highlight to the first row.
    chose: bool,
    // The highlighted row's path, for the rows to draw by: they are built while the kit's own
    // state is being updated, so they can't read it there.
    lit: Rc<Cell<Option<IndexPath>>>,
    _sidebar: Subscription,
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    // A fresh snapshot each render, so a catalog that lands while the palette is open shows.
    fn sources(&self, cx: &App) -> Sources {
        let tree = self.init.sidebar.read(cx).tree();
        let mut tables = Vec::new();
        let mut connections = Vec::new();
        let mut lone_schemas = BTreeMap::new();
        for conn in tree.known_connections() {
            let name = conn.name();
            let schemas = tree.schemas(name);
            if let Some(only) = schemas.and_then(lone_schema) {
                lone_schemas.insert(name.to_owned(), only.to_owned());
            }
            for schema in schemas.into_iter().flatten() {
                let Some(list) = tree.relations(name, schema.name()) else {
                    continue;
                };
                tables.extend(list.items().iter().map(|r| TableRef {
                    connection: name.to_owned(),
                    rel: RelationRef::new(schema.name(), r.name()),
                    kind: r.kind(),
                }));
            }
            // Only the catalog's own failure shows: Retry cannot clear a tab session's.
            let status = match (schemas, tree.link(name)) {
                (Some(_), _) => CatalogStatus::Ready,
                (None, LinkState::Failed(m)) => CatalogStatus::Failed(short_message(&m)),
                (None, _) if self.wanted.contains(name) => CatalogStatus::Loading,
                (None, _) => CatalogStatus::Idle,
            };
            connections.push(ConnectionSource {
                name: name.to_owned(),
                status,
                color: conn.effective_color(),
            });
        }
        Sources {
            tables,
            queries: (self.init.queries.iter())
                .map(|q| QuerySource {
                    path: q.path().display().to_string(),
                    connection: q.connection().map(str::to_owned),
                })
                .collect(),
            recent: self.init.recent.clone(),
            connections,
            shortcuts: keymap::shortcuts(cx),
            searched: self.searched.clone(),
            lone_schemas,
            shell_link: shell_link::available(cx),
        }
    }

    /// Asks the sidebar for each wanted connection's schemas and the relations of every
    /// schema loaded so far. Idempotent: levels already loading or loaded send nothing.
    fn pump(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<String> = self.wanted.iter().cloned().collect();
        self.init.sidebar.update(cx, |sidebar, cx| {
            for conn in wanted {
                let mut queries = vec![CatalogQuery::Schemas];
                let schemas = sidebar.tree().schemas(&conn).unwrap_or_default();
                queries.extend(schemas.iter().map(|s| CatalogQuery::Relations {
                    schema: s.name().to_owned(),
                }));
                sidebar.ensure_loaded(&conn, &queries, cx);
            }
        });
    }

    // Rows that open something emit for the shell; a shortcut row only closes; status rows
    // load their connection and the shortcuts command switches to `? `, both staying open.
    fn confirm(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        let event = match entry {
            Entry::Table(t) | Entry::Recent(t) => PaletteEvent::OpenTable(t.clone()),
            Entry::Query(i) => match self.init.queries.get(*i) {
                Some(q) => PaletteEvent::OpenQuery(q.clone()),
                None => return,
            },
            Entry::Connection(name) => PaletteEvent::OpenConnection(name.clone()),
            Entry::Command(PaletteCommand::KeyboardShortcuts) => {
                return self.state.update(cx, |s, cx| s.set_query("? ", window, cx));
            }
            Entry::Command(c) => PaletteEvent::Run(*c),
            Entry::Shortcut { .. } => return window.close_dialog(cx),
            Entry::SearchIn(name) => return self.search(name.clone(), cx),
            Entry::Failed { connection, .. } => {
                let key = NodeKey::Connection(connection.clone());
                self.init.sidebar.update(cx, |s, cx| s.retry(key, cx));
                return self.search(connection.clone(), cx);
            }
            Entry::Loading(_) | Entry::NoMatch { .. } => return,
        };
        cx.emit(event);
    }

    // Rows that changed keep the entry the user highlighted, or else the first row, until
    // the pointer moves. Under an unchanged query the kit's selection follows the kept row
    // once it has installed the new rows, since a vanished path resets it to the first row.
    fn pin(
        &mut self,
        shown: Vec<Vec<Option<String>>>,
        query: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if shown == self.shown {
            return;
        }
        if query == self.shown_query {
            let this = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                _ = this.update(cx, |p, cx| {
                    if let Some(at) = p.pinned_at() {
                        p.state
                            .update(cx, |s, cx| s.set_selected_index(Some(at), window, cx));
                    }
                });
            });
        }
        if query != self.shown_query {
            self.chose = false;
        }
        self.shown_query = query;
        let was = (self.state.read(cx).selected_index())
            .filter(|_| self.chose)
            .and_then(|ix| self.shown.get(ix.section)?.get(ix.row).cloned().flatten());
        let mut labels = shown.iter().flatten().flatten();
        self.pinned = match was {
            Some(l) if labels.clone().any(|x| *x == l) => Some(l),
            _ => labels.next().cloned(),
        };
        self.shown = shown;
    }

    // Installing new rows can move the kit's highlight without a word, so it is read back once
    // the frame that installed them is done.
    fn relight(&mut self, cx: &mut Context<Self>) {
        let at = self.state.read(cx).selected_index();
        if self.lit.replace(at) != at {
            self.state.update(cx, |_, cx| cx.notify());
        }
    }

    // A highlight the pointer took without moving goes back to the pinned row.
    fn hovered(&mut self, ix: IndexPath, window: &mut Window, cx: &mut Context<Self>) {
        if window.last_input_was_keyboard() {
            return;
        }
        if self.pinned.is_none() {
            return;
        }
        let at = self.pinned_at();
        if at.is_some_and(|at| at != ix) {
            self.under = Some(ix);
            self.state
                .update(cx, |s, cx| s.set_selected_index(at, window, cx));
        }
    }

    // Where the pinned row sits among the shown rows.
    fn pinned_at(&self) -> Option<IndexPath> {
        let pinned = self.pinned.as_deref()?;
        self.shown.iter().enumerate().find_map(|(s, rows)| {
            let r = rows.iter().position(|l| l.as_deref() == Some(pinned))?;
            Some(IndexPath::new(r).section(s))
        })
    }

    // The pointer moved: the pin ends, and the row it rests on takes the highlight it was
    // denied, since moving within that row raises no new hover.
    fn moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pinned = None;
        self.chose = true;
        if let Some(ix) = self.under.take() {
            self.state
                .update(cx, |s, cx| s.set_selected_index(Some(ix), window, cx));
        }
    }

    // A load the user asked for, whose empty result then says so instead of vanishing.
    fn search(&mut self, conn: String, cx: &mut Context<Self>) {
        if !self.searched.contains(&conn) {
            self.searched.push(conn.clone());
        }
        self.want(conn, cx);
    }

    fn want(&mut self, conn: String, cx: &mut Context<Self>) {
        self.wanted.insert(conn);
        self.pump(cx);
        cx.notify();
    }
}

/// An error's first line, cut to 80 characters with an ellipsis.
pub fn short_message(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default();
    if line.chars().count() <= 80 {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(79).collect();
    cut.push('\u{2026}');
    cut
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let src = self.sources(cx);
        let query = self.state.read(cx).query(cx);
        let groups = Rc::new(sections(&src, &query));
        let shown = groups.iter().map(|g| {
            (g.entries.iter())
                .map(|e| e.selectable().then(|| e.label(&src)))
                .collect()
        });
        self.pin(shown.collect(), query.clone(), window, cx);
        cx.defer_in(window, |p, _, cx| p.relight(cx));
        let mut command = Command::new(&self.state)
            .bordered(false)
            .filterable(false)
            .placeholder("Search tables, queries and commands; > commands, # queries, ? shortcuts")
            .max_h(crate::shell::content_size(window).height * 0.6);
        // An empty `#` list says how to make a query; other modes keep the kit's empty slot.
        if parse_query(&query).0 == Mode::Queries && self.init.queries.is_empty() {
            let dim = theme::dim(cx);
            let says = if self.init.incomplete {
                "Some query folders could not be read."
            } else {
                "No saved queries: Ctrl+S saves one under queries/."
            };
            command = command.empty(move |_, _, _| {
                div()
                    .id("palette-empty")
                    .aria_label(says)
                    .test_support()
                    .px_3()
                    .py_3()
                    .text_sm()
                    .text_color(dim)
                    .child(says)
            });
        }
        let hints = prefix_hints(&query);
        if !hints.is_empty() {
            command = command.footer(move |_, _, cx| footer(&hints, cx));
        }
        let mut n = 0;
        for (s, section) in groups.iter().enumerate() {
            let mut group = CommandGroup::new().label(section.title);
            for (r, entry) in section.entries.iter().enumerate() {
                let at = IndexPath::new(r).section(s);
                let item = row(n, at, entry, &src, Rc::clone(&self.lit), cx);
                group = group.item(item.disabled(!entry.selectable()));
                n += 1;
            }
            command = command.group(group);
        }
        let me = cx.entity().downgrade();
        let on_query = me.clone();
        let on_select = me.clone();
        command = command
            .on_query(move |_, _, cx| {
                let _ = on_query.update(cx, |_, cx| cx.notify());
            })
            .on_select(move |ix, window, cx| {
                let _ = on_select.update(cx, |p, cx| {
                    p.lit.set(Some(ix));
                    p.hovered(ix, window, cx);
                });
            })
            // With groups only, the path is (group, position in it), as `sections` built them.
            .on_confirm(move |ix, window, cx| {
                let Some(entry) = groups.get(ix.section).and_then(|s| s.entries.get(ix.row)) else {
                    return;
                };
                let _ = me.update(cx, |p, cx| p.confirm(entry, window, cx));
            });
        // The kit's Escape clears a non-empty query before it closes, and a bare mode prefix
        // counts as one; drop the prefix during capture so that Escape reaches the dialog.
        let state = self.state.clone();
        let refocus = self.state.clone();
        div()
            .id("palette")
            .test_support()
            .on_mouse_move(cx.listener(|p, _, window, cx| p.moved(window, cx)))
            // A press on a row focuses the kit's list frame, which takes no text; once the
            // press settles, hand focus back to the search field so typing carries on there.
            .on_any_mouse_down(move |_, window, cx| {
                let state = refocus.clone();
                window.defer(cx, move |window, cx| {
                    if !state.focus_handle(cx).is_focused(window) {
                        state.update(cx, |s, cx| s.focus(window, cx));
                    }
                });
            })
            .capture_action(cx.listener(|p, _: &SelectUp, _, _| p.chose = true))
            .capture_action(cx.listener(|p, _: &SelectDown, _, _| p.chose = true))
            .capture_action(move |_: &Cancel, window, cx| {
                let query = state.read(cx).query(cx);
                if !query.is_empty() && parse_query(&query).1.is_empty() {
                    state.update(cx, |s, cx| s.set_query("", window, cx));
                }
            })
            .child(command)
    }
}

/// Opens the palette dialog (640 px, 80 px from the top, list at most 60% of the window height)
/// with `mode`'s prefix typed and the input focused.
pub fn open(init: PaletteInit, mode: Mode, window: &mut Window, cx: &mut App) -> Entity<Palette> {
    let state = cx.new(|cx| CommandState::new(window, cx));
    let prefix = (PREFIXES.iter())
        .find(|(_, m, _)| *m == mode)
        .map(|(p, _, _)| format!("{p} "))
        .unwrap_or_default();
    state.update(cx, |s, cx| s.set_query(prefix, window, cx));
    // Only connections already open load on their own; the rest wait for a Search row.
    let sidebar = init.sidebar.clone();
    let known = sidebar.read(cx).tree().known_connections();
    let wanted = (known.iter())
        .map(|c| c.name())
        .filter(|name| {
            let link = sidebar.read(cx).link(name);
            matches!(link, LinkState::Connected | LinkState::Connecting)
        })
        .map(str::to_owned)
        .collect();
    let palette = cx.new(|cx| Palette {
        state: state.clone(),
        init,
        wanted,
        searched: Vec::new(),
        shown: Vec::new(),
        shown_query: SharedString::default(),
        pinned: None,
        under: None,
        chose: false,
        lit: Rc::default(),
        _sidebar: cx.observe(&sidebar, |p: &mut Palette, _, cx| p.pump(cx)),
    });
    palette.update(cx, |p, cx| p.pump(cx));
    let view = palette.clone();
    // Deferred like `confirm::ask`, so the key that asked cannot steal focus back; the
    // dialog focuses its own handle on open, so the input takes focus after it.
    window.defer(cx, move |window, cx| {
        window.open_dialog(cx, move |dialog, _, cx| {
            enter_closes(frame(dialog, px(640.), None, cx))
                .margin_top(px(80.))
                .child(view.clone())
        });
        state.update(cx, |s, cx| s.focus(window, cx));
    });
    palette
}

/// The quiet line under the rows, `palette-footer`: each prefix as a key chip
/// `("palette-prefix", i)` beside what it searches.
fn footer(hints: &[(&'static str, &'static str)], cx: &App) -> impl IntoElement + use<> {
    let (dim, edge) = (theme::dim(cx), cx.theme().border);
    let spoken: Vec<String> = hints
        .iter()
        .map(|(p, what)| format!("{p} {what}"))
        .collect();
    let mut line = h_flex()
        .id("palette-footer")
        .aria_label(spoken.join(", "))
        .test_support()
        .gap_4()
        .px_3()
        .py_1p5()
        .border_t_1()
        .border_color(edge)
        .text_xs()
        .text_color(dim);
    for (i, (prefix, what)) in hints.iter().enumerate() {
        let chip = (ui::key_chip(*prefix, cx).id(("palette-prefix", i)))
            .aria_label(*prefix)
            .test_support();
        line = line.child(h_flex().gap_1p5().child(chip).child(*what));
    }
    line
}

fn entry_icon(entry: &Entry) -> IconName {
    match entry {
        Entry::Table(t) if t.kind == RelationKind::Table => Icons::Table2,
        Entry::Table(_) => Icons::Layers,
        Entry::Recent(_) => Icons::Clock,
        Entry::Query(_) => Icons::FileCode,
        Entry::Connection(_) => Icons::Database,
        Entry::SearchIn(_) => Icons::Search,
        Entry::Loading(_) => Icons::RotateCw,
        Entry::Failed { .. } => Icons::TriangleAlert,
        Entry::Command(_) => Icons::ChevronRight,
        Entry::Shortcut { .. } => Icons::KeyRound,
        Entry::NoMatch { .. } => Icons::Search,
    }
}

/// Row `n` at path `at`: icon, the label's parts and one chip per chord at the right, grouped as
/// `("palette-keys", n)` labelled with the chords joined by "or". A coloured connection's row is
/// filled with its tint, or ringed while `lit` names it.
fn row(
    n: usize,
    at: IndexPath,
    entry: &Entry,
    src: &Sources,
    lit: Rc<Cell<Option<IndexPath>>>,
    cx: &App,
) -> CommandItem {
    let (label, parts) = (entry.label(src), entry.parts(src));
    let (color, keys, icon) = (entry.color(src), entry.keys(cx), entry_icon(entry));
    CommandItem::new().label(label.clone()).child(move |_, cx| {
        let muted = cx.theme().muted_foreground;
        let tag = color.map_or_else(|| theme::dim(cx), |c| name_color(c, cx));
        let text = parts.iter().map(|part| {
            let piece = div().min_w_0().truncate();
            match part.tone {
                Tone::Gap => return div().flex_none().w_2(),
                Tone::Main => piece,
                Tone::Dim => piece.text_color(muted),
                Tone::Tag => piece.text_color(tag),
            }
            .child(part.text.clone())
        });
        let look = row_look(
            color,
            lit.get() == Some(at),
            settings::color_backgrounds(cx),
        );
        h_flex()
            .id(("palette-row", n))
            .aria_label(label.clone())
            .test_support()
            .relative()
            .w_full()
            .gap_2()
            .children(backdrop(n, look, cx))
            .child(ui::icon(icon, px(14.), muted))
            .child(h_flex().min_w_0().children(text))
            .child(div().flex_1())
            .when(!keys.is_empty(), |el| {
                let chips: Vec<String> = keys.iter().map(|k| chip_keys(k)).collect();
                el.child(
                    ui::key_chips(chips.clone(), cx)
                        .id(("palette-keys", n))
                        .aria_label(keymap::chord_list(&chips))
                        .test_support(),
                )
            })
    })
}

// Row `n`'s tint `("palette-tint", n)` or ring `("palette-ring", n)`, under its content. The kit
// pads a row by 0.5 by 0.375 rem around ours, so it reaches out that far to fill it.
fn backdrop(n: usize, look: RowLook, cx: &App) -> Option<impl IntoElement + use<>> {
    let theme = cx.theme();
    let area = div()
        .absolute()
        .top(rems(-0.375))
        .bottom(rems(-0.375))
        .left(rems(-0.5))
        .right(rems(-0.5))
        .rounded(theme.radius);
    match look {
        RowLook::Plain => None,
        RowLook::Tinted(color) => Some(
            area.id(("palette-tint", n))
                .aria_label(color_name(color))
                .test_support()
                .bg(tint_on(theme.popover, color)),
        ),
        RowLook::Ringed => Some(
            area.id(("palette-ring", n))
                .test_support()
                .border_1()
                .border_color(theme.primary),
        ),
    }
}
