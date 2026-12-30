//! What `dbento team` says of open conflicts, a failure and an open question, and that each command
//! it prints does what it says when it is pasted.
use crate::cli_team_folder::*;
use crate::common::team::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const A: &str = "queries/a.sql";
const B: &str = "queries/top 10.sql";
/// A hook that refuses every push.
const REFUSE: &str =
    "echo 'potluck-reject secret refs%2Fheads%2Fmain dbento.toml password' >&2\nexit 1\n";

impl Env {
    /// The team's `theirs` for `rel` reaches the server; `None` deletes it.
    fn team_has(&self, rel: impl AsRef<Path>, theirs: Option<&str>) {
        let mate = self.root.path().join("mate");
        git(&mate, &["pull", "-q", "--rebase", "origin", "main"]);
        match theirs {
            Some(text) => write(&mate.join(rel), text),
            None => std::fs::remove_file(mate.join(rel)).unwrap(),
        }
        git(&mate, &["add", "-A"]);
        git(&mate, &["commit", "-q", "-m", "mate"]);
        git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    }

    async fn sync(&self) -> (i32, String, String) {
        self.run(Some(&self.tok), &["sync"]).await
    }

    pub(crate) async fn status(&self) -> String {
        let (code, stdout, stderr) = self.run(Some(&self.tok), &["status"]).await;
        assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
        stdout
    }

    /// Both sides change `rel`, and the sync takes the team's. What it printed.
    async fn clash(&self, rel: &str, mine: Option<&str>, theirs: &str) -> String {
        self.team_has(rel, Some(theirs));
        match mine {
            Some(text) => write(&self.ws.join(rel), text),
            None => std::fs::remove_file(self.ws.join(rel)).unwrap(),
        }
        let (code, stdout, stderr) = self.sync().await;
        assert_eq!(code, 4, "{stdout}{stderr}");
        stdout
    }

    /// Runs `command` in a shell in `at`, as a user who pastes it.
    async fn paste_in(&self, at: &Path, command: &str) -> (i32, String, String) {
        let program = assert_cmd::cargo::cargo_bin("dbento");
        let mut path = program.parent().unwrap().as_os_str().to_owned();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        let mut shell = Command::new("sh");
        shell
            .args(["-c", command])
            .current_dir(at)
            .env("PATH", path)
            .env("DBENTO_STATE_DIR", &self.state)
            .env("DBENTO_TEST_TOKEN_STORE", "memory")
            .env("DBENTO_TEST_TEAM_TOKEN", &self.tok)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DBENTO_TEST_ASSUME_TTY")
            .stdin(std::process::Stdio::null());
        let out = tokio::task::spawn_blocking(move || shell.output().unwrap())
            .await
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// [`Env::paste_in`] outside the workspace.
    async fn paste(&self, command: &str) -> (i32, String, String) {
        self.paste_in(self.root.path(), command).await
    }

    /// Everything in the workspace but git's loose objects, by path, time and text.
    fn everything(&self) -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
        let (mut found, mut folders) = (Vec::new(), vec![self.ws.clone()]);
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.path().ends_with(".git/objects") {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    folders.push(entry.path());
                } else {
                    let time = entry.metadata().unwrap().modified().unwrap();
                    found.push((entry.path(), time, std::fs::read(entry.path()).unwrap()));
                }
            }
        }
        found.sort();
        found
    }
}

/// What follows `label: ` in each line of `said` that begins with it.
fn after<'a>(said: &'a str, label: &str) -> Vec<&'a str> {
    let label = format!("{label}: ");
    let lines = said.lines();
    lines
        .filter_map(|l| l.trim_start().strip_prefix(&label))
        .collect()
}

/// The text of each saved version `said` names, by the path it printed.
fn versions(said: &str) -> Vec<String> {
    let copies = after(said, "your version").into_iter();
    copies
        .map(|path| std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}")))
        .collect()
}

#[tokio::test]
async fn sync_and_status_list_every_open_conflict_with_its_copy_and_commands_that_settle_it() {
    let e = joined().await;
    let first = e.clash(A, Some("mine a\n"), "theirs a\n").await;
    assert_eq!(versions(&first), ["mine a\n"]);
    // The second sync lists the first conflict as well, and so does one that meets none.
    let both = e.clash(B, Some("mine 10\n"), "theirs 10\n").await;
    assert_eq!(versions(&both), ["mine a\n", "mine 10\n"]);
    let (code, again, stderr) = e.sync().await;
    assert_eq!(code, 4, "{stderr}");
    assert!(
        again.starts_with("synced acme/shared\nconflict: "),
        "{again}"
    );
    assert_eq!(versions(&again), versions(&both));
    let status = e.status().await;
    assert_eq!(versions(&status), versions(&both));
    assert_eq!(after(&status, "keep yours"), after(&both, "keep yours"));
    for command in after(&status, "compare") {
        let (code, stdout, stderr) = e.paste(command).await;
        assert_eq!(code, 1, "the two differ: {command}: {stderr}");
        assert!(stdout.contains("+theirs"), "{stdout}");
    }

    let (code, left, stderr) = e.paste(after(&status, "keep yours")[0]).await;
    assert_eq!(code, 4, "the other one is still open: {stderr}");
    assert_eq!(versions(&left), ["mine 10\n"]);
    assert_eq!(e.origin_show(A), "mine a\n");
    let (code, left, stderr) = e.paste(after(&left, "keep both")[0]).await;
    assert_eq!(
        (code, left.as_str()),
        (0, "synced acme/shared\n"),
        "{stderr}"
    );
    assert_eq!(e.origin_show(B), "theirs 10\n");
    assert_eq!(e.origin_show("queries/top 10_mine.sql"), "mine 10\n");
    assert_eq!(e.sync().await.0, 0);
}

#[tokio::test]
async fn use_theirs_says_what_it_dropped() {
    let e = joined().await;
    let said = e.clash(A, Some("mine\n"), "theirs\n").await;
    // In the folder itself the command needs no folder.
    let inside = after(&said, "use theirs")[0].replace(
        &format!(" --workspace {}", e.ws.canonicalize().unwrap().display()),
        "",
    );
    let code = inside.split(' ').nth(5).unwrap();
    assert_eq!(code.len(), 8, "{inside}");
    assert_eq!(
        inside,
        format!("dbento team resolve {A} --copy {code} --take-theirs")
    );
    let (code, stdout, stderr) = e.paste_in(&e.ws.join("queries"), &inside).await;
    assert_eq!((code, stdout.as_str()), (0, ""), "{stderr}");
    assert_eq!(
        stderr,
        "kept queries/a.sql as it is in the folder; deleted your saved version\n"
    );
    let status = e.paste_in(&e.ws, "dbento team status").await.1;
    assert!(!status.contains("conflict"), "{status}");
}

#[tokio::test]
async fn a_file_that_changed_again_and_two_versions_are_settled_with_the_printed_codes() {
    let e = joined().await;
    e.clash(A, Some("one\n"), "theirs one\n").await;
    let said = e.clash(A, Some("two\n"), "theirs two\n").await;
    assert_eq!(versions(&said), ["two\n", "one\n"]);

    let (code, stdout, stderr) = e.run(Some(&e.tok), &["resolve", A, "--keep-mine"]).await;
    assert_eq!((code, stdout.as_str()), (1, ""), "{stderr}");
    let several = "error: You have 2 saved versions of queries/a.sql. Add --copy with one of these \
                   codes:\n";
    assert!(stderr.starts_with(several), "{stderr}");
    let paths: Vec<&str> = stderr
        .lines()
        .filter_map(|l| l.split_once("  your version: "))
        .map(|(_, path)| path)
        .collect();
    assert_eq!(std::fs::read_to_string(paths[1]).unwrap(), "one\n");
    let older = after(&stderr, "settle it")[1].to_owned();

    // What is in the folder now is not what the older conflict left there.
    let (code, _, stderr) = e.paste(&older).await;
    assert_eq!(code, 1, "{stderr}");
    let changed = "error: queries/a.sql changed after this conflict. Nothing was replaced. To put \
                   your saved version there for everyone, add --replace ";
    assert!(stderr.starts_with(changed), "{stderr}");
    assert!(
        stderr.contains(
            "To keep both, use --keep-both. To keep the file as it is, use --take-theirs."
        )
    );
    // It is not theirs any more.
    let listed = e.status().await;
    for said in [&stderr, &listed] {
        assert_eq!(after(said, "drop yours").len(), 1, "{said}");
    }
    assert!(!stderr.contains("use theirs:"), "{stderr}");
    assert_eq!(versions(&stderr), ["one\n"]);
    assert_eq!(
        std::fs::read_to_string(e.ws.join(A)).unwrap(),
        "theirs two\n"
    );
    let (code, left, stderr) = e.paste(after(&stderr, "replace it")[0]).await;
    assert_eq!(code, 4, "the newer one is still open: {stderr}");
    assert_eq!(e.origin_show(A), "one\n");
    assert_eq!(versions(&left), ["two\n"]);

    // The other two ways out of a changed file.
    for (way, left) in [("keep both", "theirs again\n"), ("drop yours", "newer\n")] {
        write(&e.ws.join(A), "newer\n");
        let (code, _, stderr) = e.run(Some(&e.tok), &["resolve", A, "--keep-mine"]).await;
        assert_eq!(code, 1, "{stderr}");
        let (code, _, stderr) = e.paste(after(&stderr, way)[0]).await;
        assert_eq!(code, 0, "{way}: {stderr}");
        assert_eq!(std::fs::read_to_string(e.ws.join(A)).unwrap(), "newer\n");
        if way == "keep both" {
            assert_eq!(e.origin_show("queries/a_mine.sql"), "two\n");
            e.clash(A, Some("three\n"), left).await;
        }
    }
    assert_eq!(e.sync().await.0, 0);
}

#[tokio::test]
async fn a_copy_a_released_version_kept_is_listed_and_settled_like_any_other() {
    use sha2::{Digest as _, Sha256};
    let e = joined().await;
    e.team_has(A, Some("theirs\n"));
    assert_eq!(e.sync().await.0, 0);
    let ws = e.ws.canonicalize().unwrap();
    let sum = Sha256::digest(ws.as_os_str().as_encoded_bytes());
    let name: String = sum[..8].iter().map(|b| format!("{b:02x}")).collect();
    let kept = e.state.join("team-conflicts").join(name).join(A);
    write(&kept, "released\n");
    let (code, said, stderr) = e.sync().await;
    assert_eq!(code, 4, "{stderr}");
    let listed = said.strip_prefix("synced acme/shared\n").unwrap();
    assert!(e.status().await.ends_with(listed), "{said}");
    assert_eq!(versions(&said), ["released\n"]);
    // Nobody knows what the team had then.
    let (code, _, stderr) = e.paste(after(&said, "keep yours")[0]).await;
    assert_eq!(code, 1, "{stderr}");
    let (code, _, stderr) = e.paste(after(&stderr, "replace it")[0]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(e.origin_show(A), "released\n");
    assert!(!kept.exists());
}

#[tokio::test]
async fn a_saved_delete_is_told_as_one() {
    let e = joined().await;
    e.team_has(A, Some("first\n"));
    assert_eq!(e.sync().await.0, 0);
    let said = e.clash(A, None, "theirs\n").await;
    assert!(said.contains("\n  you deleted it\n"), "{said}");
    for label in ["your version", "compare", "keep both"] {
        assert_eq!(after(&said, label), [""; 0], "{said}");
    }
    write(&e.ws.join(A), "newer\n");
    let (code, _, stderr) = e.paste(after(&said, "keep yours")[0]).await;
    assert_eq!(code, 1, "{stderr}");
    let asks = "To delete it for everyone, add --replace ";
    assert!(
        stderr.contains(asks) && !stderr.contains("both"),
        "{stderr}"
    );
    assert!(stderr.contains("\n  you deleted it\n"), "{stderr}");
    let (code, _, stderr) = e.paste(after(&stderr, "replace it")[0]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(e.origin_files(), [""; 0]);
}

#[tokio::test]
async fn a_command_that_was_printed_for_one_text_never_settles_another() {
    let e = joined().await;
    let said = e.clash(A, Some("first\n"), "theirs 1\n").await;
    let ways = ["keep yours", "keep both", "use theirs"];
    let old = ways.map(|way| after(&said, way)[0].to_owned());
    assert_eq!(e.paste(&old[2]).await.0, 0);
    // With nothing open there is nothing to list either.
    let (code, stdout, stderr) = e.paste(&old[2]).await;
    assert_eq!((code, stdout.as_str()), (1, ""), "{stderr}");
    assert!(stderr.contains("No conflict is open."), "{stderr}");

    e.clash(A, Some("SECOND\n"), "theirs 2\n").await;
    for command in &old {
        let (code, open, stderr) = e.paste(command).await;
        assert_eq!(code, 1, "{command}: {stderr}");
        assert!(
            stderr.contains(" of queries/a.sql is gone") && stderr.contains("Nothing was changed"),
            "{stderr}"
        );
        assert_eq!(versions(&open), ["SECOND\n"], "{open}");
    }
    assert_eq!(e.origin_show(A), "theirs 2\n");
    // Who types it without a code means the only one there is.
    let typed = ["resolve", "./queries/a.sql", "--keep-mine"];
    let (code, _, stderr) = e.run(Some(&e.tok), &typed).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(e.origin_show(A), "SECOND\n");
}

#[tokio::test]
async fn a_saved_conflict_that_cannot_be_read_is_an_error_beside_the_others() {
    let e = joined().await;
    e.clash(A, Some("mine\n"), "theirs\n").await;
    let store = e.ws.join(".git/dbento-conflicts");
    write(&store.join("1/about"), "both_changed\n-\n");
    let named = |said: &str| {
        let line = said.lines().find(|l| l.starts_with("error: "));
        let line = line.unwrap_or_else(|| panic!("{said}"));
        assert!(
            line.contains("dbento-conflicts/1 cannot be read")
                && line.contains("move that folder away"),
            "{line}"
        );
    };
    let (code, stdout, stderr) = e.sync().await;
    assert_eq!((code, stdout.as_str()), (1, "synced acme/shared\n"));
    named(&stderr);

    // A pull still keeps a new one, and that is listed beside it.
    e.team_has(B, Some("theirs 10\n"));
    write(&e.ws.join(B), "mine 10\n");
    let (code, stdout, stderr) = e.sync().await;
    assert_eq!(code, 1, "{stderr}");
    named(&stderr);
    assert_eq!(versions(&stdout), ["mine 10\n"]);
    let status = e.status().await;
    named(&status);
    assert_eq!(versions(&status), ["mine 10\n"]);
    let (code, stdout, stderr) = e.paste(after(&status, "keep yours")[0]).await;
    assert_eq!((code, stdout.as_str()), (1, "synced acme/shared\n"));
    named(&stderr);
    assert_eq!(e.origin_show(B), "mine 10\n");

    // The same goes for a store that cannot be read at all.
    std::fs::remove_dir_all(&store).unwrap();
    std::fs::write(&store, "").unwrap();
    let (code, _, stderr) = e.sync().await;
    assert_eq!(code, 1, "{stderr}");
    let unread = "error: cannot read the saved conflicts: ";
    assert!(stderr.contains(unread), "{stderr}");
    assert!(e.status().await.contains(unread));
}

#[tokio::test]
async fn a_settled_conflict_exits_as_a_sync_does_while_another_is_left() {
    let e = joined().await;
    e.clash(A, Some("mine\n"), "theirs\n").await;
    let drop = ["resolve", B, "--take-theirs"];
    let kept = "kept queries/top 10.sql as it is in the folder; deleted your saved version\n";

    // The other one is open.
    e.clash(B, Some("mine 10\n"), "theirs 10\n").await;
    let (code, left, stderr) = e.run(Some(&e.tok), &drop).await;
    assert_eq!((code, stderr.as_str()), (4, kept), "{left}");
    assert_eq!(versions(&left), ["mine\n"]);
    assert_eq!(e.sync().await.0, 4);

    // The other one cannot be read.
    e.clash(B, Some("mine 11\n"), "theirs 11\n").await;
    let about = e.ws.join(".git/dbento-conflicts/1/about");
    let whole = std::fs::read(&about).unwrap();
    write(&about, "both_changed\n-\n");
    let (code, left, stderr) = e.run(Some(&e.tok), &drop).await;
    assert_eq!((code, left.as_str()), (1, ""), "{stderr}");
    let error = stderr.strip_prefix(kept).unwrap_or_default();
    assert!(
        error.contains("dbento-conflicts/1 cannot be read"),
        "{stderr}"
    );
    assert_eq!(e.sync().await.0, 1);

    // Nothing else is left.
    std::fs::write(&about, whole).unwrap();
    let last = ["resolve", A, "--take-theirs"];
    let (code, left, stderr) = e.run(Some(&e.tok), &last).await;
    assert_eq!((code, left.as_str()), (0, ""), "{stderr}");
}

#[tokio::test]
async fn commands_for_a_folder_no_shell_takes_as_printed_say_where_to_run_them() {
    let mut e = joined().await;
    e.ws = e.root.path().join("shop+db (work)");
    let args = ["join", &e.s.uri(), "acme/shared", e.ws.to_str().unwrap()];
    let (code, _, stderr) = team(&e.state, Some(&e.tok), &args, "").await;
    assert_eq!(code, 0, "{stderr}");
    let said = e.clash(A, Some("mine\n"), "theirs\n").await;
    let hint = format!("in this folder: {}", e.ws.canonicalize().unwrap().display());
    assert_eq!(said.matches(&hint).count(), 1, "{said}");
    write(&e.ws.join(A), "newer\n");
    let command = after(&said, "keep yours")[0];
    let (code, _, stderr) = e.paste_in(&e.ws, command).await;
    assert_eq!(code, 1, "{stderr}");
    assert!(
        !stderr.contains(&hint),
        "who is there needs no hint: {stderr}"
    );
    let typed = ["resolve", A, "--keep-mine"];
    let (_, _, stderr) = e.run(Some(&e.tok), &typed).await;
    assert_eq!(stderr.matches(&hint).count(), 1, "{stderr}");
    let (code, _, stderr) = e.paste_in(&e.ws, after(&stderr, "drop yours")[0]).await;
    assert_eq!(code, 0, "{stderr}");

    std::fs::remove_file(e.ws.join("dbento.toml")).unwrap();
    let (code, _, stderr) = e.sync().await;
    assert_eq!(code, 6, "{stderr}");
    assert!(stderr.contains(&hint), "{stderr}");
    assert!(e.status().await.contains(&hint));
}

#[tokio::test]
async fn status_shows_no_failure_from_before_the_last_good_sync() {
    let e = joined().await;
    assert_eq!(e.sync().await.0, 0);
    let file = e.state.join("team.json");
    let stored = std::fs::read(&file).unwrap();
    let mut stored: serde_json::Value = serde_json::from_slice(&stored).unwrap();
    for (at, shown) in [(1, false), (u64::from(u32::MAX), true)] {
        for binding in stored["bindings"].as_object_mut().unwrap().values_mut() {
            binding["failed"] = serde_json::json!({"at": at, "text": "boom"});
        }
        std::fs::write(&file, stored.to_string()).unwrap();
        let said = e.status().await;
        assert_eq!(said.contains("boom"), shown, "{said}");
    }
}

#[tokio::test]
async fn the_help_of_sync_and_resolve_names_every_exit_code() {
    let e = joined().await;
    for (command, well) in [("sync", "in sync"), ("resolve", "settled")] {
        let (code, help, _) = e.run(None, &[command, "--help"]).await;
        assert_eq!(code, 0);
        let codes = help.split("Exit codes:").nth(1).unwrap_or_default();
        for (code, means) in [
            ("0", well),
            ("1", "failed"),
            ("2", "refused"),
            ("3", "command line"),
            ("4", "conflict"),
            ("5", "signed out"),
            ("6", "missing"),
        ] {
            let line = codes.lines().find(|l| l.trim().starts_with(code));
            assert!(line.is_some_and(|l| l.contains(means)), "{code}: {help}");
        }
    }
}

// Only Linux file systems take such a name.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_name_no_shell_takes_as_printed_is_settled_by_its_code() {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = Path::new(std::ffi::OsStr::from_bytes(b"queries/caf\xe9.sql")).to_owned();
    for name in [bytes, PathBuf::from("queries/$(touch pwned).sql")] {
        let e = joined().await;
        e.team_has(&name, Some("theirs\n"));
        write(&e.ws.join(&name), "mine\n");
        let (code, said, stderr) = e.sync().await;
        assert_eq!(code, 4, "{stderr}");
        let place = after(&said, "your version")[0];
        match place.strip_prefix("in ") {
            Some(folder) => assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1),
            None => assert_eq!(versions(&said), ["mine\n"]),
        }
        write(&e.ws.join(&name), "newer\n");
        let command = after(&said, "keep yours")[0];
        assert!(command.contains(" resolve --copy "), "{command}");
        let (code, _, stderr) = e.paste(command).await;
        assert_eq!(code, 1, "{stderr}");
        let (code, _, stderr) = e.paste(after(&stderr, "replace it")[0]).await;
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(std::fs::read(e.ws.join(&name)).unwrap(), b"mine\n");
        assert_eq!(e.sync().await.0, 0);
        assert!(!e.root.path().join("pwned").exists());
    }
}

#[tokio::test]
async fn an_error_keeps_its_exit_code_and_the_conflicts_are_listed_all_the_same() {
    let e = joined().await;
    e.clash(A, Some("mine\n"), "theirs\n").await;
    let listed = |stdout: &str| assert_eq!(versions(stdout), ["mine\n"], "{stdout}");
    let (code, stdout, _) = e.run(None, &["sync"]).await;
    assert_eq!(code, 5);
    listed(&stdout);

    e.on_push(REFUSE);
    write(&e.ws.join("queries/new.sql"), "new\n");
    let (code, stdout, stderr) = e.sync().await;
    assert_eq!(code, 2, "{stderr}");
    assert!(stdout.starts_with("refused: "), "{stdout}");
    listed(&stdout);

    let toml = std::fs::read(e.ws.join("dbento.toml")).unwrap();
    std::fs::remove_file(e.ws.join("dbento.toml")).unwrap();
    let (code, stdout, stderr) = e.sync().await;
    assert_eq!(code, 6, "{stderr}");
    listed(&stdout);
    std::fs::write(e.ws.join("dbento.toml"), toml).unwrap();

    git(&e.ws, &["checkout", "-q", "-b", "other"]);
    let (code, stdout, stderr) = e.sync().await;
    assert_eq!(code, 1, "{stderr}");
    listed(&stdout);
}

#[tokio::test]
async fn status_shows_a_conflict_a_question_and_a_failure_each_alone_and_together() {
    let e = joined().await;
    e.team_has(A, Some("theirs\n"));
    e.team_has(B, Some("theirs\n"));
    assert_eq!(e.sync().await.0, 0);
    let clean = e.status().await;
    assert_eq!(clean.lines().count(), 7, "{clean}");

    // The question, with both commands that answer it.
    std::fs::remove_dir_all(e.ws.join("queries")).unwrap();
    let asked = e.status().await;
    assert!(
        asked.contains(
            "As of the last sync with the server: Syncing would delete 2 files for the whole team"
        ),
        "{asked}"
    );
    let answers = |said: &str| -> Vec<String> {
        let commands = said.split('"').skip(1).step_by(2);
        commands.map(str::to_owned).collect()
    };
    let [_, back] = &answers(&asked)[..] else {
        panic!("{asked}")
    };
    let (code, stdout, stderr) = e.paste(back).await;
    assert_eq!(
        (code, stdout.as_str()),
        (0, "brought back 2 files\nsynced acme/shared\n"),
        "{stderr}"
    );
    assert_eq!(e.status().await.lines().count(), 7);

    // A failure, with its age.
    e.on_push(REFUSE);
    write(&e.ws.join("queries/new.sql"), "new\n");
    assert_eq!(e.sync().await.0, 2);
    let failure = |said: &str| {
        let line = said
            .lines()
            .find(|l| l.starts_with("failed "))
            .unwrap_or_default();
        let (age, why) = line.split_once("s ago: ").unwrap_or_default();
        let age = age
            .strip_prefix("failed ")
            .and_then(|age| age.parse::<u64>().ok());
        assert!(age.is_some_and(|age| age < 60), "{said}");
        assert!(
            why.starts_with("the server refused the push: dbento.toml"),
            "{why}"
        );
    };
    let failed = e.status().await;
    failure(&failed);
    assert_eq!(failed.lines().count(), 8, "{failed}");

    // All three, whoever is signed in and with the server gone.
    e.on_push("exit 0\n");
    e.team_has(A, Some("theirs again\n"));
    e.on_push(REFUSE);
    write(&e.ws.join(A), "mine\n");
    assert_eq!(e.sync().await.0, 2);
    std::fs::remove_dir_all(e.ws.join("queries")).unwrap();
    e.s.reset().await;
    let away = e.root.path().join("away.git");
    std::fs::rename(&e.bare, &away).unwrap();
    let before = e.everything();
    let team_file = std::fs::read(e.state.join("team.json")).unwrap();
    let all = e.status().await;
    let (code, signed_out, stderr) = e.run(None, &["status"]).await;
    assert_eq!(code, 0, "{stderr}");
    for said in [&all, &signed_out] {
        failure(said);
        assert_eq!(versions(said), ["mine\n"]);
        assert_eq!(answers(said).len(), 2, "{said}");
    }
    assert!(e.everything() == before, "status wrote to the folder");
    assert_eq!(std::fs::read(e.state.join("team.json")).unwrap(), team_file);
    assert!(
        e.s.received_requests().await.unwrap().is_empty(),
        "it asked the server"
    );

    // The answer of the question that was shown then is still the one that counts.
    std::fs::rename(&away, &e.bare).unwrap();
    e.s.reset().await;
    list(&e.s, &e.bare, "write").await;
    e.on_push("exit 0\n");
    let (code, _, stderr) = e.paste(&answers(&all)[0]).await;
    assert_eq!(code, 4, "the conflict is still open: {stderr}");
    assert_eq!(e.origin_files(), [""; 0]);
    let left = e.status().await;
    assert!(
        !left.contains("failed ") && !left.contains("As of"),
        "{left}"
    );
}

#[tokio::test]
async fn status_neither_waits_for_another_sync_nor_guesses_what_it_does() {
    let e = joined().await;
    e.clash(A, Some("mine\n"), "theirs\n").await;
    let pushing = e.root.path().join("pushing");
    let go = e.root.path().join("go");
    e.on_push(&format!(
        ": > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.1; done\nexit 0\n",
        pushing.display(),
        go.display()
    ));
    write(&e.ws.join("queries/new.sql"), "new\n");
    let running = e.sync();
    let look = async {
        let until = Instant::now() + Duration::from_secs(30);
        while !pushing.exists() {
            assert!(Instant::now() < until, "it never pushed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started = Instant::now();
        let said = e.status().await;
        assert!(started.elapsed() < Duration::from_secs(8), "it waited");
        assert_eq!(versions(&said), ["mine\n"]);
        assert_eq!(
            said.lines()
                .filter(|l| l.contains("sync is running"))
                .count(),
            0
        );
        std::fs::write(&go, "").unwrap();
    };
    let ((code, ..), ()) = tokio::join!(running, look);
    assert_eq!(code, 4);

    // Halfway through a landing the folder says nothing about missing files.
    let head = git(&e.ws, &["rev-parse", "HEAD"]);
    let tree = git(&e.ws, &["rev-parse", "HEAD^{tree}"]);
    let other = git(&e.ws, &["commit-tree", tree.trim(), "-m", "other"]);
    let ends = ["-p", head.trim(), "-p", other.trim(), "-m", "x"];
    let id = git(&e.ws, &[&["commit-tree", tree.trim()][..], &ends].concat());
    git(
        &e.ws,
        &["update-ref", "refs/worktree/dbento-landing", id.trim()],
    );
    let said = e.status().await;
    assert!(
        said.contains("a sync is running or was interrupted; run dbento team "),
        "{said}"
    );
}

#[tokio::test]
async fn a_reader_is_asked_nothing_and_told_why_the_folder_stands_still() {
    let e = joined_as("read").await;
    e.team_has(A, Some("first\n"));
    assert_eq!(e.sync().await.0, 0);
    write(&e.ws.join(A), "mine\n");
    e.team_has(A, Some("second\n"));
    assert_eq!(e.sync().await.0, 0);
    std::fs::remove_file(e.ws.join("dbento.toml")).unwrap();
    let said = e.status().await;
    assert!(!said.contains("As of the last sync"), "{said}");
    assert!(
        said.contains("s ago: You changed queries/a.sql, and so did the team."),
        "{said}"
    );
}

#[tokio::test]
async fn the_ways_to_settle_exclude_each_other() {
    let e = joined().await;
    for flags in [
        &[A][..],
        &["--keep-mine"],
        &[A, "--keep-mine", "--keep-both"],
        &[A, "--keep-both", "--take-theirs"],
        &[A, "--take-theirs", "--replace", "1a2b3c4d"],
    ] {
        let all = [&["resolve"][..], flags].concat();
        let (code, _, stderr) = e.run(Some(&e.tok), &all).await;
        assert_eq!(code, 3, "{flags:?}: {stderr}");
    }
    let unknown = ["resolve", "--copy", "1a2b3c4d", "--keep-both"];
    let (code, _, stderr) = e.run(Some(&e.tok), &unknown).await;
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("the saved version 1a2b3c4d is gone"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_lists_the_conflicts_once_and_says_when_they_are_settled() {
    let e = joined().await;
    e.clash(A, Some("mine\n"), "theirs\n").await;
    let watching = Watching::start(&e);
    watching.until("synced acme/shared");
    for name in ["one", "two"] {
        write(&e.ws.join(format!("queries/{name}.sql")), "new\n");
        watching.until("synced acme/shared");
    }
    let keep = ["resolve", A, "--take-theirs"];
    assert_eq!(e.run(Some(&e.tok), &keep).await.0, 0);
    // Nothing else changes, in the folder or on the server.
    watching.until("all conflicts settled");
    let said = watching.stop().join("\n");
    assert_eq!(said.matches("conflict: ").count(), 1, "{said}");
    assert_eq!(said.matches("settled").count(), 1, "{said}");
}

/// A running `dbento team sync --watch`.
pub(crate) struct Watching {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
    seen: std::cell::RefCell<Vec<String>>,
}

impl Watching {
    pub(crate) fn start(e: &Env) -> Watching {
        use std::io::BufRead as _;
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("dbento"))
            .env("DBENTO_STATE_DIR", &e.state)
            .env("DBENTO_TEST_TOKEN_STORE", "memory")
            .env("DBENTO_TEST_TEAM_TOKEN", &e.tok)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("DBENTO_TEST_POLL_MS", "500")
            .args(["team", "--workspace", e.ws.to_str().unwrap(), "sync"])
            .arg("--watch")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Watching {
            child,
            lines,
            seen: std::cell::RefCell::default(),
        }
    }

    /// Reads on to the next line `want`.
    pub(crate) fn until(&self, want: &str) {
        self.read_to(want, |line| line == want);
    }

    /// Reads on to the next line with `part` in it, and returns every line up to that.
    pub(crate) fn until_part(&self, part: &str) -> Vec<String> {
        self.read_to(part, |line| line.contains(part))
    }

    fn read_to(&self, want: &str, is_it: impl Fn(&str) -> bool) -> Vec<String> {
        let mut seen = self.seen.borrow_mut();
        let from = seen.len();
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(30));
            let line = line.unwrap_or_else(|_| panic!("no {want}: {seen:?}"));
            seen.push(line);
            if seen.last().is_some_and(|line| is_it(line)) {
                return seen[from..].to_vec();
            }
        }
    }

    /// Ends it with Ctrl-C; every line it printed.
    pub(crate) fn stop(mut self) -> Vec<String> {
        let kill = ["-INT", &self.child.id().to_string()];
        assert!(
            Command::new("kill").args(kill).status().unwrap().success(),
            "kill"
        );
        self.child.wait().unwrap();
        let mut seen = self.seen.take();
        seen.extend(self.lines.iter());
        seen
    }
}

/// A test that fails must not leave the command running.
impl Drop for Watching {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
