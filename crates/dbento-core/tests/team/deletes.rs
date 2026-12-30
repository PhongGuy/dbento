//! A sync that would delete many of the team's files, or its workspace file, asks first, however
//! they went missing.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    BindingRecord, BroughtBack, FolderSyncError, GitOptions, Role, StatePaths, SyncError,
    SyncOutcome, TeamDeletes, TeamFile, sync_once, team_bring_back, team_question,
};

use crate::support::{Sandbox, binding, read, write};

pub(crate) const TOML: &str = "dbento.toml";
pub(crate) const A: &str = "queries/a.sql";
pub(crate) const B: &str = "queries/b.sql";
pub(crate) const C: &str = "queries/c.sql";
pub(crate) const D: &str = "queries/d.sql";
pub(crate) const E: &str = "queries/e.sql";
pub(crate) const FIVE: [&str; 5] = [A, B, C, D, E];

fn sync_as(
    sb: &Sandbox,
    w: &Path,
    role: Role,
    opts: &GitOptions,
) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    sync_once(
        &binding(w).with_role(role),
        "plk_testtoken123",
        &paths,
        opts,
    )
}

pub(crate) fn sync(sb: &Sandbox, w: &Path, opts: &GitOptions) -> Result<SyncOutcome, SyncError> {
    sync_as(sb, w, Role::Write, opts)
}

#[track_caller]
pub(crate) fn synced(sb: &Sandbox, w: &Path) {
    let got = sync(sb, w, &sb.options());
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
}

/// Every file on origin.
pub(crate) fn origin(sb: &Sandbox) -> Vec<String> {
    let args = ["--git-dir", "origin.git", "ls-tree", "-r", "--name-only"];
    let tree = sb.git(sb.path(), &[&args[..], &["main"]].concat());
    tree.lines().map(str::to_owned).collect()
}

pub(crate) fn has(sb: &Sandbox, paths: &[&str]) -> bool {
    let there = origin(sb);
    paths.iter().all(|p| there.iter().any(|t| t == p))
}

/// Commits and pushes everything in clone `repo` by hand.
pub(crate) fn publish(sb: &Sandbox, repo: &Path) {
    sb.git(repo, &["add", "-A"]);
    sb.git(repo, &["commit", "-qm", "by hand"]);
    sb.git(repo, &["push", "-q", "origin", "main"]);
}

/// A clone `w` of a team that holds `dbento.toml`, `queries/a.sql` and `more`.
pub(crate) fn team(sb: &Sandbox, more: &[&str]) -> PathBuf {
    sb.origin();
    let w = sb.clone_as("w");
    for rel in more {
        write(&w, rel, &format!("select '{rel}';\n"));
    }
    if !more.is_empty() {
        publish(sb, &w);
    }
    w
}

pub(crate) fn five(sb: &Sandbox) -> PathBuf {
    team(sb, &FIVE[1..])
}

pub(crate) fn empty(w: &Path, root: &str) {
    fs::remove_dir_all(w.join(root)).unwrap();
}

pub(crate) fn remove(w: &Path, paths: &[&str]) {
    for path in paths {
        fs::remove_file(w.join(path)).unwrap();
    }
}

/// The question a sync ends with.
#[track_caller]
pub(crate) fn question(sb: &Sandbox, w: &Path, opts: &GitOptions, paths: &[&str]) -> TeamDeletes {
    let got = sync(sb, w, opts);
    let Err(SyncError::Unconfirmed { deletes, .. }) = got else {
        panic!("nothing was asked: {got:?}");
    };
    assert_eq!(deletes.paths(), paths, "other files were asked about");
    deletes
}

/// [`question`] before anything is saved: the branch, the index file, the folder and origin are
/// left as they were.
#[track_caller]
pub(crate) fn asks(sb: &Sandbox, w: &Path, opts: &GitOptions, paths: &[&str]) -> TeamDeletes {
    let look = || {
        (
            sb.rev(w, "HEAD"),
            origin(sb),
            sb.git(w, &["status", "--porcelain"]),
        )
    };
    let before = look();
    let index = fs::read(w.join(".git/index")).unwrap();
    let asked = question(sb, w, opts, paths);
    assert_eq!(
        open_question(sb, w, Role::Write).unwrap(),
        Some(asked.clone()),
        "a look tells something else"
    );
    assert!(
        fs::read(w.join(".git/index")).unwrap() == index,
        "the index changed"
    );
    let after = look();
    assert_eq!(after, before, "something was left behind");
    asked
}

pub(crate) fn bring_back(
    sb: &Sandbox,
    w: &Path,
    opts: &GitOptions,
) -> Result<Vec<String>, SyncError> {
    bring_all_back(sb, w, opts).map(|back| back.paths)
}

/// All that bringing back tells.
pub(crate) fn bring_all_back(
    sb: &Sandbox,
    w: &Path,
    opts: &GitOptions,
) -> Result<BroughtBack, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let server = "https://potluck.test";
    let git = "https://potluck.test/git/t/w.git";
    let bound = BindingRecord::new(server, git, "ada", "t", "w", "main", "write");
    let file = TeamFile::new(&paths.team);
    file.update(|d| d.put_binding(w, bound)).unwrap().unwrap();
    team_bring_back(&paths, w, opts).map_err(|e| match e {
        FolderSyncError::Sync(e) => e,
        e => panic!("{e:?}"),
    })
}

/// What is known of the question without a sync.
fn open_question(
    sb: &Sandbox,
    w: &Path,
    role: Role,
) -> Result<Option<TeamDeletes>, FolderSyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let at = "https://potluck.test";
    let role = if role == Role::Write { "write" } else { "read" };
    let bound = BindingRecord::new(at, at, "ada", "t", "w", "main", role);
    let file = TeamFile::new(&paths.team);
    file.update(|d| d.put_binding(w, bound)).unwrap().unwrap();
    team_question(&paths, w, &sb.options())
}

/// Everything is back, the sync goes on without a question and the team has lost nothing.
#[track_caller]
pub(crate) fn all_back(sb: &Sandbox, w: &Path, paths: &[&str]) {
    for path in paths {
        assert!(
            w.join(path).symlink_metadata().is_ok(),
            "{path} is not back"
        );
    }
    synced(sb, w);
    assert!(has(sb, paths), "{:?}", origin(sb));
}

#[test]
fn an_emptied_folder_asks_until_it_is_answered() {
    let sb = Sandbox::new();
    let w = five(&sb);
    empty(&w, "queries");
    write(&w, TOML, "name = \"edited\"\n");
    write(&w, "snippets/new.sql", "new\n");
    write(&w, "staged.txt", "by hand\n");
    sb.git(&w, &["add", "staged.txt"]);
    asks(&sb, &w, &sb.options(), &FIVE);
    let asked = asks(&sb, &w, &sb.options(), &FIVE);
    assert_eq!(
        asked.to_string(),
        "Syncing would delete 5 files for the whole team: queries/a.sql, queries/b.sql, \
         queries/c.sql and 2 more. Nothing was sent. Delete them for everyone, or bring them back?"
    );
    let code = asked.code();
    assert!(
        code.len() == 8 && code.chars().all(|c| c.is_ascii_hexdigit()),
        "{code}"
    );
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(origin(&sb), [TOML, "snippets/new.sql"]);
    assert_eq!(sb.origin_show(TOML).as_deref(), Some("name = \"edited\"\n"));
    synced(&sb, &w);
}

#[test]
fn the_code_for_deleted_files_stays_what_it_was() {
    let sb = Sandbox::new();
    let w = five(&sb);
    empty(&w, "queries");
    assert_eq!(asks(&sb, &w, &sb.options(), &FIVE).code(), "4ba8c7b1");
}

#[test]
fn a_few_deletes_go_through_and_a_large_part_of_a_folder_asks() {
    for (root, gone, silent) in [
        ("queries", 2, true),
        ("queries", 3, false),
        ("snippets", 1, true),
        ("snippets", 2, false),
    ] {
        let sb = Sandbox::new();
        let snippets = ["snippets/1.sql", "snippets/2.sql", "snippets/3.sql"];
        let w = team(&sb, &[&FIVE[1..], &snippets].concat());
        let all: &[&str] = if root == "queries" { &FIVE } else { &snippets };
        remove(&w, &all[..gone]);
        if silent {
            synced(&sb, &w);
            assert!(!has(&sb, &all[..1]), "{root} {gone}");
        } else {
            asks(&sb, &w, &sb.options(), &all[..gone]);
        }
    }
}

#[test]
fn the_workspace_file_asks_alone_and_though_it_has_a_copy() {
    let sb = Sandbox::new();
    let w = five(&sb);
    fs::rename(w.join(TOML), w.join("queries/old.toml")).unwrap();
    let asked = asks(&sb, &w, &sb.options(), &[TOML]);
    assert_eq!(
        asked.to_string(),
        "Syncing would delete dbento.toml for the whole team. Without dbento.toml the team cannot \
         open this workspace. Nothing was sent. Delete it for everyone, or bring it back?"
    );
}

#[test]
fn moved_files_are_not_missed_unless_they_left_the_synced_folders() {
    let more: Vec<String> = (0..9).map(|n| format!("queries/{n}.sql")).collect();
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    for to in ["queries/sub", "snippets/old"] {
        let sb = Sandbox::new();
        let w = team(&sb, &more);
        fs::rename(w.join("queries"), w.join("away")).unwrap();
        fs::create_dir_all(w.join(to).parent().unwrap()).unwrap();
        fs::rename(w.join("away"), w.join(to)).unwrap();
        synced(&sb, &w);
        assert_eq!(origin(&sb).len(), 11, "{to}");
    }
    let sb = Sandbox::new();
    let w = five(&sb);
    fs::rename(w.join("queries"), w.join("away")).unwrap();
    asks(&sb, &w, &sb.options(), &FIVE);
    // One comes back under another name, one with another text, and one as a folder that holds it.
    fs::create_dir_all(w.join("queries/c.sql")).unwrap();
    fs::rename(w.join("away/a.sql"), w.join("queries/new.sql")).unwrap();
    write(&w, "queries/edited.sql", "select 'other';\n");
    fs::rename(w.join("away/c.sql"), w.join("queries/c.sql/c.sql")).unwrap();
    asks(&sb, &w, &sb.options(), &[B, D, E]);
}

#[test]
fn files_git_is_told_not_to_watch_count_as_there() {
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let sb = Sandbox::new();
        let w = five(&sb);
        sb.git(&w, &["update-index", flag, A]);
        empty(&w, "queries");
        asks(&sb, &w, &sb.options(), &FIVE[1..]);
        sb.git(&w, &["update-index", flag, B, C, D, E]);
        write(&w, "snippets/x.sql", "x\n");
        synced(&sb, &w);
        assert!(has(&sb, &FIVE), "{flag}");
    }
}

#[test]
fn a_hand_pull_into_an_emptied_folder_does_not_hide_what_is_missing() {
    for asked_before in [false, true] {
        let sb = Sandbox::new();
        let w = five(&sb);
        let mate = sb.clone_as("mate");
        empty(&w, "queries");
        if asked_before {
            asks(&sb, &w, &sb.options(), &FIVE);
        }
        sb.teammate(&mate, "queries/new.sql", Some("new\n"));
        sb.git(&w, &["pull", "-q"]);
        assert!(w.join("queries/new.sql").exists());
        asks(&sb, &w, &sb.options(), &FIVE);
    }
}

#[test]
fn a_reader_made_a_writer_is_asked_about_an_emptied_folder() {
    for asked_before in [false, true] {
        let sb = Sandbox::new();
        let w = five(&sb);
        let mate = sb.clone_as("mate");
        empty(&w, "queries");
        if asked_before {
            asks(&sb, &w, &sb.options(), &FIVE);
        }
        sb.teammate(&mate, "queries/new.sql", Some("new\n"));
        let got = sync_as(&sb, &w, Role::Read, &sb.options()).unwrap();
        assert_eq!(got, SyncOutcome::ReadOnly);
        assert!(w.join("queries/new.sql").exists());
        asks(&sb, &w, &sb.options(), &FIVE);
    }
}

#[test]
fn a_commit_by_hand_answers_nothing() {
    for all in [false, true] {
        let sb = Sandbox::new();
        let w = five(&sb);
        empty(&w, "queries");
        asks(&sb, &w, &sb.options(), &FIVE);
        sb.git(&w, &["checkout", "-q", "HEAD", "--", A]);
        let how = if all { "-qam" } else { "-qm" };
        sb.git(&w, &["commit", "--allow-empty", how, "by hand"]);
        let asked = asks(&sb, &w, &sb.options(), &FIVE[1..]);
        // The first yes is enough.
        let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
        assert_eq!(got.unwrap(), SyncOutcome::Synced);
        assert_eq!(origin(&sb), [TOML, A]);
    }
}

#[test]
fn one_yes_covers_every_other_file_the_commit_deletes() {
    let sb = Sandbox::new();
    let more = [
        B,
        C,
        "snippets/1.sql",
        "snippets/2.sql",
        "snippets/3.sql",
        "notes.txt",
    ];
    let w = team(&sb, &more);
    sb.git(&w, &["rm", "-q", "notes.txt"]);
    sb.git(&w, &["commit", "-qm", "by hand"]);
    empty(&w, "queries");
    remove(&w, &["snippets/1.sql"]);
    let gone = ["notes.txt", A, B, C, "snippets/1.sql"];
    let asked = asks(&sb, &w, &sb.options(), &gone);
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(origin(&sb), [TOML, "snippets/2.sql", "snippets/3.sql"]);
}

#[test]
fn a_folder_moved_back_by_hand_ends_the_question() {
    let sb = Sandbox::new();
    let w = five(&sb);
    fs::rename(w.join("queries"), sb.path().join("away")).unwrap();
    asks(&sb, &w, &sb.options(), &FIVE);
    fs::rename(sb.path().join("away"), w.join("queries")).unwrap();
    synced(&sb, &w);
    remove(&w, &[A]);
    synced(&sb, &w);
    assert_eq!(origin(&sb), [&[TOML][..], &FIVE[1..]].concat());
}

#[test]
fn a_teammate_s_edit_survives_while_the_folder_is_away() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    fs::rename(w.join("queries"), sb.path().join("away")).unwrap();
    asks(&sb, &w, &sb.options(), &FIVE);
    sb.teammate(&mate, B, Some("theirs\n"));
    let rest = [A, C, D, E];
    let asked = asks(&sb, &w, &sb.options(), &rest);
    assert_eq!(
        asked.to_string(),
        "5 files are missing here. Syncing would delete 4 files for the whole team: \
         queries/a.sql, queries/c.sql, queries/d.sql and 1 more. The other one was changed or \
         deleted by the team and stays as the team has it. Nothing was sent. Delete them for \
         everyone, or bring the files back?"
    );
    fs::rename(sb.path().join("away"), w.join("queries")).unwrap();
    synced(&sb, &w);
    assert_eq!(read(&w, B).as_deref(), Some("theirs\n"));
    assert_eq!(sb.origin_show(B).as_deref(), Some("theirs\n"));
}

#[test]
fn files_the_team_changed_since_are_told_apart_and_stay() {
    let sb = Sandbox::new();
    let w = team(&sb, &[B, C]);
    let mate = sb.clone_as("mate");
    write(&mate, B, "theirs\n");
    fs::remove_file(mate.join(C)).unwrap();
    publish(&sb, &mate);
    empty(&w, "queries");
    let asked = asks(&sb, &w, &sb.options(), &[A]);
    assert_eq!(
        asked.to_string(),
        "3 files are missing here. Syncing would delete queries/a.sql for the whole team. The \
         other 2 were changed or deleted by the team and stay as the team has them. Nothing was \
         sent. Delete it for everyone, or bring the files back?"
    );
    let first = asked.code();
    sb.teammate(&mate, A, Some("theirs too\n"));
    let asked = asks(&sb, &w, &sb.options(), &[]);
    assert_ne!(asked.code(), first);
    assert_eq!(
        asked.to_string(),
        "3 files are missing here. The team changed or deleted them since, so syncing deletes \
         nothing and keeps the team's versions. Nothing was sent. Sync anyway, or bring the files \
         back?"
    );
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
    assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
    assert_eq!(read(&w, A).as_deref(), Some("theirs too\n"));
    assert!(has(&sb, &[A, B]));
    synced(&sb, &w);
}

#[test]
fn files_the_team_deleted_as_well_need_no_question() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    empty(&mate, "queries");
    publish(&sb, &mate);
    empty(&w, "queries");
    synced(&sb, &w);
    assert_eq!(origin(&sb), [TOML]);
}

#[test]
fn an_unrelated_push_of_the_team_keeps_the_yes() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    empty(&w, "queries");
    let asked = asks(&sb, &w, &sb.options(), &FIVE);
    sb.teammate(&mate, "queries/new.sql", Some("new\n"));
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(origin(&sb), [TOML, "queries/new.sql"]);
}

#[test]
fn a_yes_does_not_hold_for_other_files() {
    let sb = Sandbox::new();
    let w = team(
        &sb,
        &[&FIVE[1..], &["snippets/1.sql", "snippets/2.sql"]].concat(),
    );
    empty(&w, "queries");
    let yes = sb
        .options()
        .delete_for_everyone(asks(&sb, &w, &sb.options(), &FIVE));
    remove(&w, &["snippets/1.sql"]);
    asks(&sb, &w, &yes, &[&FIVE[..], &["snippets/1.sql"]].concat());
}

#[test]
fn an_edit_of_the_team_to_a_missing_file_voids_the_yes_it_did_not_know() {
    let sb = Sandbox::new();
    let w = team(&sb, &[&FIVE[1..], &["queries/f.sql"]].concat());
    let mate = sb.clone_as("mate");
    empty(&w, "queries");
    let all = [&FIVE[..], &["queries/f.sql"]].concat();
    let asked = asks(&sb, &w, &sb.options(), &all);
    sb.teammate(&mate, A, Some("theirs\n"));
    // The save went by what was last fetched, so the look before the push has to catch it.
    let yes = sb.options().delete_for_everyone(asked);
    let asked = question(&sb, &w, &yes, &all[1..]);
    assert!(has(&sb, &all));
    assert_eq!(
        read(&w, A).as_deref(),
        Some("theirs\n"),
        "the pull has landed"
    );
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(origin(&sb), [TOML, A]);
}

#[test]
fn deletes_saved_offline_add_up() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let away = sb.path().join("off.git");
    fs::rename(sb.path().join("origin.git"), &away).unwrap();
    for (path, saves) in [(A, true), (B, true), (C, false)] {
        let head = sb.rev(&w, "HEAD");
        remove(&w, &[path]);
        let got = sync(&sb, &w, &sb.options());
        assert!(matches!(got, Err(SyncError::Git(_))), "{path}: {got:?}");
        assert_eq!(sb.rev(&w, "HEAD") != head, saves, "{path}");
    }
    fs::rename(&away, sb.path().join("origin.git")).unwrap();
    asks(&sb, &w, &sb.options(), &[A, B, C]);
}

#[test]
fn bringing_back_restores_every_missing_file_whatever_happened_to_it() {
    // By hand: how many of the five are committed as deleted before the rest go missing.
    for committed in [0, 2, 5] {
        let sb = Sandbox::new();
        let w = five(&sb);
        if committed > 0 {
            sb.git(&w, &[&["rm", "-q"][..], &FIVE[..committed]].concat());
            sb.git(&w, &["commit", "-qm", "by hand"]);
        }
        let _ = fs::remove_dir_all(w.join("queries"));
        write(&w, TOML, "name = \"edited\"\n");
        asks(&sb, &w, &sb.options(), &FIVE);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
        let status = sb.git(&w, &["status", "--porcelain"]);
        assert_eq!(status, " M dbento.toml\n", "{committed}");
        assert_eq!(read(&w, A).as_deref(), Some("select 1;\n"));
        all_back(&sb, &w, &FIVE);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [""; 0]);
    }
}

#[test]
fn bringing_back_keeps_unsent_work_and_what_the_team_did() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    write(&w, A, "my edit\n");
    write(&w, "queries/mine.sql", "my own\n");
    sb.git(&w, &["add", "queries"]);
    sb.git(&w, &["commit", "-qm", "unsent"]);
    sb.git(&w, &["rm", "-q", B, C]);
    sb.git(&w, &["commit", "-qm", "unsent deletes"]);
    write(&mate, B, "theirs\n");
    fs::remove_file(mate.join(C)).unwrap();
    publish(&sb, &mate);
    empty(&w, "queries");
    asks(&sb, &w, &sb.options(), &[A, D, E]);
    let back = bring_back(&sb, &w, &sb.options()).unwrap();
    assert_eq!(back, [A, B, D, E, "queries/mine.sql"]);
    assert_eq!(read(&w, A).as_deref(), Some("my edit\n"));
    // The team's edit is the pull's to bring.
    assert_eq!(read(&w, B).as_deref(), Some("select 'queries/b.sql';\n"));
    synced(&sb, &w);
    assert_eq!(read(&w, B).as_deref(), Some("theirs\n"));
    let all = [TOML, A, B, D, E, "queries/mine.sql"];
    assert_eq!(origin(&sb), all);
    assert_eq!(sb.origin_show(A).as_deref(), Some("my edit\n"));
}

/// Commits everything in `w`, and nothing is sent.
fn commit(sb: &Sandbox, w: &Path) {
    sb.git(w, &["add", "-A"]);
    sb.git(w, &["commit", "-qm", "by hand"]);
}

#[test]
fn files_renamed_first_and_edited_later_come_back_for_good() {
    for (renamed, by_hand) in [(5, true), (5, false), (3, true)] {
        let sb = Sandbox::new();
        let w = five(&sb);
        let new = |path: &str| path.replace("queries/", "queries/sub/");
        fs::create_dir(w.join("queries/sub")).unwrap();
        for path in &FIVE[..renamed] {
            fs::rename(w.join(path), w.join(new(path))).unwrap();
        }
        if by_hand {
            commit(&sb, &w);
        } else {
            let away = sb.path().join("off.git");
            fs::rename(sb.path().join("origin.git"), &away).unwrap();
            let got = sync(&sb, &w, &sb.options());
            assert!(matches!(got, Err(SyncError::Git(_))), "{got:?}");
            fs::rename(&away, sb.path().join("origin.git")).unwrap();
        }
        for path in &FIVE[..renamed] {
            write(&w, &new(path), &format!("edited {path}\n"));
        }
        remove(&w, &FIVE[renamed..]);
        asks(&sb, &w, &sb.options(), &FIVE);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
        all_back(&sb, &w, &FIVE);
        assert!(has(&sb, &[&new(A)]), "the edited ones are sent as well");
    }
}

#[test]
fn an_edit_right_after_the_save_of_a_renamed_file_is_seen() {
    let sb = Sandbox::new();
    let w = five(&sb);
    sb.git(&w, &["config", "core.trustctime", "false"]);
    let new = |path: &str| path.replace("queries/", "queries/sub/");
    fs::create_dir(w.join("queries/sub")).unwrap();
    for path in FIVE {
        fs::rename(w.join(path), w.join(new(path))).unwrap();
    }
    // Everything happens at one moment, so only the time of the index tells git to look again.
    let at = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let set = |path: &str| {
        let file = fs::OpenOptions::new().write(true).open(w.join(path));
        file.unwrap().set_modified(at).unwrap();
    };
    FIVE.iter().for_each(|path| set(&new(path)));
    commit(&sb, &w);
    for path in FIVE {
        let text = read(&w, &new(path)).unwrap();
        write(&w, &new(path), &"x".repeat(text.len()));
        set(&new(path));
    }
    set(".git/index");
    let head = sb.rev(&w, "HEAD");
    question(&sb, &w, &sb.options(), &FIVE);
    assert_eq!(sb.rev(&w, "HEAD"), head, "it asks before it saves");
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
}

#[test]
fn folders_committed_in_place_of_files_are_in_the_way() {
    let sb = Sandbox::new();
    let w = five(&sb);
    empty(&w, "queries");
    for path in FIVE {
        write(&w, &format!("{path}/x.sql"), &format!("other {path}\n"));
    }
    commit(&sb, &w);
    asks(&sb, &w, &sb.options(), &FIVE);
    let got = bring_back(&sb, &w, &sb.options()).unwrap_err();
    assert!(
        matches!(&got, SyncError::BackBlocked { paths } if paths[..] == FIVE),
        "{got:?}"
    );
    let moved = FIVE.map(|path| path.replace("queries/", "queries/own-"));
    for (path, to) in FIVE.iter().zip(&moved) {
        fs::rename(w.join(path), w.join(to)).unwrap();
    }
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
    assert!(has(&sb, &[&format!("{}/x.sql", moved[0])]));
}

#[test]
fn a_folder_that_has_to_come_back_itself_is_then_in_the_way() {
    let sb = Sandbox::new();
    let w = team(&sb, &[B]);
    remove(&w, &[A, B]);
    write(&w, "queries/a.sql/x.sql", "unsent\n");
    commit(&sb, &w);
    empty(&w, "queries");
    asks(&sb, &w, &sb.options(), &[A, B]);
    let got = bring_back(&sb, &w, &sb.options()).unwrap_err();
    assert!(
        matches!(&got, SyncError::BackBlocked { paths } if paths[..] == [A]),
        "{got:?}"
    );
    assert_eq!(read(&w, "queries/a.sql/x.sql").as_deref(), Some("unsent\n"));
    fs::rename(w.join(A), w.join("queries/own")).unwrap();
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [A]);
    all_back(&sb, &w, &[A, B, "queries/own/x.sql"]);
}

#[test]
fn a_new_file_stands_for_one_missing_file_only() {
    // The pull carries an edit of the team over to the new name, so it matters which one that is.
    for (new, stands_for, edited) in [
        ("queries/new.sql", 0, false),
        ("queries/new.sql", 0, true),
        ("queries/sub/4.sql", 4, true),
    ] {
        let sb = Sandbox::new();
        let same: Vec<String> = (0..6).map(|n| format!("queries/{n}.sql")).collect();
        let w = team(&sb, &FIVE[1..]);
        for path in &same {
            write(&w, path, "same\n");
        }
        publish(&sb, &w);
        if edited {
            let mate = sb.clone_as("mate");
            sb.teammate(&mate, &same[stands_for], Some("theirs\n"));
            sb.git(&w, &["fetch", "-q"]);
        }
        let mut gone: Vec<&str> = same.iter().map(String::as_str).collect();
        remove(&w, &gone);
        write(&w, new, "same\n");
        gone.remove(stands_for);
        let asked = asks(&sb, &w, &sb.options(), &gone);
        let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
        assert!(matches!(got, Ok(SyncOutcome::Synced)), "{new}: {got:?}");
        assert_eq!(origin(&sb), [&[TOML][..], &FIVE, &[new]].concat());
        let text = if edited { "theirs\n" } else { "same\n" };
        assert_eq!(sb.origin_show(new).as_deref(), Some(text), "{new}");
    }
}

#[test]
fn files_replaced_by_repositories_are_missing() {
    let sb = Sandbox::new();
    let w = five(&sb);
    empty(&w, "queries");
    for path in FIVE {
        let repo = w.join(path);
        fs::create_dir_all(&repo).unwrap();
        sb.git(&repo, &["init", "-q", "-b", "main"]);
        sb.git(&repo, &["commit", "-q", "--allow-empty", "-m", "own"]);
    }
    commit(&sb, &w);
    asks(&sb, &w, &sb.options(), &FIVE);
    let got = bring_back(&sb, &w, &sb.options()).unwrap_err();
    assert!(
        matches!(&got, SyncError::BackBlocked { paths } if paths[..] == FIVE),
        "{got:?}"
    );
    empty(&w, "queries");
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
}

#[test]
fn a_file_comes_back_so_that_later_edits_of_the_team_merge() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    sb.git(&w, &["rm", "-rq", "queries"]);
    sb.git(&w, &["commit", "-qm", "by hand"]);
    sb.teammate(&mate, A, Some("theirs\n"));
    asks(&sb, &w, &sb.options(), &FIVE[1..]);
    sb.teammate(&mate, A, Some("theirs again\n"));
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
    assert_eq!(read(&w, A).as_deref(), Some("theirs again\n"));
}

#[test]
fn what_only_the_look_before_the_push_asks_about_comes_back_as_well() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    // Both move the files to the same place, but the team keeps the old ones too.
    for path in FIVE {
        let new = path.replace("queries/", "queries/sub/");
        write(&mate, &new, &read(&mate, path).unwrap());
    }
    publish(&sb, &mate);
    fs::rename(w.join("queries"), w.join("sub")).unwrap();
    fs::create_dir(w.join("queries")).unwrap();
    fs::rename(w.join("sub"), w.join("queries/sub")).unwrap();
    question(&sb, &w, &sb.options(), &FIVE);
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
}

#[test]
fn bringing_back_works_below_the_threshold_and_leaves_moved_files() {
    let sb = Sandbox::new();
    let w = five(&sb);
    remove(&w, &[A]);
    fs::rename(w.join(B), w.join("queries/new.sql")).unwrap();
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [A]);
    assert!(!w.join(B).exists());
    all_back(&sb, &w, &[A, C, D, E, "queries/new.sql"]);
}

#[test]
fn an_ignored_database_comes_back_too_and_whatever_is_in_the_way_stays() {
    let sb = Sandbox::new();
    let w = five(&sb);
    write(&w, ".gitignore", "*.db3\n");
    write(&w, "queries/x.db3", "data\n");
    sb.git(&w, &["add", "-f", "queries/x.db3"]);
    publish(&sb, &w);
    sb.git(&w, &["rm", "-rq", "queries"]);
    sb.git(&w, &["commit", "-qm", "by hand"]);
    let gone = [&FIVE[..], &["queries/x.db3"]].concat();
    for (blocker, text, named) in [
        // Git would call this one identical and say nothing.
        ("queries/x.db3", "data\n", "queries/x.db3"),
        ("queries/x.db3-wal", "log\n", "queries/x.db3-wal"),
        ("queries/a.sql/own.db3", "mine\n", "queries/a.sql"),
        ("queries", "mine\n", "queries"),
    ] {
        write(&w, blocker, text);
        let head = sb.rev(&w, "HEAD");
        let index = fs::read(w.join(".git/index")).unwrap();
        let got = bring_back(&sb, &w, &sb.options()).unwrap_err();
        assert_eq!(
            got.to_string(),
            format!(
                "{named} is in the way of the files to bring back. Move it out of the workspace, then try \
                 again. Nothing was overwritten."
            )
        );
        assert_eq!(read(&w, blocker).as_deref(), Some(text));
        assert!(!w.join(B).exists());
        assert_eq!(sb.rev(&w, "HEAD"), head);
        assert!(fs::read(w.join(".git/index")).unwrap() == index);
        if blocker == "queries" {
            remove(&w, &["queries"]);
        } else {
            empty(&w, "queries");
        }
    }
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), gone);
    assert_eq!(read(&w, "queries/x.db3").as_deref(), Some("data\n"));
    all_back(&sb, &w, &gone);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::support::{Settled, alone_wrapped, at_every_call};
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// A git under which the files vanish right before the save stages what is gone.
    fn vanishing(sb: &Sandbox) -> GitOptions {
        sb.wrapped(
            "case \" $* \" in *' add -u '*) [ -n \"$GIT_INDEX_FILE\" ] || rm -rf queries;; esac\n\
             exec \"$real\" \"$@\"",
        )
    }

    #[test]
    fn files_that_vanish_after_the_first_look_are_asked_about_before_the_push() {
        for back in [false, true] {
            let sb = Sandbox::new();
            let w = five(&sb);
            let mate = sb.clone_as("mate");
            sb.teammate(&mate, "queries/new.sql", Some("new\n"));
            question(&sb, &w, &vanishing(&sb), &FIVE);
            assert!(has(&sb, &FIVE), "nothing was sent");
            assert!(w.join("queries/new.sql").exists(), "the pull has landed");
            let asked = asks(&sb, &w, &sb.options(), &FIVE);
            if back {
                assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
                all_back(&sb, &w, &FIVE);
            } else {
                let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
                assert_eq!(got.unwrap(), SyncOutcome::Synced);
                assert_eq!(origin(&sb), [TOML, "queries/new.sql"]);
            }
        }
    }

    #[test]
    fn a_conflict_met_before_the_question_is_told_with_it() {
        let sb = Sandbox::new();
        let w = team(&sb, &[&FIVE[1..], &["snippets/x.sql"]].concat());
        let mate = sb.clone_as("mate");
        sb.teammate(&mate, "snippets/x.sql", Some("theirs\n"));
        write(&w, "snippets/x.sql", "mine\n");
        let got = sync(&sb, &w, &vanishing(&sb)).unwrap_err();
        let SyncError::Unconfirmed { deletes, conflicts } = &got else {
            panic!("nothing was asked: {got:?}");
        };
        assert_eq!(deletes.paths(), FIVE);
        assert_eq!(*conflicts, ["snippets/x.sql"]);
        let told = "bring them back? There is also a conflict on snippets/x.sql: ";
        assert!(got.to_string().contains(told), "{got}");
    }

    #[test]
    fn an_ordinary_sync_makes_no_more_git_calls_than_before_it_could_ask() {
        let calls = |change: &dyn Fn(&Path)| {
            let sb = Sandbox::new();
            let w = five(&sb);
            write(&w, ".gitignore", "queries/private/\n");
            write(&w, "queries/private/own.sql", "mine\n");
            publish(&sb, &w);
            change(&w);
            let log = sb.path().join("calls");
            let body = format!("echo \"$*\" >> '{}'\nexec \"$real\" \"$@\"", log.display());
            let got = sync(&sb, &w, &sb.wrapped(&body));
            assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
            let log = fs::read_to_string(log).unwrap();
            // The one call that notes what git hides, whatever there is to do.
            let looks = log.lines().filter(|c| c.contains(" --ignored=matching "));
            assert_eq!(looks.count(), 1, "{log}");
            log.lines().count()
        };
        assert_eq!(calls(&|_| {}), 42 + 1, "nothing to do");
        // With one more to tell which commit the save became.
        let edit = calls(&|w| write(w, A, "edited\n"));
        assert_eq!(edit, 52 + 2, "one edit");
        assert_eq!(calls(&|w| write(w, A, "")), edit, "one emptied file");
        // The last look before a push asks git twice who deleted what.
        assert_eq!(calls(&|w| remove(w, &[A])), edit + 2, "one deleted file");
        let rules = "queries/private/\n*.tmp\n";
        // What they hid until then is judged once more after the commit.
        assert_eq!(calls(&|w| write(w, ".gitignore", rules)), edit + 1, "rules");
    }

    #[test]
    fn links_come_back_as_the_team_has_them() {
        let sb = Sandbox::new();
        let w = five(&sb);
        symlink("a.sql", w.join("queries/link")).unwrap();
        publish(&sb, &w);
        empty(&w, "queries");
        let gone = [&FIVE[..], &["queries/link"]].concat();
        asks(&sb, &w, &sb.options(), &gone);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), gone);
        all_back(&sb, &w, &gone);
        let tree = ["--git-dir", "origin.git", "ls-tree", "main", "queries/link"];
        assert!(sb.git(sb.path(), &tree).starts_with("120000 "));
    }

    #[test]
    fn a_link_in_place_of_the_folder_is_in_the_way() {
        let sb = Sandbox::new();
        let w = five(&sb);
        let away = sb.path().join("away");
        fs::rename(w.join("queries"), &away).unwrap();
        symlink(&away, w.join("queries")).unwrap();
        let got = bring_back(&sb, &w, &sb.options()).unwrap_err();
        assert!(
            matches!(&got, SyncError::BackBlocked { paths } if paths[..] == ["queries"]),
            "{got:?}"
        );
        assert_eq!(fs::read_dir(&away).unwrap().count(), 5);
    }

    #[test]
    fn bringing_back_stopped_at_any_call_loses_nothing() {
        alone_wrapped(back_stopped_at_any_call);
    }

    fn back_stopped_at_any_call() {
        let ready = Sandbox::new();
        let w = five(&ready);
        write(&w, A, "my edit\n");
        ready.git(&w, &["commit", "-qam", "unsent"]);
        ready.git(&w, &["rm", "-q", B, C]);
        ready.git(&w, &["commit", "-qm", "by hand"]);
        empty(&w, "queries");
        // Counts its calls and is gone from call `at` on, before or after that did its work.
        let gone_from = |sb: &Sandbox, at: usize, after: bool| {
            let work = if after { "\"$real\" \"$@\";" } else { "" };
            sb.wrapped(&format!(
                "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1)); \
                 echo $n > \"$P/n\"\n[ $n -gt {at} ] && exit 1\n\
                 [ $n = {at} ] && {{ {work} exit 1; }}\nexec \"$real\" \"$@\"",
                sb.path().display()
            ))
        };
        let count = ready.copy(&["w"]);
        let opts = gone_from(&count, usize::MAX >> 1, false);
        bring_back(&count, &count.path().join("w"), &opts).unwrap();
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
        assert!(calls > 10, "{calls}");
        let (asked, finished) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let settled = Settled::default();
        at_every_call(calls, |at, after| {
            let what = format!("call {at} of {calls}, after {after}");
            let sb = ready.copy(&["w"]);
            let w = sb.path().join("w");
            let _ = bring_back(&sb, &w, &gone_from(&sb, at, after));
            // Most calls only read, so many stops leave a disk that was already seen to be sound.
            if !settled.is_new(&sb, &w) {
                return;
            }
            match sync(&sb, &w, &sb.options()) {
                Err(SyncError::Unconfirmed { .. }) => {
                    asked.fetch_add(1, SeqCst);
                    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE, "{what}");
                    synced(&sb, &w);
                }
                Ok(SyncOutcome::Synced) => {
                    finished.fetch_add(1, SeqCst);
                }
                got => panic!("{what}: {got:?}"),
            }
            assert!(has(&sb, &FIVE), "{what}");
            assert_eq!(sb.origin_show(A).as_deref(), Some("my edit\n"), "{what}");
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{what}");
        });
        let (asked, finished) = (asked.into_inner(), finished.into_inner());
        assert!(
            asked > 0 && finished > 0,
            "{asked} asked, {finished} finished"
        );
    }
}

/// The folder with everything in git's folder but loose objects, by path, time and text.
fn everything(w: &Path) -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
    let (mut found, mut folders) = (Vec::new(), vec![w.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            if entry.path().ends_with(".git/objects") {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                let time = entry.metadata().unwrap().modified().unwrap();
                found.push((entry.path(), time, fs::read(entry.path()).unwrap()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_look_at_the_question_changes_nothing_and_needs_neither_lock_nor_server() {
    let sb = Sandbox::new();
    let w = five(&sb);
    synced(&sb, &w);
    let ask = |role| open_question(&sb, &w, role).unwrap();
    assert_eq!(ask(Role::Write), None);
    empty(&w, "queries");
    write(&w, "queries/new.sql", "new\n");
    fs::rename(sb.path().join("origin.git"), sb.path().join("away.git")).unwrap();
    let lock = dbento_core::repo_lock(&w, &sb.options()).unwrap();
    let before = everything(&w);
    let asked = ask(Role::Write).unwrap();
    assert_eq!(asked.paths(), FIVE);
    assert_eq!(ask(Role::Read), None, "a reader deletes nothing");
    assert!(everything(&w) == before, "something was written");
    drop(lock);
    fs::rename(sb.path().join("away.git"), sb.path().join("origin.git")).unwrap();
    // The answer to what was shown is the answer to what the sync asks.
    let yes = sb.options().delete_for_everyone(asked);
    assert!(matches!(sync(&sb, &w, &yes), Ok(SyncOutcome::Synced)));
    assert!(!has(&sb, &[A]));
}

#[cfg(unix)]
#[test]
fn half_a_sync_is_no_question() {
    let sb = Sandbox::new();
    let w = five(&sb);
    synced(&sb, &w);
    let under_way = |got: Result<_, FolderSyncError>| {
        let said = got.unwrap_err().to_string();
        let want = "a sync is running or was interrupted; run dbento team sync";
        assert_eq!(said, want);
    };
    // The record that a landing writes before it touches the folder.
    let mate = sb.clone_as("mate");
    remove(&mate, &FIVE[1..]);
    publish(&sb, &mate);
    let dead = sb.path().join("dead");
    let cut = format!(
        "[ -e '{0}' ] && exit 1\ncase \" $* \" in *' --no-overwrite-ignore '*) : > '{0}'; exit 1;; esac\n\
         exec \"$real\" \"$@\"",
        dead.display()
    );
    sync(&sb, &w, &sb.wrapped(&cut)).unwrap_err();
    empty(&w, "queries");
    under_way(open_question(&sb, &w, Role::Write));

    // A commit made while it looks.
    let sb = Sandbox::new();
    let w = five(&sb);
    synced(&sb, &w);
    assert_eq!(open_question(&sb, &w, Role::Write).unwrap(), None);
    empty(&w, "queries");
    let body = "case \" $* \" in *' write-tree '*) \"$real\" -c user.name=x -c user.email=x@x commit -q --allow-empty -m x;; esac\n\
                exec \"$real\" \"$@\"";
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    under_way(team_question(&paths, &w, &sb.wrapped(body)));
}
