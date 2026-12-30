//! Which tabs a workspace reopens with: its saved session, then drafts no session names.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use dbento_core::display_key;

use crate::app::{LeftOutTab, TabState, TableState, WorkspaceSession};
use crate::drafts::Draft;
use crate::schema_tree::runs_on;
use crate::ui;

/// One tab to reopen.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredTab {
    /// The connection's name.
    pub connection: String,
    /// The tab's draft id, kept so its later drafts replace the same file.
    pub draft: String,
    /// The saved query the tab edited, relative to the workspace.
    pub file: Option<PathBuf>,
    /// The script outside the workspace the tab was bound to; None whenever `file` is Some.
    pub outside_file: Option<PathBuf>,
    /// The draft's text, when the tab had one.
    pub sql: Option<String>,
    /// The tab's user-given name, from its draft.
    pub label: Option<String>,
    /// The relation a table tab was opened on, from the session; None for an orphan draft.
    pub table: Option<TableState>,
    /// The untitled tab's "Query N" number, from the session; None for an orphan draft.
    pub number: Option<usize>,
}

/// The tabs to reopen and the index to activate, the first when the active tab is left out.
/// The session's tabs come first, then the ones earlier opens left out, then the drafts neither
/// names, oldest first; [`left_out`] gives those whose connection is not in `connections`.
/// A tab bound to both a saved query and an outside script keeps only the saved query.
pub fn plan_restore(
    session: Option<&WorkspaceSession>,
    mut drafts: Vec<Draft>,
    connections: &[&str],
) -> (Vec<RestoredTab>, Option<usize>) {
    let known = |name: &str| connections.contains(&name);
    let saved = session.map_or(&[][..], |s| &s.tabs[..]);
    let named = named(session);
    let mut tabs = Vec::new();
    let mut active = None;
    // The carried tabs follow the saved ones, so the active index still means a saved tab.
    for (ix, tab) in saved.iter().chain(carried(session)).enumerate() {
        if !known(&tab.connection) {
            continue;
        }
        if session.and_then(|s| s.active) == Some(ix) {
            active = Some(tabs.len());
        }
        let draft = drafts.iter().find(|d| d.id == tab.draft);
        tabs.push(RestoredTab {
            connection: tab.connection.clone(),
            draft: tab.draft.clone(),
            file: tab.file.clone(),
            outside_file: tab.outside_file.clone().filter(|_| tab.file.is_none()),
            sql: draft.map(|d| d.sql.clone()),
            label: draft.and_then(|d| d.label.clone()),
            table: tab.table.clone(),
            number: tab.number,
        });
    }
    // A crash between a draft's write and the next session save leaves a draft no saved tab
    // names; it comes back as an extra tab rather than being lost.
    drafts.sort_by_key(|d| d.saved_at_ms);
    tabs.extend(
        drafts
            .into_iter()
            .filter(|d| !named.contains(d.id.as_str()) && known(&d.connection))
            .map(|d| RestoredTab {
                connection: d.connection,
                draft: d.id,
                outside_file: d.outside_file.filter(|_| d.file.is_none()),
                file: d.file,
                sql: Some(d.sql),
                label: d.label,
                table: None,
                number: None,
            }),
    );
    let active = active.or((!tabs.is_empty()).then_some(0));
    (tabs, active)
}

/// What [`plan_restore`] leaves closed: the tabs earlier opens left out, then the session's
/// own, then the drafts neither names, each only while its connection is not in `connections`.
pub fn left_out(
    session: Option<&WorkspaceSession>,
    drafts: &[Draft],
    connections: &[&str],
) -> Vec<LeftOutTab> {
    let gone = |name: &str| !connections.contains(&name);
    let still = session
        .into_iter()
        .flat_map(|s| &s.left_out)
        .filter(|l| carried(session).any(|t| t.draft == l.tab.draft));
    let mut left: Vec<LeftOutTab> = still.cloned().collect();
    let new = |tab: TabState| LeftOutTab { tab, told: false };
    left.extend(session.into_iter().flat_map(|s| &s.tabs).cloned().map(new));
    let named = named(session);
    let orphans = drafts.iter().filter(|d| !named.contains(d.id.as_str()));
    left.extend(orphans.map(|d| {
        new(TabState {
            connection: d.connection.clone(),
            draft: d.id.clone(),
            file: d.file.clone(),
            outside_file: d.outside_file.clone(),
            ..TabState::default()
        })
    }));
    left.retain(|l| gone(&l.tab.connection));
    left
}

// The tabs earlier opens left out. One the session also lists as open (an older Dbento reopened
// it) is that open tab, so it never comes back twice.
fn carried(session: Option<&WorkspaceSession>) -> impl Iterator<Item = &TabState> {
    session.into_iter().flat_map(|s| {
        let open = |t: &&TabState| !s.tabs.iter().any(|o| o.draft == t.draft);
        s.left_out.iter().map(|l| &l.tab).filter(open)
    })
}

// The draft ids the session names, open or left out.
fn named(session: Option<&WorkspaceSession>) -> HashSet<&str> {
    let tabs = session.into_iter().flat_map(|s| &s.tabs);
    tabs.chain(carried(session))
        .map(|t| t.draft.as_str())
        .collect()
}

/// The notice for the tabs of `left` no notice named yet, with up to three connections by
/// name; None when each was told already.
pub fn left_out_notice(left: &[LeftOutTab]) -> Option<String> {
    let new: Vec<&str> = (left.iter().filter(|l| !l.told))
        .map(|l| l.tab.connection.as_str())
        .collect();
    let (why, conns) = missing(&new)?;
    let left = match new.len() {
        1 => "1 tab was left closed".to_owned(),
        n => format!("{n} tabs were left closed"),
    };
    let back = match (new.len(), conns) {
        (1, _) => "It comes back when the connection does.",
        (_, 1) => "They come back when it does.",
        _ => "They come back when their connections do.",
    };
    let them = if new.len() == 1 { "it" } else { "them" };
    Some(format!(
        "{left} because the {why}. {back} To discard {them}, use \"Discard left-closed tabs\" in \
         the command palette."
    ))
}

// Says the connections `conns` names are not here, up to three by name, and counts them; None
// for none.
fn missing(conns: &[&str]) -> Option<(String, usize)> {
    let mut names: Vec<String> = Vec::new();
    for conn in conns {
        // A name is the user's text, so hidden characters in it show as escapes.
        let name = format!("\"{}\"", display_key(conn));
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let count = names.len();
    if count > 3 {
        names.truncate(3);
        names.push(format!("{} more", count - 3));
    }
    let list = ui::and_list(&names)?;
    let why = match count {
        1 => format!("connection {list} is not in this workspace"),
        _ => format!("connections {list} are not in this workspace"),
    };
    Some((why, count))
}

/// The tabs of `left` a discard takes: those whose connection does not resolve now.
pub fn discardable(left: &[LeftOutTab], resolves: impl Fn(&str) -> bool) -> Vec<LeftOutTab> {
    let gone = left.iter().filter(|l| !resolves(&l.tab.connection));
    gone.cloned().collect()
}

/// The title and detail that ask before the tabs of `left` are discarded; None for none.
pub fn discard_question(left: &[LeftOutTab]) -> Option<(String, String)> {
    let conns: Vec<&str> = left.iter().map(|l| l.tab.connection.as_str()).collect();
    let (why, _) = missing(&conns)?;
    let (title, these) = match left.len() {
        1 => ("Discard 1 closed tab?".to_owned(), "this tab"),
        n => (format!("Discard {n} closed tabs?"), "these tabs"),
    };
    let detail = format!(
        "The {why}. Any unsaved SQL and table filters in {these} are deleted for good. \
         Saved query files are kept."
    );
    Some((title, detail))
}

/// The notice for `asked`, tabs that were to be discarded, when all their connections came back
/// before the answer.
pub fn kept_back(asked: &[LeftOutTab]) -> String {
    let first = asked.first().map(|l| &l.tab.connection);
    let one = asked.iter().all(|l| Some(&l.tab.connection) == first);
    let back = if one {
        "connection is"
    } else {
        "connections are"
    };
    let kept = if asked.len() == 1 {
        "tab was"
    } else {
        "tabs were"
    };
    format!("The {back} back, so the {kept} kept.")
}

/// The warning for `n` tabs whose drafts could not be removed; None for none.
pub fn not_discarded(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 closed tab could not be discarded.".to_owned()),
        n => Some(format!("{n} closed tabs could not be discarded.")),
    }
}

/// Points the tabs of `left` on connection `old`, or on a database of it, at `new`, as a
/// rename in the app does for open tabs; `moved` when its `queries/` folder was renamed too.
pub fn rename_left_out(left: &mut [LeftOutTab], old: &str, new: &str, moved: bool) {
    let (from, to) = (
        Path::new("queries").join(old),
        Path::new("queries").join(new),
    );
    for tab in left.iter_mut().map(|l| &mut l.tab) {
        if runs_on(&tab.connection, old) {
            tab.connection = format!("{new}{}", &tab.connection[old.len()..]);
        }
        let rest = tab.file.as_deref().and_then(|f| f.strip_prefix(&from).ok());
        if let Some(file) = rest.filter(|_| moved).map(|rest| to.join(rest)) {
            tab.file = Some(file);
        }
    }
}
