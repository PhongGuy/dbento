//! A repository inside the workspace that the user and the team both change.

use std::path::{Path, PathBuf};
use std::process::Command;

use dbento_core::{
    ConflictKind, Resolution, Settle, StatePaths, SubmoduleMove, SubmoduleThere, SyncError,
    SyncOutcome, TeamResolveError, sync_once,
};

use crate::support::{Sandbox, binding, open_conflicts, read, saved_text, settle, write};

/// Commit ids of repositories that are not checked out, which git never looks up.
const BASE: &str = "1111111111111111111111111111111111111111";
const MINE: &str = "2222222222222222222222222222222222222222";
const THEIRS: &str = "3333333333333333333333333333333333333333";

fn sync(sb: &Sandbox, w: &Path) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    sync_once(&binding(w), "plk_testtoken123", &paths, &sb.options())
}

#[track_caller]
fn synced(sb: &Sandbox, w: &Path) {
    let got = sync(sb, w);
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
}

#[track_caller]
fn conflicted(sb: &Sandbox, w: &Path) {
    let got = sync(sb, w);
    assert!(matches!(got, Ok(SyncOutcome::Conflicted(_))), "{got:?}");
}

/// Commits `id` as the repository at `rel`, with no file for it; `None` removes it.
fn point(sb: &Sandbox, repo: &Path, rel: &str, id: Option<&str>) {
    match id {
        Some(id) => {
            let entry = format!("160000,{id},{rel}");
            sb.git(repo, &["update-index", "--add", "--cacheinfo", &entry]);
        }
        None => drop(sb.git(repo, &["update-index", "--force-remove", rel])),
    }
    sb.git(repo, &["commit", "-qm", "point"]);
}

fn push(sb: &Sandbox, repo: &Path) {
    sb.git(repo, &["push", "-q", "origin", "main"]);
}

/// What `tip` of `repo` holds at `rel`, as git's mode and id.
fn holds(sb: &Sandbox, repo: &Path, tip: &str, rel: &str) -> String {
    let line = sb.git(repo, &["ls-tree", tip, "--", rel]);
    line.split('\t').next().unwrap().to_owned()
}

fn team_holds(sb: &Sandbox, rel: &str) -> String {
    holds(sb, &sb.path().join("origin.git"), "main", rel)
}

/// A teammate's clone and mine, both with [`BASE`] at `rel`.
fn both_have(sb: &Sandbox, rel: &str) -> (PathBuf, PathBuf) {
    sb.origin();
    let mate = sb.clone_as("mate");
    point(sb, &mate, rel, Some(BASE));
    push(sb, &mate);
    (mate, sb.clone_as("w"))
}

/// A clone in which the repository at `rel` is checked out at `ours`, a commit of its own beside
/// `team`, the one the team has; both follow `first`.
struct Real {
    sb: Sandbox,
    mate: PathBuf,
    w: PathBuf,
    first: String,
    ours: String,
    team: String,
}

fn commit(sb: &Sandbox, repo: &Path, text: &str) -> String {
    write(repo, "in.txt", text);
    sb.git(repo, &["add", "-A"]);
    sb.git(repo, &["commit", "-qm", text]);
    sb.rev(repo, "HEAD")
}

/// Both sides have `first` of the repository at `rel`, checked out there in mine.
fn checked_out(rel: &str) -> Real {
    let sb = Sandbox::new();
    // For the clones of the sandbox alone.
    let allow = "[protocol \"file\"]\n\tallow = always\n";
    std::fs::write(sb.path().join("gitconfig"), allow).unwrap();
    sb.origin();
    sb.git(sb.path(), &["init", "-q", "-b", "main", "lib.src"]);
    let lib = sb.path().join("lib.src");
    let first = commit(&sb, &lib, "first");
    sb.git(&lib, &["checkout", "-q", "-b", "ours"]);
    let ours = commit(&sb, &lib, "ours");
    sb.git(&lib, &["checkout", "-q", "main"]);
    let team = commit(&sb, &lib, "team");
    let mate = sb.clone_as("mate");
    let add = ["submodule", "add", "-q", lib.to_str().unwrap(), rel];
    sb.git(&mate, &add);
    sb.git(&mate.join(rel), &["checkout", "-q", &first]);
    sb.git(&mate, &["add", "-A"]);
    sb.git(&mate, &["commit", "-qm", "add it"]);
    push(&sb, &mate);
    let w = sb.clone_as("w");
    sb.git(&w, &["submodule", "update", "-q", "--init"]);
    Real {
        sb,
        mate,
        w,
        first,
        ours,
        team,
    }
}

impl Real {
    /// The team moves the repository at `rel` to `id`.
    fn team_moves(&self, rel: &str, id: &str) {
        let Real { sb, mate, .. } = self;
        sb.git(mate, &["pull", "-q", "--rebase", "origin", "main"]);
        sb.git(&mate.join(rel), &["checkout", "-q", id]);
        sb.git(mate, &["add", "--", rel]);
        sb.git(mate, &["commit", "-qm", "move it"]);
        push(sb, mate);
    }
}

/// Runs the commands for keeping mine of the one open conflict in `w`, as a user who pastes them.
#[track_caller]
fn use_yours(sb: &Sandbox, w: &Path) {
    let open = open_conflicts(sb, w);
    let moved = open[0].submodule.as_ref().unwrap();
    for command in moved.to_use_yours("git").unwrap() {
        let out = Command::new("sh")
            .args(["-c", &command])
            .current_dir(w)
            .envs(sb.env())
            .envs(["AUTHOR", "COMMITTER"].map(|who| (format!("GIT_{who}_NAME"), "me")))
            .envs(["AUTHOR", "COMMITTER"].map(|who| (format!("GIT_{who}_EMAIL"), "me@x.invalid")))
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}: {out:?}");
    }
}

#[test]
fn a_submodule_both_sides_moved_waits_while_the_rest_syncs_both_ways() {
    let real = checked_out("lib");
    let Real {
        sb,
        mate,
        w,
        ours,
        team,
        ..
    } = &real;
    let lib = w.join("lib");
    sb.git(&lib, &["checkout", "-q", ours]);
    sb.git(w, &["commit", "-qam", "mine"]);
    write(w, "queries/mine.sql", "mine\n");
    real.team_moves("lib", team);
    sb.teammate(mate, "queries/t.sql", Some("team\n"));
    conflicted(sb, w);

    let open = open_conflicts(sb, w);
    let [one] = &open[..] else {
        panic!("{open:?}");
    };
    assert_eq!((&*one.path, one.kind), ("lib", ConflictKind::Submodule));
    assert!(!one.changed && !one.can_keep_both());
    let moved = one.submodule.as_ref().unwrap();
    assert_eq!(moved.yours.as_deref(), Some(ours.as_str()));
    assert_eq!(moved.there, SubmoduleThere::Commit(team.clone()));
    assert_eq!(saved_text(sb, w, "lib"), format!("{ours}\n"));

    // The entry stays, and nothing waits for it.
    write(w, "queries/mine.sql", "mine 2\n");
    sb.git(mate, &["pull", "-q", "--ff-only", "origin", "main"]);
    sb.teammate(mate, "queries/a.sql", Some("team 2\n"));
    synced(sb, w);
    assert_eq!(sb.origin_show("queries/mine.sql").unwrap(), "mine 2\n");
    assert_eq!(read(w, "queries/a.sql").unwrap(), "team 2\n");
    assert_eq!(read(w, "queries/t.sql").unwrap(), "team\n");
    assert_eq!(open_conflicts(sb, w).len(), 1);
    assert_eq!(team_holds(sb, "lib"), format!("160000 commit {team}"));

    // No choice writes the commit id into a file or touches the repository's own files.
    for choice in [Resolution::KeepMine, Resolution::KeepBoth] {
        let got = settle(sb, w, "lib", Settle::new(choice));
        assert!(
            matches!(got, Err(TeamResolveError::Submodule(_))),
            "{got:?}"
        );
        assert_eq!(open_conflicts(sb, w).len(), 1);
    }
    settle(sb, w, "lib", Settle::new(Resolution::TakeTheirs)).unwrap();
    assert!(open_conflicts(sb, w).is_empty());
    synced(sb, w);
    assert_eq!(sb.rev(&lib, "HEAD"), *ours);
    assert_eq!(sb.git(&lib, &["status", "--porcelain"]), "");
    let own = sb.git(w, &["ls-files", "--others", "--exclude-standard"]);
    assert_eq!(own, "", "no file was written");
}

/// What the team does with the repository at `rel` in place of moving it.
fn replace(sb: &Sandbox, mate: &Path, rel: &str, there: &SubmoduleThere) {
    let below = match there {
        SubmoduleThere::Commit(id) => return point(sb, mate, rel, Some(id)),
        SubmoduleThere::Folder => "/x.sql",
        _ => "",
    };
    point(sb, mate, rel, None);
    let _ = std::fs::remove_dir_all(mate.join(rel));
    if *there != SubmoduleThere::Nothing {
        let file = format!("{rel}{below}");
        write(mate, &file, "team\n");
        sb.git(mate, &["add", "--", &file]);
        sb.git(mate, &["commit", "-qm", "instead"]);
    }
}

fn instead() -> [SubmoduleThere; 3] {
    [
        SubmoduleThere::Folder,
        SubmoduleThere::File,
        SubmoduleThere::Nothing,
    ]
}

/// The one open conflict of `w`, which is about a repository.
#[track_caller]
fn moved(sb: &Sandbox, w: &Path) -> SubmoduleMove {
    let open = open_conflicts(sb, w);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].kind, ConflictKind::Submodule, "{open:?}");
    let moved = open[0].submodule.clone().unwrap();
    assert_eq!(open[0].changed, moved.changed, "{open:?}");
    moved
}

/// Every file of `w` that is not git's, with its text.
fn work_tree(w: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let (mut found, mut folders) = (Vec::new(), vec![w.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() == ".git" {
                continue;
            }
            if path.is_dir() {
                folders.push(path);
            } else {
                found.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    found.sort();
    found
}

/// Pastes all of `commands` at once, so that each runs whatever became of the one before.
fn paste(sb: &Sandbox, w: &Path, commands: &[String]) {
    let me = ["AUTHOR", "COMMITTER"].map(|who| (format!("GIT_{who}_NAME"), "me"));
    let at = ["AUTHOR", "COMMITTER"].map(|who| (format!("GIT_{who}_EMAIL"), "me@x.invalid"));
    let ran = Command::new("sh")
        .args(["-c", &commands.join("\n")])
        .current_dir(w)
        .envs(sb.env())
        .envs(me)
        .envs(at)
        .output();
    ran.unwrap();
}

#[test]
fn the_commands_send_my_commit() {
    for rel in ["lib", "my lib", "queries/lib"] {
        let sb = Sandbox::new();
        let (mate, w) = both_have(&sb, rel);
        point(&sb, &w, rel, Some(MINE));
        point(&sb, &mate, rel, Some(THEIRS));
        push(&sb, &mate);
        conflicted(&sb, &w);
        use_yours(&sb, &w);
        // The entry tells that mine is in place, and what to paste is no more.
        let now = moved(&sb, &w);
        assert_eq!(now.there, SubmoduleThere::Commit(MINE.to_owned()));
        assert!(now.is_yours(), "{now:?}");
        assert_eq!(now.to_use_yours("git"), None);
        settle(&sb, &w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
        synced(&sb, &w);
        let there = format!("160000 commit {MINE}");
        assert_eq!(team_holds(&sb, rel), there, "{rel}");
        assert!(open_conflicts(&sb, &w).is_empty(), "{rel}");
    }
}

#[test]
fn the_entry_tells_what_the_team_has_there_now() {
    let later = SubmoduleThere::Commit("4".repeat(40));
    for (rel, now) in [
        ("lib", later.clone()),
        ("queries/lib", later),
        ("lib", SubmoduleThere::Nothing),
        ("my lib", SubmoduleThere::File),
        ("lib", SubmoduleThere::Folder),
    ] {
        let sb = Sandbox::new();
        let (mate, w) = both_have(&sb, rel);
        point(&sb, &w, rel, Some(MINE));
        point(&sb, &mate, rel, Some(THEIRS));
        push(&sb, &mate);
        conflicted(&sb, &w);
        assert!(!moved(&sb, &w).changed);
        replace(&sb, &mate, rel, &now);
        push(&sb, &mate);
        synced(&sb, &w);
        let told = moved(&sb, &w);
        assert_eq!((&told.there, told.changed), (&now, true), "{rel}");
        assert_eq!(told.yours.as_deref(), Some(MINE));
        // What a refused choice tells is as new.
        let got = settle(&sb, &w, rel, Settle::new(Resolution::KeepMine));
        assert!(
            matches!(&got, Err(TeamResolveError::Submodule(m)) if *m == told),
            "{got:?}"
        );
    }
}

#[test]
fn no_command_is_told_where_the_team_removed_or_replaced_the_repository() {
    for rel in ["lib", "queries/lib"] {
        for there in instead() {
            let what = format!("{rel}, {there:?}");
            let sb = Sandbox::new();
            let (mate, w) = both_have(&sb, rel);
            point(&sb, &w, rel, Some(MINE));
            replace(&sb, &mate, rel, &there);
            push(&sb, &mate);
            conflicted(&sb, &w);
            let told = moved(&sb, &w);
            // An edit of the team's file, not saved yet.
            let file = if there == SubmoduleThere::Folder {
                format!("{rel}/x.sql")
            } else {
                rel.to_owned()
            };
            if there != SubmoduleThere::Nothing {
                write(&w, &file, "my edit\n");
            }
            let before = work_tree(&w);
            paste(&sb, &w, &told.to_use_yours("git").unwrap_or_default());
            assert_eq!(work_tree(&w), before, "{what}");
            assert_eq!(told.to_use_yours("git"), None, "{what}");
            assert_eq!((&told.there, told.changed), (&there, false), "{what}");
        }
    }
}

#[test]
fn the_commands_touch_no_file_pasted_at_once_twice_or_late() {
    for rel in ["lib", "queries/lib"] {
        // Mine moved it, and mine removed it, with the folder left where it is.
        for removed in [false, true] {
            for late in [
                None,
                Some(SubmoduleThere::File),
                Some(SubmoduleThere::Folder),
            ] {
                let what = format!("{rel}, removed {removed}, late {late:?}");
                let real = checked_out(rel);
                let Real {
                    sb,
                    mate,
                    w,
                    ours,
                    team,
                    ..
                } = &real;
                let lib = w.join(rel);
                if removed {
                    point(sb, w, rel, None);
                    std::fs::rename(&lib, sb.path().join("mine")).unwrap();
                } else {
                    sb.git(&lib, &["checkout", "-q", ours]);
                    point(sb, w, rel, Some(ours));
                }
                real.team_moves(rel, team);
                conflicted(sb, w);
                let commands = moved(sb, w).to_use_yours("git").unwrap();
                if removed {
                    let _ = std::fs::remove_dir(&lib);
                    std::fs::rename(sb.path().join("mine"), &lib).unwrap();
                }
                if let Some(now) = &late {
                    std::fs::rename(&lib, sb.path().join("away")).unwrap();
                    replace(sb, mate, rel, now);
                    push(sb, mate);
                    // In queries/ the missing folder is a delete of mine, which is fine here.
                    drop(sync(sb, w).unwrap());
                    let below = if *now == SubmoduleThere::File {
                        ""
                    } else {
                        "/x.sql"
                    };
                    write(w, &format!("{rel}{below}"), "my edit\n");
                } else {
                    write(&lib, "in.txt", "my edit\n");
                    write(&lib, "new.txt", "new\n");
                }
                let before = work_tree(w);
                paste(sb, w, &commands);
                assert_eq!(work_tree(w), before, "{what}");
                paste(sb, w, &commands);
                assert_eq!(work_tree(w), before, "{what}, twice");
            }
        }
    }
}

/// The steps the entry tells in words, for each thing the team can have there.
#[test]
fn adding_the_repository_again_brings_mine_back_whatever_the_team_has_there() {
    let nothing = SubmoduleThere::Nothing;
    for (rel, there) in [
        ("lib", SubmoduleThere::File),
        ("lib", SubmoduleThere::Folder),
        ("lib", nothing.clone()),
        ("queries/lib", nothing),
    ] {
        let what = format!("{rel}, {there:?}");
        let real = checked_out(rel);
        let Real {
            sb, mate, w, ours, ..
        } = &real;
        let lib = w.join(rel);
        sb.git(&lib, &["checkout", "-q", ours]);
        sb.git(w, &["commit", "-qam", "mine"]);
        sb.git(mate, &["rm", "-q", "-f", rel]);
        sb.git(mate, &["commit", "-qm", "remove it"]);
        let taken = there != SubmoduleThere::Nothing;
        if taken {
            let below = if there == SubmoduleThere::File {
                ""
            } else {
                "/x.sql"
            };
            let file = format!("{rel}{below}");
            write(mate, &file, "team\n");
            sb.git(mate, &["add", "--", &file]);
            sb.git(mate, &["commit", "-qm", "instead"]);
            // The checkout has to make room first, so git has its history but no folder.
            push(sb, mate);
            let got = sync(sb, w);
            assert!(matches!(got, Err(SyncError::InTheWay { .. })), "{got:?}");
            std::fs::rename(&lib, sb.path().join("mine")).unwrap();
        } else {
            push(sb, mate);
        }
        conflicted(sb, w);
        assert_eq!(moved(sb, w).there, there, "{what}");
        if taken {
            std::fs::rename(&lib, sb.path().join("theirs")).unwrap();
            sb.git(w, &["add", "--", rel]);
            sb.git(w, &["commit", "-qm", "away"]);
        }
        let from = sb.path().join("lib.src");
        let from = from.to_str().unwrap();
        sb.git(w, &["submodule", "add", "-q", "--force", from, rel]);
        sb.git(&lib, &["checkout", "-q", ours]);
        sb.git(w, &["add", rel]);
        sb.git(w, &["commit", "-qm", "again"]);
        assert!(moved(sb, w).is_yours(), "{what}");
        settle(sb, w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
        synced(sb, w);
        assert_eq!(
            team_holds(sb, rel),
            format!("160000 commit {ours}"),
            "{what}"
        );
    }
}

#[test]
fn a_file_of_the_team_where_i_removed_the_repository_is_not_my_side() {
    for there in instead() {
        let sb = Sandbox::new();
        let (mate, w) = both_have(&sb, "lib");
        point(&sb, &w, "lib", None);
        std::fs::remove_dir(w.join("lib")).unwrap();
        point(&sb, &mate, "lib", Some(THEIRS));
        push(&sb, &mate);
        conflicted(&sb, &w);
        assert!(!moved(&sb, &w).is_settled(), "the team's is there");
        replace(&sb, &mate, "lib", &there);
        push(&sb, &mate);
        synced(&sb, &w);
        let told = moved(&sb, &w);
        assert_eq!(told.there, there, "{told:?}");
        assert_eq!(
            told.is_yours(),
            there == SubmoduleThere::Nothing,
            "{told:?}"
        );
        assert!(told.is_settled(), "nothing is left to send: {told:?}");
        assert_eq!(told.to_use_yours("git"), None, "{told:?}");
    }
}

#[test]
fn my_own_file_in_place_of_the_repository_is_never_overwritten() {
    let moves = SubmoduleThere::Commit(THEIRS.to_owned());
    for there in instead().into_iter().chain([moves]) {
        for link in [false, true] {
            // Beside the queries no save takes it first.
            let sb = Sandbox::new();
            let (mate, w) = both_have(&sb, "lib");
            let mine = w.join("lib");
            std::fs::remove_dir(&mine).unwrap();
            if link {
                std::os::unix::fs::symlink("elsewhere", &mine).unwrap();
            } else {
                write(&w, "lib", "my own\n");
            }
            let kept = || {
                if link {
                    std::fs::read_link(&mine).is_ok_and(|to| to == Path::new("elsewhere"))
                } else {
                    read(&w, "lib").as_deref() == Some("my own\n")
                }
            };
            replace(&sb, &mate, "lib", &there);
            push(&sb, &mate);
            let got = sync(&sb, &w);
            assert!(kept(), "{there:?}, link {link}: {got:?}");
            // Where the team only removed the repository nothing is written there. A link git
            // may refuse by itself, before the pull looks.
            if !link && there != SubmoduleThere::Nothing {
                assert!(
                    matches!(&got, Err(SyncError::InTheWay { paths }) if *paths == ["lib"]),
                    "{there:?}: {got:?}"
                );
            }
            if there != SubmoduleThere::Nothing {
                assert!(got.is_err(), "{there:?}, link {link}: {got:?}");
            }
            if got.is_err() {
                std::fs::rename(&mine, sb.path().join("moved")).unwrap();
            }
            synced(&sb, &w);
        }
    }
}

#[test]
fn my_own_file_in_place_of_a_repository_in_queries_is_saved_before_the_team_s_lands() {
    let moves = SubmoduleThere::Commit(THEIRS.to_owned());
    for there in instead().into_iter().chain([moves]) {
        let rel = "queries/lib";
        let sb = Sandbox::new();
        let (mate, w) = both_have(&sb, rel);
        std::fs::remove_dir(w.join(rel)).unwrap();
        write(&w, rel, "my own\n");
        replace(&sb, &mate, rel, &there);
        push(&sb, &mate);
        conflicted(&sb, &w);
        assert_eq!(saved_text(&sb, &w, rel), "my own\n", "{there:?}");
    }
}

#[test]
fn a_submodule_i_removed_and_the_team_moved_can_be_removed_again() {
    for rel in ["my lib", "queries/lib"] {
        let sb = Sandbox::new();
        let (mate, w) = both_have(&sb, rel);
        point(&sb, &w, rel, None);
        std::fs::remove_dir(w.join(rel)).unwrap();
        point(&sb, &mate, rel, Some(THEIRS));
        push(&sb, &mate);
        conflicted(&sb, &w);
        let open = open_conflicts(&sb, &w);
        assert_eq!(open[0].kind, ConflictKind::Submodule);
        let moved = open[0].submodule.clone().unwrap();
        assert_eq!(moved.yours, None);
        assert_eq!(moved.there, SubmoduleThere::Commit(THEIRS.to_owned()));
        // It would say that mine is kept and leave the team's.
        let got = settle(&sb, &w, rel, Settle::new(Resolution::KeepMine));
        assert!(
            matches!(got, Err(TeamResolveError::Submodule(_))),
            "{got:?}"
        );

        use_yours(&sb, &w);
        settle(&sb, &w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
        synced(&sb, &w);
        assert_eq!(team_holds(&sb, rel), "");
        assert!(open_conflicts(&sb, &w).is_empty());
    }
}

#[test]
fn a_file_of_mine_against_a_submodule_of_the_team_is_an_ordinary_conflict() {
    let sb = Sandbox::new();
    sb.origin();
    let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
    write(&w, "queries/lib", "my text\n");
    point(&sb, &mate, "queries/lib", Some(THEIRS));
    push(&sb, &mate);
    conflicted(&sb, &w);
    let open = open_conflicts(&sb, &w);
    assert_eq!(open[0].kind, ConflictKind::BothChanged);
    assert_eq!(open[0].submodule, None);
    assert_eq!(saved_text(&sb, &w, "queries/lib"), "my text\n");
}

#[test]
fn a_file_of_the_team_never_lands_in_a_repository_that_is_checked_out() {
    for (rel, below) in [
        ("lib", ""),
        ("lib", "/in.txt"),
        ("queries/lib", ""),
        ("queries/lib", "/in.txt"),
    ] {
        let real = checked_out(rel);
        let Real {
            sb, mate, w, first, ..
        } = &real;
        sb.git(mate, &["rm", "-q", "-f", rel]);
        let file = format!("{rel}{below}");
        write(mate, &file, "team\n");
        sb.git(mate, &["add", "--", &file]);
        sb.git(mate, &["commit", "-qm", "instead"]);
        push(sb, mate);
        write(w, "queries/mine.sql", "mine\n");
        let got = sync(sb, w);
        assert!(
            matches!(&got, Err(SyncError::InTheWay { paths }) if *paths == [rel]),
            "{file}: {got:?}"
        );
        assert_eq!(sb.rev(&w.join(rel), "HEAD"), *first);
        assert_eq!(read(w, &format!("{rel}/in.txt")).as_deref(), Some("first"));
        assert!(open_conflicts(sb, w).is_empty(), "nothing happened yet");
        // What it asks for ends it.
        std::fs::rename(w.join(rel), sb.path().join("moved")).unwrap();
        synced(sb, w);
        assert_eq!(read(w, &file).as_deref(), Some("team\n"));
        assert_eq!(sb.origin_show("queries/mine.sql").unwrap(), "mine\n");
    }
}

#[test]
fn a_name_no_shell_takes_as_printed_gets_no_command() {
    for rel in ["lib;id", "$(id)", "a`id`", "it's", "-\"x"] {
        let sb = Sandbox::new();
        let (mate, w) = both_have(&sb, rel);
        point(&sb, &w, rel, Some(MINE));
        point(&sb, &mate, rel, Some(THEIRS));
        push(&sb, &mate);
        conflicted(&sb, &w);
        let moved = open_conflicts(&sb, &w)[0].submodule.clone().unwrap();
        assert_eq!(moved.to_use_yours("git"), None, "{rel}");
        settle(&sb, &w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
        assert!(open_conflicts(&sb, &w).is_empty(), "{rel}");
    }
}

#[test]
fn a_move_i_pulled_is_never_sent_back_and_my_next_one_goes() {
    // As a pattern the name would keep the query out too.
    let rel = "queries/l*";
    let real = checked_out(rel);
    let Real {
        sb,
        w,
        first,
        ours,
        team,
        ..
    } = &real;
    let lib = w.join(rel);
    real.team_moves(rel, team);
    synced(sb, w);
    for n in 0..2 {
        write(w, "queries/lx.sql", &format!("{n}\n"));
        synced(sb, w);
        let sent = sb.origin_show("queries/lx.sql");
        assert_eq!(sent, Some(format!("{n}\n")));
        assert_eq!(team_holds(sb, rel), format!("160000 commit {team}"));
        assert_eq!(sb.rev(&lib, "HEAD"), *first, "my checkout is mine");
        assert_eq!(sb.git(w, &["diff", "--cached", "--name-only"]), "");
    }
    // Neither does one beside the team's.
    sb.git(&lib, &["checkout", "-q", ours]);
    synced(sb, w);
    assert_eq!(team_holds(sb, rel), format!("160000 commit {team}"));

    sb.git(&lib, &["checkout", "-q", team]);
    let next = commit(sb, &lib, "next");
    synced(sb, w);
    assert_eq!(team_holds(sb, rel), format!("160000 commit {next}"));
    std::fs::remove_dir_all(&lib).unwrap();
    synced(sb, w);
    assert_eq!(team_holds(sb, rel), "", "a delete still goes");
}

#[test]
fn a_submodule_in_queries_both_sides_moved_stays_the_team_s_until_i_send_mine() {
    let rel = "queries/my lib";
    let real = checked_out(rel);
    let Real {
        sb, w, ours, team, ..
    } = &real;
    sb.git(&w.join(rel), &["checkout", "-q", ours]);
    real.team_moves(rel, team);
    conflicted(sb, w);
    for n in 0..2 {
        write(w, "queries/mine.sql", &format!("{n}\n"));
        synced(sb, w);
        assert_eq!(team_holds(sb, rel), format!("160000 commit {team}"));
        assert_eq!(open_conflicts(sb, w).len(), 1);
    }
    use_yours(sb, w);
    settle(sb, w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
    for _ in 0..2 {
        synced(sb, w);
        assert_eq!(team_holds(sb, rel), format!("160000 commit {ours}"));
    }
    assert!(open_conflicts(sb, w).is_empty());
}

#[test]
fn a_save_between_the_commands_leaves_the_staged_commit_to_them() {
    let rel = "queries/lib";
    let real = checked_out(rel);
    let Real {
        sb,
        w,
        first,
        ours,
        team,
        ..
    } = &real;
    real.team_moves(rel, team);
    synced(sb, w);
    let entry = format!("160000,{ours},{rel}");
    // With an older commit checked out, and with the staged one.
    for checked in [first, ours] {
        sb.git(&w.join(rel), &["checkout", "-q", checked]);
        sb.git(w, &["update-index", "--cacheinfo", &entry]);
        write(w, "queries/mine.sql", checked);
        synced(sb, w);
        assert_eq!(team_holds(sb, rel), format!("160000 commit {team}"));
        let staged = sb.git(w, &["ls-files", "-s", "--", rel]);
        assert!(staged.contains(ours), "{staged}");
    }
    sb.git(w, &["commit", "-qm", "mine"]);
    synced(sb, w);
    assert_eq!(team_holds(sb, rel), format!("160000 commit {ours}"));
}

#[test]
fn a_repository_that_lacks_the_team_s_commit_is_left_out_of_a_save() {
    let rel = "queries/lib";
    let real = checked_out(rel);
    let Real { sb, w, .. } = &real;
    point(sb, w, rel, Some(BASE));
    write(w, "queries/mine.sql", "mine\n");
    synced(sb, w);
    assert_eq!(team_holds(sb, rel), format!("160000 commit {BASE}"));
    assert_eq!(sb.origin_show("queries/mine.sql").unwrap(), "mine\n");
}

#[test]
fn a_workspace_without_a_repository_asks_git_nothing_more() {
    let sb = Sandbox::new();
    sb.origin();
    let w = sb.clone_as("w");
    write(&w, "queries/a.sql", "select 2;\n");
    let log = sb.path().join("calls");
    let body = format!(
        "printf '%s\\n' \"$*\" >> '{}'\nexec \"$real\" \"$@\"",
        log.display()
    );
    let saved = dbento_core::commit_pending(&binding(&w), "save", &sb.wrapped(&body));
    assert!(saved.unwrap());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("merge-base"), "{calls}");
    // Two of them for the note of what git hides: the look, and which commit the save became.
    assert_eq!(calls.lines().count(), 29, "{calls}");
}

#[cfg(unix)]
#[test]
fn any_number_of_repositories_costs_a_sync_one_git_call() {
    let sb = Sandbox::new();
    sb.origin();
    let w = sb.clone_as("w");
    synced(&sb, &w);
    let log = sb.path().join("calls");
    let body = format!(
        "printf '%s\\n' \"$*\" >> '{}'\nexec \"$real\" \"$@\"",
        log.display()
    );
    let calls = || {
        let paths = StatePaths::in_dir(&sb.path().join("state"));
        let got = sync_once(&binding(&w), "plk_testtoken123", &paths, &sb.wrapped(&body));
        assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
        let calls = std::fs::read_to_string(&log).unwrap();
        std::fs::remove_file(&log).unwrap();
        calls
    };
    let without = calls().lines().count();
    let looked_at = |calls: &str, id: &str| calls.contains(&format!("--is-ancestor {id} HEAD"));
    for n in 0..3 {
        let rel = format!("{}/lib{n}", ["queries", "snippets"][n % 2]);
        sb.git(&w, &["init", "-q", "-b", "main", &rel]);
        let id = commit(&sb, &w.join(&rel), &format!("first {n}"));
        // Changed files of its own are no move.
        write(&w.join(&rel), "in.txt", "edited");
        point(&sb, &w, &rel, Some(&id));
        push(&sb, &w);
        synced(&sb, &w);
        let with = calls();
        assert_eq!(with.lines().count(), without + 1, "{n}: {with}");
        assert!(!looked_at(&with, &id), "{with}");
    }
    // Only the one that moved is looked at any closer.
    let lib = w.join("snippets/lib1");
    let old = sb.rev(&lib, "HEAD");
    let new = commit(&sb, &lib, "next");
    let with = calls();
    assert!(looked_at(&with, &old), "{with}");
    let still = sb.rev(&w.join("queries/lib0"), "HEAD");
    assert!(!looked_at(&with, &still), "{with}");
    let theirs = team_holds(&sb, "snippets/lib1");
    assert_eq!(theirs, format!("160000 commit {new}"));
}
