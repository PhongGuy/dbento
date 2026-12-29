use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dbento_core::{CancelFlag, GitError, SAVE_MESSAGE, SyncError, commit_pending, repo_lock};

use crate::support::{Sandbox, binding, write};

fn workspace(sb: &Sandbox) -> PathBuf {
    sb.origin();
    sb.clone_as("w")
}

fn commit(sb: &Sandbox, w: &Path) -> Result<bool, SyncError> {
    commit_pending(&binding(w), SAVE_MESSAGE, &sb.options())
}

#[test]
fn nothing_changed_commits_nothing() {
    let sb = Sandbox::new();
    assert!(!commit(&sb, &workspace(&sb)).unwrap());
}

#[test]
fn a_seed_without_queries_commits_dbento_toml() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    sb.git(&w, &["rm", "-rq", "queries"]);
    sb.git(&w, &["commit", "-qm", "drop queries"]);
    write(&w, "dbento.toml", "name = \"edited\"\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(
        sb.git(&w, &["log", "-1", "--format=%s"]).trim(),
        "Save changes"
    );
    assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
}

#[test]
fn only_the_workspace_paths_are_committed() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, "queries/new.sql", "select 2;\n");
    write(&w, "local.db", "SQLite format 3");
    write(&w, "notes.txt", "mine\n");
    write(&w, "staged.txt", "by hand\n");
    sb.git(&w, &["add", "staged.txt"]);
    assert!(commit(&sb, &w).unwrap());
    let files = sb.git(&w, &["show", "--name-only", "--format=", "HEAD"]);
    assert_eq!(files.trim(), "queries/new.sql");
    let status = sb.git(&w, &["status", "--porcelain"]);
    for line in ["A  staged.txt", "?? local.db", "?? notes.txt"] {
        assert!(status.contains(line), "{line} missing: {status}");
    }
}

#[test]
fn a_removed_queries_folder_is_committed_as_deletes() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    fs::remove_dir_all(w.join("queries")).unwrap();
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(sb.git(&w, &["ls-files", "queries"]), "");
}

#[test]
fn the_username_is_the_fallback_and_the_config_identity_wins() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    let who = |sb: &Sandbox| sb.git(&w, &["log", "-1", "--format=%an <%ae>|%cn <%ce>"]);
    write(&w, "dbento.toml", "name = \"a\"\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(
        who(&sb).trim(),
        "ada <ada@potluck.invalid>|ada <ada@potluck.invalid>"
    );
    sb.set_identity("Grace", "grace@example.com");
    write(&w, "dbento.toml", "name = \"g\"\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(
        who(&sb).trim(),
        "Grace <grace@example.com>|Grace <grace@example.com>"
    );
}

#[cfg(unix)]
#[test]
fn a_hook_planted_in_the_repo_never_runs() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    let marker = sb.path().join("hook-ran");
    let body = format!("touch '{}'\nexit 1", marker.display());
    let evil = sb.path().join("evil-hooks");
    sb.script(&w.join(".git/hooks/pre-commit"), &body);
    sb.script(&evil.join("pre-commit"), &body);
    sb.git(&w, &["config", "core.hooksPath", evil.to_str().unwrap()]);
    write(&w, "dbento.toml", "name = \"x\"\n");
    assert!(commit(&sb, &w).unwrap());
    assert!(!marker.exists(), "a planted hook ran");
}

#[test]
fn a_detached_head_or_another_branch_is_refused_before_any_write() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, "dbento.toml", "name = \"x\"\n");
    sb.git(&w, &["checkout", "-q", "--detach"]);
    let err = commit(&sb, &w).unwrap_err();
    assert!(
        matches!(err, SyncError::WrongBranch { found: None, .. }),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "workspace is not on main");
    sb.git(&w, &["switch", "-q", "-c", "other"]);
    let err = commit(&sb, &w).unwrap_err();
    assert!(
        matches!(&err, SyncError::WrongBranch { found: Some(b), .. } if b == "other"),
        "{err:?}"
    );
    assert_eq!(
        sb.git(&w, &["status", "--porcelain"]).trim(),
        "M dbento.toml"
    );
}

#[test]
fn a_second_holder_waits_then_reports_busy() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    let opts = sb.options().lock_wait(Duration::from_millis(200));
    let first = repo_lock(&w, &opts).expect("first lock");
    let begun = Instant::now();
    let err = repo_lock(&w, &opts).unwrap_err();
    assert!(begun.elapsed() >= Duration::from_millis(200));
    let SyncError::Busy { lock } = &err else {
        panic!("{err:?}")
    };
    assert!(lock.ends_with(".git/dbento-team.lock"), "{lock:?}");
    drop(first);
    let _again = repo_lock(&w, &opts).expect("free after release");
}

#[test]
fn a_cancel_ends_the_wait_for_the_lock() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    let _held = repo_lock(&w, &sb.options()).expect("first lock");
    let flag = CancelFlag::new();
    let opts = sb.options().lock_wait(Duration::from_secs(20));
    let opts = opts.cancel(flag.clone());
    std::thread::scope(|s| {
        let waits = s.spawn(|| repo_lock(&w, &opts));
        // Long enough for git to have told where the lock is, so that the wait has begun.
        std::thread::sleep(Duration::from_secs(1));
        assert!(!waits.is_finished(), "it waits");
        let begun = Instant::now();
        flag.cancel();
        let got = waits.join().unwrap();
        assert!(
            matches!(got, Err(SyncError::Git(GitError::Cancelled))),
            "{got:?}"
        );
        assert!(begun.elapsed() < Duration::from_secs(5), "it waited on");
    });
}

#[test]
fn an_empty_queries_folder_does_not_break_a_save() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    fs::remove_file(w.join("queries/a.sql")).unwrap();
    assert!(commit(&sb, &w).unwrap());
    assert!(w.join("queries").is_dir(), "the emptied folder stays");
    write(&w, "dbento.toml", "name = \"x\"\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
}

#[test]
fn a_queries_folder_removed_with_git_rm_is_committed() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    sb.git(&w, &["rm", "-rq", "queries"]);
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(
        sb.git(&w, &["ls-tree", "-r", "--name-only", "HEAD"]).trim(),
        "dbento.toml"
    );
}

#[test]
fn a_merge_in_progress_is_refused() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    let head = sb.rev(&w, "HEAD");
    fs::write(w.join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
    write(&w, "dbento.toml", "name = \"x\"\n");
    let err = commit(&sb, &w).unwrap_err();
    assert!(
        matches!(err, SyncError::WrongBranch { found: None, .. }),
        "{err:?}"
    );
    assert_eq!(
        sb.git(&w, &["status", "--porcelain"]).trim(),
        "M dbento.toml"
    );
}

fn committed(sb: &Sandbox, w: &Path) -> Vec<String> {
    let names = sb.git(w, &["show", "--name-only", "--format=", "HEAD"]);
    names.lines().map(str::to_owned).collect()
}

#[test]
fn snippets_are_committed_changed_and_deleted_like_queries() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, "snippets/rec.sql", "select 1;\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(committed(&sb, &w), ["snippets/rec.sql"]);
    write(&w, "snippets/rec.sql", "select 2;\n");
    assert!(commit(&sb, &w).unwrap());
    fs::remove_dir_all(w.join("snippets")).unwrap();
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(sb.git(&w, &["ls-files", "snippets"]), "");
    fs::create_dir(w.join("snippets")).unwrap();
    assert!(!commit(&sb, &w).unwrap(), "an empty folder is no change");
}

#[test]
fn an_ignored_snippets_folder_is_left_out_and_never_stops_a_save() {
    for rule in ["snippets/\n", "snippets\n", "/snippets/*\n"] {
        let sb = Sandbox::new();
        let w = workspace(&sb);
        write(&w, ".gitignore", rule);
        write(&w, "snippets/own.sql", "select 1;\n");
        write(&w, "dbento.toml", "name = \"edited\"\n");
        assert!(commit(&sb, &w).unwrap(), "{rule:?}");
        assert_eq!(
            committed(&sb, &w),
            [".gitignore", "dbento.toml"],
            "{rule:?}"
        );
        assert!(!commit(&sb, &w).unwrap(), "{rule:?}: nothing is left over");
    }
}

#[test]
fn tracked_files_of_an_ignored_folder_still_follow() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, "snippets/team.sql", "select 1;\n");
    assert!(commit(&sb, &w).unwrap());
    write(&w, ".gitignore", "snippets/\n");
    write(&w, "snippets/team.sql", "select 2;\n");
    write(&w, "snippets/own.sql", "select 3;\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(committed(&sb, &w), [".gitignore", "snippets/team.sql"]);
    fs::remove_file(w.join("snippets/team.sql")).unwrap();
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(sb.git(&w, &["ls-files", "snippets"]), "");
    assert!(w.join("snippets/own.sql").exists());
}

#[test]
fn a_partly_ignored_folder_commits_the_rest() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, ".gitignore", "snippets/my_*\n");
    write(&w, "snippets/my_own.sql", "select 1;\n");
    write(&w, "snippets/team.sql", "select 2;\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(committed(&sb, &w), [".gitignore", "snippets/team.sql"]);
}

#[test]
fn a_snippets_folder_removed_with_git_rm_is_committed() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, "snippets/rec.sql", "select 1;\n");
    assert!(commit(&sb, &w).unwrap());
    sb.git(&w, &["rm", "-rq", "snippets"]);
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(sb.git(&w, &["ls-tree", "-r", "HEAD", "snippets"]), "");
}

/// A workspace whose HEAD holds two snippets and whose dbento.toml has an unsaved edit.
fn with_team_snippets(sb: &Sandbox) -> PathBuf {
    let w = workspace(sb);
    write(&w, "snippets/a.sql", "select 1;\n");
    write(&w, "snippets/b.sql", "select 2;\n");
    assert!(commit(sb, &w).unwrap(), "the snippets are committed");
    write(&w, "dbento.toml", "name = \"edited\"\n");
    w
}

/// Asserts that a save is refused for the snippets folder and changes neither HEAD nor the index.
fn refused_untouched(sb: &Sandbox, w: &Path, is: &str, what: &str) {
    let staged = || sb.git(w, &["diff", "--cached", "--name-status"]);
    let before = (sb.rev(w, "HEAD"), staged());
    let err = commit(sb, w).unwrap_err();
    assert!(
        matches!(&err, SyncError::UnusableFolder { path, .. } if path == "snippets"),
        "{what}: {err}"
    );
    let said = err.to_string();
    assert!(
        said.starts_with(&format!("\"snippets\" {is}. ")),
        "{what}: {said}"
    );
    assert_eq!((sb.rev(w, "HEAD"), staged()), before, "{what}");
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_team_snippets_is_refused_and_never_read_through() {
    for rule in ["snippets\n", "snippets/\n", ""] {
        // With a private file for one team file, then for each of them.
        for names in [&["a.sql"][..], &["a.sql", "b.sql"]] {
            let sb = Sandbox::new();
            let w = with_team_snippets(&sb);
            write(&w, ".gitignore", rule);
            let away = sb.path().join("away");
            for name in names {
                write(&away, name, "private\n");
            }
            fs::remove_dir_all(w.join("snippets")).unwrap();
            std::os::unix::fs::symlink(&away, w.join("snippets")).unwrap();
            refused_untouched(
                &sb,
                &w,
                "is a link, not a folder",
                &format!("{rule:?} {names:?}"),
            );
        }
    }
}

#[test]
fn a_file_in_place_of_team_snippets_is_refused() {
    let sb = Sandbox::new();
    let w = with_team_snippets(&sb);
    fs::remove_dir_all(w.join("snippets")).unwrap();
    write(&w, "snippets", "not a folder\n");
    refused_untouched(
        &sb,
        &w,
        "is a file, not a folder",
        "known to HEAD and the index",
    );
    sb.git(&w, &["rm", "-rq", "--cached", "snippets"]);
    refused_untouched(&sb, &w, "is a file, not a folder", "known to HEAD alone");
    // Removing it is a delete like any other.
    fs::remove_file(w.join("snippets")).unwrap();
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(sb.git(&w, &["ls-tree", "-r", "HEAD", "snippets"]), "");
}

#[cfg(unix)]
#[test]
fn a_snippets_folder_that_cannot_be_read_is_not_taken_for_empty() {
    use std::os::unix::fs::PermissionsExt as _;
    let sb = Sandbox::new();
    let w = with_team_snippets(&sb);
    let dir = w.join("snippets");
    let mode = |bits| fs::set_permissions(&dir, fs::Permissions::from_mode(bits)).unwrap();
    // Neither, only listing, only entering.
    for bits in [0o000, 0o444, 0o311] {
        mode(bits);
        // Root reads anything, so there is nothing to see.
        if bits == 0 && fs::read_dir(&dir).is_ok() {
            return;
        }
        refused_untouched(&sb, &w, "cannot be read", &format!("{bits:o}"));
    }
    mode(0o755);
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(committed(&sb, &w), ["dbento.toml"], "nothing was deleted");
}

#[cfg(unix)]
#[test]
fn a_link_git_does_not_know_is_left_out_of_a_save() {
    for rule in ["snippets\n", "snippets/\n", "# none\n"] {
        let sb = Sandbox::new();
        let w = workspace(&sb);
        let away = sb.path().join("away");
        write(&away, "own.sql", "private\n");
        std::os::unix::fs::symlink(&away, w.join("snippets")).unwrap();
        write(&w, ".gitignore", rule);
        write(&w, "dbento.toml", "name = \"edited\"\n");
        assert!(commit(&sb, &w).unwrap(), "{rule:?}");
        assert_eq!(
            committed(&sb, &w),
            [".gitignore", "dbento.toml"],
            "{rule:?}"
        );
        assert!(!commit(&sb, &w).unwrap(), "{rule:?}: nothing is left over");
    }
}

#[test]
fn a_file_git_does_not_know_is_left_out_of_a_save() {
    let sb = Sandbox::new();
    let w = workspace(&sb);
    write(&w, "snippets", "not a folder\n");
    write(&w, "dbento.toml", "name = \"edited\"\n");
    assert!(commit(&sb, &w).unwrap());
    assert_eq!(committed(&sb, &w), ["dbento.toml"]);
}
