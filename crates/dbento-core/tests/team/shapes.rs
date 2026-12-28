//! What a sync saves when a workspace path is not the plain folder or file git knows.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{SAVE_MESSAGE, StatePaths, SyncError, SyncOutcome, commit_pending, sync_once};

use crate::support::{Sandbox, binding, read, write};

fn sync(sb: &Sandbox, w: &Path) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    sync_once(&binding(w), "plk_testtoken123", &paths, &sb.options())
}

#[track_caller]
fn synced(sb: &Sandbox, w: &Path) {
    let got = sync(sb, w);
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
}

/// Origin's `<mode> <path>` lines.
fn origin(sb: &Sandbox) -> Vec<String> {
    let args = ["--git-dir", "origin.git", "ls-tree", "-r", "main"];
    let tree = sb.git(sb.path(), &args);
    tree.lines()
        .map(|l| {
            let (meta, path) = l.split_once('\t').unwrap();
            format!("{} {path}", &meta[..6])
        })
        .collect()
}

/// A clone whose team has queries and snippets, each with a subfolder, and an unsaved edit.
fn team(sb: &Sandbox) -> PathBuf {
    sb.origin();
    let w = sb.clone_as("w");
    for root in ["queries", "snippets"] {
        write(&w, &format!("{root}/a.sql"), "select 1;\n");
        write(&w, &format!("{root}/sub/x.sql"), "team\n");
        write(&w, &format!("{root}/sub/deep/y.sql"), "team\n");
    }
    synced(sb, &w);
    write(&w, "dbento.toml", "name = \"edited\"\n");
    w
}

/// Asserts that a sync fails with `why` and leaves HEAD, the index and origin as they were.
#[track_caller]
fn refused(sb: &Sandbox, w: &Path, why: &str) {
    let look = || {
        let staged = sb.git(w, &["ls-files", "-s"]);
        (sb.rev(w, "HEAD"), staged, origin(sb))
    };
    let before = look();
    let got = sync(sb, w).map_err(|e| e.to_string());
    assert_eq!(got, Err(why.to_owned()), "the sync is refused");
    assert_eq!(look(), before, "{why}");
}

fn folder(path: &str) -> String {
    format!("{path} must be a readable folder and not a link; nothing was synced")
}

#[test]
fn a_file_in_place_of_a_team_folder_is_refused() {
    for at in ["queries", "queries/sub", "snippets/sub"] {
        let sb = Sandbox::new();
        let w = team(&sb);
        fs::remove_dir_all(w.join(at)).unwrap();
        write(&w, at, "not a folder\n");
        refused(&sb, &w, &folder(at));
    }
}

fn file(path: &str) -> String {
    format!("{path} must be a regular file and not a link; nothing was synced")
}

#[test]
fn a_folder_in_place_of_a_root_file_is_refused() {
    let sb = Sandbox::new();
    let w = team(&sb);
    fs::remove_file(w.join("dbento.toml")).unwrap();
    write(&w, "dbento.toml/own.sql", "own\n");
    refused(&sb, &w, &file("dbento.toml"));
}

#[test]
fn a_query_replaced_by_a_folder_of_queries_syncs_as_a_delete_and_an_add() {
    for root in ["queries", "snippets"] {
        let sb = Sandbox::new();
        let w = team(&sb);
        write(&w, "staged.txt", "by hand\n");
        sb.git(&w, &["add", "staged.txt"]);
        fs::remove_file(w.join(root).join("a.sql")).unwrap();
        write(&w, &format!("{root}/a.sql/b.sql"), "select 2;\n");
        let mut want = origin(&sb);
        want.retain(|l| *l != format!("100644 {root}/a.sql"));
        want.push(format!("100644 {root}/a.sql/b.sql"));
        want.sort();
        synced(&sb, &w);
        let mut got = origin(&sb);
        got.sort();
        assert_eq!(got, want);
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "A  staged.txt\n");
    }
}

// Git would push the repository's commit id in place of the query.
#[test]
fn a_repository_in_place_of_a_query_is_refused() {
    let sb = Sandbox::new();
    let w = team(&sb);
    let nested = w.join("queries/a.sql");
    fs::remove_file(&nested).unwrap();
    write(&nested, "z.sql", "own\n");
    sb.git(&nested, &["init", "-q"]);
    sb.git(&nested, &["add", "-A"]);
    sb.git(&nested, &["commit", "-qm", "own"]);
    refused(&sb, &w, &file("queries/a.sql"));
}

#[test]
fn an_empty_folder_in_place_of_a_query_waits_for_its_first_file() {
    let sb = Sandbox::new();
    let w = team(&sb);
    let before = origin(&sb);
    fs::remove_file(w.join("queries/a.sql")).unwrap();
    fs::create_dir(w.join("queries/a.sql")).unwrap();
    let err = sync(&sb, &w).unwrap_err();
    assert_eq!(err.to_string(), file("queries/a.sql"));
    assert_eq!(origin(&sb), before);
    write(&w, "queries/a.sql/b.sql", "select 2;\n");
    synced(&sb, &w);
    assert_eq!(
        sb.origin_show("queries/a.sql/b.sql").as_deref(),
        Some("select 2;\n")
    );
}

#[test]
fn an_ignored_queries_folder_keeps_new_files_local_and_the_rest_syncs() {
    for rule in ["queries\n", "queries/\n", "/queries/*\n"] {
        let sb = Sandbox::new();
        let w = team(&sb);
        write(&w, ".gitignore", rule);
        write(&w, "queries/own.sql", "own\n");
        write(&w, "queries/a.sql", "select 2;\n");
        synced(&sb, &w);
        assert_eq!(sb.origin_show("queries/own.sql"), None, "{rule:?}");
        let toml = sb.origin_show("dbento.toml");
        assert_eq!(toml.as_deref(), Some("name = \"edited\"\n"), "{rule:?}");
        let tracked = sb.origin_show("queries/a.sql");
        assert_eq!(tracked.as_deref(), Some("select 2;\n"), "{rule:?}");
    }
}

#[test]
fn deletes_an_older_version_left_staged_are_not_synced_once_the_folder_is_back() {
    let sb = Sandbox::new();
    let w = team(&sb);
    let before = origin(&sb);
    // As left behind by a save that failed halfway on an ignored folder.
    write(&w, ".gitignore", "queries\n");
    sb.git(&w, &["rm", "-rq", "--cached", "queries"]);
    sb.git(&w, &["add", ".gitignore", "dbento.toml"]);
    synced(&sb, &w);
    let after = origin(&sb);
    assert!(before.iter().all(|l| after.contains(l)), "{after:?}");
    let toml = sb.origin_show("dbento.toml");
    assert_eq!(toml.as_deref(), Some("name = \"edited\"\n"));
}

#[test]
fn a_nested_repository_is_left_out_of_a_save() {
    let sb = Sandbox::new();
    let w = team(&sb);
    let nested = w.join("queries/nested");
    write(&nested, "z.sql", "own\n");
    sb.git(&nested, &["init", "-q"]);
    sb.git(&nested, &["add", "-A"]);
    sb.git(&nested, &["commit", "-qm", "own"]);
    write(&w, "queries/new.sql", "new\n");
    let mut want = origin(&sb);
    want.push("100644 queries/new.sql".to_owned());
    want.sort();
    synced(&sb, &w);
    let mut got = origin(&sb);
    got.sort();
    assert_eq!(got, want);
}

#[test]
fn deleting_the_last_query_or_the_whole_folder_still_syncs() {
    for whole in [false, true] {
        let sb = Sandbox::new();
        sb.origin();
        let w = sb.clone_as("w");
        if whole {
            fs::remove_dir_all(w.join("queries")).unwrap();
        } else {
            fs::remove_file(w.join("queries/a.sql")).unwrap();
        }
        synced(&sb, &w);
        assert_eq!(origin(&sb), ["100644 dbento.toml"], "{whole}");
    }
}

#[test]
fn a_repository_without_a_commit_takes_its_first_save() {
    let sb = Sandbox::new();
    sb.git(sb.path(), &["init", "-q", "-b", "main", "w"]);
    let w = sb.path().join("w");
    let save = || commit_pending(&binding(&w), SAVE_MESSAGE, &sb.options()).unwrap();
    assert!(!save(), "nothing to save yet");
    write(&w, "queries/a.sql", "select 1;\n");
    write(&w, "notes.txt", "mine\n");
    assert!(save());
    let saved = sb.git(&w, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert_eq!(saved, "queries/a.sql\n");
}

/// Makes git hold `rel` as a link by mode, with its text as the target, here and on origin.
fn commit_as_link(sb: &Sandbox, w: &Path, rels: &[&str]) {
    for rel in rels {
        let id = sb.git(w, &["hash-object", "-w", rel]);
        let entry = format!("120000,{},{rel}", id.trim());
        sb.git(w, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    sb.git(w, &["commit", "-qm", "as links"]);
    sb.git(w, &["push", "-q", "origin", "main"]);
}

#[test]
fn an_edited_file_the_team_holds_as_a_link_becomes_a_file_and_others_stay() {
    let sb = Sandbox::new();
    sb.origin();
    let w = sb.clone_as("w");
    write(&w, "queries/l.sql", "../../x");
    write(&w, "queries/m.sql", "../../x");
    commit_as_link(&sb, &w, &["queries/l.sql", "queries/m.sql"]);
    write(&w, "queries/l.sql", "select 1;\n");
    synced(&sb, &w);
    assert_eq!(
        origin(&sb),
        [
            "100644 dbento.toml",
            "100644 queries/a.sql",
            "100644 queries/l.sql",
            "120000 queries/m.sql"
        ]
    );
    assert_eq!(read(&w, "queries/m.sql").as_deref(), Some("../../x"));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    /// Moves the folder or file at `at` out of the workspace, changes it and links to it.
    fn link_away(sb: &Sandbox, w: &Path, at: &str) {
        let away = sb.path().join("away");
        fs::rename(w.join(at), &away).unwrap();
        let file = if away.is_dir() && away.join("x.sql").exists() {
            away.join("x.sql")
        } else if away.is_dir() {
            away.join("a.sql")
        } else {
            away.clone()
        };
        fs::write(file, "PRIVATE\n").unwrap();
        symlink(&away, w.join(at)).unwrap();
    }

    #[test]
    fn a_link_in_place_of_a_team_folder_is_refused_and_nothing_private_leaves() {
        for at in ["queries", "queries/sub", "snippets/sub"] {
            for rule in ["", "queries\nsnippets\n"] {
                let sb = Sandbox::new();
                let w = team(&sb);
                write(&w, ".gitignore", rule);
                link_away(&sb, &w, at);
                refused(&sb, &w, &folder(at));
                let all = ["--git-dir", "origin.git", "grep", "-c", "PRIVATE", "main"];
                let found = std::process::Command::new("git")
                    .args(all)
                    .current_dir(sb.path())
                    .envs(sb.env())
                    .output()
                    .unwrap();
                assert_eq!(found.status.code(), Some(1), "{at}: {found:?}");
            }
        }
    }

    // Git keeps the files of a folder it cannot read, so nothing was ever deleted here; what
    // the refusal adds is that an edit inside no longer stays behind without a word.
    #[test]
    fn a_team_folder_that_cannot_be_read_is_refused() {
        for at in ["queries", "queries/sub", "snippets/sub"] {
            let sb = Sandbox::new();
            let w = team(&sb);
            let dir = w.join(at);
            let mode = |bits| fs::set_permissions(&dir, fs::Permissions::from_mode(bits)).unwrap();
            // Neither, only listing, only entering.
            for bits in [0o000, 0o444, 0o311] {
                mode(bits);
                // Root reads anything, so there is nothing to see.
                if bits == 0 && fs::read_dir(&dir).is_ok() {
                    return;
                }
                refused(&sb, &w, &folder(at));
            }
            mode(0o755);
            let before = origin(&sb);
            synced(&sb, &w);
            assert_eq!(origin(&sb), before, "nothing was deleted");
        }
    }

    #[test]
    fn a_link_in_place_of_a_team_file_is_refused() {
        for at in ["dbento.toml", ".gitignore", "queries/a.sql"] {
            let sb = Sandbox::new();
            let w = team(&sb);
            write(&w, ".gitignore", "*.db\n");
            synced(&sb, &w);
            link_away(&sb, &w, at);
            let why = format!("{at} must be a regular file and not a link; nothing was synced");
            refused(&sb, &w, &why);
        }
    }

    #[test]
    fn new_links_and_pipes_are_left_out_of_a_save() {
        let sb = Sandbox::new();
        let w = team(&sb);
        write(sb.path(), "away/own.sql", "PRIVATE\n");
        for root in ["queries", "snippets"] {
            symlink(sb.path().join("away"), w.join(root).join("linked")).unwrap();
            symlink(sb.path().join("away/own.sql"), w.join(root).join("l.sql")).unwrap();
            let pipe = w.join(root).join("pipe.sql");
            let made = std::process::Command::new("mkfifo").arg(pipe).status();
            assert!(made.unwrap().success());
        }
        let before = origin(&sb);
        synced(&sb, &w);
        assert_eq!(origin(&sb), before);
        let toml = sb.origin_show("dbento.toml");
        assert_eq!(toml.as_deref(), Some("name = \"edited\"\n"));
        assert!(w.join("queries/linked").is_symlink(), "the link stays here");
    }

    #[test]
    fn a_refusal_shows_hidden_characters_of_a_team_path() {
        let sb = Sandbox::new();
        let w = team(&sb);
        write(&w, "queries/\u{202e}lqs/a.sql", "select 1;\n");
        synced(&sb, &w);
        fs::remove_dir_all(w.join("queries/\u{202e}lqs")).unwrap();
        write(&w, "queries/\u{202e}lqs", "a file\n");
        refused(&sb, &w, &folder("queries/\\u{202e}lqs"));
    }
}
