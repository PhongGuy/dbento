//! `dbento team` asks about the files that a rule kept here until it went, and takes the answers.

use std::time::Duration;

use crate::cli_team_conflicts::Watching;
use crate::cli_team_folder::{Env, joined};
use crate::common::team::git;

const OWN: &str = "queries/private/own.sql";
const TWO: &str = "queries/private/two.sql";

impl Env {
    async fn sync_with(&self, args: &[&str]) -> (i32, String, String) {
        self.run(Some(&self.tok), &[&["sync"], args].concat()).await
    }

    /// What the team has below `queries/`.
    fn sent(&self) -> String {
        let args = ["ls-tree", "-r", "--name-only", "main", "queries/"];
        git(&self.bare, &args)
    }
}

/// A workspace whose rule for its private file has just gone.
async fn asking() -> Env {
    let e = joined().await;
    e.write(".gitignore", "*.db\nqueries/private/\n");
    e.write(OWN, "my own\n");
    let (code, stdout, stderr) = e.sync_with(&[]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    e.write(".gitignore", "*.db\n");
    e
}

/// The code in `said` after `--share `.
fn code_in(said: &str) -> String {
    let rest = said.split_once("--share ").expect(said).1;
    rest.chars().take(8).collect()
}

#[tokio::test]
async fn a_sync_and_the_status_ask_and_a_no_is_kept() {
    let e = asking().await;
    e.write(TWO, "two\n");
    let (code, stdout, stderr) = e.sync_with(&[]).await;
    let ws = e.ws.display();
    let share = code_in(&stdout);
    let asked = format!(
        "2 files stay on this machine for now: {OWN}, {TWO}. They were left out of the sync \
         until now. Share them with the team, or keep them here?\n  {OWN}\n  {TWO}\n\
         Run \"dbento team --workspace {ws} sync --share {share}\" to share them, or \
         \"dbento team --workspace {ws} sync --keep-here\" to keep them here.\n\
         To share only some of them, add those with \"git add\", then sync.\n"
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, format!("synced acme/shared\n{asked}"));
    let status = e.status().await;
    assert!(status.ends_with(&format!("\n{asked}")), "{status}");

    let (code, stdout, stderr) = e.sync_with(&["--keep-here"]).await;
    assert_eq!(code, 0, "{stderr}");
    let kept = "Kept here. New files in queries/private/ stay here too.\nsynced acme/shared\n";
    assert_eq!(stdout, kept);
    assert_eq!(e.sent(), "");
    let status = e.status().await;
    let code = code_in(&status);
    assert_eq!(code, share, "the same files have the same code");
    let told = format!(
        "\nkept here by you: 2 files; \"dbento team --workspace {ws} sync --share {code}\" shares \
         them\n  {OWN}\n  {TWO}\n\
         To share only some of them, add those with \"git add\", then sync.\n"
    );
    assert!(status.ends_with(&told), "{status}");
    let (code, stdout, _) = e.sync_with(&["--keep-here"]).await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "nothing waits for an answer\nsynced acme/shared\n");

    // Changing one's mind.
    let (code, stdout, stderr) = e.sync_with(&["--share", &share]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    assert_eq!(e.origin_show(OWN), "my own\n");
    assert_eq!(e.origin_show(TWO), "two\n");
    let status = e.status().await;
    assert!(!status.contains("private"), "{status}");
}

#[tokio::test]
async fn a_code_counts_only_for_the_files_it_was_shown_for() {
    let e = asking().await;
    let (_, stdout, _) = e.sync_with(&[]).await;
    let (old, one) = (code_in(&stdout), "It was left out of the sync until now.");
    assert!(stdout.contains(one), "{stdout}");
    e.write(TWO, "two\n");
    e.write("queries/new.sql", "new\n");
    let (code, stdout, stderr) = e.sync_with(&["--share", &old]).await;
    assert_eq!(code, 6, "{stdout}{stderr}");
    let changed = "error: that code fits no files that stay here now: they changed since it was \
                   shown, or the team has them\n";
    assert_eq!(stderr, changed);
    assert_eq!(e.sent(), "queries/new.sql\n", "the rest goes all the same");
    let now = code_in(&stdout);
    assert_ne!(now, old);
    let (code, stdout, stderr) = e.sync_with(&["--share", &now]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    assert_eq!(e.origin_show(TWO), "two\n");
    // Given once more, it has nothing left to share.
    let (code, stdout, stderr) = e.sync_with(&["--share", &now]).await;
    assert_eq!((code, &*stdout), (6, "synced acme/shared\n"));
    assert_eq!(stderr, changed);
}

#[tokio::test]
async fn one_file_and_a_common_folder() {
    let e = joined().await;
    e.write(".gitignore", "*.db\nqueries/\n");
    e.write("queries/own.sql", "my own\n");
    e.sync_with(&[]).await;
    e.write(".gitignore", "*.db\n");
    let (_, stdout, _) = e.sync_with(&[]).await;
    assert!(stdout.contains(" to share it, or "), "{stdout}");
    assert!(stdout.ends_with(" to keep it here.\n"), "{stdout}");
    let (code, stdout, stderr) = e.sync_with(&["--keep-here"]).await;
    assert_eq!(code, 0, "{stderr}");
    let kept = "Kept here. New files go to the team.\n";
    assert!(stdout.starts_with(kept), "{stdout}");
    let status = e.status().await;
    assert!(status.contains("kept here by you: 1 file; "), "{status}");
    assert!(status.contains(" shares it\n"), "{status}");
}

#[tokio::test]
async fn queries_kept_here_by_the_name_of_their_folder() {
    let e = joined().await;
    let (one, two) = ("queries/trade-journal/a.sql", "queries/trade-journal/b.sql");
    e.write(one, "one\n");
    e.write(two, "two\n");
    let (code, stdout, stderr) = e.sync_with(&[]).await;
    assert_eq!(code, 0, "{stderr}");
    let ws = e.ws.display();
    let share = code_in(&stdout);
    let asked = format!(
        "2 files stay on this machine for now: {one}, {two}. They were left out of the sync until \
         now. Dbento keeps queries/trade-journal/ here because its name looks like that of a \
         private file, such as a database or a key. If you rename the folder, everything in it but \
         databases and keys goes to the team, also what you kept. Share them with the team, or keep them here?\n  \
         {one}\n  {two}\n\
         Run \"dbento team --workspace {ws} sync --share {share}\" to share them, or \
         \"dbento team --workspace {ws} sync --keep-here\" to keep them here.\n\
         To share only some of them, add those with \"git add -f\", then sync.\n"
    );
    assert_eq!(stdout, format!("synced acme/shared\n{asked}"));
    let status = e.status().await;
    assert!(status.ends_with(&format!("\n{asked}")), "{status}");
    git(&e.ws, &["add", "-f", two]);
    let (code, _, stderr) = e.sync_with(&["--keep-here"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        e.sent(),
        format!("{two}\n"),
        "the advice shares just that one"
    );
    let status = e.status().await;
    assert_eq!(status.matches(one).count(), 1, "{status}");
    assert!(status.contains("kept here by you: 1 file; "), "{status}");
    let (code, stdout, stderr) = e.sync_with(&["--share", &code_in(&status)]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    assert_eq!(e.origin_show(one), "one\n");
}

#[tokio::test]
async fn the_question_about_missing_files_comes_first() {
    let e = asking().await;
    let share = code_in(&e.sync_with(&[]).await.1);
    std::fs::remove_file(e.ws.join("dbento.toml")).unwrap();
    let (code, stdout, stderr) = e.sync_with(&["--share", &share]).await;
    assert_eq!(code, 6);
    assert!(stderr.contains("dbento.toml"), "{stderr}");
    let status = e.status().await;
    for said in [stdout, stderr, status] {
        assert!(!said.contains("private"), "{said}");
    }
    assert_eq!(e.sent(), "");
    let (code, stdout, stderr) = e.sync_with(&["--bring-back"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(code_in(&stdout), share);
}

#[tokio::test]
async fn the_answers_exclude_the_others_and_the_help_tells_them() {
    let e = joined().await;
    let all: [&[&str]; 5] = [
        &["--watch"],
        &["--delete", "3f9a1c2e"],
        &["--bring-back"],
        &["--keep-here"],
        &["--share", "3f9a1c2e"],
    ];
    for (at, one) in all.iter().enumerate() {
        for other in &all[at + 1..] {
            let (code, _, stderr) = e.sync_with(&[*one, *other].concat()).await;
            assert_eq!(code, 3, "{one:?} {other:?}: {stderr}");
        }
    }
    let help = e.sync_with(&["--help"]).await.1;
    for said in [
        "--share <CODE>",
        "--keep-here",
        "the code of other files",
        "git add",
    ] {
        assert!(help.contains(said), "{said} in {help}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_tells_once_that_a_yes_is_not_sent_yet() {
    let (e, away, _) = unsent().await;
    let watching = Watching::start(&e);
    watching.until_part("to keep it here instead");
    // It tries again all the while.
    std::thread::sleep(Duration::from_secs(1));
    std::fs::rename(&away, &e.bare).unwrap();
    watching.until("synced acme/shared");
    let said = watching.stop();
    let told = said.iter().filter(|l| l.contains("not sent yet"));
    assert_eq!(told.count(), 1, "{said:?}");
    assert_eq!(e.origin_show(OWN), "my own\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_asks_whenever_the_files_are_others() {
    let e = asking().await;
    let watching = Watching::start(&e);
    let questions = |said: &[String]| said.iter().filter(|l| l.contains("for now")).count();
    let first = watching.until_part("--share");
    assert_eq!(questions(&first), 1, "{first:?}");
    // An ordinary sync is no reason to ask again, and another file is.
    e.write("queries/new.sql", "new\n");
    let quiet = watching.until_part("synced");
    assert_eq!(questions(&quiet), 0, "{quiet:?}");
    std::thread::sleep(Duration::from_secs(1));
    e.write(TWO, "two\n");
    let again = watching.until_part("--share");
    assert_eq!(questions(&again), 1, "{again:?}");
    // The answer from another terminal ends it here too.
    let (code, _, stderr) = e.sync_with(&["--keep-here"]).await;
    assert_eq!(code, 0, "{stderr}");
    let over = watching.until_part("no file waits");
    assert_eq!(questions(&over), 0, "{over:?}");
}

/// [`asking`] after a yes that the server never got: the workspace, where the server is, where it has
/// to be, and the code.
async fn unsent() -> (Env, std::path::PathBuf, String) {
    let e = asking().await;
    let share = code_in(&e.sync_with(&[]).await.1);
    let away = e.root.path().join("away.git");
    std::fs::rename(&e.bare, &away).unwrap();
    let (code, stdout, stderr) = e.sync_with(&["--share", &share]).await;
    assert_eq!(code, 1, "{stderr}");
    assert_eq!(stdout, on_its_way(&e), "after the sync");
    let status = e.status().await;
    assert!(status.ends_with(&on_its_way(&e)), "{status}");
    (e, away, share)
}

/// What is said while the file is saved but not sent.
fn on_its_way(e: &Env) -> String {
    format!(
        "{OWN} is saved for the team, but not sent yet. It goes with the next sync.\n  {OWN}\n\
         Run \"dbento team --workspace {} sync --keep-here\" to keep it here instead.\n",
        e.ws.display()
    )
}

#[tokio::test]
async fn a_yes_that_was_saved_but_not_sent_is_told_and_goes_with_the_same_command() {
    let (e, away, share) = unsent().await;
    let (code, stdout, _) = e.sync_with(&["--share", &share]).await;
    assert_eq!((code, stdout), (1, on_its_way(&e)), "still away");
    std::fs::rename(&away, &e.bare).unwrap();
    let (code, stdout, stderr) = e.sync_with(&["--share", &share]).await;
    assert_eq!((code, &*stdout), (0, "synced acme/shared\n"), "{stderr}");
    assert_eq!(stderr, "");
    assert_eq!(e.origin_show(OWN), "my own\n");
}

#[tokio::test]
async fn a_no_after_a_yes_that_was_not_sent_yet_keeps_the_file_here() {
    let (e, away, _) = unsent().await;
    std::fs::rename(&away, &e.bare).unwrap();
    let (code, stdout, stderr) = e.sync_with(&["--keep-here"]).await;
    let kept = "Kept here. New files in queries/private/ stay here too.\nsynced acme/shared\n";
    assert_eq!((code, &*stdout), (0, kept), "{stderr}");
    assert_eq!(e.sent(), "");
    let status = e.status().await;
    assert!(status.contains("kept here by you: 1 file; "), "{status}");
    assert!(!status.contains("saved for the team"), "{status}");
}

#[tokio::test]
async fn keeping_my_version_of_a_team_file_in_a_kept_folder_sends_it() {
    for both in [false, true] {
        let e = asking().await;
        e.write(TWO, "v1\n");
        e.sync_with(&[]).await;
        assert_eq!(e.sync_with(&["--keep-here"]).await.0, 0);
        git(&e.ws, &["add", TWO]);
        assert_eq!(e.sync_with(&[]).await.0, 0);
        assert_eq!(e.origin_show(TWO), "v1\n", "the set-up");
        let mate = e.root.path().join("mate");
        git(&mate, &["pull", "-q", "--rebase", "origin", "main"]);
        if both {
            std::fs::write(mate.join(TWO), "theirs\n").unwrap();
        } else {
            std::fs::remove_file(mate.join(TWO)).unwrap();
        }
        git(&mate, &["commit", "-q", "-am", "mate"]);
        git(&mate, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        e.write(TWO, "mine\n");
        assert_eq!(e.sync_with(&[]).await.0, 4, "a conflict");
        let how = if both { "--keep-both" } else { "--keep-mine" };
        let (exit, _, stderr) = e.run(Some(&e.tok), &["resolve", TWO, how]).await;
        assert_eq!(exit, 0, "{stderr}");
        let at = if both {
            "queries/private/two_mine.sql"
        } else {
            TWO
        };
        assert!(
            e.sent().contains(at),
            "{how}: {at} never left: {}",
            e.sent()
        );
        assert!(!e.sent().contains(OWN));
    }
}

#[tokio::test]
async fn a_file_made_in_a_kept_folder_before_a_yes_lands_stays_here() {
    let e = asking().await;
    e.sync_with(&["--keep-here"]).await;
    let share = code_in(&e.status().await);
    let away = e.root.path().join("away.git");
    std::fs::rename(&e.bare, &away).unwrap();
    assert_eq!(e.sync_with(&["--share", &share]).await.0, 1);
    e.write(TWO, "later\n");
    let status = e.status().await;
    assert!(status.contains("kept here by you: 1 file; "), "{status}");
    std::fs::rename(&away, &e.bare).unwrap();
    for _ in 0..2 {
        e.sync_with(&[]).await;
        assert!(!e.sent().contains(TWO), "never asked about: {}", e.sent());
    }
}

#[tokio::test]
async fn a_sync_gets_a_lost_team_ref_back_while_a_yes_waits() {
    let (e, away, _) = unsent().await;
    std::fs::rename(&away, &e.bare).unwrap();
    git(&e.ws, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let (code, _, stderr) = e.sync_with(&[]).await;
    assert_eq!(code, 0, "{stderr}");
}
