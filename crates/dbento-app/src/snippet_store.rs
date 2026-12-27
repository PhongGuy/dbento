//! The one set of snippets every editor of a window offers, so a new set reaches them all.

use dbento_core::snippet::{SnippetSet, WorkspaceSnippets};

/// The snippets every editor of a window offers.
#[derive(Debug)]
pub struct SnippetStore {
    set: SnippetSet,
}

impl SnippetStore {
    /// A store of the built-in snippets.
    pub fn new() -> SnippetStore {
        SnippetStore {
            set: SnippetSet::built_in(),
        }
    }

    /// The snippets to offer now.
    pub fn set(&self) -> &SnippetSet {
        &self.set
    }

    /// Replaces the set with the one `loaded` from a workspace. An open popup keeps what it
    /// shows; the next keystroke reads the new set.
    pub fn install(&mut self, loaded: &WorkspaceSnippets) {
        self.set = loaded.set().clone();
    }

    /// Goes back to the built-in snippets.
    pub fn clear(&mut self) {
        *self = SnippetStore::new();
    }
}

impl Default for SnippetStore {
    fn default() -> Self {
        SnippetStore::new()
    }
}
