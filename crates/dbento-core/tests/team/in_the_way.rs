//! A sync never writes over a file of the user's own that git does not hold, and a pull that
//! does not finish leaves the folder on its branch.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    GitOptions, Landing, Over, Role, StatePaths, SyncError, SyncOutcome, sync_once, unpushed,
};

use crate::support::{Sandbox, binding, read, write};

fn sync(sb: &Sandbox, w: &Path, opts: &GitOptions, role: Role) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    sync_once(
        &binding(w).with_role(role),
        "plk_testtoken123",
        &paths,
        opts,
    )
}

/// What the user is told: the block's or the error's text.
fn said(got: Result<SyncOutcome, SyncError>) -> String {
    match got {
        Ok(SyncOutcome::ReadOnlyBlocked(block)) => block.to_string(),
        Ok(other) => format!("{other:?}"),
        Err(e) => e.to_string(),
    }
}

#[track_caller]
fn on_main(sb: &Sandbox, w: &Path) {
    let head = sb.git(w, &["symbolic-ref", "HEAD"]);
    assert_eq!(head.trim(), "refs/heads/main", "HEAD is on the branch");
    for state in ["rebase-merge", "rebase-apply", "index.lock"] {
        assert!(!w.join(".git").join(state).exists(), "{state} is left");
    }
}

/// Commits and pushes `rels` as the team, ignored or not.
fn team_adds(sb: &Sandbox, mate: &Path, rels: &[&str]) {
    for rel in rels {
        write(mate, rel, "TEAM");
        sb.git(mate, &["add", "-f", rel]);
    }
    sb.git(mate, &["commit", "-qm", "add"]);
    sb.git(mate, &["push", "-q", "origin", "main"]);
}

/// A teammate's clone and mine, with databases and `data` ignored.
fn pair(sb: &Sandbox) -> (PathBuf, PathBuf) {
    sb.origin();
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, ".gitignore", Some("*.db\n/data\n"));
    let w = sb.clone_as("w");
    (mate, w)
}

const WRITER: (&str, &str) = (
    "the team has files where you have your own: ",
    "; move or rename yours, then sync again; nothing was overwritten",
);
const READER: (&str, &str) = (
    "your own files are in the way of updates (",
    "); move or rename them",
);

#[test]
fn an_ignored_file_in_the_way_is_kept_and_named() {
    let shapes = [
        ("x.db", "x.db"),
        ("data", "data/a.sql"),
        ("data/x.db", "data"),
    ];
    for (own, theirs) in shapes {
        for route in ["fast-forward", "rebase", "conflict", "reader"] {
            let what = format!("{own} against {theirs}, {route}");
            let sb = Sandbox::new();
            let (mate, w) = pair(&sb);
            write(&w, own, "PRECIOUS");
            let (mut role, mut text, mut saved) = (Role::Write, WRITER, 0);
            match route {
                "rebase" => {
                    write(&w, "queries/mine.sql", "mine\n");
                    saved = 1;
                }
                "conflict" => {
                    sb.teammate(&mate, "queries/a.sql", Some("theirs\n"));
                    write(&w, "queries/a.sql", "mine\n");
                    saved = 1;
                }
                "reader" => (role, text) = (Role::Read, READER),
                _ => {}
            }
            team_adds(&sb, &mate, &[theirs]);
            let origin = sb.rev(&mate, "HEAD");
            // Twice, since a refusal must not make the next sync go through.
            for _ in 0..2 {
                let got = said(sync(&sb, &w, &sb.options(), role));
                assert_eq!(read(&w, own).as_deref(), Some("PRECIOUS"), "{what}: {got}");
                assert_eq!(got, format!("{}{own}{}", text.0, text.1), "{what}");
                on_main(&sb, &w);
                assert_eq!(unpushed(&binding(&w), &sb.options()).unwrap(), saved);
            }
            sb.git(&mate, &["fetch", "-q"]);
            assert_eq!(sb.rev(&mate, "origin/main"), origin, "{what}");

            fs::rename(w.join(own), sb.path().join("moved")).unwrap();
            let got = sync(&sb, &w, &sb.options(), role).unwrap();
            match route {
                "conflict" => assert!(matches!(got, SyncOutcome::Conflicted(_)), "{what}: {got:?}"),
                "reader" => assert_eq!(got, SyncOutcome::ReadOnly, "{what}"),
                _ => assert_eq!(got, SyncOutcome::Synced, "{what}"),
            }
            assert_eq!(read(&w, theirs).as_deref(), Some("TEAM"), "{what}");
            on_main(&sb, &w);
        }
    }
}

#[test]
fn many_files_in_the_way_are_counted_and_shown_safely() {
    let sb = Sandbox::new();
    let (mate, w) = pair(&sb);
    let rels = ["a.db", "b\u{202e}.db", "c.txt", "d.db", "e.db"];
    for rel in rels {
        write(&w, rel, "PRECIOUS");
    }
    team_adds(&sb, &mate, &rels);
    let got = said(sync(&sb, &w, &sb.options(), Role::Write));
    let names = "a.db, b\\u{202e}.db, c.txt and 2 more";
    assert_eq!(got, format!("{}{names}{}", WRITER.0, WRITER.1));
    for rel in rels {
        assert_eq!(read(&w, rel).as_deref(), Some("PRECIOUS"), "{rel}");
    }
}

#[test]
fn an_edited_file_dbento_does_not_sync_stops_a_pull_with_git_s_own_words() {
    // Once where the team changed that file too, once where it did not.
    for theirs in ["README.md", "queries/new.sql"] {
        for saves in [false, true] {
            let sb = Sandbox::new();
            let (mate, w) = pair(&sb);
            sb.teammate(&mate, "README.md", Some("one\n"));
            assert_eq!(said(sync(&sb, &w, &sb.options(), Role::Write)), "Synced");
            sb.teammate(&mate, theirs, Some("two\n"));
            write(&w, "README.md", "edited by hand\n");
            if saves {
                write(&w, "queries/mine.sql", "mine\n");
            }
            let got = sync(&sb, &w, &sb.options(), Role::Write);
            if saves || theirs == "README.md" {
                assert!(matches!(got, Err(SyncError::Git(_))), "{theirs}: {got:?}");
            } else {
                assert_eq!(got.unwrap(), SyncOutcome::Synced);
            }
            on_main(&sb, &w);
            assert_eq!(read(&w, "README.md").as_deref(), Some("edited by hand\n"));
            let mine = saves.then_some("mine\n");
            assert_eq!(read(&w, "queries/mine.sql").as_deref(), mine);
            let status = sb.git(&w, &["status", "--porcelain"]);
            assert_eq!(status, " M README.md\n");
        }
    }
}

#[test]
fn a_new_leftover_or_database_file_is_left_out_and_a_team_one_can_be_deleted() {
    let sb = Sandbox::new();
    sb.origin();
    let mate = sb.clone_as("mate");
    team_adds(&sb, &mate, &["queries/.dbento-export-old"]);
    let w = sb.clone_as("w");
    let names = || {
        let args = [
            "--git-dir",
            "origin.git",
            "ls-tree",
            "-r",
            "--name-only",
            "main",
        ];
        sb.git(sb.path(), &args)
    };
    // One made by the code that makes them, so the name is always the one it uses.
    let landing = Landing::begin(&w.join("queries/new.sql"), Over::Nothing, false).unwrap();
    assert!(landing.temp_path().exists());
    for rel in [
        "queries/sub/.dbento-export-abc",
        "snippets/.dbento-export-abc",
        "queries/x.duckdb.wal",
        "queries/x.db3",
    ] {
        write(&w, rel, "half");
    }
    write(&w, "queries/b.sql", "select 2;\n");
    let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap();
    assert_eq!(got, SyncOutcome::Synced);
    let old = "dbento.toml\nqueries/.dbento-export-old\nqueries/a.sql\nqueries/b.sql\n";
    assert_eq!(names(), old);

    fs::remove_file(w.join("queries/.dbento-export-old")).unwrap();
    let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap();
    assert_eq!(got, SyncOutcome::Synced);
    assert_eq!(names(), "dbento.toml\nqueries/a.sql\nqueries/b.sql\n");
}

const BASE: &str = "dbento = 1\n\n[connections.a]\nengine = \"sqlite\"\npath = \"a.db\"\n";

fn plus(name: &str) -> String {
    format!("{BASE}\n[connections.{name}]\nengine = \"sqlite\"\npath = \"{name}.db\"\n")
}

/// Origin's mode for dbento.toml, with its text checked to hold both sides' connections.
fn merged_mode(sb: &Sandbox) -> String {
    let text = sb.origin_show("dbento.toml").unwrap();
    for name in ["[connections.b]", "[connections.c]"] {
        assert!(text.contains(name), "{text}");
    }
    let args = ["--git-dir", "origin.git", "ls-tree", "main", "dbento.toml"];
    sb.git(sb.path(), &args)[..6].to_owned()
}

#[test]
fn a_merge_onto_a_workspace_file_the_team_holds_as_a_link_makes_it_a_file() {
    let sb = Sandbox::new();
    sb.origin();
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, "dbento.toml", Some(BASE));
    let w = sb.clone_as("w");
    write(&mate, "t", &plus("b"));
    let id = sb.git(&mate, &["hash-object", "-w", "t"]);
    let entry = format!("120000,{},dbento.toml", id.trim());
    sb.git(&mate, &["update-index", "--cacheinfo", &entry]);
    sb.git(&mate, &["commit", "-qm", "as link"]);
    sb.git(&mate, &["push", "-q", "origin", "main"]);
    write(&w, "dbento.toml", &plus("c"));
    let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap();
    assert_eq!(got, SyncOutcome::Synced);
    assert_eq!(merged_mode(&sb), "100644");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    use dbento_core::CancelFlag;

    /// Options whose `git` runs `body` with `$real` as the real one.
    fn wrapped(sb: &Sandbox, body: &str) -> GitOptions {
        let real = crate::support::real_git();
        let body = format!("real='{}'\n{body}", real.display());
        sb.options().env("PATH", sb.fake_git("fake", &body))
    }

    /// A clone with one save the team's new commit conflicts with.
    fn conflicting(sb: &Sandbox) -> PathBuf {
        let (mate, w) = pair(sb);
        sb.teammate(&mate, "queries/a.sql", Some("theirs\n"));
        write(&w, "queries/a.sql", "mine\n");
        w
    }

    fn recovers(sb: &Sandbox, w: &Path) {
        on_main(sb, w);
        assert_eq!(
            read(w, "queries/a.sql").as_deref(),
            Some("mine\n"),
            "my edit"
        );
        let saves = unpushed(&binding(w), &sb.options()).unwrap();
        assert_eq!(saves, 1, "the save stays local");
        let got = sync(sb, w, &sb.options(), Role::Write).unwrap();
        assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
    }

    #[test]
    fn a_rebase_that_never_starts_leaves_the_folder_on_its_branch() {
        let sb = Sandbox::new();
        let w = conflicting(&sb);
        let body = "case \" $* \" in *' --no-autostash '*) echo broken >&2; exit 128;; esac\n\
                    exec \"$real\" \"$@\"";
        let got = sync(&sb, &w, &wrapped(&sb, body), Role::Write);
        assert!(got.unwrap_err().to_string().ends_with("failed: broken"));
        recovers(&sb, &w);
    }

    #[test]
    fn a_cancelled_rebase_leaves_the_folder_on_its_branch() {
        // Before git has begun, and once it has stopped halfway with its state on disk.
        for begun in ["", "\"$real\" \"$@\"; "] {
            let sb = Sandbox::new();
            let w = conflicting(&sb);
            let mark = sb.path().join("mark");
            let body = format!(
                "case \" $* \" in *' --no-autostash '*) {begun}: > '{}'; exec sleep 60;; esac\n\
                 exec \"$real\" \"$@\"",
                mark.display()
            );
            let flag = CancelFlag::new();
            let opts = wrapped(&sb, &body)
                .cancel(flag.clone())
                .timeout(Duration::from_secs(50));
            let got = std::thread::scope(|s| {
                let run = s.spawn(|| sync(&sb, &w, &opts, Role::Write));
                let until = Instant::now() + Duration::from_secs(40);
                while !mark.exists() && !run.is_finished() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                flag.cancel();
                run.join().unwrap()
            });
            assert_eq!(got.unwrap_err().to_string(), "git was cancelled");
            recovers(&sb, &w);
        }
    }

    #[test]
    fn an_ignored_file_made_while_a_conflict_is_settled_is_kept() {
        let sb = Sandbox::new();
        let (mate, w) = pair(&sb);
        sb.teammate(&mate, "queries/a.sql", Some("theirs\n"));
        team_adds(&sb, &mate, &["x.db"]);
        write(&w, "queries/a.sql", "mine\n");
        let body = "\"$real\" \"$@\"; rc=$?\n\
                    case \" $* \" in *' rebase --abort '*) printf PRECIOUS > x.db;; esac\nexit $rc";
        let got = said(sync(&sb, &w, &wrapped(&sb, body), Role::Write));
        assert_eq!(read(&w, "x.db").as_deref(), Some("PRECIOUS"), "{got}");
        assert_eq!(got, format!("{}x.db{}", WRITER.0, WRITER.1));
        fs::remove_file(w.join("x.db")).unwrap();
        recovers(&sb, &w);
    }

    #[test]
    fn a_link_put_at_the_workspace_file_during_a_sync_is_never_written_through() {
        // After a clean rebase, and after the fallback for a conflict in another file.
        for other in [false, true] {
            let sb = Sandbox::new();
            sb.origin();
            let mate = sb.clone_as("mate");
            sb.teammate(&mate, "dbento.toml", Some(BASE));
            let w = sb.clone_as("w");
            if other {
                sb.teammate(&mate, "queries/a.sql", Some("theirs\n"));
                write(&w, "queries/a.sql", "mine\n");
            }
            // Added above and below, so git merges the lines itself.
            let above = plus("b").replace(BASE, "dbento = 1\n") + &BASE["dbento = 1\n".len()..];
            sb.teammate(&mate, "dbento.toml", Some(&above));
            write(&w, "dbento.toml", &plus("c"));
            let outside = sb.path().join("outside.toml");
            fs::write(&outside, "PRECIOUS").unwrap();
            let swapped = sb.path().join("swapped");
            // Swapped once git is done with the file: after the rebase, or the fallback's switch.
            let body = format!(
                "\"$real\" \"$@\"; rc=$?\ncase \"$rc $* \" in\n\
                 '0 '*' --no-autostash '*|'0 '*' --hard '*|'0 '*' -B '*)\n\
                 rm -f dbento.toml; ln -s '{}' dbento.toml; : > '{}';;\nesac\nexit $rc",
                outside.display(),
                swapped.display()
            );
            let got = sync(&sb, &w, &wrapped(&sb, &body), Role::Write);
            assert!(swapped.exists(), "{got:?}");
            assert_eq!(fs::read_to_string(&outside).unwrap(), "PRECIOUS", "{other}");
            match got.unwrap() {
                SyncOutcome::Conflicted(files) => assert!(other && files.len() == 1),
                got => assert!(!other && got == SyncOutcome::Synced, "{got:?}"),
            }
            assert_eq!(merged_mode(&sb), "100644");
            assert!(!w.join("dbento.toml").is_symlink());
        }
    }

    // Git writes a link the team commits as a plain file here, so this never went outside.
    #[test]
    fn a_workspace_file_the_team_makes_a_link_is_a_plain_file_here() {
        let sb = Sandbox::new();
        let (mate, w) = pair(&sb);
        let outside = sb.path().join("outside.toml");
        fs::write(&outside, "PRECIOUS").unwrap();
        fs::remove_file(mate.join("dbento.toml")).unwrap();
        symlink(&outside, mate.join("dbento.toml")).unwrap();
        sb.git(&mate, &["commit", "-qam", "link"]);
        sb.git(&mate, &["push", "-q", "origin", "main"]);
        write(&w, "dbento.toml", BASE);
        let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap();
        assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
        assert!(!w.join("dbento.toml").is_symlink());
        assert_eq!(read(&w, "dbento.toml").as_deref(), outside.to_str());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "PRECIOUS");
    }
}
