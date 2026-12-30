//! What a sync says when the team changed a file that is something else here, and that doing what
//! it says is enough.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{GitOptions, Role, StatePaths, SyncError, SyncOutcome, sync_once};

use crate::support::{Sandbox, binding, read, write};

const ROLES: [Role; 2] = [Role::Write, Role::Read];

fn sync(sb: &Sandbox, w: &Path, opts: &GitOptions, role: Role) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let bound = binding(w).with_role(role);
    sync_once(&bound, "plk_testtoken123", &paths, opts)
}

/// What the user is told: the block's or the error's text.
fn said(sb: &Sandbox, w: &Path, role: Role) -> String {
    match sync(sb, w, &sb.options(), role) {
        Ok(SyncOutcome::ReadOnlyBlocked(block)) => block.to_string(),
        Ok(other) => format!("{other:?}"),
        Err(e) => e.to_string(),
    }
}

/// A clone holding `rel` as `one`, once the team has made it `two` and I have a new query.
fn theirs_and(sb: &Sandbox, rel: &str) -> PathBuf {
    sb.origin();
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, rel, Some("one\n"));
    let w = sb.clone_as("w");
    sb.teammate(&mate, rel, Some("two\n"));
    write(&w, "queries/mine.sql", "mine\n");
    w
}

/// Asserts that a sync goes through, brings the team's `rel` and sends a writer's query.
#[track_caller]
fn goes_through(sb: &Sandbox, w: &Path, rel: &str, role: Role) {
    let want = match role {
        Role::Read => "ReadOnly",
        _ => "Synced",
    };
    assert_eq!(said(sb, w, role), want, "{rel}");
    assert_eq!(read(w, rel).as_deref(), Some("two\n"), "{rel}");
    let mine = (role == Role::Write).then(|| "mine\n".to_owned());
    assert_eq!(sb.origin_show("queries/mine.sql"), mine, "{rel}");
}

fn not_synced(rel: &str, role: Role) -> String {
    match role {
        Role::Read => format!(
            "You changed {rel}, and so did the team. You can only read here. Move yours \
             out of the workspace, then sync again."
        ),
        _ => format!(
            "You and the team both changed {rel}, which Dbento does not sync. Move yours out \
             of the workspace, then sync again to get the team's. Your saved queries are sent after that."
        ),
    }
}

fn held(rel: &str, role: Role) -> String {
    let start = format!("{rel} is staged or flagged in git, and the team changed it too. ");
    // A commit of a reader's own would block every later update.
    start
        + match role {
            Role::Read => "You can only read here. Undo that in git, then sync again.",
            _ => "Commit it, or undo that in git, then sync again.",
        }
}

const FLAGS: [&str; 3] = ["", "--assume-unchanged", "--skip-worktree"];

#[test]
fn moving_my_edit_of_a_file_dbento_does_not_sync_away_is_enough() {
    for role in ROLES {
        for flag in FLAGS {
            let sb = Sandbox::new();
            let w = theirs_and(&sb, "README.md");
            write(&w, "README.md", "by hand\n");
            if !flag.is_empty() {
                sb.git(&w, &["update-index", flag, "README.md"]);
            }
            for _ in 0..2 {
                assert_eq!(said(&sb, &w, role), not_synced("README.md", role), "{flag}");
                assert_eq!(read(&w, "README.md").as_deref(), Some("by hand\n"));
                assert_eq!(sb.origin_show("queries/mine.sql"), None, "{flag}");
            }
            fs::rename(w.join("README.md"), w.join("my-readme.md")).unwrap();
            goes_through(&sb, &w, "README.md", role);
            assert_eq!(read(&w, "my-readme.md").as_deref(), Some("by hand\n"));
        }
    }
}

#[test]
fn a_missing_file_dbento_does_not_sync_takes_the_team_s() {
    for role in ROLES {
        for flag in FLAGS {
            let sb = Sandbox::new();
            let w = theirs_and(&sb, "docs/x.md");
            if !flag.is_empty() {
                sb.git(&w, &["update-index", flag, "docs/x.md"]);
            }
            fs::remove_dir_all(w.join("docs")).unwrap();
            goes_through(&sb, &w, "docs/x.md", role);
        }
    }
}

#[test]
fn a_query_a_reader_deleted_takes_the_team_s_and_an_edited_one_waits() {
    let sb = Sandbox::new();
    let w = theirs_and(&sb, "queries/a.sql");
    write(&w, "queries/a.sql", "by hand\n");
    let why = not_synced("queries/a.sql", Role::Read);
    assert_eq!(said(&sb, &w, Role::Read), why);
    fs::remove_file(w.join("queries/a.sql")).unwrap();
    goes_through(&sb, &w, "queries/a.sql", Role::Read);
}

#[test]
fn a_file_staged_by_hand_is_told_as_such() {
    for role in ROLES {
        for how in ["edited", "edited back", "deleted"] {
            let sb = Sandbox::new();
            let w = theirs_and(&sb, "README.md");
            if how == "deleted" {
                sb.git(&w, &["rm", "-q", "README.md"]);
            } else {
                write(&w, "README.md", "by hand\n");
                sb.git(&w, &["add", "README.md"]);
            }
            if how == "edited back" {
                write(&w, "README.md", "one\n");
            }
            let staged = || sb.git(&w, &["diff", "--cached", "HEAD", "--", "README.md"]);
            let before = staged();
            for _ in 0..2 {
                assert_eq!(said(&sb, &w, role), held("README.md", role), "{how}");
                assert_eq!(staged(), before, "{how}");
            }
            sb.git(&w, &["reset", "-q", "--", "README.md"]);
            if how == "edited" {
                fs::rename(w.join("README.md"), w.join("mine.md")).unwrap();
            }
            goes_through(&sb, &w, "README.md", role);
        }
    }
}

#[test]
fn a_query_git_was_told_to_ignore_is_told_as_such() {
    for flag in &FLAGS[1..] {
        let sb = Sandbox::new();
        let w = theirs_and(&sb, "queries/a.sql");
        sb.git(&w, &["update-index", flag, "queries/a.sql"]);
        write(&w, "queries/a.sql", "by hand\n");
        for _ in 0..2 {
            assert_eq!(
                said(&sb, &w, Role::Write),
                held("queries/a.sql", Role::Write)
            );
            let mine = read(&w, "queries/a.sql");
            assert_eq!(mine.as_deref(), Some("by hand\n"));
        }
        // Undone in git, it is an edit like any other.
        let undo = flag.replacen("--", "--no-", 1);
        sb.git(&w, &["update-index", &undo, "queries/a.sql"]);
        let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap();
        assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
    }
}

#[test]
fn a_checkout_that_leaves_every_query_out_still_syncs() {
    let sb = Sandbox::new();
    let w = theirs_and(&sb, "docs/x.md");
    fs::remove_file(w.join("queries/mine.sql")).unwrap();
    sb.git(&w, &["sparse-checkout", "set", "docs"]);
    assert!(!w.join("queries/a.sql").exists(), "left out");
    let before = sb.origin_show("queries/a.sql");
    write(&w, "dbento.toml", "name = \"mine\"\n");
    assert_eq!(said(&sb, &w, Role::Write), "Synced");
    assert_eq!(read(&w, "docs/x.md").as_deref(), Some("two\n"));
    let toml = sb.origin_show("dbento.toml");
    assert_eq!(toml.as_deref(), Some("name = \"mine\"\n"));
    assert_eq!(sb.origin_show("queries/a.sql"), before, "not deleted");
}

#[test]
fn a_database_in_use_is_never_replaced_under_its_log() {
    for role in ROLES {
        for (state, log) in [
            ("edited", "x.db-wal"),
            ("edited", "x.db-journal"),
            ("unchanged", "x.db-wal"),
            ("moved away", "x.db-wal"),
            ("ignored", "x.db-wal"),
            ("team deletes", "x.db-wal"),
        ] {
            let what = format!("{role:?}, {state}, {log}");
            let sb = Sandbox::new();
            sb.origin();
            let mate = sb.clone_as("mate");
            if state == "ignored" {
                sb.teammate(&mate, ".gitignore", Some("*.db*\n"));
            } else {
                sb.teammate(&mate, "x.db", Some("one\n"));
            }
            let w = sb.clone_as("w");
            if state == "team deletes" {
                sb.teammate(&mate, "x.db", None);
            } else {
                write(&mate, "x.db", "two\n");
                sb.git(&mate, &["add", "-f", "x.db"]);
                sb.teammate(&mate, "other.txt", Some("x\n"));
            }
            write(&w, log, "log");
            match state {
                "moved away" => fs::remove_file(w.join("x.db")).unwrap(),
                "edited" | "ignored" => write(&w, "x.db", "my rows\n"),
                _ => {}
            }
            let before = read(&w, "x.db");
            for _ in 0..2 {
                let why = format!(
                    "The team changed x.db, and yours is in use ({log}). Close it, move both \
                     files out of the folder, then sync again."
                );
                assert_eq!(said(&sb, &w, role), why, "{what}");
                assert_eq!(read(&w, "x.db"), before, "{what}");
                assert_eq!(read(&w, log).as_deref(), Some("log"), "{what}");
            }
            for name in ["x.db", log] {
                let _ = fs::rename(w.join(name), sb.path().join(name));
            }
            let got = said(&sb, &w, role);
            assert!(["Synced", "ReadOnly"].contains(&&*got), "{what}: {got}");
            let theirs = (state != "team deletes").then(|| "two\n".to_owned());
            assert_eq!(read(&w, "x.db"), theirs, "{what}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_query_that_changes_on_every_try_is_told_and_kept() {
    let sb = Sandbox::new();
    let w = theirs_and(&sb, "queries/a.sql");
    let body = "case \" $* \" in *' --no-overwrite-ignore '*) echo $$ >> queries/a.sql;; esac\n\
                exec \"$real\" \"$@\"";
    let got = sync(&sb, &w, &sb.wrapped(body), Role::Write).unwrap_err();
    let why = "queries/a.sql changed while syncing. Sync again.";
    assert_eq!(got.to_string(), why);
    let typed = read(&w, "queries/a.sql").unwrap();
    assert!(typed.lines().count() > 2, "tried more than once: {typed}");
    let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap();
    assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
}

/// Asserts that `text` is the one for a lock and names `lock`.
#[track_caller]
fn locked(text: &str, lock: &str) {
    let (start, end) = (
        "Another program is using this folder's git data, or the last sync was interrupted. Sync \
         again in a minute. If this stays and no other program is using the folder, delete ",
        " and sync again.",
    );
    let path = text.strip_prefix(start).and_then(|t| t.strip_suffix(end));
    let path = path.unwrap_or_else(|| panic!("{lock}: {text}"));
    assert!(Path::new(path).ends_with(format!(".git/{lock}")), "{text}");
    assert!(Path::new(path).is_file(), "{text}");
}

#[test]
fn a_lock_git_left_is_named_and_the_sync_goes_on_once_it_is_deleted() {
    for role in ROLES {
        for lock in [
            "index.lock",
            "HEAD.lock",
            "packed-refs.lock",
            "refs/heads/main.lock",
            "refs/remotes/origin/main.lock",
            "refs/worktree/dbento-landing.lock",
        ] {
            let sb = Sandbox::new();
            let w = theirs_and(&sb, "queries/a.sql");
            let path = w.join(".git").join(lock);
            write(&w, &format!(".git/{lock}"), "");
            let mut told = false;
            for _ in 0..3 {
                if let Err(e) = sync(&sb, &w, &sb.options(), role) {
                    locked(&e.to_string(), lock);
                    told = true;
                }
                assert!(path.exists(), "{lock}: nobody but the user deletes it");
            }
            assert!(told, "{role:?}, {lock}: nothing was said");
            fs::remove_file(path).unwrap();
            goes_through(&sb, &w, "queries/a.sql", role);
        }
    }
}

#[cfg(unix)]
#[test]
fn a_landing_whose_git_was_killed_is_undone_once_its_lock_is_deleted() {
    for role in ROLES {
        let sb = Sandbox::new();
        let w = theirs_and(&sb, "queries/a.sql");
        let body = "[ -e ../dead ] && exit 1\ncase \" $* \" in *' --no-overwrite-ignore '*) : > \
                    ../dead; : > .git/index.lock; rm queries/a.sql; exit 1;; esac\n\
                    exec \"$real\" \"$@\"";
        sync(&sb, &w, &sb.wrapped(body), role).unwrap_err();
        for _ in 0..2 {
            locked(&said(&sb, &w, role), "index.lock");
            assert_eq!(sb.origin_show("queries/mine.sql"), None, "nothing is sent");
        }
        fs::remove_file(w.join(".git/index.lock")).unwrap();
        goes_through(&sb, &w, "queries/a.sql", role);
    }
}
