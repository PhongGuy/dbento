//! The query parameter values a tab or file was last run with, kept for this process only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use dbento_core::ParamValues;
use gpui_kit::Global;

/// What a set of values is remembered under: a file in one workspace, or an unsaved tab's id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MemoryKey {
    /// The file a tab is bound to, in the workspace it was opened in: another workspace may hold
    /// the same path, or open the same outside script, against another database.
    File {
        /// The workspace folder.
        workspace: PathBuf,
        /// The saved query's path in it, or an outside script's own.
        path: PathBuf,
    },
    /// An unbound tab, by its entity id.
    Tab(u64),
}

/// The values last run under each key. Nothing here is ever written to disk.
#[derive(Default)]
pub struct ParamMemory {
    values: HashMap<MemoryKey, ParamValues>,
}

impl Global for ParamMemory {}

impl ParamMemory {
    /// The values remembered under `key`; empty when it has none.
    pub fn recall(&self, key: &MemoryKey) -> ParamValues {
        self.values.get(key).cloned().unwrap_or_default()
    }

    /// Merges `values` over what `key` already holds, so a name not run this time keeps its value.
    pub fn remember(&mut self, key: MemoryKey, values: &ParamValues) {
        let entry = self.values.entry(key).or_default();
        for (name, value) in values.iter() {
            entry.set(name.clone(), value.clone());
        }
    }

    /// `to` takes over `from`'s values, as when a tab is saved to a file. Re-saving onto the
    /// same key keeps them rather than dropping them.
    pub fn moved(&mut self, from: &MemoryKey, to: MemoryKey) {
        if *from == to {
            return;
        }
        if let Some(values) = self.values.remove(from) {
            self.values.insert(to, values);
        }
    }

    /// The files under folder `from` of `workspace` were moved to under `to`: their values go
    /// along, so a new file at an old path is offered none.
    pub fn folder_moved(&mut self, workspace: &Path, from: &Path, to: &Path) {
        let moved = |key: &MemoryKey| match key {
            MemoryKey::File { workspace: w, path } if w == workspace => {
                let path = to.join(path.strip_prefix(from).ok()?);
                let workspace = w.clone();
                Some((key.clone(), MemoryKey::File { workspace, path }))
            }
            MemoryKey::File { .. } | MemoryKey::Tab(_) => None,
        };
        let moves: Vec<_> = self.values.keys().filter_map(moved).collect();
        for (old, new) in moves {
            self.moved(&old, new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbento_core::{ParamName, ParamValue};
    fn one(name: &str, v: &str) -> ParamValues {
        let mut p = ParamValues::default();
        p.set(ParamName::Named(name.into()), ParamValue::Text(v.into()));
        p
    }
    fn file() -> MemoryKey {
        MemoryKey::File {
            workspace: "/w".into(),
            path: "queries/lite/q.sql".into(),
        }
    }
    #[test]
    fn values_come_back_per_key_and_merge() {
        let mut m = ParamMemory::default();
        assert!(m.recall(&MemoryKey::Tab(1)).is_empty());
        m.remember(MemoryKey::Tab(1), &one(":a", "1"));
        m.remember(MemoryKey::Tab(1), &one(":b", "2"));
        m.remember(MemoryKey::Tab(2), &one(":a", "9"));
        let t1 = m.recall(&MemoryKey::Tab(1));
        assert_eq!(
            t1.get(&ParamName::Named(":a".into())),
            Some(&ParamValue::Text("1".into()))
        );
        assert_eq!(
            t1.get(&ParamName::Named(":b".into())),
            Some(&ParamValue::Text("2".into()))
        );
        assert_eq!(m.recall(&MemoryKey::Tab(2)), one(":a", "9"));
    }
    #[test]
    fn a_move_carries_the_values_to_the_new_key() {
        let mut m = ParamMemory::default();
        let file = file();
        m.remember(file.clone(), &one(":a", "old"));
        m.remember(MemoryKey::Tab(1), &one(":a", "1"));
        m.moved(&MemoryKey::Tab(1), file.clone());
        assert!(m.recall(&MemoryKey::Tab(1)).is_empty());
        assert_eq!(m.recall(&file), one(":a", "1"));
    }
    #[test]
    fn a_move_onto_the_same_key_keeps_the_values() {
        let mut m = ParamMemory::default();
        let file = file();
        m.remember(file.clone(), &one(":a", "1"));
        m.moved(&file, file.clone());
        assert_eq!(
            m.recall(&file),
            one(":a", "1"),
            "re-saving a bound file keeps its values"
        );
    }
}
