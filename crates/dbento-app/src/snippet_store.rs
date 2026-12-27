//! The one set of snippets every editor of a window offers, so a new set reaches them all, and
//! what kept a workspace's files out of it.

use dbento_core::snippet::{SnippetFileError, SnippetFileProblem, SnippetSet, WorkspaceSnippets};

/// The snippets every editor of a window offers, and the problems of the files left out.
#[derive(Debug)]
pub struct SnippetStore {
    set: SnippetSet,
    problems: Vec<SnippetFileProblem>,
    // The user has hidden `problems` as they are now.
    dismissed: bool,
}

impl SnippetStore {
    /// A store of the built-in snippets.
    pub fn new() -> SnippetStore {
        SnippetStore {
            set: SnippetSet::built_in(),
            problems: Vec::new(),
            dismissed: false,
        }
    }

    /// The snippets to offer now.
    pub fn set(&self) -> &SnippetSet {
        &self.set
    }

    /// What kept files of the workspace from being offered.
    pub fn problems(&self) -> &[SnippetFileProblem] {
        &self.problems
    }

    /// Whether the banner shows the problems: there are some, and they were not dismissed as
    /// they are.
    pub fn shows_problems(&self) -> bool {
        !self.problems.is_empty() && !self.dismissed
    }

    /// Hides the problems until `install` brings a different list.
    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// Whether a problem can go away without any file event, so only a reload would notice.
    pub fn needs_reload(&self) -> bool {
        self.problems.iter().any(|p| {
            matches!(
                p.error(),
                SnippetFileError::TooManyFiles | SnippetFileError::Unreadable { .. }
            )
        })
    }

    /// Replaces the set and the problems with those `loaded` from a workspace. An open popup
    /// keeps what it shows; the next keystroke reads the new set.
    pub fn install(&mut self, loaded: &WorkspaceSnippets) {
        self.set = loaded.set().clone();
        if self.problems != loaded.problems() {
            self.problems = loaded.problems().to_vec();
            self.dismissed = false;
        }
    }

    /// Goes back to the built-in snippets, without problems.
    pub fn clear(&mut self) {
        *self = SnippetStore::new();
    }
}

impl Default for SnippetStore {
    fn default() -> Self {
        SnippetStore::new()
    }
}
