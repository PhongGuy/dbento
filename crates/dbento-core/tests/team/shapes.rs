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

/// What is said of `path`, where a folder should be, when it `is` something else.
fn folder(path: &str, is: &str) -> String {
    let files = path.split('/').next().unwrap();
    let help = if is == "cannot be read" {
        "Allow access to it, then sync again.".to_owned()
    } else {
        format!(
            "Put the original folder with your {files} back, then sync again. Do not leave it empty \
             or missing: a sync deletes a few missing {files} for the team without asking."
        )
    };
    format!("\"{path}\" {is}. {help} Nothing was synced.")
}

#[test]
fn a_file_in_place_of_a_team_folder_is_refused() {
    for at in ["queries", "queries/sub", "snippets/sub"] {
        let sb = Sandbox::new();
        let w = team(&sb);
        fs::remove_dir_all(w.join(at)).unwrap();
        write(&w, at, "not a folder\n");
        refused(&sb, &w, &folder(at, "is a file, not a folder"));
    }
}

/// What is said of `path` when a folder is where a file should be.
fn file(path: &str) -> String {
    format!("{path} is a folder. Put the file back, then sync again. Nothing was synced.")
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

/// Makes a repository of its own at `at` with one commit.
fn nest(sb: &Sandbox, at: &Path) {
    write(at, "z.sql", "own\n");
    sb.git(at, &["init", "-q"]);
    sb.git(at, &["add", "-A"]);
    sb.git(at, &["commit", "-qm", "own"]);
}

// Older versions committed such a repository as the id of its commit.
#[test]
fn a_repository_the_team_holds_follows_and_never_stops_a_save() {
    let sb = Sandbox::new();
    let w = team(&sb);
    let nested = w.join("queries/nested");
    nest(&sb, &nested);
    sb.git(&w, &["add", "-A"]);
    sb.git(&w, &["commit", "-qm", "as an older version"]);
    sb.git(&w, &["push", "-q", "origin", "main"]);
    sb.git(&nested, &["commit", "-q", "--allow-empty", "-m", "two"]);
    write(&w, "dbento.toml", "name = \"two\"\n");
    synced(&sb, &w);
    let args = [
        "--git-dir",
        "origin.git",
        "rev-parse",
        "main:queries/nested",
    ];
    let pushed = sb.git(sb.path(), &args);
    assert_eq!(pushed.trim(), sb.rev(&nested, "HEAD"));
    let toml = sb.origin_show("dbento.toml");
    assert_eq!(toml.as_deref(), Some("name = \"two\"\n"));

    // Taken out of the index by hand, it is still there and still the team's.
    sb.git(&w, &["rm", "-q", "--cached", "queries/nested"]);
    write(&w, "dbento.toml", "name = \"three\"\n");
    synced(&sb, &w);
    assert_eq!(sb.git(sb.path(), &args), pushed);
}

// Older versions pushed whatever stood at a root, and deleted the files below it.
#[test]
fn a_repository_taken_out_of_the_index_leaves_its_empty_folder_and_stops_no_save() {
    let sb = Sandbox::new();
    let w = team(&sb);
    nest(&sb, &w.join("queries/nested"));
    sb.git(&w, &["add", "queries/nested"]);
    sb.git(&w, &["commit", "-qm", "hold it"]);
    synced(&sb, &w);
    // A fresh clone has the folder, empty.
    let v = sb.clone_as("v");
    assert!(v.join("queries/nested").is_dir());
    sb.git(&v, &["rm", "-q", "--cached", "queries/nested"]);
    write(&v, "queries/more.sql", "select 2;\n");
    synced(&sb, &v);
    let more = sb.origin_show("queries/more.sql");
    assert_eq!(more.as_deref(), Some("select 2;\n"));
}

#[cfg(unix)]
#[test]
fn a_failed_save_leaves_new_files_unstaged_so_they_can_still_be_ignored() {
    // Git fails at the commit, or at staging once it has staged.
    for at in ["*' commit '*", "*' add --pathspec-from-file'*"] {
        for fresh in [false, true] {
            let sb = Sandbox::new();
            let w = team(&sb);
            if fresh {
                // No commit yet, so there is no HEAD to compare with.
                sb.git(&w, &["update-ref", "-d", "refs/heads/main"]);
            }
            write(&w, "queries/private.sql", "secret\n");
            write(&w, "queries/forced.sql", "by hand\n");
            sb.git(&w, &["add", "queries/forced.sql"]);
            let body = format!(
                "case \" $* \" in {at}) case \" $* \" in *' add '*) \"$real\" \"$@\";; esac; \
                 exit 1;; esac\nexec \"$real\" \"$@\""
            );
            let opts = sb.wrapped(&body);
            commit_pending(&binding(&w), SAVE_MESSAGE, &opts).unwrap_err();
            let staged = sb.git(&w, &["ls-files", "queries"]);
            assert!(!staged.contains("private"), "{at} {fresh}: {staged}");
            assert!(staged.contains("forced"), "{at} {fresh}: {staged}");
            write(
                &w,
                ".git/info/exclude",
                "queries/private.sql\nqueries/forced.sql\n",
            );
            assert!(commit_pending(&binding(&w), SAVE_MESSAGE, &sb.options()).unwrap());
            let held = sb.git(&w, &["ls-tree", "-r", "--name-only", "HEAD"]);
            assert!(!held.contains("private"), "{at} {fresh}: {held}");
            assert!(held.contains("queries/forced.sql"), "{at} {fresh}: {held}");
        }
    }
}

#[test]
fn a_root_folder_the_team_holds_as_a_file_or_a_link_can_be_put_back() {
    for root in ["queries", "snippets"] {
        for link in [false, true] {
            let what = format!("{root}, link {link}");
            let sb = Sandbox::new();
            let w = team(&sb);
            fs::remove_dir_all(w.join(root)).unwrap();
            write(&w, root, "../away");
            sb.git(&w, &["add", "-A"]);
            sb.git(&w, &["commit", "-qm", "damage"]);
            sb.git(&w, &["push", "-q", "origin", "main"]);
            if link {
                commit_as_link(&sb, &w, &[root]);
            }
            let held = if link { "120000" } else { "100644" };
            assert!(origin(&sb).contains(&format!("{held} {root}")), "{what}");
            fs::remove_file(w.join(root)).unwrap();
            write(&w, &format!("{root}/a.sql"), "back\n");
            synced(&sb, &w);
            let back = sb.origin_show(&format!("{root}/a.sql"));
            assert_eq!(back.as_deref(), Some("back\n"), "{what}");
        }
    }
}

#[test]
fn a_repository_in_place_of_a_link_the_team_holds_is_refused() {
    let sb = Sandbox::new();
    let w = team(&sb);
    write(&w, "queries/l.sql", "../../x");
    commit_as_link(&sb, &w, &["queries/l.sql"]);
    fs::remove_file(w.join("queries/l.sql")).unwrap();
    nest(&sb, &w.join("queries/l.sql"));
    refused(&sb, &w, &file("queries/l.sql"));
}

#[test]
fn an_ignored_query_added_by_force_syncs() {
    let sb = Sandbox::new();
    let w = team(&sb);
    write(&w, ".gitignore", "queries/own*\n");
    write(&w, "queries/own.sql", "forced\n");
    write(&w, "queries/own2.sql", "local\n");
    sb.git(&w, &["add", "-f", "queries/own.sql"]);
    synced(&sb, &w);
    let forced = sb.origin_show("queries/own.sql");
    assert_eq!(forced.as_deref(), Some("forced\n"));
    assert_eq!(sb.origin_show("queries/own2.sql"), None);
}

#[test]
fn a_query_only_announced_to_git_syncs() {
    let sb = Sandbox::new();
    let w = team(&sb);
    write(&w, "queries/n.sql", "new\n");
    sb.git(&w, &["add", "-N", "queries/n.sql"]);
    synced(&sb, &w);
    assert_eq!(sb.origin_show("queries/n.sql").as_deref(), Some("new\n"));
}

#[test]
fn an_index_an_older_version_left_half_staged_syncs_what_is_on_disk() {
    // The edits staged, then every query as deleted with a link in the folder's place.
    for linked in [false, true] {
        let sb = Sandbox::new();
        let w = team(&sb);
        write(&w, ".gitignore", "queries\n");
        write(&w, "queries/a.sql", "select 2;\n");
        if linked {
            sb.git(&w, &["rm", "-rq", "--cached", "queries"]);
            write(&w, "t", "/away");
            let id = sb.git(&w, &["hash-object", "-w", "t"]);
            fs::remove_file(w.join("t")).unwrap();
            let entry = format!("120000,{},queries", id.trim());
            sb.git(&w, &["update-index", "--add", "--cacheinfo", &entry]);
        }
        let paths: &[&str] = if linked {
            &["add", ".gitignore", "dbento.toml"]
        } else {
            &["add", ".gitignore", "dbento.toml", "queries/a.sql"]
        };
        sb.git(&w, &[paths, &["-f"]].concat());
        let mut want = origin(&sb);
        want.push("100644 .gitignore".to_owned());
        want.sort();
        synced(&sb, &w);
        let mut got = origin(&sb);
        got.sort();
        assert_eq!(got, want, "linked {linked}");
        let edited = sb.origin_show("queries/a.sql");
        assert_eq!(edited.as_deref(), Some("select 2;\n"), "linked {linked}");
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{linked}");
    }
}

#[test]
fn queries_taken_out_of_the_index_and_the_folder_are_deleted() {
    let sb = Sandbox::new();
    let w = team(&sb);
    sb.git(&w, &["rm", "-rq", "queries"]);
    let Err(SyncError::Unconfirmed { deletes, .. }) = sync(&sb, &w) else {
        panic!("nothing was asked");
    };
    let yes = sb.options().delete_for_everyone(deletes);
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let got = sync_once(&binding(&w), "plk_testtoken123", &paths, &yes);
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
    assert!(origin(&sb).iter().all(|l| !l.contains("queries")));
}

/// Stages a link and a repository by hand in `w` and asserts that a save takes neither, leaves
/// both staged and still takes a new query.
fn stays_staged(sb: &Sandbox, w: &Path) {
    write(w, "queries/new.sql", "new\n");
    nest(sb, &w.join("queries/nested"));
    let mut staged = vec!["queries/nested"];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/private/path", w.join("queries/l.sql")).unwrap();
        staged.insert(0, "queries/l.sql");
    }
    sb.git(w, &[&["add", "--"], staged.as_slice()].concat());
    let saved = commit_pending(&binding(w), SAVE_MESSAGE, &sb.options()).unwrap();
    assert!(saved, "the new query is saved");
    let tree = sb.git(w, &["ls-tree", "-r", "--name-only", "HEAD", "queries"]);
    assert!(tree.contains("queries/new.sql"), "{tree}");
    assert!(staged.iter().all(|p| !tree.contains(p)), "{tree}");
    let still = sb.git(w, &["diff", "--cached", "--name-only"]);
    assert_eq!(still.lines().collect::<Vec<_>>(), staged, "still staged");
    let again = commit_pending(&binding(w), SAVE_MESSAGE, &sb.options()).unwrap();
    assert!(!again, "nothing is left to save");
}

#[test]
fn a_link_or_repository_staged_by_hand_stays_out_of_a_save_and_staged() {
    let sb = Sandbox::new();
    stays_staged(&sb, &team(&sb));
    let sb = Sandbox::new();
    sb.git(sb.path(), &["init", "-q", "-b", "main", "w"]);
    stays_staged(&sb, &sb.path().join("w"));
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
                refused(&sb, &w, &folder(at, "is a link, not a folder"));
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
                refused(&sb, &w, &folder(at, "cannot be read"));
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
            let why = format!(
                "{at} is a link. Replace it with a copy of the file it points to, then sync \
                 again. Nothing was synced."
            );
            refused(&sb, &w, &why);
        }
    }

    #[test]
    fn a_link_in_place_of_a_repository_the_team_holds_is_left_out_of_a_save() {
        let sb = Sandbox::new();
        let w = team(&sb);
        let nested = w.join("queries/nested");
        nest(&sb, &nested);
        sb.git(&w, &["add", "-A"]);
        sb.git(&w, &["commit", "-qm", "as an older version"]);
        sb.git(&w, &["push", "-q", "origin", "main"]);
        let before = origin(&sb);
        fs::remove_dir_all(&nested).unwrap();
        symlink("/private/path", &nested).unwrap();
        write(&w, "dbento.toml", "name = \"two\"\n");
        synced(&sb, &w);
        assert_eq!(origin(&sb), before);
        let toml = sb.origin_show("dbento.toml");
        assert_eq!(toml.as_deref(), Some("name = \"two\"\n"));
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
        refused(
            &sb,
            &w,
            &folder("queries/\\u{202e}lqs", "is a file, not a folder"),
        );
    }
}
