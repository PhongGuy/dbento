//! How `dbento team` tells which files a sync leaves on this machine.

use std::path::Path;

use dbento_core::paths::StatePaths;
use dbento_core::{GitOptions, LeftOut, LeftOutWhy, team_kept_here, team_left_out};

use crate::team_conflicts::Commands;
use crate::{Exit, team_held_back};

/// How many of the rules that look like a choice the status names.
const RULES: usize = 10;

/// After a sync that ended as `done`: the question about those that wait for an answer, and a line for each reason files stay here. They change no exit
/// code, but not being able to tell does, for a sync that went well.
pub(crate) fn after_sync(paths: &StatePaths, dir: &Path, commands: &Commands, done: Exit) -> Exit {
    let done = team_held_back::after_sync(paths, dir, commands, done);
    match team_left_out(paths, dir, &GitOptions::new()) {
        Ok(left) => {
            print(&left);
            done
        }
        Err(e) => {
            eprintln!("error: cannot tell which files stay on this machine: {e}");
            Exit::Failed
        }
    }
}

/// For the status: those, and what stays here by choice.
pub(crate) fn in_status(paths: &StatePaths, dir: &Path) {
    let mut left = match team_kept_here(paths, dir, &GitOptions::new()) {
        Ok(left) => left,
        Err(e) => return println!("cannot tell which files stay on this machine: {e}"),
    };
    let is_choice = |left: &LeftOut| matches!(left.why, LeftOutWhy::Rule { narrow: true, .. });
    // These come one after the other, below the rules that hide every new file.
    let first = left.iter().position(is_choice).unwrap_or(left.len());
    let last = first + left.iter().filter(|left| is_choice(left)).count();
    let cut = last.min(first + RULES);
    let rest = left.split_off(last);
    print(&left[..cut]);
    match last - cut {
        0 => {}
        1 => println!("and 1 more rule like these"),
        more => println!("and {more} more rules like these"),
    }
    print(&rest);
}

/// Whether `now` tells of the same files for the same reasons as `last`. What else a rule hides comes
/// and goes and is no news by itself.
pub(crate) fn is_same_note(last: &[LeftOut], now: &[LeftOut]) -> bool {
    let is_same = |(a, b): (&LeftOut, &LeftOut)| a.why == b.why && a.paths == b.paths;
    last.len() == now.len() && last.iter().zip(now).all(is_same)
}

/// For `--watch`: `now` in place of what was told last.
pub(crate) fn changed(now: &[LeftOut]) {
    if now.is_empty() {
        println!("nothing left to tell about files that stay on this machine");
    } else {
        print(now);
    }
}

fn print(left: &[LeftOut]) {
    for left in left {
        println!("{left}");
    }
}
