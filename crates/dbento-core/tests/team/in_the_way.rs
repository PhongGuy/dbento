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

/// What is said when one file of mine, `own`, is in the way.
fn in_the_way(own: &str, role: Role) -> String {
    let sent = match role {
        Role::Read => "",
        _ => "; your saved changes are sent after that",
    };
    format!(
        "The team added {own}, and you already have your own {own}. Move yours out of the workspace, then \
         sync again. Nothing was overwritten{sent}."
    )
}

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
            let (mut role, mut saved) = (Role::Write, 0);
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
                "reader" => role = Role::Read,
                _ => {}
            }
            team_adds(&sb, &mate, &[theirs]);
            let origin = sb.rev(&mate, "HEAD");
            // Twice, since a refusal must not make the next sync go through.
            for _ in 0..2 {
                let got = said(sync(&sb, &w, &sb.options(), role));
                assert_eq!(read(&w, own).as_deref(), Some("PRECIOUS"), "{what}: {got}");
                assert_eq!(got, in_the_way(own, role), "{what}");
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
fn a_reader_s_query_is_an_edit_in_a_folder_of_any_name_unless_a_rule_of_theirs_hides_it() {
    let own = "queries/trade-journal/a.sql";
    let edit = |path: &str| {
        format!(
            "You changed {path}, and so did the team. You can only read here. Move yours out of the \
             workspace, then sync again."
        )
    };
    for (exclude, mine, says) in [
        (
            "*-journal\n*.db\n",
            &["queries/trades/a.sql"][..],
            edit("queries/trades/a.sql"),
        ),
        ("*-journal\n*.db\n", &[own], edit(own)),
        ("*-journal\n*.db\n", &[own, "queries/x.db"], edit(own)),
        (
            "*-journal\nqueries/trade-journal/\n",
            &[own],
            in_the_way(own, Role::Read),
        ),
        (
            "*-journal\n*.db\n",
            &["queries/x.db"],
            in_the_way("queries/x.db", Role::Read),
        ),
    ] {
        let sb = Sandbox::new();
        sb.origin();
        let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
        write(&w, ".git/info/exclude", exclude);
        for path in mine {
            write(&w, path, "mine\n");
        }
        team_adds(&sb, &mate, mine);
        for _ in 0..2 {
            let got = said(sync(&sb, &w, &sb.options(), Role::Read));
            assert_eq!(got, says, "{exclude:?}");
        }
        for path in mine {
            assert_eq!(read(&w, path).as_deref(), Some("mine\n"));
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
    let want = format!(
        "The team added files where you have your own: {names}. Move yours out of the workspace, then sync \
         again. Nothing was overwritten; your saved changes are sent after that."
    );
    assert_eq!(got, want);
    for rel in rels {
        assert_eq!(read(&w, rel).as_deref(), Some("PRECIOUS"), "{rel}");
    }
}

#[test]
fn an_edited_file_dbento_does_not_sync_stops_a_pull_only_when_the_team_changed_it() {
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
            if theirs == "README.md" {
                let Err(SyncError::NotSynced { paths }) = got else {
                    panic!("{theirs}: {got:?}")
                };
                assert_eq!(paths, ["README.md"]);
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
    fn a_landing_that_never_starts_leaves_the_folder_on_its_branch() {
        let sb = Sandbox::new();
        let w = conflicting(&sb);
        let body = "case \" $* \" in *' --no-autostash '*) echo broken >&2; exit 128;; esac\n\
                    exec \"$real\" \"$@\"";
        let got = sync(&sb, &w, &sb.wrapped(body), Role::Write);
        assert!(got.unwrap_err().to_string().ends_with("failed: broken"));
        recovers(&sb, &w);
    }

    #[test]
    fn a_landing_is_not_cancelled_and_one_that_hangs_is_undone() {
        // Hanging before git has begun, and once it is done.
        for (begun, lands) in [("", false), ("\"$real\" \"$@\"; ", true)] {
            let sb = Sandbox::new();
            let w = conflicting(&sb);
            let mark = sb.path().join("mark");
            let body = format!(
                "case \" $* \" in *' --no-autostash '*) {begun}: > '{}'; exec sleep 60;; esac\n\
                 exec \"$real\" \"$@\"",
                mark.display()
            );
            let flag = CancelFlag::new();
            let limit = Duration::from_secs(5);
            let opts = sb
                .wrapped(&body)
                .cancel(flag.clone())
                .network_timeout(limit);
            let got = std::thread::scope(|s| {
                let run = s.spawn(|| sync(&sb, &w, &opts, Role::Write));
                let until = Instant::now() + Duration::from_secs(40);
                while !mark.exists() && !run.is_finished() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                flag.cancel();
                run.join().unwrap()
            });
            if lands {
                // What the team's side replaced is told, though the push was cancelled.
                assert!(matches!(got, Ok(SyncOutcome::Conflicted(_))), "{got:?}");
                on_main(&sb, &w);
            } else {
                let said = got.unwrap_err().to_string();
                assert!(said.starts_with("git took longer than 5s"), "{said}");
                recovers(&sb, &w);
            }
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
                    case \" $* \" in *' commit-tree '*) printf PRECIOUS > x.db;; esac\nexit $rc";
        let got = said(sync(&sb, &w, &sb.wrapped(body), Role::Write));
        assert_eq!(read(&w, "x.db").as_deref(), Some("PRECIOUS"), "{got}");
        assert_eq!(got, in_the_way("x.db", Role::Write));
        fs::remove_file(w.join("x.db")).unwrap();
        recovers(&sb, &w);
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
