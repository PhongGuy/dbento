//! A repository inside the workspace that the user and the team both change.

use std::path::{Path, PathBuf};
use std::process::Command;

use dbento_core::{
    ConflictKind, Resolution, Settle, StatePaths, SyncError, SyncOutcome, TeamResolveError,
    sync_once,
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
    assert_eq!(moved.theirs.as_deref(), Some(team.as_str()));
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

#[test]
fn the_commands_put_my_side_at_the_team_whatever_the_team_did() {
    for rel in ["lib", "my lib", "queries/lib"] {
        for theirs in ["commit", "delete", "file", "folder"] {
            let what = format!("{rel}, {theirs}");
            let sb = Sandbox::new();
            let (mate, w) = both_have(&sb, rel);
            point(&sb, &w, rel, Some(MINE));
            match theirs {
                "commit" => point(&sb, &mate, rel, Some(THEIRS)),
                "delete" => point(&sb, &mate, rel, None),
                _ => {
                    point(&sb, &mate, rel, None);
                    let _ = std::fs::remove_dir(mate.join(rel));
                    let below = if theirs == "file" { "" } else { "/x.sql" };
                    let file = format!("{rel}{below}");
                    write(&mate, &file, "team\n");
                    sb.git(&mate, &["add", "--", &file]);
                    sb.git(&mate, &["commit", "-qm", "instead"]);
                }
            }
            push(&sb, &mate);
            conflicted(&sb, &w);
            let open = open_conflicts(&sb, &w);
            assert_eq!(open.len(), 1, "{what}");
            assert_eq!(open[0].kind, ConflictKind::Submodule, "{what}");
            let moved = open[0].submodule.clone().unwrap();
            assert_eq!(moved.yours.as_deref(), Some(MINE), "{what}");
            let there = (theirs == "commit").then_some(THEIRS);
            assert_eq!(moved.theirs.as_deref(), there, "{what}");

            use_yours(&sb, &w);
            settle(&sb, &w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
            synced(&sb, &w);
            assert_eq!(
                team_holds(&sb, rel),
                format!("160000 commit {MINE}"),
                "{what}"
            );
            assert!(open_conflicts(&sb, &w).is_empty(), "{what}");
        }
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
        assert_eq!((moved.yours, moved.theirs.as_deref()), (None, Some(THEIRS)));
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
    for below in ["", "/in.txt"] {
        let real = checked_out("lib");
        let Real {
            sb, mate, w, first, ..
        } = &real;
        sb.git(mate, &["rm", "-q", "-f", "lib"]);
        let file = format!("lib{below}");
        write(mate, &file, "team\n");
        sb.git(mate, &["add", "--", &file]);
        sb.git(mate, &["commit", "-qm", "instead"]);
        push(sb, mate);
        write(w, "queries/mine.sql", "mine\n");
        let got = sync(sb, w);
        assert!(
            matches!(&got, Err(SyncError::InTheWay { paths }) if *paths == ["lib"]),
            "{below}: {got:?}"
        );
        assert_eq!(sb.rev(&w.join("lib"), "HEAD"), *first);
        assert_eq!(read(w, "lib/in.txt").as_deref(), Some("first"));
        assert!(open_conflicts(sb, w).is_empty(), "nothing happened yet");
        // What it asks for ends it.
        std::fs::rename(w.join("lib"), sb.path().join("moved")).unwrap();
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
    assert_eq!(calls.lines().count(), 27, "{calls}");
}
