//! Every conflict keeps its own copy until it is settled, and settling one replaces no text the
//! user was not asked about.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    ConflictKind, OpenConflict, Resolution, Settle, StatePaths, SyncOutcome,
    TeamResolveError as ResolveError, sync_once,
};

use crate::support::{Sandbox, binding, open_conflicts, read, saved, settle, write};

const A: &str = "queries/a.sql";

/// A teammate's clone and mine.
struct Two {
    sb: Sandbox,
    mate: PathBuf,
    w: PathBuf,
}

impl Two {
    fn new() -> Two {
        let sb = Sandbox::new();
        sb.origin();
        let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
        Two { sb, mate, w }
    }

    fn sync(&self) -> SyncOutcome {
        let paths = StatePaths::in_dir(&self.sb.path().join("state"));
        sync_once(
            &binding(&self.w),
            "plk_testtoken123",
            &paths,
            &self.sb.options(),
        )
        .expect("sync")
    }

    /// The team's `theirs` for `rel` reaches the server; `None` deletes it.
    fn team(&self, rel: &str, theirs: Option<&str>) {
        self.sb.git(&self.mate, &["pull", "-q", "--rebase"]);
        self.sb.teammate(&self.mate, rel, theirs);
    }

    fn mine(&self, rel: &str, mine: Option<&str>) {
        match mine {
            Some(text) => write(&self.w, rel, text),
            None => fs::remove_file(self.w.join(rel)).unwrap(),
        }
    }

    /// Both sides change `rel`, and the sync takes the team's.
    #[track_caller]
    fn clash(&self, rel: &str, mine: Option<&str>, theirs: Option<&str>) {
        self.team(rel, theirs);
        self.mine(rel, mine);
        match self.sync() {
            SyncOutcome::Conflicted(files) => {
                assert_eq!(files[0].path, rel, "another file conflicts")
            }
            got => panic!("no conflict: {got:?}"),
        }
        assert_eq!(read(&self.w, rel).as_deref(), theirs, "{rel}");
    }

    fn open(&self) -> Vec<OpenConflict> {
        open_conflicts(&self.sb, &self.w)
    }

    fn saved(&self, rel: &str) -> Vec<Option<String>> {
        saved(&self.sb, &self.w, rel)
    }

    fn settle(&self, rel: &str, how: Settle) -> Result<(), ResolveError> {
        settle(&self.sb, &self.w, rel, how)
    }

    /// Keep mine on `rel` refuses over the text in the folder and changes nothing; its code.
    #[track_caller]
    fn asks(&self, rel: &str, how: &Settle) -> String {
        let (disk, open) = (fs::read(self.w.join(rel)).unwrap(), self.open());
        let got = self.settle(rel, how.clone());
        let Err(ResolveError::Changed { path, code, copy }) = got else {
            panic!("{rel} was not asked about: {got:?}")
        };
        assert_eq!(path, rel, "another file was asked about");
        assert_eq!(fs::read(self.w.join(rel)).unwrap(), disk, "nothing changed");
        assert_eq!(self.open(), open, "the conflict stays open");
        let named = |c: &OpenConflict| c.path == rel && c.copy == copy;
        assert!(open.iter().any(named), "the saved copy is named: {copy:?}");
        code
    }
}

fn keep_mine() -> Settle {
    Settle::new(Resolution::KeepMine)
}

fn keep_both() -> Settle {
    Settle::new(Resolution::KeepBoth)
}

fn take_theirs() -> Settle {
    Settle::new(Resolution::TakeTheirs)
}

fn texts(all: &[&str]) -> Vec<Option<String>> {
    all.iter().map(|t| Some((*t).to_owned())).collect()
}

#[test]
fn two_conflicts_on_one_file_keep_both_of_my_texts() {
    let t = Two::new();
    t.clash(A, Some("mine 1\n"), Some("theirs 1\n"));
    t.clash(A, Some("mine 2\n"), Some("theirs 2\n"));
    assert_eq!(t.saved(A), texts(&["mine 2\n", "mine 1\n"]));
    let codes: Vec<String> = t.open().into_iter().map(|c| c.code).collect();
    assert!(
        codes[0] != codes[1] && codes.iter().all(|c| c.len() == 8),
        "{codes:?}"
    );

    // Without a code nobody can tell which one is meant.
    for how in [keep_mine(), keep_both(), take_theirs()] {
        let got = t.settle(A, how.clone());
        let Err(ResolveError::Several {
            path,
            codes: told,
            copies,
        }) = got
        else {
            panic!("{how:?}: {got:?}")
        };
        assert_eq!((path.as_str(), &told), (A, &codes));
        let at: Vec<_> = t.open().into_iter().map(|c| c.copy).collect();
        assert_eq!(copies, at, "each saved copy is named");
    }
    assert_eq!(t.saved(A).len(), 2);
    // The team's second text came after the older of the two, whose reader never saw it.
    let older = keep_mine().copy(&codes[1]);
    let code = t.asks(A, &older);
    t.settle(A, older.replace(code)).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine 1\n"));
    assert_eq!(t.saved(A), texts(&["mine 2\n"]), "only one is settled");
    assert_eq!(t.sync(), SyncOutcome::Synced);
    assert_eq!(t.sb.origin_show(A).as_deref(), Some("mine 1\n"));
}

#[test]
fn a_code_that_is_none_of_the_saved_versions_settles_nothing() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let got = t.settle(A, take_theirs().copy("00000000"));
    assert!(matches!(got, Err(ResolveError::Several { .. })), "{got:?}");
    assert_eq!(t.saved(A), texts(&["mine\n"]));
}

#[test]
fn the_same_text_in_conflict_again_is_one_entry_that_knows_the_team_s_new_text() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs 1\n"));
    t.clash(A, Some("mine\n"), Some("theirs 2\n"));
    assert_eq!(t.saved(A), texts(&["mine\n"]));
    assert!(!t.open()[0].changed);
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine\n"));
    assert!(t.open().is_empty());
}

#[test]
fn an_edit_and_a_delete_of_one_file_are_two_conflicts() {
    for edit_first in [true, false] {
        let t = Two::new();
        let mut mine = [Some("mine\n"), None];
        if !edit_first {
            mine.reverse();
        }
        t.clash(A, mine[0], Some("theirs 1\n"));
        t.clash(A, mine[1], Some("theirs 2\n"));
        let want = [mine[1], mine[0]].map(|m| m.map(str::to_owned));
        assert_eq!(t.saved(A), want);
        let kinds = [ConflictKind::BothChanged, ConflictKind::DeletedLocally];
        let deleted = usize::from(!edit_first);
        assert_eq!(t.open()[deleted].kind, kinds[1], "{edit_first}");
        assert_eq!(t.open()[1 - deleted].kind, kinds[0], "{edit_first}");
    }
}

#[test]
fn how_the_sides_differed_outlives_the_sync_that_met_it() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), None);
    assert_eq!(t.open()[0].kind, ConflictKind::DeletedRemotely);
    assert!(!t.open()[0].changed);
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine\n"));
}

/// What is in the folder when Keep mine is asked for after a conflict.
#[derive(Debug, Clone, Copy)]
enum Newer {
    Unsaved,
    Synced,
    Teammates,
}

#[test]
fn keep_mine_asks_before_it_replaces_a_text_newer_than_the_conflict() {
    for newer in [Newer::Unsaved, Newer::Synced, Newer::Teammates] {
        for mine in [Some("mine\n"), None] {
            let t = Two::new();
            t.clash(A, mine, Some("theirs\n"));
            match newer {
                Newer::Unsaved => t.mine(A, Some("newer\n")),
                Newer::Synced => {
                    t.mine(A, Some("newer\n"));
                    assert_eq!(t.sync(), SyncOutcome::Synced);
                }
                Newer::Teammates => {
                    t.team(A, Some("newer\n"));
                    assert_eq!(t.sync(), SyncOutcome::Synced);
                }
            }
            let what = format!("{newer:?} {mine:?}");
            assert!(t.open()[0].changed, "{what}");
            let code = t.asks(A, &keep_mine());
            // A code stands for one text only.
            t.mine(A, Some("newest\n"));
            let newest = t.asks(A, &keep_mine().replace(&code));
            assert_ne!(code, newest, "{what}");
            t.settle(A, keep_mine().replace(newest)).unwrap();
            assert_eq!(read(&t.w, A).as_deref(), mine, "{what}");
            assert!(t.open().is_empty(), "{what}");
            assert_eq!(t.sync(), SyncOutcome::Synced, "{what}");
            assert_eq!(t.sb.origin_show(A).as_deref(), mine, "{what}");
        }
    }
}

#[test]
fn keep_mine_needs_no_answer_where_my_text_or_nothing_is_there() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    t.mine(A, Some("mine\n"));
    assert!(!t.open()[0].changed);
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(t.sync(), SyncOutcome::Synced);

    t.clash(A, Some("mine 2\n"), Some("theirs 2\n"));
    t.mine(A, None);
    assert!(!t.open()[0].changed);
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine 2\n"));
}

#[test]
fn take_theirs_leaves_a_newer_text_alone() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    t.mine(A, Some("newer\n"));
    t.settle(A, take_theirs()).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("newer\n"));
    assert!(t.open().is_empty());
}

#[test]
fn keep_both_saves_mine_under_the_first_free_name_beside_the_file() {
    let t = Two::new();
    let rel = "queries/top.v1.sql";
    t.clash(rel, Some("mine 1\n"), Some("theirs 1\n"));
    t.settle(rel, keep_both()).unwrap();
    t.clash(rel, Some("mine 2\n"), Some("theirs 2\n"));
    // It is the way out over a newer text as well.
    t.mine(rel, Some("newer\n"));
    t.settle(rel, keep_both()).unwrap();
    assert_eq!(t.sync(), SyncOutcome::Synced);
    for (rel, text) in [
        (rel, "newer\n"),
        ("queries/top_mine.v1.sql", "mine 1\n"),
        ("queries/top_mine_2.v1.sql", "mine 2\n"),
    ] {
        assert_eq!(read(&t.w, rel).as_deref(), Some(text), "{rel}");
        assert_eq!(t.sb.origin_show(rel).as_deref(), Some(text), "{rel}");
    }
    assert!(t.open().is_empty());
}

#[test]
fn keep_both_is_refused_where_only_one_side_can_stay() {
    for (rel, mine) in [
        ("dbento.toml", Some("mine\n")),
        (".gitignore", Some("mine\n")),
        (A, None),
    ] {
        let t = Two::new();
        if rel == ".gitignore" {
            t.team(rel, Some("old\n"));
            t.sync();
        }
        t.clash(rel, mine, Some("theirs\n"));
        let got = t.settle(rel, keep_both());
        assert!(
            matches!(got, Err(ResolveError::OnlyOne(_))),
            "{rel}: {got:?}"
        );
        assert_eq!(t.saved(rel), [mine.map(str::to_owned)], "{rel}");
    }
}

#[test]
fn a_folder_where_my_file_was_stops_keep_mine_but_not_keep_both() {
    let t = Two::new();
    t.team("queries/d/t.sql", Some("theirs\n"));
    t.mine("queries/d", Some("mine\n"));
    assert!(matches!(t.sync(), SyncOutcome::Conflicted(_)));
    let got = t.settle("queries/d", keep_mine()).unwrap_err();
    assert_eq!(
        got.to_string(),
        "queries/d is a folder now. Move it out of the workspace and try again, or use Keep both to save \
         yours as queries/d_mine."
    );
    t.settle("queries/d", keep_both()).unwrap();
    assert_eq!(read(&t.w, "queries/d_mine").as_deref(), Some("mine\n"));
    assert_eq!(read(&t.w, "queries/d/t.sql").as_deref(), Some("theirs\n"));
    assert!(t.open().is_empty());
}

#[test]
fn a_file_where_my_folder_was_stops_keep_mine_but_not_keep_both() {
    let t = Two::new();
    t.team("queries/d", Some("theirs\n"));
    t.mine("queries/d/m.sql", Some("mine\n"));
    assert!(matches!(t.sync(), SyncOutcome::Conflicted(_)));
    let got = t.settle("queries/d/m.sql", keep_mine()).unwrap_err();
    assert_eq!(
        got.to_string(),
        "queries/d is a file now, not a folder. Move it out of the workspace and try again, or use Keep both \
         to save yours as queries/d_m_mine.sql."
    );
    assert_eq!(t.saved("queries/d/m.sql"), texts(&["mine\n"]));
    t.settle("queries/d/m.sql", keep_both()).unwrap();
    assert_eq!(
        read(&t.w, "queries/d_m_mine.sql").as_deref(),
        Some("mine\n")
    );
    assert_eq!(read(&t.w, "queries/d").as_deref(), Some("theirs\n"));
}

#[test]
fn a_kept_delete_counts_as_done_where_a_folder_took_the_place() {
    let t = Two::new();
    t.clash(A, None, Some("theirs\n"));
    t.mine(A, None);
    write(&t.w, "queries/a.sql/new.sql", "new\n");
    assert!(!t.open()[0].changed);
    t.settle(A, keep_mine()).unwrap();
    assert!(t.open().is_empty());
    assert_eq!(
        read(&t.w, "queries/a.sql/new.sql").as_deref(),
        Some("new\n")
    );
}

/// Where the released versions kept the copies of `w`, and the marks of its deletes.
fn released(t: &Two) -> (PathBuf, PathBuf) {
    use sha2::{Digest as _, Sha256};
    let w = fs::canonicalize(&t.w).unwrap();
    let name = hex::encode(&Sha256::digest(w.as_os_str().as_encoded_bytes())[..8]);
    let all = t.sb.path().join("state/team-conflicts");
    (all.join(&name), all.join(format!("{name}.deleted")))
}

#[test]
fn what_a_released_version_saved_is_listed_last_and_settled_on_its_own() {
    let t = Two::new();
    let (copies, marks) = released(&t);
    write(&copies, A, "released\n");
    write(&copies, "queries/other.sql", "other\n");
    write(&marks, A, "");
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let mine = [Some("mine\n"), None, Some("released\n")];
    assert_eq!(t.saved(A), mine.map(|m| m.map(str::to_owned)));
    let open = t.open();
    assert_eq!(open[1].kind, ConflictKind::DeletedLocally);
    // Nobody knows what the team had then, so it always asks.
    assert!(open[2].changed);
    let old = keep_mine().copy(&open[2].code);
    let code = t.asks(A, &old);
    t.settle(A, old.replace(code)).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("released\n"));
    assert_eq!(t.saved(A), [Some("mine\n".to_owned()), None]);
    t.settle(A, take_theirs().copy(&open[1].code)).unwrap();
    assert_eq!(t.saved(A), texts(&["mine\n"]));
    assert_eq!(t.saved("queries/other.sql"), texts(&["other\n"]));
    t.settle("queries/other.sql", keep_mine()).unwrap();
    assert_eq!(read(&t.w, "queries/other.sql").as_deref(), Some("other\n"));
    assert!(
        !copies.exists() && !marks.exists(),
        "no empty folder is left"
    );
}

#[test]
fn a_released_copy_is_listed_with_its_path_and_settled_by_each_choice() {
    for (how, file, second) in [
        (keep_mine(), "released\n", None),
        (keep_both(), "select 1;\n", Some("released\n")),
        (take_theirs(), "select 1;\n", None),
    ] {
        let t = Two::new();
        let (copies, _) = released(&t);
        write(&copies, A, "released\n");
        assert_eq!(t.open()[0].copy, Some(copies.join(A)));
        let mut answer = how.clone();
        if matches!(how.choice, Resolution::KeepMine) {
            answer = answer.replace(t.asks(A, &how));
        }
        t.settle(A, answer).unwrap();
        assert!(t.open().is_empty() && !copies.exists(), "{how:?}");
        assert_eq!(read(&t.w, A).as_deref(), Some(file), "{how:?}");
        assert_eq!(read(&t.w, "queries/a_mine.sql").as_deref(), second);
    }
}

#[test]
fn a_released_copy_with_the_text_of_a_new_conflict_goes_with_it() {
    let t = Two::new();
    let (copies, _) = released(&t);
    write(&copies, A, "mine\n");
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    assert_eq!(t.saved(A), texts(&["mine\n"]));
    assert!(
        !t.open()[0].changed,
        "the new conflict knows the team's text"
    );
}

#[test]
fn open_conflicts_follow_a_folder_that_moves_and_stay_apart_between_clones() {
    let mut t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let twin = t.sb.clone_as("twin");
    assert!(open_conflicts(&t.sb, &twin).is_empty());
    let moved = t.sb.path().join("moved");
    fs::rename(&t.w, &moved).unwrap();
    t.w = moved;
    assert_eq!(t.saved(A), texts(&["mine\n"]));
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine\n"));
}

#[test]
fn two_worktrees_of_one_repository_keep_their_own_conflicts() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    t.sb.git(&t.w, &["worktree", "add", "-q", "-b", "other", "../w2"]);
    assert!(open_conflicts(&t.sb, &t.sb.path().join("w2")).is_empty());
}

#[test]
fn the_team_s_text_is_known_by_its_content_whatever_line_ends_the_disk_has() {
    let t = Two::new();
    t.sb.git(&t.w, &["config", "core.autocrlf", "true"]);
    t.team(A, Some("theirs\n"));
    t.mine(A, Some("mine\r\n"));
    assert!(matches!(t.sync(), SyncOutcome::Conflicted(_)));
    assert_eq!(read(&t.w, A).as_deref(), Some("theirs\r\n"));
    assert!(!t.open()[0].changed);
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(t.sync(), SyncOutcome::Synced);
    assert_eq!(t.sb.origin_show(A).as_deref(), Some("mine\n"));
}

#[test]
fn a_damaged_entry_is_named_and_hides_no_other() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    fs::create_dir_all(t.w.join(".git/dbento-conflicts/7")).unwrap();
    let list = || {
        let store = crate::support::store(&t.sb, &t.w);
        store.list(&t.sb.options()).unwrap()
    };
    let got = list();
    let [damaged] = &got.damaged[..] else {
        panic!("{got:?}")
    };
    assert!(
        (damaged.contains("dbento-conflicts/7") || cfg!(windows))
            && damaged.contains("cannot be read")
            && damaged.contains("move that folder away"),
        "{damaged}"
    );
    assert_eq!(t.saved(A), texts(&["mine\n"]));

    // A new conflict is kept, and the ones that can be read are settled.
    t.clash(A, Some("mine 2\n"), Some("theirs 2\n"));
    assert_eq!(t.saved(A), texts(&["mine 2\n", "mine\n"]));
    let older = t.open()[1].code.clone();
    t.settle(A, take_theirs().copy(&older)).unwrap();
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine 2\n"));
    // The one that is asked for may be the one that cannot be read.
    let got = t.settle(A, take_theirs());
    assert!(
        matches!(&got, Err(ResolveError::Io(why)) if why.contains("cannot be read")),
        "{got:?}"
    );
    assert_eq!(list().damaged.len(), 1, "it is still there");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::symlink;

    // Other systems take no such name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_whose_name_is_no_utf_8_is_kept_and_settled_by_its_code() {
        use std::os::unix::ffi::OsStrExt as _;
        let t = Two::new();
        let rel = Path::new(std::ffi::OsStr::from_bytes(b"queries/n\xff.sql"));
        let team = |text: &str| {
            fs::write(t.mate.join(rel), text).unwrap();
            t.sb.git(&t.mate, &["add", "-A"]);
            t.sb.git(&t.mate, &["commit", "-qm", "team"]);
            t.sb.git(&t.mate, &["push", "-q", "origin", "main"]);
        };
        team("old\n");
        t.sync();
        team("theirs\n");
        fs::write(t.w.join(rel), "mine\n").unwrap();
        assert!(matches!(t.sync(), SyncOutcome::Conflicted(_)));
        let open = t.open();
        assert_eq!(open[0].path, "queries/n\u{fffd}.sql");
        assert!(!open[0].changed);
        t.settle(&open[0].path, keep_mine().copy(&open[0].code))
            .unwrap();
        assert_eq!(fs::read(t.w.join(rel)).unwrap(), b"mine\n");
        assert_eq!(t.sync(), SyncOutcome::Synced);
    }

    #[test]
    fn a_link_at_the_path_is_asked_about_and_never_followed() {
        let t = Two::new();
        t.clash(A, Some("mine\n"), Some("theirs\n"));
        let outside = t.sb.path().join("outside");
        fs::write(&outside, "PRECIOUS").unwrap();
        t.mine(A, None);
        symlink(&outside, t.w.join(A)).unwrap();
        assert!(t.open()[0].changed);
        let code = t.asks(A, &keep_mine());
        t.settle(A, keep_mine().replace(code)).unwrap();
        assert!(!t.w.join(A).is_symlink());
        assert_eq!(read(&t.w, A).as_deref(), Some("mine\n"));
        assert_eq!(fs::read(&outside).unwrap(), b"PRECIOUS");
    }

    #[test]
    fn keep_both_goes_around_a_folder_that_is_a_link() {
        let t = Two::new();
        let rel = "queries/d/m.sql";
        t.team(rel, Some("old\n"));
        t.sync();
        t.clash(rel, Some("mine\n"), Some("theirs\n"));
        let outside = t.sb.path().join("outside");
        fs::rename(t.w.join("queries/d"), &outside).unwrap();
        symlink(&outside, t.w.join("queries/d")).unwrap();
        let got = t.settle(rel, keep_mine());
        assert!(matches!(got, Err(ResolveError::LinkedFolder(_))), "{got:?}");
        t.settle(rel, keep_both()).unwrap();
        assert_eq!(
            read(&t.w, "queries/d_m_mine.sql").as_deref(),
            Some("mine\n")
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn keep_both_never_leaves_the_synced_folders() {
        let t = Two::new();
        t.clash(A, Some("mine\n"), Some("theirs\n"));
        let outside = t.sb.path().join("outside");
        fs::rename(t.w.join("queries"), &outside).unwrap();
        symlink(&outside, t.w.join("queries")).unwrap();
        let got = t.settle(A, keep_both());
        assert!(matches!(got, Err(ResolveError::LinkedFolder(_))), "{got:?}");
        assert_eq!(t.saved(A), texts(&["mine\n"]));
    }

    #[test]
    fn keep_both_is_the_way_out_where_a_database_took_the_place() {
        let t = Two::new();
        t.clash(A, Some("mine\n"), Some("theirs\n"));
        let database = "SQLite format 3\0 and the rest";
        t.mine(A, Some(database));
        let got = t.settle(A, keep_mine());
        assert!(matches!(got, Err(ResolveError::Database(_))), "{got:?}");
        t.settle(A, keep_both()).unwrap();
        assert_eq!(read(&t.w, A).as_deref(), Some(database));
        assert_eq!(read(&t.w, "queries/a_mine.sql").as_deref(), Some("mine\n"));
    }

    // Memory is a disk of its own on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_git_folder_on_another_disk_changes_nothing_and_names_a_way_out() {
        use std::os::unix::fs::MetadataExt as _;
        use std::process::Command;
        for mine in [Some("mine\n"), None] {
            let t = Two::new();
            let Ok(far) = tempfile::tempdir_in("/dev/shm") else {
                return;
            };
            let disk = |path: &Path| fs::metadata(path).unwrap().dev();
            if disk(far.path()) == disk(&t.w) {
                return;
            }
            let git = far.path().join("git");
            // git's own way to do this renames the folder, which no two disks allow.
            let here = t.w.join(".git");
            let copied = Command::new("cp").arg("-R").args([&here, &git]).status();
            assert!(copied.unwrap().success());
            fs::remove_dir_all(&here).unwrap();
            write(
                &t.w,
                ".git",
                &format!(
                    "gitdir: {}
",
                    git.display()
                ),
            );
            t.clash(A, mine, Some("theirs\n"));
            let got = t.settle(A, keep_mine()).unwrap_err().to_string();
            let way = match mine {
                Some(_) => "Use Keep both to save yours as queries/a_mine.sql.",
                None => "Delete it yourself, then use theirs to close this conflict.",
            };
            assert_eq!(
                got,
                format!(
                    "queries/a.sql cannot be replaced, as this folder's git data is on another \
                     disk. Nothing was changed. {way}"
                )
            );
            assert_eq!(read(&t.w, A).as_deref(), Some("theirs\n"));
            assert_eq!(t.saved(A), [mine.map(str::to_owned)]);
            let left = fs::read_dir(git.join("dbento-conflicts")).unwrap().count();
            assert_eq!(left, 1, "nothing is left over");
            if mine.is_some() {
                t.settle(A, keep_both()).unwrap();
            } else {
                t.mine(A, None);
                t.settle(A, take_theirs()).unwrap();
            }
            assert!(t.open().is_empty());
        }
    }
}

#[cfg(unix)]
#[test]
fn a_saved_copy_is_the_owner_s_alone_and_a_settled_file_is_not() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let t = Two::new();
    write(&t.w, "notes.txt", "");
    let plain = mode(&t.w.join("notes.txt"));
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    t.clash("queries/b.sql", Some("mine\n"), Some("theirs\n"));
    t.clash(A, Some("mine 2\n"), Some("theirs 2\n"));
    t.clash("queries/b.sql", None, Some("theirs 2\n"));
    let mut look = vec![t.w.join(".git/dbento-conflicts")];
    let mut files = 0;
    while let Some(at) = look.pop() {
        if at.is_dir() {
            assert_eq!(mode(&at), 0o700, "{}", at.display());
            look.extend(fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()));
        } else {
            assert_eq!(mode(&at), 0o600, "{}", at.display());
            files += 1;
        }
    }
    assert_eq!(
        files, 8,
        "four conflicts with a text or mark and a note each"
    );
    let code = |rel: &str, at: usize| {
        let open = t.open().into_iter().filter(|c| c.path == rel);
        open.map(|c| c.code).nth(at).unwrap()
    };
    fs::set_permissions(t.w.join(A), fs::Permissions::from_mode(0o640)).unwrap();
    t.settle(A, keep_both().copy(code(A, 1))).unwrap();
    assert_eq!(mode(&t.w.join("queries/a_mine.sql")), plain);
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(mode(&t.w.join(A)), 0o640);
    let b = "queries/b.sql";
    let how = keep_mine().copy(code(b, 1));
    fs::remove_file(t.w.join(b)).unwrap();
    t.settle(b, how).unwrap();
    assert_eq!(mode(&t.w.join(b)), plain);
}

/// The files below `dir` that are no conflict's own, by name.
fn left(t: &Two) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut look = vec![t.w.join(".git/dbento-conflicts")];
    while let Some(at) = look.pop() {
        for entry in fs::read_dir(at).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                look.push(path);
            } else {
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                found.push((name, fs::read_to_string(&path).unwrap_or_default()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn files_an_editor_puts_beside_a_copy_are_no_conflict_and_are_never_deleted() {
    for name in [".a.sql.swp", ".DS_Store", "a.sql~", "#a.sql#", "z.sql"] {
        for how in [keep_mine(), keep_both(), take_theirs()] {
            let t = Two::new();
            t.clash(A, Some("mine\n"), Some("theirs\n"));
            let open = t.open();
            let copy = open[0].copy.clone().unwrap();
            fs::write(copy.with_file_name(name), "unsaved\n").unwrap();
            fs::create_dir(copy.with_file_name("folder")).unwrap();
            assert_eq!(t.open(), open, "{name}");
            let kept = [(name.to_owned(), "unsaved\n".to_owned())];
            t.settle(A, how.clone()).unwrap();
            assert!(t.open().is_empty(), "{name} {how:?}");
            assert_eq!(left(&t), kept, "{name} {how:?}");
            // Neither the next sync nor the next conflict minds it.
            t.sync();
            t.clash(A, Some("mine 2\n"), Some("theirs 2\n"));
            assert_eq!(t.saved(A), texts(&["mine 2\n"]), "{name}");
            t.settle(A, take_theirs()).unwrap();
            assert_eq!(left(&t), kept, "{name}");
        }
    }
}

#[test]
fn an_entry_without_its_own_file_is_damaged_whatever_else_is_in_it() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let copy = t.open()[0].copy.clone().unwrap();
    fs::rename(&copy, copy.with_file_name("b.sql")).unwrap();
    let store = crate::support::store(&t.sb, &t.w);
    let got = store.list(&t.sb.options()).unwrap();
    assert!(got.damaged[0].contains("is incomplete"), "{got:?}");
}

#[test]
fn a_copy_edited_where_it_is_counts_as_edited_and_has_a_new_code() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let old = t.open().remove(0);
    fs::write(old.copy.as_ref().unwrap(), "mine, edited\n").unwrap();
    let new = t.open().remove(0);
    assert_ne!(new.code, old.code);
    match t.settle(A, keep_mine().copy(old.code)) {
        Err(ResolveError::Several { codes, .. }) => {
            assert_eq!(codes, std::slice::from_ref(&new.code))
        }
        got => panic!("{got:?}"),
    }
    assert_eq!(read(&t.w, A).as_deref(), Some("theirs\n"));
    t.settle(A, keep_mine().copy(new.code)).unwrap();
    assert_eq!(read(&t.w, A).as_deref(), Some("mine, edited\n"));
    assert!(t.open().is_empty(), "it is settled");
}

#[test]
fn only_files_a_sync_carries_are_conflicts_of_a_released_version() {
    let t = Two::new();
    let (copies, _) = released(&t);
    let others = [
        "queries/.a.sql.swp",
        "queries/.DS_Store",
        "queries/._a.sql",
        "queries/a.sql~",
        "queries/#a.sql#",
        "notes.txt",
    ];
    for other in others.iter().chain(&[A, "queries/.hidden.sql"]) {
        write(&copies, other, "released\n");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("me@host.1", copies.join("queries/.#a.sql")).unwrap();
    let paths: Vec<String> = t.open().into_iter().map(|c| c.path).collect();
    assert_eq!(paths, ["queries/.hidden.sql", A]);
    t.settle(A, take_theirs()).unwrap();
    assert!(!copies.join(A).exists(), "it is settled");
    for other in others {
        assert!(copies.join(other).exists(), "{other} is not Dbento's");
    }
}

#[test]
fn a_team_file_with_windows_line_ends_is_still_the_team_s() {
    for by_attribute in [false, true] {
        let t = Two::new();
        if by_attribute {
            write(&t.w, ".git/info/attributes", "* text=auto\n");
        } else {
            t.sb.git(&t.w, &["config", "core.autocrlf", "true"]);
        }
        t.clash(A, Some("mine\n"), Some("theirs\r\n"));
        assert!(!t.open()[0].changed, "attribute {by_attribute}");
        t.settle(A, keep_mine()).unwrap();
        assert_eq!(read(&t.w, A).as_deref(), Some("mine\n"));
    }
}

#[test]
fn a_path_is_found_however_it_is_spelled() {
    let windows = if cfg!(windows) { "queries\\a.sql" } else { A };
    for rel in [
        "queries//a.sql",
        "./queries/a.sql",
        "queries/./a.sql",
        windows,
    ] {
        let t = Two::new();
        t.clash(A, Some("mine\n"), Some("theirs\n"));
        t.settle(rel, keep_mine()).unwrap();
        assert_eq!(read(&t.w, A).as_deref(), Some("mine\n"), "{rel}");
    }
    let t = Two::new();
    for rel in ["", ".", "../a.sql", "/a.sql", "queries/../a.sql"] {
        let got = t.settle(rel, take_theirs());
        assert!(
            matches!(got, Err(ResolveError::BadPath(_))),
            "{rel}: {got:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_released_copy_is_found_through_a_link_to_the_folder() {
    let t = Two::new();
    let (copies, _) = released(&t);
    write(&copies, A, "released\n");
    let link = t.sb.path().join("link");
    std::os::unix::fs::symlink(&t.w, &link).unwrap();
    assert_eq!(saved(&t.sb, &link, A), texts(&["released\n"]));
}

#[cfg(unix)]
#[test]
fn git_is_asked_twice_only_about_a_file_that_differs() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let log = t.sb.path().join("log");
    let body = format!(
        "case \" $* \" in *' hash-object '*) echo x >> '{}';; esac\nexec \"$real\" \"$@\"",
        log.display()
    );
    let opts = t.sb.wrapped(&body);
    let store = crate::support::store(&t.sb, &t.w);
    for (newer, calls) in [(None, 1), (Some("newer\n"), 3)] {
        if newer.is_some() {
            t.mine(A, newer);
        }
        assert_eq!(store.list(&opts).unwrap().open[0].changed, newer.is_some());
        let said = fs::read_to_string(&log).unwrap();
        assert_eq!(said.lines().count(), calls, "{newer:?}");
    }
}

#[cfg(unix)]
fn may_write(folder: &Path, may: bool) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = if may { 0o755 } else { 0o555 };
    fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn what_cannot_be_deleted_stops_neither_a_choice_nor_a_sync() {
    let t = Two::new();
    t.clash(A, Some("mine\n"), Some("theirs\n"));
    let copy = t.open()[0].copy.clone().unwrap();
    may_write(copy.parent().unwrap(), false);
    t.settle(A, take_theirs()).unwrap();
    assert!(t.open().is_empty(), "it is settled");
    t.mine("queries/new.sql", Some("new\n"));
    assert_eq!(t.sync(), SyncOutcome::Synced);
    t.clash(A, Some("mine 2\n"), Some("theirs 2\n"));
    t.settle(A, keep_mine()).unwrap();
    assert_eq!(t.sync(), SyncOutcome::Synced);
    // It goes as soon as it can.
    let mut held = Vec::new();
    for entry in fs::read_dir(t.w.join(".git/dbento-conflicts")).unwrap() {
        held.push(entry.unwrap().path());
    }
    assert_eq!(held.len(), 1, "{held:?}");
    may_write(&held[0].join("mine/queries"), true);
    t.sync();
    assert!(!held[0].exists(), "nothing is left over");
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_go_back_stops_the_sync_and_says_where_it_is() {
    let t = Two::new();
    let aside = t.w.join(".git/dbento-conflicts/moving-1");
    write(&aside, "about", "sum\nasked\n-\n");
    fs::create_dir_all(aside.join("old-/queries")).unwrap();
    let file = aside.join("old-").join(A);
    fs::rename(t.w.join(A), &file).unwrap();
    let folder = t.w.join("queries");
    may_write(&folder, false);
    let sync = || {
        let paths = StatePaths::in_dir(&t.sb.path().join("state"));
        sync_once(&binding(&t.w), "plk_testtoken123", &paths, &t.sb.options())
    };
    let got = sync().unwrap_err().to_string();
    may_write(&folder, true);
    let place = format!("It is in {}. Move it back yourself", file.display());
    assert!(got.starts_with(A) && got.contains(&place), "{got}");
    assert_eq!(sync().unwrap(), SyncOutcome::Synced);
    assert_eq!(read(&t.w, A).as_deref(), Some("select 1;\n"));
}
