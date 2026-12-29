//! `dbento team` says which files a sync leaves on this machine.

use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::cli_team_folder::{Env, joined, joined_as};
use crate::common::team::git;

const NOTE: &str = "1 file stays on this machine: queries/new.sql. Line 2 of .gitignore, \
                    \"queries/\", keeps new files like this from the team. ";

impl Env {
    fn write(&self, rel: &str, text: &str) {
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

#[tokio::test]
async fn watch_prints_the_note_once_and_when_it_is_over() {
    let e = joined().await;
    e.write(".gitignore", "*.db\nqueries/\n");
    e.write("queries/new.sql", "select 1;\n");
    let (state, ws, tok) = (e.state.clone(), e.ws.clone(), e.tok.clone());
    let out = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("dbento"))
            .env("DBENTO_STATE_DIR", &state)
            .env("DBENTO_TEST_TOKEN_STORE", "memory")
            .env("DBENTO_TEST_TEAM_TOKEN", &tok)
            .env("DBENTO_TEST_POLL_MS", "300")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["team", "--workspace", ws.to_str().unwrap()])
            .args(["sync", "--watch"])
            .stdin(Stdio::null())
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
        // Looks go on meanwhile.
        std::thread::sleep(Duration::from_secs(1));
        std::fs::write(ws.join(".gitignore"), "*.db\n").unwrap();
        let over = until("nothing left to tell");
        let _ = child.kill();
        let _ = child.wait();
        assert!(told && again && over, "{told} {again} {over}: {out:?}");
        out
    })
    .await
    .unwrap();
    let notes: Vec<&String> = out.iter().filter(|line| line.contains("stay")).collect();
    assert_eq!(notes.len(), 2, "{out:?}");
    assert!(notes[0].starts_with(NOTE), "{out:?}");
    assert_eq!(
        notes[1],
        "nothing left to tell about files that stay on this machine"
    );
}
