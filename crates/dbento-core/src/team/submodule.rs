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
    /// The commit id the team has there now; `None` when it has none, but a file or nothing.
    pub theirs: Option<String>,
}

impl SubmoduleMove {
    /// The commands that commit the local side again, in turn. They are for the workspace folder
    /// itself, or for anywhere when `git` names that folder with `-C`, and leave the repository's
    /// own files alone. `None` for a path that no quotes make safe in every shell.
    pub fn to_use_yours(&self, git: &str) -> Option<Vec<String>> {
        let path = &self.path;
        let safe = |c: char| c.is_alphanumeric() || " _./-".contains(c);
        if !path.chars().all(safe) {
            return None;
        }
        let Some(id) = &self.yours else {
            return Some(vec![
                format!("{git} update-index --force-remove -- \"{path}\""),
                format!("{git} commit -m \"Remove {path}\""),
            ]);
        };
        let entry = format!("--cacheinfo \"160000,{id},{path}\"");
        let commit = format!("{git} commit -m \"Move {path}\"");
        if self.theirs.is_some() {
            return Some(vec![format!("{git} update-index {entry}"), commit]);
        }
        // What the team put there goes first, unless it was edited since. The folder has to be
        // there in the end, or the next save would take the repository for deleted.
        Some(vec![
            format!("{git} rm -r -q --ignore-unmatch -- \"{path}\""),
            format!("{git} update-index --add {entry}"),
            format!("{git} checkout --no-recurse-submodules -- \"{path}\""),
            commit,
        ])
    }
}
