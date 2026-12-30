//! What `dbento team` says of a repository inside the workspace that both sides moved, and that
//! the commands it prints end the conflict.
use crate::cli_team_conflicts::Watching;
use crate::cli_team_folder::*;
use crate::common::team::*;
use std::path::Path;
use std::process::Command;

// Git never looks up the commits of a repository that is not checked out.
const BASE: &str = "1111111111111111111111111111111111111111";
const MINE: &str = "2222222222222222222222222222222222222222";
const THEIRS: &str = "3333333333333333333333333333333333333333";

fn point(repo: &Path, rel: &str, id: &str) {
    let entry = format!("160000,{id},{rel}");
    git(repo, &["update-index", "--add", "--cacheinfo", &entry]);
    git(repo, &["commit", "-q", "-m", "point"]);
}

/// Both sides moved the repository at `rel` in `e`, and a sync told of it. What that printed.
async fn both_moved(e: &Env, rel: &str) -> String {
    let mate = e.root.path().join("mate");
    let push = ["push", "-q", "origin", "HEAD:refs/heads/main"];
    point(&mate, rel, BASE);
    git(&mate, &push);
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stdout}{stderr}");
    // That sync may send files of its own too.
    git(&mate, &["pull", "-q", "--ff-only", "origin", "main"]);
    point(&mate, rel, THEIRS);
    git(&mate, &push);
    point(&e.ws, rel, MINE);
    for (key, value) in [("user.name", "Me"), ("user.email", "me@example.invalid")] {
        git(&e.ws, &["config", key, value]);
    }
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{stdout}{stderr}");
    stdout
}

/// Runs `command` in a shell in `at`, as a user who pastes it.
async fn paste(e: &Env, at: &Path, command: &str) -> (i32, String) {
    let program = assert_cmd::cargo::cargo_bin("dbento");
    let mut path = program.parent().unwrap().as_os_str().to_owned();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap());
    let mut shell = Command::new("sh");
    shell
        .args(["-c", command])
        .current_dir(at)
        .env("PATH", path)
        .env("DBENTO_STATE_DIR", &e.state)
        .env("DBENTO_TEST_TOKEN_STORE", "memory")
        .env("DBENTO_TEST_TEAM_TOKEN", &e.tok)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null());
    let out = tokio::task::spawn_blocking(move || shell.output().unwrap())
        .await
        .unwrap();
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said).into_owned();
    (out.status.code().unwrap_or(-1), said)
}

/// The commands `said` lists for using mine, in turn.
fn steps(said: &str) -> Vec<&str> {
    let lines = said.lines().skip_while(|l| !l.contains("use yours"));
    let steps = lines.skip(1).take_while(|l| l.starts_with("    "));
    steps.map(str::trim).collect()
}

fn team_has(e: &Env, rel: &str) -> String {
    git(&e.bare, &["rev-parse", &format!("main:{rel}")])
        .trim()
        .to_owned()
}

#[tokio::test]
async fn the_printed_commands_send_my_commit_and_end_the_conflict_wherever_they_run() {
    for (rel, at) in [
        ("lib", ""),
        ("my lib", "ws"),
        ("my lib", ""),
        // Git would take the first repository it finds there, so the folder is named.
        ("my lib", "ws/queries"),
        ("queries/my lib", ""),
    ] {
        let e = joined().await;
        let first = both_moved(&e, rel).await;
        let said = format!("conflict: {rel} (a git repository of its own, moved on both sides)");
        assert!(first.contains(&said), "{first}");
        assert!(first.contains(MINE) && first.contains(THEIRS), "{first}");
        assert!(
            !first.contains("compare:") && !first.contains("--keep-"),
            "{first}"
        );
        let at = e.root.path().join(at);
        std::fs::create_dir_all(&at).unwrap();
        // Status prints them for the place it is run in.
        let ws = e.ws.display();
        let (code, said) = paste(&e, &at, &format!("dbento team --workspace {ws} status")).await;
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("whatever else is staged"), "{said}");
        let steps = steps(&said);
        assert_eq!(steps.len(), 4, "{said}");
        assert!(steps[2].contains("resolve"), "the entry goes too: {said}");
        for command in &steps {
            let (code, out) = paste(&e, &at, command).await;
            assert_eq!(code, 0, "{command}: {out}");
        }
        assert_eq!(team_has(&e, rel), MINE);
        let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
        assert_eq!(
            (code, stdout.as_str()),
            (0, "synced acme/shared\n"),
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn one_command_takes_the_team_s_commit_and_keep_mine_says_what_to_run() {
    let e = joined().await;
    let said = both_moved(&e, "lib").await;
    for flag in ["--keep-mine", "--keep-both"] {
        let (code, _, stderr) = e.run(Some(&e.tok), &["resolve", "lib", flag]).await;
        assert_eq!(code, 1, "{stderr}");
        assert_eq!(steps(&stderr), steps(&said), "{stderr}");
    }
    let theirs = said
        .lines()
        .find_map(|l| l.trim().strip_prefix("use theirs: "));
    let (code, out) = paste(&e, e.root.path(), theirs.unwrap()).await;
    assert_eq!(code, 0, "{out}");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(
        (code, stdout.as_str()),
        (0, "synced acme/shared\n"),
        "{stderr}"
    );
    assert_eq!(team_has(&e, "lib"), THEIRS);
}

#[tokio::test]
async fn a_name_no_shell_takes_as_printed_is_told_in_words() {
    let e = joined().await;
    let said = both_moved(&e, "lib;id").await;
    assert!(steps(&said).is_empty(), "{said}");
    assert!(said.contains(&format!("commit {MINE} for it")), "{said}");
}

#[tokio::test]
async fn status_says_what_the_team_has_there_now_and_that_it_changed() {
    let e = joined().await;
    let said = both_moved(&e, "lib").await;
    assert!(!said.contains("changed since"), "{said}");
    let mate = e.root.path().join("mate");
    let push = ["push", "-q", "origin", "HEAD:refs/heads/main"];
    let later = "4".repeat(40);
    point(&mate, "lib", &later);
    git(&mate, &push);
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{said}");
    assert!(said.contains(&format!("{later} (changed since")), "{said}");
    assert!(!said.contains(THEIRS), "{said}");

    git(&mate, &["update-index", "--force-remove", "lib"]);
    let _ = std::fs::remove_dir(mate.join("lib"));
    write(&mate.join("lib"), "team\n");
    git(&mate, &["add", "lib"]);
    git(&mate, &["commit", "-q", "-m", "a file"]);
    git(&mate, &push);
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{said}");
    assert!(said.contains("a file"), "{said}");
    let first = "move what is there away and commit that, add the repository again";
    assert!(said.contains(first), "{said}");
    assert!(said.contains("git submodule add --force"), "{said}");
    assert!(said.contains(MINE) && steps(&said).is_empty(), "{said}");
    assert!(said.contains("resolve lib --copy"), "{said}");
}

#[tokio::test]
async fn once_mine_is_committed_only_the_command_that_drops_the_entry_is_left() {
    let e = joined().await;
    let said = both_moved(&e, "lib").await;
    for command in &steps(&said)[..2] {
        let (code, out) = paste(&e, e.root.path(), command).await;
        assert_eq!(code, 0, "{command}: {out}");
    }
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{said}");
    assert_eq!(team_has(&e, "lib"), MINE);
    assert!(steps(&said).is_empty(), "{said}");
    let done = said.lines().find_map(|l| l.trim().strip_prefix("done: "));
    let (code, out) = paste(&e, e.root.path(), done.expect(&said)).await;
    assert_eq!(code, 0, "{out}");
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!((code, said.as_str()), (0, "synced acme/shared\n"));
}

#[tokio::test]
async fn watch_tells_the_conflict_again_when_the_team_moves_on() {
    let e = joined().await;
    both_moved(&e, "lib").await;
    let watching = Watching::start(&e);
    watching.until(&format!("  there now: {THEIRS}"));
    let mate = e.root.path().join("mate");
    let later = "4".repeat(40);
    point(&mate, "lib", &later);
    git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    // The commands on the screen would undo that move.
    watching.until(&format!(
        "  there now: {later} (changed since this conflict)"
    ));
    let said = watching.stop().join("\n");
    assert_eq!(said.matches("conflict: ").count(), 2, "{said}");
}

#[tokio::test]
async fn a_file_of_the_team_where_i_removed_the_repository_is_not_called_mine() {
    let e = joined().await;
    let mate = e.root.path().join("mate");
    let push = ["push", "-q", "origin", "HEAD:refs/heads/main"];
    point(&mate, "lib", BASE);
    git(&mate, &push);
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{said}");
    git(&mate, &["pull", "-q", "--ff-only", "origin", "main"]);
    point(&mate, "lib", THEIRS);
    git(&mate, &push);
    let gone = |repo: &Path| {
        git(repo, &["update-index", "--force-remove", "lib"]);
        git(repo, &["commit", "-q", "-m", "gone"]);
        let _ = std::fs::remove_dir(repo.join("lib"));
    };
    gone(&e.ws);
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{said}");
    gone(&mate);
    write(&mate.join("lib"), "team\n");
    git(&mate, &["add", "lib"]);
    git(&mate, &["commit", "-q", "-m", "a file"]);
    git(&mate, &push);
    let (code, said, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{said}");
    let now = "  there now: a file (changed since this conflict)\n  \
               the repository is removed, as you had it\n  done: ";
    assert!(said.contains(now), "{said}");
    assert!(!said.contains("your side"), "{said}");
}
