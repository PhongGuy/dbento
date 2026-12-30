//! One saved session between several running Dbentos: which of its entries a window may use,
//! which it must leave to the others when it saves, and what it says about them.

use std::collections::HashSet;
use std::path::Path;

use crate::app::{SavedState, TabState, WorkspaceSession};
use crate::drafts::Draft;

/// The draft ids the session and the drafts name, once each: the open tabs, the ones left
/// closed, then the drafts neither names.
pub fn listed_ids(session: Option<&WorkspaceSession>, drafts: &[Draft]) -> Vec<String> {
    let mut seen = HashSet::new();
    let tabs = session.into_iter().flat_map(entries).map(|t| &t.draft);
    tabs.chain(drafts.iter().map(|d| &d.id))
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect()
}

/// The app state in the file at `path`; None when it cannot be read, which leaves the file as it is.
pub fn state_at(path: &Path) -> Option<SavedState> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Every tab the session holds, open or left closed.
pub fn entries(session: &WorkspaceSession) -> impl Iterator<Item = &TabState> {
    let closed = session.left_out.iter().map(|l| &l.tab);
    session.tabs.iter().chain(closed)
}

/// `session` with only the tabs whose draft id passes `mine`; the active tab stays the same one,
/// or none when it does not pass.
pub fn only_mine(session: &WorkspaceSession, mine: impl Fn(&str) -> bool) -> WorkspaceSession {
    let mine = |t: &TabState| mine(&t.draft);
    let mut kept = session.clone();
    kept.active = (session.active)
        .filter(|&a| session.tabs.get(a).is_some_and(mine))
        .map(|a| session.tabs[..a].iter().filter(|&t| mine(t)).count());
    kept.tabs.retain(mine);
    kept.left_out.retain(|l| mine(&l.tab));
    kept
}

/// Adds to `ours` the tabs of `saved`, the session it replaces, that are another window's: those
/// `ours` does not list and whose id is not in `claimed`, the ids this window has had. They go
/// last, so `ours.active` still names the same tab; without a tab of its own `ours` leaves the
/// saved active one. Of the tabs `ours` left closed, the file decides about those not in
/// `claimed`: another window may have opened or closed them since.
pub fn keep_others(
    ours: &mut WorkspaceSession,
    saved: Option<&WorkspaceSession>,
    claimed: &HashSet<String>,
) {
    let Some(saved) = saved else {
        return;
    };
    ours.left_out.retain_mut(|l| {
        let id = &l.tab.draft;
        if claimed.contains(id) {
            return true;
        }
        let open = saved.tabs.iter().any(|t| t.draft == *id);
        let closed = saved.left_out.iter().find(|s| s.tab.draft == *id);
        l.told |= closed.is_some_and(|s| s.told);
        closed.is_some() && !open
    });
    let listed: HashSet<String> = entries(ours).map(|t| t.draft.clone()).collect();
    let theirs = |t: &TabState| !claimed.contains(&t.draft) && !listed.contains(&t.draft);
    if ours.tabs.is_empty() {
        ours.active = only_mine(saved, |id| !claimed.contains(id) && !listed.contains(id)).active;
    }
    ours.tabs
        .extend(saved.tabs.iter().filter(|t| theirs(t)).cloned());
    let closed = saved.left_out.iter().filter(|l| theirs(&l.tab));
    ours.left_out.extend(closed.cloned());
}

/// The notice for `n` tabs that did not open because another window has them; None for none.
pub fn in_use(n: usize) -> Option<String> {
    let (tabs, them) = match n {
        0 => return None,
        1 => ("1 tab is".to_owned(), "it was"),
        n => (format!("{n} tabs are"), "they were"),
    };
    Some(format!(
        "{tabs} open in another Dbento window, so {them} not opened here."
    ))
}

/// The notice for `n` tabs whose text went to a draft of its own, since another window had
/// changed theirs; `title` names a single one. None for none.
pub fn kept_apart(n: usize, title: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!(
            "\"{title}\" was changed in another Dbento window, so the text here is kept as a tab \
             of its own."
        )),
        n => Some(format!(
            "{n} tabs were changed in another Dbento window, so their text here is kept in tabs \
             of their own."
        )),
    }
}

/// The notice for `n` tabs whose text went to a new draft, since the file of theirs could not be
/// read; `title` names a single one. None for none.
pub fn unread_apart(n: usize, title: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!(
            "The saved text of \"{title}\" could not be read. Its file was left as it is, and the \
             text here is saved in a new one."
        )),
        n => Some(format!(
            "The saved text of {n} tabs could not be read. Their files were left as they are, and \
             the text here is saved in new ones."
        )),
    }
}

/// The notice for `n` closed tabs whose draft files stay, since they could not be read; `title`
/// names a single one. None for none.
pub fn unread_closed(n: usize, title: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!(
            "The saved text of \"{title}\" could not be read, so its file was left as it is."
        )),
        n => Some(format!(
            "The saved text of {n} closed tabs could not be read, so their files were left as they \
             are."
        )),
    }
}

/// The notice for `n` tabs a discard left alone because another window has them; None for none.
pub fn kept_in_use(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 tab is open in another Dbento window and was kept.".to_owned()),
        n => Some(format!(
            "{n} tabs are open in another Dbento window and were kept."
        )),
    }
}

/// The notice for `n` tabs a discard left alone because their text changed after the question;
/// None for none.
pub fn kept_changed(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 tab was changed in another Dbento window and was kept.".to_owned()),
        n => Some(format!(
            "{n} tabs were changed in another Dbento window and were kept."
        )),
    }
}

/// What the question about discarding `n` tabs adds where locks do not work.
pub fn cannot_tell(n: usize) -> String {
    let them = if n == 1 { "it" } else { "them" };
    format!("Dbento can't tell whether another window uses {them}.")
}
