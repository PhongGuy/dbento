//! A repository inside the workspace that both sides changed: only its commit id is the team's
//! business, so mine is put back with git and never written as a file.

/// Where each side left a repository inside the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubmoduleMove {
    /// The path relative to the workspace, `/`-separated; what is not UTF-8 in it is replaced.
    pub path: String,
    /// The commit id the local side had there; `None` when that side removed the repository.
    pub yours: Option<String>,
    /// What the branch holds there now, the team's side unless it was changed here since.
    pub there: SubmoduleThere,
    /// Whether that is something else than the conflict put there.
    pub changed: bool,
}

/// What the branch holds at the path of a [`SubmoduleMove`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubmoduleThere {
    /// A repository, by its commit id.
    Commit(String),
    /// A file or a link.
    File,
    /// A folder with files of its own.
    Folder,
    /// Nothing.
    Nothing,
}

impl SubmoduleMove {
    /// Whether the branch has the local side again.
    pub fn is_yours(&self) -> bool {
        match (&self.yours, &self.there) {
            (Some(yours), SubmoduleThere::Commit(there)) => yours == there,
            (None, there) => *there == SubmoduleThere::Nothing,
            (Some(_), _) => false,
        }
    }

    /// Whether nothing is left to send, so that only the entry is to be dropped: the local side is
    /// there again, or the repository it removed is gone with something of the team in its place.
    pub fn is_settled(&self) -> bool {
        let moved = matches!(self.there, SubmoduleThere::Commit(_));
        self.is_yours() || (self.yours.is_none() && !moved)
    }

    /// The commands that commit the local side again, in turn. They are for the workspace folder
    /// itself, or for anywhere when `git` names that folder with `-C`, and change the index and the
    /// branch alone, never a file. `None` when that side is there, when the branch has no
    /// repository there to move, and for a path that no quotes make safe in every shell.
    pub fn to_use_yours(&self, git: &str) -> Option<Vec<String>> {
        let path = &self.path;
        let safe = |c: char| c.is_alphanumeric() || " _./-".contains(c);
        let moves = matches!(self.there, SubmoduleThere::Commit(_)) && !self.is_yours();
        if !moves || !path.chars().all(safe) {
            return None;
        }
        let (stage, what) = match &self.yours {
            Some(id) => (format!("--cacheinfo \"160000,{id},{path}\""), "Move"),
            None => (format!("--force-remove -- \"{path}\""), "Remove"),
        };
        Some(vec![
            format!("{git} update-index {stage}"),
            format!("{git} commit -m \"{what} {path}\""),
        ])
    }
}
