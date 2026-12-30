//! `dbento team` says which files a sync leaves on this machine.

use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::cli_team_folder::{Env, joined, joined_as};
use crate::common::team::git;

const NOTE: &str = "1 file stays on this machine: queries/new.sql. Line 2 of .gitignore, \
                    \"queries/\", hides new files like it. ";

impl Env {
    pub(crate) fn write(&self, rel: &str, text: &str) {
        let at = self.ws.join(rel);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }
}

#[tokio::test]
async fn a_sync_and_the_status_name_what_stays_here_until_the_advice_is_followed() {
    let e = joined().await;
    e.write(".gitignore", "*.db\nqueries/\n");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    e.write("queries/new.sql", "select 1;\n");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!(code, 0, "{stderr}");
    let (first, note) = stdout.split_once('\n').unwrap();
    assert_eq!(first, "synced acme/shared");
    assert!(note.starts_with(NOTE), "{note}");
    assert_eq!(note.lines().count(), 1, "{note}");
    let (code, status, _) = e.run(Some(&e.tok), &["status"]).await;
    assert_eq!(code, 0);
    assert!(status.ends_with(&format!("\n{note}")), "{status}");

    e.write(".gitignore", "*.db\n");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    // The line is gone, but nobody has said that the file it kept here goes.
    let asked = "synced acme/shared\nqueries/new.sql stays on this machine for now. ";
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with(asked), "{stdout}");
    let sent = git(
        &e.ws,
        &["ls-tree", "-r", "--name-only", "origin/main", "queries"],
    );
    assert!(!sent.contains("new.sql"), "{sent}");
    git(&e.ws, &["add", "-f", "queries/new.sql"]);
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    assert_eq!(e.origin_show("queries/new.sql"), "select 1;\n");
    let status = e.run(Some(&e.tok), &["status"]).await.1;
    assert!(
        status.lines().last().unwrap().starts_with("last sync:"),
        "{status}"
    );
}

#[tokio::test]
async fn the_status_alone_names_what_looks_like_a_choice_with_a_bound() {
    let e = joined().await;
    let rules: Vec<String> = (10..22).map(|n| format!("mine-{n}.sql\n")).collect();
    e.write(".gitignore", &rules.concat());
    for n in 10..22 {
        e.write(&format!("queries/mine-{n}.sql"), "x\n");
    }
    e.write("queries/seed.db", "rows\n");
    let (code, stdout, stderr) = e.run(Some(&e.tok), &["sync"]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    let status = e.run(Some(&e.tok), &["status"]).await.1;
    let kept: Vec<&str> = status
        .lines()
        .filter(|l| l.starts_with("kept here"))
        .collect();
    assert_eq!(kept.len(), 11, "{status}");
    assert_eq!(
        kept[0],
        "kept here by .gitignore: queries/mine-10.sql (line 1, \"mine-10.sql\")"
    );
    let end = "\nand 2 more rules like these\nkept here by Dbento: queries/seed.db, ";
    assert!(status.contains(end), "{status}");
}

#[tokio::test]
async fn a_reader_is_told_nothing() {
    let e = joined_as("read").await;
    let mate = e.root.path().join("mate");
    std::fs::write(mate.join(".gitignore"), "queries/\n").unwrap();
    git(&mate, &["add", ".gitignore"]);
    git(&mate, &["commit", "-qm", "rules"]);
    git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    e.write("queries/new.sql", "mine\n");
    for args in [["sync"], ["status"]] {
        let (code, stdout, stderr) = e.run(Some(&e.tok), &args).await;
        assert_eq!(code, 0, "{stderr}");
        assert!(!stdout.contains("new.sql"), "{stdout}");
    }
}

/// `dbento team` in the folder of `e`, with a git that fails to say which rule hides a file while
/// the file it returns is there.
fn with_failing_look(e: &Env) -> (Command, PathBuf) {
    let bin = e.root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let (stop, git) = (e.root.path().join("stop"), bin.join("git"));
    let own = std::env::var_os("PATH").unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *\" check-ignore \"*) [ -e '{}' ] && exit 3;; esac\n\
         PATH='{}' exec git \"$@\"\n",
        stop.display(),
        own.to_str().unwrap()
    );
    // A child shell writes it, so no open descriptor of ours can make its exec fail.
    let write = "printf %s \"$1\" > \"$2\" && chmod 755 \"$2\"";
    let mut sh = Command::new("sh");
    sh.args(["-c", write, "sh", &script]).arg(&git);
    assert!(sh.status().unwrap().success(), "the git was written");
    let dirs = std::iter::once(bin).chain(std::env::split_paths(&own));
    let mut command = Command::new(assert_cmd::cargo::cargo_bin("dbento"));
    command
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .env("DBENTO_STATE_DIR", &e.state)
        .env("DBENTO_TEST_TOKEN_STORE", "memory")
        .env("DBENTO_TEST_TEAM_TOKEN", &e.tok)
        .env("DBENTO_TEST_POLL_MS", "300")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["team", "--workspace", e.ws.to_str().unwrap()])
        .stdin(Stdio::null());
    (command, stop)
}

#[tokio::test]
async fn a_sync_that_cannot_tell_what_stays_here_says_so_after_its_result() {
    let e = joined().await;
    e.write(".gitignore", "*.db\nqueries/\n");
    e.write("queries/new.sql", "select 1;\n");
    let (mut command, stop) = with_failing_look(&e);
    std::fs::write(stop, "").unwrap();
    let out = tokio::task::spawn_blocking(move || command.arg("sync").output().unwrap());
    let out = out.await.unwrap();
    let (stdout, stderr) = (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    );
    assert_eq!(stdout, "synced acme/shared\n", "{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let why = "error: cannot tell which files stay on this machine: ";
    assert!(stderr.starts_with(why), "{stderr}");
    let status = e.run(Some(&e.tok), &["status"]).await.1;
    assert!(!status.contains("last sync failed"), "{status}");
}

#[tokio::test]
async fn watch_prints_the_note_once_and_when_it_is_over() {
    let e = joined().await;
    e.write(".gitignore", "*.db\nqueries/\n");
    e.write("queries/new.sql", "select 1;\n");
    let ((mut command, stop), ws) = (with_failing_look(&e), e.ws.clone());
    let out = tokio::task::spawn_blocking(move || {
        let mut child = command
            .args(["sync", "--watch"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut out: Vec<String> = Vec::new();
        let mut until = |part: &str| {
            loop {
                match lines.recv_timeout(Duration::from_secs(30)) {
                    Ok(line) => out.push(line),
                    Err(_) => return false,
                }
                if out.last().unwrap().contains(part) {
                    return true;
                }
            }
        };
        let told = until("stays on this machine");
        let text = std::fs::read_to_string(ws.join("dbento.toml")).unwrap();
        std::fs::write(ws.join("dbento.toml"), format!("{text}\n# more\n")).unwrap();
        let again = until("synced");
        // Looks go on meanwhile, and another file that the rule hides is not worth a second note.
        std::fs::write(ws.join("queries/notes.txt"), "x\n").unwrap();
        std::thread::sleep(Duration::from_secs(1));
        std::fs::write(ws.join(".gitignore"), "*.db\n").unwrap();
        let over = until("nothing left to tell");
        std::fs::write(&stop, "").unwrap();
        std::fs::write(ws.join(".gitignore"), "*.db\n*.js\n").unwrap();
        std::fs::write(ws.join("queries/new.js"), "x\n").unwrap();
        let unknown = until("cannot tell");
        std::thread::sleep(Duration::from_secs(1));
        std::fs::remove_file(&stop).unwrap();
        let known = until("queries/new.js");
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            told && again && over && unknown && known,
            "{told} {again} {over} {unknown} {known}: {out:?}"
        );
        out
    })
    .await
    .unwrap();
    // Without the line the files are asked about, once.
    let (asked, notes): (Vec<&String>, Vec<&String>) = out
        .iter()
        .filter(|line| line.contains("stay"))
        .partition(|line| line.contains("for now"));
    assert_eq!(asked.len(), 1, "{out:?}");
    assert_eq!(notes.len(), 4, "{out:?}");
    assert!(notes[0].starts_with(NOTE), "{out:?}");
    assert_eq!(
        notes[1],
        "nothing left to tell about files that stay on this machine"
    );
    let why = "error: cannot tell which files stay on this machine: ";
    assert!(notes[2].starts_with(why), "{out:?}");
}
