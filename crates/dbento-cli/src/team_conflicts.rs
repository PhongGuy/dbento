//! How `dbento team` tells of open conflicts and of a choice that was refused: where the user's
//! version is, and commands that settle it as they are pasted.

use std::path::{Path, PathBuf};

use dbento_core::paths::StatePaths;
use dbento_core::{
    ConflictKind, GitOptions, OpenConflict, Resolution, Settle, TeamResolveError, display_key,
    team_conflicts,
};

/// How a command for one folder begins, wherever the user is.
#[derive(Debug, Clone)]
pub(crate) struct Commands {
    folder: PathBuf,
    team: String,
}

impl Commands {
    /// Those for the workspace `folder`, which is named unless the user is in it.
    pub(crate) fn for_folder(folder: &Path) -> Commands {
        let canonical = |path: &Path| std::fs::canonicalize(path).ok();
        let here = std::env::current_dir().ok().and_then(|at| canonical(&at));
        let inside = here
            .zip(canonical(folder))
            .is_some_and(|(here, folder)| here.starts_with(folder));
        let named = folder.to_str().and_then(quoted).filter(|_| !inside);
        Commands {
            folder: folder.to_owned(),
            team: named.map_or_else(
                || "dbento team".to_owned(),
                |name| format!("dbento team --workspace {name}"),
            ),
        }
    }

    /// `dbento team` with `args`.
    pub(crate) fn team(&self, args: &str) -> String {
        format!("{} {args}", self.team)
    }

    /// The command that settles `path` with `flags`. The code stands in for a name that no shell
    /// takes as it is printed, and names the version where there are several.
    fn resolve(&self, path: &str, code: Option<&str>, several: bool, flags: &str) -> String {
        let name = quoted(path);
        let copy = code
            .filter(|_| several || name.is_none())
            .map(|code| format!(" --copy {code}"));
        let name = name.map(|name| format!(" {name}"));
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

/// Whether a command can name `path`.
pub(crate) fn can_be_pasted(path: &str) -> bool {
    quoted(path).is_some()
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
    for conflict in open {
        for line in lines(commands, open, conflict) {
            println!("{line}");
        }
    }
}

fn lines(commands: &Commands, open: &[OpenConflict], conflict: &OpenConflict) -> Vec<String> {
    let OpenConflict {
        path, kind, code, ..
    } = conflict;
    let copy = conflict.copy.as_deref();
    let several = open.iter().filter(|c| c.path == *path).count() > 1;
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
    let settle = |flag: &str| commands.resolve(path, Some(code), several, flag);
    lines.push(format!("  keep yours: {}", settle("--keep-mine")));
    if can_be_twice(path, copy) {
        lines.push(format!("  keep both: {}", settle("--keep-both")));
    }
    lines.push(format!("  use theirs: {}", settle("--take-theirs")));
    lines
}

/// Prints every open conflict of the folder at `dir`. Returns whether there is one; a list that
/// cannot be read is told and counts as none.
pub(crate) fn print_open(paths: &StatePaths, dir: &Path, commands: &Commands) -> bool {
    match team_conflicts(paths, dir, &GitOptions::new()) {
        Ok(open) => {
            print_conflicts(commands, &open);
            !open.is_empty()
        }
        Err(e) => {
            eprintln!("error: {e}");
            false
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
    let settle =
        |code: Option<&str>, flags: &str| commands.resolve(path, code, code.is_some(), flags);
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
            lines.push(format!("  use theirs: {}", settle(given, "--take-theirs")));
        }
        TeamResolveError::Several { codes, copies, .. } => {
            let (versions, codes_are) = match codes.len() {
                1 => ("1 saved version".to_owned(), "this code"),
                n => (format!("{n} saved versions"), "one of these codes"),
            };
            lines.push(format!(
                "You have {versions} of {shown}. Add --copy with {codes_are}:"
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
        other => {
            let said = other.to_string();
            let offers = said.contains("Keep both");
            lines.push(said);
            if offers {
                lines.push(format!("  keep both: {}", settle(given, "--keep-both")));
            }
        }
    }
    lines.join("\n")
}

fn kind_text(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::BothChanged => "changed on both sides",
        ConflictKind::DeletedLocally => "deleted here, changed on the server",
        ConflictKind::DeletedRemotely => "changed here, deleted on the server",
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
        };
        for (path, several, want) in [
            ("queries/a.sql", false, "queries/a.sql"),
            ("queries/a.sql", true, "queries/a.sql --copy 1a2b3c4d"),
            ("queries/top 10.sql", false, "\"queries/top 10.sql\""),
            // A name from a teammate must not become a command of its own.
            ("queries/$(id).sql", false, "--copy 1a2b3c4d"),
            ("queries/a;id.sql", true, "--copy 1a2b3c4d"),
            ("queries/caf\u{fffd}.sql", false, "--copy 1a2b3c4d"),
        ] {
            let got = commands.resolve(path, Some("1a2b3c4d"), several, "--keep-mine");
            assert_eq!(got, format!("dbento team resolve {want} --keep-mine"));
        }
    }
}
