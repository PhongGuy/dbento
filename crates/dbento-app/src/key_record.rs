//! The shortcut recorder's key rules: which captured strokes may be recorded, and the string
//! each recording is stored as in `keymap.json`. Pure, so every rule is testable without a window.

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::{Keystroke, OperatingSystem};

use crate::{keymap, user_keymap};

/// Why a stroke cannot be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// A bare or Shift-only key that needs Ctrl, Alt or Cmd.
    NeedsModifier,
    /// The stored string would not parse back to the same stroke.
    CantRecord,
}

impl Rejection {
    /// The dim hint line, in the host's own key names.
    pub fn message(self, os: OperatingSystem) -> &'static str {
        match self {
            Self::NeedsModifier if os == OperatingSystem::Mac => "Add Ctrl, Alt or Cmd",
            Self::NeedsModifier => "Add Ctrl or Alt",
            Self::CantRecord => "That key can't be recorded",
        }
    }
}

/// What the recorder does with one stroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// A modifier on its own: not consumed.
    Ignore,
    /// Bare Escape: end without writing.
    Cancel,
    /// Bare Enter: save what was captured.
    Save,
    /// A recordable stroke.
    Take,
    /// A stroke that may not be recorded.
    Reject(Rejection),
}

/// Keys that cannot type text, so they may be bound bare or with Shift alone.
fn bare_allowed(key: &str) -> bool {
    let function_key = key
        .strip_prefix('f')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=35).contains(&n));
    function_key
        || matches!(
            key,
            "up" | "down"
                | "left"
                | "right"
                | "home"
                | "end"
                | "pageup"
                | "pagedown"
                | "insert"
                | "delete"
        )
}

/// Judges one stroke.
pub fn verdict(stroke: &Keystroke) -> Verdict {
    let m = &stroke.modifiers;
    let bare = !(m.control || m.alt || m.platform || m.shift || m.function);
    if stroke.is_modifier_key() {
        Verdict::Ignore
    } else if bare && stroke.key == "escape" {
        Verdict::Cancel
    } else if bare && stroke.key == "enter" {
        Verdict::Save
    } else if m.control || m.alt || m.platform || bare_allowed(&stroke.key) {
        Verdict::Take
    } else {
        Verdict::Reject(Rejection::NeedsModifier)
    }
}

/// The stored string for `strokes` on `os`: `secondary-` for the host primary, strokes joined by
/// a space; Err(CantRecord) when empty or when it does not parse back to the same modifiers+key.
pub fn key_string(strokes: &[Keystroke], os: OperatingSystem) -> Result<String, Rejection> {
    if strokes.is_empty() {
        return Err(Rejection::CantRecord);
    }
    // GPUI spells everything but the host primary; that one is cleared and written as
    // `secondary-` so the file means the same key on every OS.
    let spelled: Vec<String> = strokes
        .iter()
        .map(|stroke| {
            let mut rest = stroke.clone();
            let primary = if os == OperatingSystem::Mac {
                &mut rest.modifiers.platform
            } else {
                &mut rest.modifiers.control
            };
            let had_primary = std::mem::take(primary);
            let tail = rest.unparse(os);
            if had_primary {
                format!("secondary-{tail}")
            } else {
                tail
            }
        })
        .collect();
    let text = spelled.join(" ");
    // Compare modifiers and key only: the platform's key_char never survives a parse.
    let back = user_keymap::parse_keys_with(&text, os).map_err(|_| Rejection::CantRecord)?;
    let same = back.len() == strokes.len()
        && back
            .iter()
            .zip(strokes)
            .all(|(b, s)| b.modifiers == s.modifiers && b.key == s.key);
    if same {
        Ok(text)
    } else {
        Err(Rejection::CantRecord)
    }
}

/// Every command id whose default rows bind different key sets in different contexts, in
/// one pass over the binding table.
pub fn context_split_ids() -> BTreeSet<&'static str> {
    type ByContext = BTreeMap<Option<&'static str>, BTreeSet<&'static str>>;
    let mut by_id: BTreeMap<&'static str, ByContext> = BTreeMap::new();
    for row in keymap::bindings() {
        by_id
            .entry(row.id)
            .or_default()
            .entry(row.context)
            .or_default()
            .insert(row.keys);
    }
    by_id
        .into_iter()
        .filter(|(_, by_context)| {
            let mut sets = by_context.values();
            let first = sets.next();
            by_context.len() >= 2 && sets.any(|set| Some(set) != first)
        })
        .map(|(id, _)| id)
        .collect()
}

/// Whether `id`'s default rows bind different key sets in different contexts.
pub fn context_split(id: &str) -> bool {
    context_split_ids().contains(id)
}
