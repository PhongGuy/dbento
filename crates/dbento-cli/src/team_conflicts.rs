//! How `dbento team` tells of open conflicts and of a choice that was refused: where the user's
//! version is, and commands that settle it as they are pasted.

use std::path::{Path, PathBuf};

use dbento_core::paths::StatePaths;
use dbento_core::{
    ConflictKind, FolderSyncError, GitOptions, OpenConflict, Resolution, Settle, SubmoduleMove,
    SubmoduleThere, TeamResolveError, display_key, team_conflicts,
};

use crate::Exit;

/// How a command for one folder begins, wherever the user is.
#[derive(Debug, Clone)]
pub(crate) struct Commands {
    folder: PathBuf,
    team: String,
    /// The folder they have to be run in, where no command can name it.
    only_in: Option<String>,
    /// `git`, with the folder unless the user is in that very one: below it, git could take
    /// another repository.
    git: String,
    /// Whether `git` has to be run in the folder itself, as no command can name it.
    git_there: bool,
}

impl Commands {
    /// Those for the workspace `folder`, which is named unless the user is in it.
    pub(crate) fn for_folder(folder: &Path) -> Commands {
        let canonical = |path: &Path| std::fs::canonicalize(path).ok();
        let here = std::env::current_dir().ok().and_then(|at| canonical(&at));
        let both = here.zip(canonical(folder));
        let inside = both
            .as_ref()
            .is_some_and(|(here, folder)| here.starts_with(folder));
        let there = both.is_some_and(|(here, folder)| here == folder);
        let name = folder.to_str().and_then(quoted);
        let (git, git_there) = match &name {
            _ if there => ("git".to_owned(), false),
            Some(name) => (format!("git -C {name}"), false),
            None => ("git".to_owned(), true),
        };
        let plain = "dbento team".to_owned();
        let (team, only_in) = match name {
            _ if inside => (plain, None),
            Some(name) => (format!("{plain} --workspace {name}"), None),
            None => (plain, Some(display_key(&folder.to_string_lossy()))),
        };
        Commands {
            folder: folder.to_owned(),
            team,
            only_in,
            git,
            git_there,
        }
    }

    /// Where the commands that `these` stands for have to be run, unless it is anywhere.
    pub(crate) fn where_to_run(&self, these: &str) -> Option<String> {
        let folder = self.only_in.as_ref()?;
        Some(format!("Run {these} in this folder: {folder}"))
    }

    /// `dbento team` with `args`.
    pub(crate) fn team(&self, args: &str) -> String {
        format!("{} {args}", self.team)
    }

    /// The command that settles `path` with `flags`. The code of the version keeps a command that
    /// is pasted later from settling another text, and stands in for a name that no shell takes as
    /// it is printed.
    fn resolve(&self, path: &str, code: Option<&str>, flags: &str) -> String {
        let copy = code.map(|code| format!(" --copy {code}"));
        let name = quoted(path).map(|name| format!(" {name}"));
        let which = [name, copy].into_iter().flatten().collect::<String>();
        self.team(&format!("resolve{which} {flags}"))
    }
}

/// `path` as every shell takes it, or `None` for one that no quotes make safe in all of them.
fn quoted(path: &str) -> Option<String> {
    let safe = |c: char| {
        let windows = cfg!(windows) && "\\:".contains(c);
        windows || c.is_alphanumeric() || "_./-".contains(c)
    };
    if path.chars().all(safe) {
        Some(path.to_owned())
    } else if path.chars().all(|c| c == ' ' || safe(c)) {
        Some(format!("\"{path}\""))
    } else {
        None
    }
}

/// Where the user finds `copy`: the file, or the folder it is in when its name cannot be printed
/// as it is.
fn place(copy: &Path) -> String {
    let plain = |path: &&Path| {
        path.to_str()
            .is_some_and(|text| !text.contains(|c: char| c.is_control() || c == '\u{fffd}'))
    };
    match copy.ancestors().find(plain) {
        Some(path) if path == copy => path.display().to_string(),
        Some(folder) => format!("in {}", folder.display()),
        None => display_key(&copy.to_string_lossy()),
    }
}

/// The line that says what the user's side is.
fn yours(copy: Option<&Path>) -> String {
    match copy {
        Some(copy) => format!("your version: {}", place(copy)),
        None => "you deleted it".to_owned(),
    }
}

/// Whether both sides of `path` can be kept.
fn can_be_twice(path: &str, copy: Option<&Path>) -> bool {
    copy.is_some() && path != "dbento.toml" && path != ".gitignore"
}

/// Prints every conflict in `open` with where the local side is and the commands that settle it.
pub(crate) fn print_conflicts(commands: &Commands, open: &[OpenConflict]) {
    let hint = commands.where_to_run("the commands below");
    if let Some(hint) = hint.filter(|_| !open.is_empty()) {
        println!("{hint}");
    }
    for conflict in open {
        for line in lines(commands, conflict) {
            println!("{line}");
        }
    }
}

fn lines(commands: &Commands, conflict: &OpenConflict) -> Vec<String> {
    let OpenConflict {
        path, kind, code, ..
    } = conflict;
    if let Some(moved) = &conflict.submodule {
        return submodule_lines(commands, moved, code);
    }
    let copy = conflict.copy.as_deref();
    let mut lines = vec![
        format!("conflict: {} ({})", display_key(path), kind_text(*kind)),
        format!("  {}", yours(copy)),
    ];
    if conflict.changed {
        lines.push("  the file in the folder changed again since".to_owned());
    }
    let there = commands.folder.join(path);
    let there = Some(there).filter(|file| file.is_file());
    let both = copy
        .and_then(Path::to_str)
        .and_then(quoted)
        .zip(there.as_deref().and_then(Path::to_str).and_then(quoted));
    if let Some((mine, there)) = both {
        lines.push(format!("  compare: git diff --no-index {mine} {there}"));
    }
    let settle = |flag: &str| commands.resolve(path, Some(code), flag);
    lines.push(format!("  keep yours: {}", settle("--keep-mine")));
    if can_be_twice(path, copy) {
        lines.push(format!("  keep both: {}", settle("--keep-both")));
    }
    // What the user saved there since is not theirs.
    let leave = if conflict.changed {
        "drop yours"
    } else {
        "use theirs"
    };
    lines.push(format!("  {leave}: {}", settle("--take-theirs")));
    lines
}

/// [`lines`] for a repository inside the workspace that both sides changed.
fn submodule_lines(commands: &Commands, moved: &SubmoduleMove, code: &str) -> Vec<String> {
    let what = match (&moved.yours, &moved.there) {
        (Some(_), SubmoduleThere::Commit(_)) => "moved on both sides",
        (Some(_), _) => "moved here, removed or replaced on the server",
        (None, _) => "removed here, moved on the server",
    };
    let path = display_key(&moved.path);
    let mut lines = vec![format!(
        "conflict: {path} (a git repository of its own, {what})"
    )];
    let there = match &moved.there {
        SubmoduleThere::Commit(id) => id,
        SubmoduleThere::File => "a file",
        SubmoduleThere::Folder => "a folder of files",
        SubmoduleThere::Nothing | _ => "nothing",
    };
    let since = if moved.is_yours() {
        " (your side; sync sends it if the team does not have it yet)"
    } else if moved.changed {
        " (changed since this conflict)"
    } else {
        ""
    };
    lines.push(format!("  there now: {there}{since}"));
    if let Some(id) = &moved.yours {
        lines.push(format!("  your commit: {id}"));
    }
    lines.extend(use_yours(commands, moved, Some(code)));
    lines
}

/// How to send the user's side of `moved`, and the command that drops the conflict: last once that
/// side is in place, and before the last sync, so that one ends without it.
fn use_yours(commands: &Commands, moved: &SubmoduleMove, code: Option<&str>) -> Vec<String> {
    let drop = commands.resolve(&moved.path, code, "--take-theirs");
    if moved.is_settled() {
        let mut lines = vec![format!("  done: {drop}")];
        if !moved.is_yours() {
            lines.insert(0, "  the repository is removed, as you had it".to_owned());
        }
        return lines;
    }
    let theirs = format!("  use theirs: {drop}");
    if let Some(steps) = moved.to_use_yours(&commands.git) {
        let place = if commands.git_there {
            " in the workspace folder itself"
        } else {
            ""
        };
        let mut lines = vec![
            "  git commit takes whatever else is staged too".to_owned(),
            format!("  use yours, with these commands in turn{place}:"),
        ];
        let steps = steps.into_iter().chain([drop, commands.team("sync")]);
        lines.extend(steps.map(|step| format!("    {step}")));
        lines.push(theirs);
        return lines;
    }
    let how = match (&moved.yours, &moved.there) {
        (None, _) => "commit its removal with git yourself".to_owned(),
        (Some(id), SubmoduleThere::Commit(_)) => format!("commit {id} for it with git yourself"),
        (Some(id), there) => {
            let room = if *there == SubmoduleThere::Nothing {
                ""
            } else {
                "move what is there away and commit that, "
            };
            format!(
                "{room}add the repository again with git submodule add --force, check out {id} \
                 in it and commit that"
            )
        }
    };
    vec![
        format!("  to send yours, {how}; then run the command below and sync"),
        theirs,
    ]
}

/// The open conflicts of a folder, and an error for each that cannot be read.
pub(crate) struct Listed {
    pub(crate) open: Vec<OpenConflict>,
    pub(crate) errors: Vec<String>,
}

/// What is open in the folder at `dir`: nothing where no team workspace is known, which is for the
/// caller to tell.
pub(crate) fn list(paths: &StatePaths, dir: &Path, git: &GitOptions) -> Listed {
    let (open, errors) = match team_conflicts(paths, dir, git) {
        Ok(list) => (list.open, list.damaged),
        Err(FolderSyncError::NotBound | FolderSyncError::File(_)) => (Vec::new(), Vec::new()),
        Err(e) => {
            let why = format!("cannot read the saved conflicts: {e}");
            (Vec::new(), vec![why])
        }
    };
    Listed { open, errors }
}

impl Listed {
    /// Prints the conflicts, and what cannot be read as errors.
    pub(crate) fn print(&self, commands: &Commands) {
        print_conflicts(commands, &self.open);
        for error in &self.errors {
            eprintln!("error: {error}");
        }
    }

    /// The exit code of a command that ended as `done` and left these. One that went well exits
    /// with `Conflicted` when any is open, and with `Failed` when one cannot be read.
    pub(crate) fn exit(&self, done: Exit) -> Exit {
        match done {
            Exit::Ok | Exit::Conflicted if !self.errors.is_empty() => Exit::Failed,
            Exit::Ok if !self.open.is_empty() => Exit::Conflicted,
            exit => exit,
        }
    }
}

/// What to say when `how` could not settle `path`, for after "error: ".
pub(crate) fn refused(
    commands: &Commands,
    path: &str,
    how: &Settle,
    e: &TeamResolveError,
) -> String {
    let given = how.copy.as_deref();
    let shown = display_key(path);
    let settle = |code: Option<&str>, flags: &str| commands.resolve(path, code, flags);
    let mut lines = Vec::new();
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "every other refusal says all there is to say itself"
    )]
    match e {
        TeamResolveError::Changed { code, copy, .. } => {
            let copy = copy.as_deref();
            let twice = can_be_twice(path, copy);
            let mine = if copy.is_some() {
                "To put your saved version there for everyone"
            } else {
                "To delete it for everyone"
            };
            let both = if twice {
                " To keep both, use --keep-both."
            } else {
                ""
            };
            lines.push(format!(
                "{shown} changed after this conflict. Nothing was replaced. {mine}, add --replace \
                 {code}.{both} To keep the file as it is, use --take-theirs."
            ));
            lines.push(format!("  {}", yours(copy)));
            let replace = format!("--keep-mine --replace {code}");
            lines.push(format!("  replace it: {}", settle(given, &replace)));
            if twice {
                lines.push(format!("  keep both: {}", settle(given, "--keep-both")));
            }
            lines.push(format!("  drop yours: {}", settle(given, "--take-theirs")));
        }
        TeamResolveError::Several { codes, copies, .. } => {
            lines.push(format!(
                "You have {} saved versions of {shown}. Add --copy with one of these codes:",
                codes.len()
            ));
            let flag = match how.choice {
                Resolution::KeepBoth => "--keep-both",
                Resolution::TakeTheirs => "--take-theirs",
                _ => "--keep-mine",
            };
            for (code, copy) in codes.iter().zip(copies) {
                lines.push(format!("  {code}  {}", yours(copy.as_deref())));
                lines.push(format!("    settle it: {}", settle(Some(code), flag)));
            }
        }
        TeamResolveError::Submodule(moved) => {
            lines.push(e.to_string());
            lines.extend(use_yours(commands, moved, given));
        }
        other => {
            let said = other.to_string();
            let offers = said.contains("Keep both");
            lines.push(said);
            if offers {
                lines.push(format!("  keep both: {}", settle(given, "--keep-both")));
            }
        }
    }
    if lines.len() > 1
        && let Some(hint) = commands.where_to_run("the commands below")
    {
        lines.insert(1, format!("  {hint}"));
    }
    lines.join("\n")
}

/// What to say when the version `code`, of `path` if that was given, is not open any more, for
/// after "error: ".
pub(crate) fn gone(code: &str, path: Option<&str>, open: &[OpenConflict]) -> String {
    let of = path.map_or_else(String::new, |path| format!(" of {}", display_key(path)));
    let left = if open.is_empty() {
        "No conflict is open."
    } else {
        "These conflicts are open now:"
    };
    format!(
        "the saved version {code}{of} is gone: it was settled, or its text was edited since. \
         Nothing was changed. {left}"
    )
}

fn kind_text(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::BothChanged => "changed on both sides",
        ConflictKind::DeletedLocally => "deleted here, changed on the server",
        ConflictKind::DeletedRemotely => "changed here, deleted on the server",
        ConflictKind::Submodule => "a git repository of its own",
        _ => "conflicted",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_can_be_pasted_whatever_the_file_is_called() {
        let commands = Commands {
            folder: PathBuf::new(),
            team: "dbento team".to_owned(),
            only_in: None,
            git: "git".to_owned(),
            git_there: false,
        };
        for (path, name) in [
            ("queries/a.sql", "queries/a.sql "),
            ("queries/top 10.sql", "\"queries/top 10.sql\" "),
            // A name from a teammate must not become a command of its own.
            ("queries/$(id).sql", ""),
            ("queries/a;id.sql", ""),
            ("queries/caf\u{fffd}.sql", ""),
        ] {
            let got = commands.resolve(path, Some("1a2b3c4d"), "--keep-mine");
            let want = format!("dbento team resolve {name}--copy 1a2b3c4d --keep-mine");
            assert_eq!(got, want);
        }
    }
}
