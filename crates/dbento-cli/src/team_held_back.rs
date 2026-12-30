//! How `dbento team` asks about the files that a sync left on this machine until now.

use std::path::Path;

use dbento_core::paths::StatePaths;
use dbento_core::{
    FolderSyncError, GitOptions, HeldBack, display_key, team_held_back, team_keep_here, team_kept,
    team_unsent,
};

use crate::Exit;
use crate::team_conflicts::Commands;
use crate::team_folder::named;

/// What a code stands for.
pub(crate) enum Meant {
    /// These files, which wait for an answer or are kept here.
    Here(HeldBack),
    /// Files that are saved for the team already, so that any sync sends them.
    Saved,
    /// None that are here now.
    Nothing,
}

pub(crate) fn meant(paths: &StatePaths, dir: &Path, code: &str) -> Result<Meant, FolderSyncError> {
    let git = GitOptions::new();
    let fits = |held: &HeldBack| held.code() == code;
    for look in [team_held_back, team_kept] {
        if let Some(held) = look(paths, dir, &git)?.filter(fits) {
            return Ok(Meant::Here(held));
        }
    }
    let saved = team_unsent(paths, dir, &git)?.filter(fits);
    Ok(saved.map_or(Meant::Nothing, |_| Meant::Saved))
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

/// Says that a code fits no files. Theirs may have gone to the team since it was shown.
pub(crate) fn fits_nothing() {
    eprintln!(
        "error: that code fits no files that stay here now: they changed since it was shown, or the \
         team has them"
    );
}

/// Says that the files of a code became others before they were shared.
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

/// After any sync: the files that are saved for the team but did not get there, if there are any.
/// Whatever keeps this from being told has stopped the sync as well.
pub(crate) fn unsent(paths: &StatePaths, dir: &Path, git: &GitOptions, commands: &Commands) {
    if let Ok(Some(unsent)) = team_unsent(paths, dir, git) {
        tell_unsent(&unsent, commands);
    }
}

/// `unsent` with every file, and the command that takes them back.
pub(crate) fn tell_unsent(unsent: &HeldBack, commands: &Commands) {
    println!("{unsent}");
    list(unsent);
    println!(
        "Run {} to keep {} here instead.{}",
        named(&commands.team("sync --keep-here")),
        them(unsent),
        hint(commands),
    );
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

/// For the status: what is on its way to the team, the question unless `another` stands, and what the
/// user has kept.
pub(crate) fn in_status(paths: &StatePaths, dir: &Path, commands: &Commands, another: bool) {
    let git = GitOptions::new();
    unsent(paths, dir, &git, commands);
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
        only_some(&kept);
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
    only_some(held);
}

/// Both answers are for all of `held`, so with several it says how to share a few.
fn only_some(held: &HeldBack) {
    if held.paths().len() > 1 {
        let add = held.add_command();
        println!("To share only some of them, add those with \"{add}\", then sync.");
    }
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
