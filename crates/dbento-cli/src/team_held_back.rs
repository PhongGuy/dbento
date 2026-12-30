//! How `dbento team` asks about the files that a rule kept on this machine until it went.

use std::path::Path;

use dbento_core::paths::StatePaths;
use dbento_core::{
    FolderSyncError, GitOptions, HeldBack, display_key, team_held_back, team_keep_here, team_kept,
};

use crate::Exit;
use crate::team_conflicts::Commands;
use crate::team_folder::named;

/// The files that `code` was shown for, which wait for an answer or are kept here. `None` when it fits
/// neither.
pub(crate) fn meant(
    paths: &StatePaths,
    dir: &Path,
    code: &str,
) -> Result<Option<HeldBack>, FolderSyncError> {
    let git = GitOptions::new();
    let fits = |held: &HeldBack| held.code() == code;
    let asked = team_held_back(paths, dir, &git)?.filter(fits);
    match asked {
        Some(asked) => Ok(Some(asked)),
        None => Ok(team_kept(paths, dir, &git)?.filter(fits)),
    }
}

/// Whether a sync that was told to share `held` has left them here, as the files were others by then.
pub(crate) fn is_still_here(paths: &StatePaths, dir: &Path, held: &HeldBack) -> bool {
    let git = GitOptions::new();
    let (shared, here) = (held.paths(), [team_held_back, team_kept]);
    here.iter().any(|look| match look(paths, dir, &git) {
        Ok(left) => left.is_some_and(|left| left.paths().iter().any(|p| shared.contains(p))),
        Err(_) => true,
    })
}

/// Says that a code fits no files any more.
pub(crate) fn changed_since() {
    eprintln!("error: the files changed since that code was shown; nothing of them was shared");
}

/// Keeps every file that waits for an answer here.
pub(crate) fn keep(paths: &StatePaths, dir: &Path) -> Result<(), FolderSyncError> {
    match team_keep_here(paths, dir, &GitOptions::new())? {
        Some(kept) => println!("{kept}"),
        None => println!("nothing waits for an answer"),
    }
    Ok(())
}

/// After a sync that ended as `done`: the question, if there is one. It changes no exit code, as the
/// sync did all it may; not being able to tell does.
pub(crate) fn after_sync(paths: &StatePaths, dir: &Path, commands: &Commands, done: Exit) -> Exit {
    match team_held_back(paths, dir, &GitOptions::new()) {
        Ok(held) => {
            held.iter().for_each(|held| ask(held, commands));
            done
        }
        Err(e) => {
            eprintln!("error: cannot tell which files wait for an answer: {e}");
            Exit::Failed
        }
    }
}

/// For the status: the question unless `another` stands, and what the user has kept.
pub(crate) fn in_status(paths: &StatePaths, dir: &Path, commands: &Commands, another: bool) {
    let git = GitOptions::new();
    let look = || {
        Ok((
            team_held_back(paths, dir, &git)?,
            team_kept(paths, dir, &git)?,
        ))
    };
    let (held, kept) = match look() {
        Ok(found) => found,
        Err::<_, FolderSyncError>(e) => {
            return println!("cannot tell which files wait for an answer: {e}");
        }
    };
    if let Some(held) = held.filter(|_| !another) {
        ask(&held, commands);
    }
    if let Some(kept) = kept {
        let share = named(&share(&kept, commands));
        println!("{kept}; {share} shares {}{}", them(&kept), hint(commands));
        list(&kept);
    }
}

/// The question about `held` with every file, and the commands that answer it.
pub(crate) fn ask(held: &HeldBack, commands: &Commands) {
    println!("{held}");
    list(held);
    let them = them(held);
    println!(
        "Run {} to share {them}, or {} to keep {them} here.{}",
        named(&share(held, commands)),
        named(&commands.team("sync --keep-here")),
        hint(commands),
    );
}

fn share(held: &HeldBack, commands: &Commands) -> String {
    commands.team(&format!("sync --share {}", held.code()))
}

fn list(held: &HeldBack) {
    for path in held.paths() {
        println!("  {}", display_key(&path));
    }
}

fn them(held: &HeldBack) -> &'static str {
    if held.paths().len() == 1 {
        "it"
    } else {
        "them"
    }
}

fn hint(commands: &Commands) -> String {
    let hint = commands.where_to_run("them");
    hint.map_or_else(String::new, |hint| format!(" {hint}"))
}
