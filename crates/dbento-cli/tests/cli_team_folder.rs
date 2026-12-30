use crate::common::team::*;
use serde_json::json;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOML: &str = "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"db.example\"\ndatabase = \"app\"\nuser = \"app\"\n";

pub(crate) struct Env {
    pub(crate) root: tempfile::TempDir,
    pub(crate) s: MockServer,
    pub(crate) state: PathBuf,
    pub(crate) ws: PathBuf,
    pub(crate) bare: PathBuf,
    pub(crate) tok: String,
}

pub(crate) async fn list(s: &MockServer, bare: &Path, role: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/workspaces"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([ws_json(
            &format!("file://{}", bare.display()),
            "acme",
            "shared",
            role,
            "main"
        )])))
        .mount(s)
        .await;
}

pub(crate) async fn joined() -> Env {
    joined_as("write").await
}

pub(crate) async fn joined_as(role: &str) -> Env {
    let root = tempfile::tempdir().unwrap();
    let bare = seed(root.path(), TOML);
    let s = MockServer::start().await;
    list(&s, &bare, role).await;
    let state = root.path().join("state");
    signed_in(&state, &s.uri());
    let (tok, ws) = (fresh_token(), root.path().join("ws"));
    let (code, _, stderr) = team(
        &state,
        Some(&tok),
        &["join", &s.uri(), "acme/shared", ws.to_str().unwrap()],
        "",
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains("joined acme/shared"), "{stderr}");
    Env {
        root,
        s,
        state,
        ws,
        bare,
        tok,
    }
}

impl Env {
    pub(crate) async fn run(&self, seed: Option<&str>, args: &[&str]) -> (i32, String, String) {
        let mut all = vec!["--workspace", self.ws.to_str().unwrap()];
        all.extend_from_slice(args);
        team(&self.state, seed, &all, "").await
    }

    fn mate_pushes(&self, toml: &str) {
        let mate = self.root.path().join("mate");
        git(&mate, &["pull", "-q", "--rebase", "origin", "main"]);
        std::fs::write(mate.join("dbento.toml"), toml).unwrap();
        git(&mate, &["commit", "-q", "-am", "mate"]);
        git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    }

    /// Makes the server run the shell script `body` on every push, before it takes anything.
    pub(crate) fn on_push(&self, body: &str) {
        // A child shell writes the hook, so no open descriptor of ours can make its exec fail.
        let ok = Command::new("sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\n%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
                body,
            ])
            .arg(self.bare.join("hooks/pre-receive"))
            .status()
            .unwrap();
        assert!(ok.success(), "the hook was written");
    }

    pub(crate) fn origin_show(&self, rel: &str) -> String {
        git(&self.bare, &["show", &format!("main:{rel}")])
    }
}

#[tokio::test]
async fn join_then_status_shows_the_binding_and_no_token_on_disk() {
    let e = joined().await;
    assert!(
        e.ws.join(".gitignore").exists(),
        "join commits a .gitignore"
    );
    assert!(
        !any_file_contains(&e.state, &e.tok) && !any_file_contains(&e.ws, &e.tok),
        "the token is in no file"
    );
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["status"]).await;
    assert_eq!(code, 0, "{stderr}");
    for want in [
        "workspace: acme/shared",
        "branch:    main",
        "role:      write",
        "ada (signed in)",
        // The join's .gitignore commit waits for the first sync to push it.
        "unpushed:  1",
        "last sync: never",
    ] {
        assert!(stdout.contains(want), "{want} in {stdout}");
    }
    assert!(
        e.run(None, &["status"])
            .await
            .1
            .contains("ada (signed out)"),
        "no token reads as signed out"
    );
}

#[tokio::test]
async fn join_into_a_non_empty_folder_is_refused_and_help_names_the_import() {
    let e = joined().await;
    let busy = e.root.path().join("busy");
    std::fs::create_dir(&busy).unwrap();
    std::fs::write(busy.join("x"), "x").unwrap();
    assert_eq!(
        team(
            &e.state,
            Some(&e.tok),
            &["join", &e.s.uri(), "acme/shared", busy.to_str().unwrap()],
            ""
        )
        .await
        .0,
        1,
        "a non-empty folder is refused"
    );
    assert!(!busy.join(".git").exists(), "nothing was cloned into it");
    let (_, help, _) = team(&e.state, None, &["join", "--help"], "").await;
    assert!(
        help.contains("potluck admin workspace create --import"),
        "{help}"
    );
}

#[tokio::test]
async fn sync_pushes_prints_renames_and_records_the_time() {
    let e = joined().await;
    e.mate_pushes(&TOML.replace("[connections.prod]", "[connections.main]"));
    std::fs::create_dir_all(e.ws.join("queries")).unwrap();
    std::fs::write(e.ws.join("queries/a.sql"), "select 1;\n").unwrap();
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("synced acme/shared"), "{stdout}");
    assert!(
        stdout.contains("renamed connection 'prod' to 'main'"),
        "{stdout}"
    );
    assert_eq!(
        e.origin_show("queries/a.sql"),
        "select 1;\n",
        "the new query reached the server"
    );
    let (_, status, _) = e.run(Some(&e.tok), &["status"]).await;
    assert!(!status.contains("last sync: never"), "{status}");
    assert!(status.contains("unpushed:  0"), "{status}");
}

#[tokio::test]
async fn sync_exit_codes_for_signed_out_and_unbound() {
    let e = joined().await;
    assert_eq!(e.run(None, &["sync"]).await.0, 5, "no token is signed out");
    e.s.reset().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workspaces"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&e.s)
        .await;
    assert_eq!(
        e.run(Some(&e.tok), &["sync"]).await.0,
        5,
        "a rejected token is signed out"
    );
    let (code, _, stderr) = team(
        &e.state,
        Some(&e.tok),
        &["--workspace", e.root.path().to_str().unwrap(), "sync"],
        "",
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("dbento team join"), "{stderr}");
}

#[tokio::test]
async fn a_refused_push_prints_every_finding_and_exits_2() {
    let e = joined().await;
    e.on_push(
        "echo 'potluck-reject secret refs%2Fheads%2Fmain dbento.toml password' >&2\n\
         echo 'potluck-reject-detail line%203' >&2\necho 'potluck-reject-more 2' >&2\nexit 1\n",
    );
    std::fs::write(
        e.ws.join("dbento.toml"),
        TOML.replace("db.example", "x.example"),
    )
    .unwrap();
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stdout.contains("dbento.toml") && stdout.contains("line 3"),
        "{stdout}"
    );
    assert!(stdout.contains("and 2 more"), "{stdout}");
}

#[tokio::test]
async fn a_conflict_exits_4_then_keep_mine_pushes_my_copy_and_unlink_keeps_the_folder() {
    let e = joined().await;
    let (mine, theirs) = (
        TOML.replace("db.example", "mine.example"),
        TOML.replace("db.example", "theirs.example"),
    );
    e.mate_pushes(&theirs);
    std::fs::write(e.ws.join("dbento.toml"), &mine).unwrap();
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 4, "{stderr}");
    assert!(
        stdout.contains("conflict: dbento.toml") && stdout.contains("git diff --no-index"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(e.ws.join("dbento.toml")).unwrap(),
        theirs,
        "the server's side is checked out"
    );
    let (code, _, stderr) = e
        .run(Some(&e.tok), &["resolve", "dbento.toml", "--keep-mine"])
        .await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        e.origin_show("dbento.toml"),
        mine,
        "keeping mine pushed my copy"
    );
    assert_eq!(e.run(None, &["unlink"]).await.0, 0, "unlink succeeds");
    assert!(
        e.ws.join(".git").is_dir() && e.ws.join("dbento.toml").is_file(),
        "the folder and its history stay"
    );
    let (code, _, stderr) = e.run(None, &["status"]).await;
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("not a team workspace"), "{stderr}");
}

#[tokio::test]
async fn a_read_member_keeps_following_the_server() {
    let e = joined_as("read").await;
    let theirs = TOML.replace("db.example", "theirs.example");
    e.mate_pushes(&theirs);
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("read-only: acme/shared is up to date with the server"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(e.ws.join("dbento.toml")).unwrap(),
        theirs,
        "the teammate's change arrived"
    );
    let (_, status, _) = e.run(Some(&e.tok), &["status"]).await;
    assert!(status.contains("unpushed:  0"), "{status}");
}

#[tokio::test]
async fn a_read_member_with_a_colliding_edit_is_told_why_nothing_was_pulled() {
    let e = joined_as("read").await;
    e.mate_pushes(&TOML.replace("db.example", "theirs.example"));
    let mine = TOML.replace("db.example", "mine.example");
    std::fs::write(e.ws.join("dbento.toml"), &mine).unwrap();
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains(
            "read-only: acme/shared not updated. You changed dbento.toml, and so did the team. You \
             can only read here. Move yours out of the workspace, then sync again."
        ),
        "{stdout}"
    );
    assert!(!stdout.contains("pulled"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(e.ws.join("dbento.toml")).unwrap(),
        mine
    );
}

const FILES: [&str; 3] = ["queries/a.sql", "queries/b.sql", "queries/c.sql"];
const ASKED: &str = "Syncing would delete 3 files for the whole team: queries/a.sql, \
                     queries/b.sql, queries/c.sql. Nothing was sent. Delete them for everyone, or \
                     bring them back?";

/// A joined folder whose three shared queries are gone.
async fn emptied() -> Env {
    let e = joined().await;
    for path in FILES {
        write(&e.ws.join(path), &format!("select '{path}';\n"));
    }
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    std::fs::remove_dir_all(e.ws.join("queries")).unwrap();
    e
}

pub(crate) fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The code `said` offers, once the commands in it read as they should.
#[track_caller]
fn offered(said: &str) -> String {
    let code = said.split("sync --delete ").nth(1).expect(said);
    let code = code.split('"').next().unwrap().to_owned();
    assert_eq!(code.len(), 8, "{said}");
    // The tests run outside the workspace, so the commands name it.
    let team = said.split("Run \"").nth(1).expect(said);
    let team = team.split(" sync --delete ").next().unwrap();
    assert!(team.starts_with("dbento team --workspace /"), "{said}");
    let hint = format!(
        "Run \"{team} sync --delete {code}\" to delete them for everyone, or \"{team} sync \
         --bring-back\" to get them back."
    );
    assert!(said.contains(&hint), "{said}");
    code
}

impl Env {
    pub(crate) fn origin_files(&self) -> Vec<String> {
        let list = ["ls-tree", "-r", "--name-only", "main", "queries"];
        let list = git(&self.bare, &list);
        list.lines().map(str::to_owned).collect()
    }

    /// `sync` with `flags`, at a terminal where `answer` is typed when there is one. One that goes
    /// on for a minute is stopped and has no exit code.
    async fn sync_and_answer(&self, flags: &[&str], answer: Option<&str>) -> (i32, String, String) {
        let mut cmd = crate::common::dbento();
        cmd.env("DBENTO_STATE_DIR", &self.state)
            .env("DBENTO_TEST_TOKEN_STORE", "memory")
            .env("DBENTO_TEST_TEAM_TOKEN", &self.tok)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["team", "--workspace", self.ws.to_str().unwrap(), "sync"])
            .args(flags)
            .timeout(Duration::from_secs(60));
        if let Some(answer) = answer {
            cmd.env("DBENTO_TEST_ASSUME_TTY", "1").write_stdin(answer);
        }
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

#[tokio::test]
async fn a_script_s_sync_stops_at_missing_files_until_it_is_given_their_code() {
    let e = emptied().await;
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 6, "{stderr}");
    assert!(
        stderr.starts_with(&format!("error: {ASKED} Run ")),
        "{stderr}"
    );
    assert_eq!(stdout, "");
    let first = offered(&stderr);

    // Other files are missing by now, so the first code answers nothing.
    std::fs::remove_file(e.ws.join(".gitignore")).unwrap();
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync", "--delete", &first]).await;
    assert_eq!(code, 6, "{stderr}");
    let old = "The files changed since that code was shown.\nerror: Syncing would delete 4 files";
    assert!(stderr.starts_with(old), "{stderr}");
    let second = offered(&stderr);
    assert_ne!(first, second);
    assert_eq!(e.origin_files(), FILES);

    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync", "--delete", &second]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("synced acme/shared"), "{stdout}");
    assert_eq!(e.origin_files(), [""; 0]);
}

#[tokio::test]
async fn bring_back_restores_the_files_and_syncs_unless_something_is_in_the_way() {
    let e = emptied().await;
    write(&e.ws.join("queries/a.sql/own.wal"), "mine\n");
    write(&e.ws.join("snippets/new.sql"), "new\n");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync", "--bring-back"]).await;
    assert_eq!(code, 1, "{stderr}");
    assert_eq!(stdout, "", "nothing was synced");
    assert!(
        stderr.starts_with("error: queries/a.sql is in the way of the files to bring back."),
        "{stderr}"
    );
    assert!(!origin_has(&e.bare, "snippets/new.sql", "new\n"));
    std::fs::remove_dir_all(e.ws.join("queries")).unwrap();
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync", "--bring-back"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "brought back 3 files\nsynced acme/shared\n");
    let query = std::fs::read_to_string(e.ws.join("queries/a.sql")).unwrap();
    assert_eq!(query, "select 'queries/a.sql';\n");
    assert_eq!(e.origin_files(), FILES);

    // One file alone would go without a question.
    std::fs::remove_file(e.ws.join("queries/b.sql")).unwrap();
    for said in ["brought back 1 file", "nothing to bring back"] {
        let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync", "--bring-back"]).await;
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout, format!("{said}\nsynced acme/shared\n"));
    }
    assert_eq!(e.origin_files(), FILES);
}

#[tokio::test]
async fn at_a_terminal_the_sync_asks_and_only_yes_deletes() {
    let e = emptied().await;
    for no in ["n\n", "\n"] {
        let (code, _, stderr) = e.sync_and_answer(&[], Some(no)).await;
        assert_eq!(code, 6, "{stderr}");
        let lines = "  queries/a.sql\n  queries/b.sql\n  queries/c.sql\n\
                     Delete these 3 files for the whole team? [y/N]";
        assert!(stderr.starts_with(&format!("{ASKED}\n{lines}")), "{stderr}");
        offered(&stderr);
        assert_eq!(e.origin_files(), FILES);
    }
    let (code, stdout, stderr) = e.sync_and_answer(&[], Some("y\n")).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("synced acme/shared"), "{stdout}");
    assert_eq!(e.origin_files(), [""; 0]);
}

#[tokio::test]
async fn a_lost_gitignore_and_emptied_files_ask_to_sync_anyway() {
    let e = emptied().await;
    git(&e.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    let rules = "queries/private/\n";
    write(&e.ws.join(".gitignore"), rules);
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    write(&e.ws.join("queries/private/own.sql"), "mine\n");
    std::fs::remove_file(e.ws.join(".gitignore")).unwrap();
    write(&e.ws.join("queries/a.sql"), "");
    let asked = "Syncing would delete 1 file and empty 1 for the whole team: .gitignore, \
                 queries/a.sql. Without .gitignore its rules are gone for the whole team. \
                 queries/private/own.sql, which it kept on this machine, would be sent too. \
                 Nothing was sent. Sync anyway, or bring them back?";
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 6, "{stderr}");
    assert!(
        stderr.starts_with(&format!("error: {asked} Run ")),
        "{stderr}"
    );
    assert!(stderr.contains("\" to sync anyway, or \""), "{stderr}");
    assert!(stderr.contains(" to get them back."), "{stderr}");
    let yes = stderr.split("sync --delete ").nth(1).unwrap();
    let yes = yes.split('"').next().unwrap().to_owned();

    // At a terminal all of them are listed, as the yes is for all.
    let (code, _, stderr) = e.sync_and_answer(&[], Some("n\n")).await;
    assert_eq!(code, 6, "{stderr}");
    let lines = "  .gitignore\n  queries/a.sql (empty)\n  queries/private/own.sql (would be sent)\n\
                 Sync anyway? [y/N]";
    assert!(stderr.starts_with(&format!("{asked}\n{lines}")), "{stderr}");
    assert!(origin_has(&e.bare, ".gitignore", rules));

    // Saved but not taken by the server, the private file can still be kept back.
    e.on_push("exit 1");
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync", "--delete", &yes]).await;
    assert_ne!(code, 0);
    let saved = git(&e.ws, &["ls-files", "queries/private"]);
    assert_eq!(saved, "queries/private/own.sql\n", "{stderr}");
    e.on_push("exit 0");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync", "--bring-back"]).await;
    assert_eq!(code, 0, "{stderr}");
    let told = "brought back 2 files\n\
                no longer to be sent, as .gitignore is back: queries/private/own.sql\n";
    assert!(stdout.starts_with(told), "{stdout}");
    let list = git(&e.bare, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(!list.contains("own.sql"), "{list}");

    std::fs::remove_file(e.ws.join(".gitignore")).unwrap();
    write(&e.ws.join("queries/a.sql"), "");
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync", "--delete", &yes]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(origin_has(&e.bare, "queries/a.sql", ""));
    assert!(origin_has(&e.bare, "queries/private/own.sql", "mine\n"));
    assert!(!origin_has(&e.bare, ".gitignore", rules));
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
}

#[tokio::test]
async fn every_private_file_is_named_wherever_the_question_is() {
    let e = emptied().await;
    git(&e.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    write(&e.ws.join(".gitignore"), "queries/private/\n");
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    for n in 1..=5 {
        write(&e.ws.join(format!("queries/private/{n}.sql")), "mine\n");
    }
    std::fs::remove_file(e.ws.join(".gitignore")).unwrap();
    let (code, _, asked) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 6, "{asked}");
    let (code, _, watched) = e.sync_and_answer(&["--watch"], None).await;
    assert_eq!(code, 6, "{watched}");
    let (code, status, _) = e.run(Some(&e.tok), &["status"]).await;
    assert_eq!(code, 0, "{status}");
    let (_, _, terminal) = e.sync_and_answer(&[], Some("n\n")).await;
    let all: String = (1..=5)
        .map(|n| format!("  queries/private/{n}.sql (would be sent)\n"))
        .collect();
    for said in [asked, watched, status, terminal] {
        assert!(said.contains(&format!("  .gitignore\n{all}")), "{said}");
    }
}

#[tokio::test]
async fn a_lost_gitignore_git_does_not_look_at_is_told_with_the_way_out() {
    let e = emptied().await;
    git(&e.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    write(&e.ws.join(".gitignore"), "queries/private/\n");
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    write(&e.ws.join("queries/private/own.sql"), "mine\n");
    git(&e.ws, &["update-index", "--assume-unchanged", ".gitignore"]);
    write(&e.ws.join(".gitignore"), "");
    let way_out = "git update-index --no-assume-unchanged .gitignore";
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains(way_out), "{stderr}");
    let (_, status, _) = e.run(Some(&e.tok), &["status"]).await;
    assert!(status.contains(way_out), "{status}");
    assert!(!status.contains("cannot tell"), "{status}");
    assert_eq!(e.origin_files(), FILES);
}

#[tokio::test]
async fn sync_and_resolve_say_the_same_of_exit_code_6() {
    let e = joined().await;
    for command in ["sync", "resolve"] {
        let (_, help, _) = team(&e.state, None, &[command, "--help"], "").await;
        let says = "6  files are missing or empty and the question about them has no answer yet";
        assert!(help.contains(says), "{command}: {help}");
    }
}

#[tokio::test]
async fn a_lost_gitignore_the_team_never_had_is_listed_at_the_terminal() {
    let e = emptied().await;
    git(&e.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    write(&e.ws.join("queries/.gitignore"), "private/\n");
    write(&e.ws.join("queries/private/own.sql"), "mine\n");
    e.on_push("exit 1");
    let (code, _, _) = e.run(Some(&e.tok), &["sync"]).await;
    assert_ne!(code, 0);
    e.on_push("exit 0");
    std::fs::remove_file(e.ws.join("queries/.gitignore")).unwrap();
    let (code, _, stderr) = e.sync_and_answer(&[], Some("n\n")).await;
    assert_eq!(code, 6, "{stderr}");
    let lines = "  queries/.gitignore (gone or empty here)\n  \
                 queries/private/own.sql (would be sent)\nSync anyway? [y/N]";
    assert!(stderr.contains(lines), "{stderr}");
    assert!(stderr.contains(" to get it back."), "{stderr}");
}

#[tokio::test]
async fn the_answers_exclude_each_other_and_watch() {
    let e = joined().await;
    let (code, _, stderr) = e.run(Some(&e.tok), &["sync", "--delete", "3f9a1c2e"]).await;
    assert_eq!(code, 0, "nothing had to be asked: {stderr}");
    for flags in [
        &["--watch", "--delete", "3f9a1c2e"][..],
        &["--watch", "--bring-back"],
        &["--bring-back", "--delete", "3f9a1c2e"],
    ] {
        let all = [&["sync"][..], flags].concat();
        let (code, _, stderr) = e.run(Some(&e.tok), &all).await;
        assert_eq!(code, 3, "{flags:?}: {stderr}");
    }
    let (_, help, _) = team(&e.state, None, &["sync", "--help"], "").await;
    assert!(help.contains("exit code 6"), "{help}");
}

#[tokio::test]
async fn keeping_mine_in_an_emptied_folder_asks_about_the_rest() {
    let e = emptied().await;
    git(&e.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    let mate = e.root.path().join("mate");
    git(&mate, &["pull", "-q", "--rebase", "origin", "main"]);
    write(&mate.join("queries/a.sql"), "theirs\n");
    git(&mate, &["commit", "-q", "-am", "mate"]);
    git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    write(&e.ws.join("queries/a.sql"), "mine\n");
    assert_eq!(e.run(Some(&e.tok), &["sync"]).await.0, 4);
    std::fs::remove_dir_all(e.ws.join("queries")).unwrap();
    let keep = ["resolve", "queries/a.sql", "--keep-mine"];
    let (code, _, stderr) = e.run(Some(&e.tok), &keep).await;
    assert_eq!(code, 6, "{stderr}");
    let asked = "error: Syncing would delete 2 files for the whole team: queries/b.sql, ";
    assert!(stderr.starts_with(asked), "{stderr}");
    offered(&stderr);
    assert_eq!(e.origin_files(), FILES);
}

#[tokio::test]
async fn watch_prints_the_question_and_stops() {
    let e = emptied().await;
    let (code, _, stderr) = e.sync_and_answer(&["--watch"], None).await;
    assert_eq!(code, 6, "{stderr}");
    assert!(stderr.contains(&format!("error: {ASKED} Run ")), "{stderr}");
    offered(&stderr);
    assert_eq!(e.origin_files(), FILES);
}

fn origin_has(bare: &Path, rel: &str, text: &str) -> bool {
    Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("--git-dir")
        .arg(bare)
        .args(["show", &format!("main:{rel}")])
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout == text.as_bytes())
}

#[tokio::test]
async fn watch_pushes_a_saved_file_and_exits_0_on_ctrl_c() {
    let e = joined().await;
    let (state, ws, bare, tok) = (e.state.clone(), e.ws.clone(), e.bare.clone(), e.tok.clone());
    let mine = TOML.replace("db.example", "watched.example");
    // Off the runtime, so the wiremock server keeps answering the child.
    let (code, out) = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("dbento"))
            .env("DBENTO_STATE_DIR", &state)
            .env("DBENTO_TEST_TOKEN_STORE", "memory")
            .env("DBENTO_TEST_TEAM_TOKEN", &tok)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DBENTO_TEST_ASSUME_TTY")
            .args([
                "team",
                "--workspace",
                ws.to_str().unwrap(),
                "sync",
                "--watch",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut out = Vec::new();
        loop {
            let line = lines
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no first sync: {out:?}"));
            let hit = line.contains("synced acme/shared");
            out.push(line);
            if hit {
                break;
            }
        }
        std::fs::write(ws.join("dbento.toml"), &mine).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !origin_has(&bare, "dbento.toml", &mine) {
            assert!(
                Instant::now() < deadline,
                "the save never reached the server: {out:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        // The push is a new end state of its own, so it prints a second synced line.
        loop {
            let line = lines
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("no line for the push: {out:?}"));
            let hit = line.contains("synced acme/shared");
            out.push(line);
            if hit {
                break;
            }
        }
        assert!(
            Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()
                .unwrap()
                .success(),
            "kill -INT failed"
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("--watch did not stop: {out:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        (status.code(), out)
    })
    .await
    .unwrap();
    assert_eq!(code, Some(0), "{out:?}");
}

#[tokio::test]
async fn watch_exits_5_when_signed_out_and_1_when_unbound() {
    let e = joined().await;
    let (code, _, stderr) = e.run(None, &["sync", "--watch"]).await;
    assert_eq!(code, 5, "{stderr}");
    assert!(stderr.contains("signed out"), "{stderr}");
    let elsewhere = e.root.path().to_str().unwrap().to_owned();
    let (code, _, stderr) = team(
        &e.state,
        Some(&e.tok),
        &["--workspace", &elsewhere, "sync", "--watch"],
        "",
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("not a team workspace"), "{stderr}");
}

/// A `dbento team sync` at a terminal whose question was answered with yes.
#[cfg(unix)]
struct Answered(std::process::Child);

#[cfg(unix)]
impl Answered {
    fn start(e: &Env) -> Answered {
        use std::io::Write as _;
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("dbento"))
            .env("DBENTO_STATE_DIR", &e.state)
            .env("DBENTO_TEST_TOKEN_STORE", "memory")
            .env("DBENTO_TEST_TEAM_TOKEN", &e.tok)
            .env("DBENTO_TEST_ASSUME_TTY", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["team", "--workspace", e.ws.to_str().unwrap(), "sync"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"y\n").unwrap();
        Answered(child)
    }

    fn press_ctrl_c(&self) {
        let kill = ["-INT", &self.0.id().to_string()];
        let sent = Command::new("kill").args(kill).status().unwrap();
        assert!(sent.success(), "kill -INT failed");
    }

    /// Its exit code, stdout and stderr, once it has ended by itself within ten seconds.
    async fn ended(mut self) -> (Option<i32>, String, String) {
        let until = Instant::now() + Duration::from_secs(10);
        while self.0.try_wait().unwrap().is_none() {
            if Instant::now() > until {
                let _ = self.0.kill();
                let out = self.0.wait_with_output().unwrap();
                panic!("it went on: {}", String::from_utf8_lossy(&out.stderr));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let out = self.0.wait_with_output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_first_ctrl_c_after_the_answer_stops_the_sync() {
    let e = emptied().await;
    let pushing = e.root.path().join("pushing");
    e.on_push(&format!(": > '{}'\nexec sleep 60\n", pushing.display()));
    let run = Answered::start(&e);
    let until = Instant::now() + Duration::from_secs(30);
    while !pushing.exists() {
        assert!(Instant::now() < until, "it never pushed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asked = hits(&e.s, "GET", "/api/v1/workspaces").await;
    run.press_ctrl_c();
    let (code, stdout, stderr) = run.ended().await;
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "");
    let said = stderr.split("[y/N] ").nth(1).expect(&stderr);
    assert_eq!(
        said,
        "stopping; press Ctrl-C again to exit now\ninterrupted\n"
    );
    assert_eq!(
        hits(&e.s, "GET", "/api/v1/workspaces").await,
        asked,
        "a stopped sync asks the server nothing more"
    );
    assert_eq!(e.origin_files(), FILES, "nothing was deleted");

    // An open conflict is listed even then.
    let copy = e.ws.join(".git/dbento-conflicts/1/mine/queries/old.sql");
    write(&copy, "mine\n");
    let hex: String = "queries/old.sql"
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    let about = format!("both_changed\n-\n{}\n", hex);
    write(&e.ws.join(".git/dbento-conflicts/1/about"), &about);
    std::fs::remove_file(&pushing).unwrap();
    let run = Answered::start(&e);
    while !pushing.exists() {
        assert!(Instant::now() < until, "it never pushed again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    run.press_ctrl_c();
    let pressed = Instant::now();
    let (code, stdout, stderr) = run.ended().await;
    assert!(pressed.elapsed() < Duration::from_secs(3), "it lingered");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.ends_with("interrupted\n"), "{stderr}");
    assert!(stdout.starts_with("conflict: queries/old.sql "), "{stdout}");
    std::fs::remove_dir_all(e.ws.join(".git/dbento-conflicts/1")).unwrap();

    // The folder is on its branch with nothing half done, and the next sync finishes the job.
    let on = git(&e.ws, &["symbolic-ref", "HEAD"]);
    assert_eq!(on.trim(), "refs/heads/main");
    e.on_push("exit 0\n");
    let (code, stdout, stderr) = e.sync_and_answer(&[], Some("y\n")).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("synced acme/shared"), "{stdout}");
    assert_eq!(e.origin_files(), [""; 0]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_second_ctrl_c_exits_while_the_sync_waits_for_the_server() {
    let e = emptied().await;
    // The try that ends in the question gets its answer, the one after the yes waits for it.
    e.s.reset().await;
    let answer = ResponseTemplate::new(200).set_body_json(json!([ws_json(
        &format!("file://{}", e.bare.display()),
        "acme",
        "shared",
        "write",
        "main"
    )]));
    let list = || Mock::given(method("GET")).and(path("/api/v1/workspaces"));
    let slow = answer.clone().set_delay(Duration::from_secs(25));
    list()
        .respond_with(answer)
        .up_to_n_times(1)
        .mount(&e.s)
        .await;
    list().respond_with(slow).mount(&e.s).await;
    let mut run = Answered::start(&e);
    let until = Instant::now() + Duration::from_secs(30);
    while hits(&e.s, "GET", "/api/v1/workspaces").await < 2 {
        assert!(Instant::now() < until, "it never asked again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    run.press_ctrl_c();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(run.0.try_wait().unwrap().is_none(), "one press waits");
    run.press_ctrl_c();
    let (code, stdout, stderr) = run.ended().await;
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "");
    assert_eq!(e.origin_files(), FILES);
}

#[tokio::test]
async fn a_conflict_outlives_unlinking_and_joining_again() {
    let e = joined().await;
    let mate = e.root.path().join("mate");
    write(&mate.join("queries/a.sql"), "theirs\n");
    git(&mate, &["add", "-A"]);
    git(&mate, &["commit", "-q", "-m", "mate"]);
    git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    write(&e.ws.join("queries/a.sql"), "mine\n");
    assert_eq!(e.run(Some(&e.tok), &["sync"]).await.0, 4);
    assert_eq!(e.run(None, &["unlink"]).await.0, 0);
    let again = ["join", &e.s.uri(), "acme/shared", e.ws.to_str().unwrap()];
    let (code, _, stderr) = team(&e.state, Some(&e.tok), &again, "").await;
    assert_eq!(code, 0, "{stderr}");
    let keep = ["resolve", "queries/a.sql", "--keep-mine"];
    let (code, _, stderr) = e.run(Some(&e.tok), &keep).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(e.origin_show("queries/a.sql"), "mine\n");
}
