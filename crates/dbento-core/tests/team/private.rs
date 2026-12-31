//! A file that a rule kept on this machine stays here once the rule is gone, whoever took it away
//! and however, until the user says that it goes to the team. Everything else syncs.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    BindingRecord, NoteTrouble, Role, StatePaths, SyncError, SyncOutcome, TeamFile, sync_once,
    team_held_back, team_keep_here, team_unsent,
};

use crate::deletes::{A, asks, bring_all_back, has, publish, remove, sync, synced, team};
use crate::support::{Sandbox, binding, read, write};

pub(crate) const RULES: &str = ".gitignore";
pub(crate) const HIDE: &str = "queries/private/\n";
pub(crate) const OWN: &str = "queries/private/own.sql";
pub(crate) const TWO: &str = "queries/private/two.sql";
pub(crate) const NOTE: &str = ".git/dbento-private";

/// Clone `w` of a team whose rules are `rules`, before Dbento ever synced it.
pub(crate) fn ruled(sb: &Sandbox, rules: &str) -> PathBuf {
    let w = team(sb, &[]);
    write(&w, RULES, rules);
    publish(sb, &w);
    w
}

/// The same with a private file, after a first sync.
pub(crate) fn hidden(sb: &Sandbox) -> PathBuf {
    let w = ruled(sb, HIDE);
    write(&w, OWN, "my own\n");
    synced(sb, &w);
    w
}

/// Binds `w` in the sandbox's state as `role`.
pub(crate) fn bind(sb: &Sandbox, w: &Path, role: &str) -> StatePaths {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let at = "https://potluck.test";
    let bound = BindingRecord::new(at, at, "ada", "t", "w", "main", role);
    let file = TeamFile::new(&paths.team);
    file.update(|d| d.put_binding(w, bound)).unwrap().unwrap();
    paths
}

/// The files a sync of `w` holds back.
#[track_caller]
pub(crate) fn held(sb: &Sandbox, w: &Path) -> Vec<String> {
    let note = fs::read(w.join(NOTE)).ok();
    let held = team_held_back(&bind(sb, w, "write"), w, &sb.options()).unwrap();
    assert!(
        fs::read(w.join(NOTE)).ok() == note,
        "a look at it wrote the note"
    );
    held.map(|held| held.paths()).unwrap_or_default()
}

/// The files that `w` tells are saved for the team but not sent.
#[track_caller]
pub(crate) fn unsent(sb: &Sandbox, w: &Path) -> Vec<String> {
    let unsent = team_unsent(&bind(sb, w, "write"), w, &sb.options()).unwrap();
    unsent.map(|unsent| unsent.paths()).unwrap_or_default()
}

pub(crate) fn bare(sb: &Sandbox) -> PathBuf {
    sb.path().join("origin.git")
}

/// Takes the server away until [`online`].
pub(crate) fn offline(sb: &Sandbox) -> PathBuf {
    let away = sb.path().join("off.git");
    fs::rename(bare(sb), &away).unwrap();
    away
}

pub(crate) fn online(sb: &Sandbox, away: PathBuf) {
    fs::rename(away, bare(sb)).unwrap();
}

/// A sync goes well, asks about just `paths` and has sent none of them, nor even stored one.
#[track_caller]
pub(crate) fn stays(sb: &Sandbox, w: &Path, paths: &[&str]) {
    synced(sb, w);
    assert_eq!(held(sb, w), paths, "asked about");
    for path in paths {
        assert!(!has(sb, &[path]), "{path} was sent");
        let id = sb.git(w, &["hash-object", "--", path]);
        let all = ["cat-file", "--batch-all-objects", "--batch-check"];
        assert!(!sb.git(w, &all).contains(id.trim()), "{path} was stored");
    }
}

/// A sync of `w` by a member who may only read.
#[track_caller]
pub(crate) fn reads(sb: &Sandbox, w: &Path) {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let reader = binding(w).with_role(Role::Read);
    let got = sync_once(&reader, "plk_testtoken123", &paths, &sb.options());
    assert_eq!(got.unwrap(), SyncOutcome::ReadOnly, "a reader");
}

#[test]
fn a_teammate_takes_the_rule_away() {
    for rules in [
        None,
        Some(""),
        Some("*.tmp\n"),
        Some("queries/private/\n!queries/private/\n"),
    ] {
        let sb = Sandbox::new();
        let w = hidden(&sb);
        let mate = sb.clone_as("mate");
        sb.teammate(&mate, RULES, rules);
        write(&w, TWO, "made since the last sync\n");
        write(&w, "queries/new.sql", "new\n");
        stays(&sb, &w, &[OWN, TWO]);
        assert!(has(&sb, &["queries/new.sql"]), "the rest goes");
        write(&w, A, "edited\n");
        stays(&sb, &w, &[OWN, TWO]);
        assert_eq!(sb.origin_show(A).as_deref(), Some("edited\n"));
    }
}

#[test]
fn a_teammate_takes_the_rule_away_while_there_is_something_to_merge() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    let mate = sb.clone_as("mate");
    write(&mate, A, "theirs\n");
    sb.teammate(&mate, RULES, Some("*.tmp\n"));
    write(&w, A, "mine\n");
    let got = sync(&sb, &w, &sb.options()).unwrap();
    assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
    assert_eq!(held(&sb, &w), [OWN]);
    stays(&sb, &w, &[OWN]);
}

#[test]
fn my_own_edit_takes_the_rule_away() {
    for rules in ["\n", "*.tmp\n", "queries/private/\n!queries/private/\n"] {
        let sb = Sandbox::new();
        let w = hidden(&sb);
        write(&w, TWO, "made since the last sync\n");
        write(&w, RULES, rules);
        write(&w, "queries/new.sql", "new\n");
        stays(&sb, &w, &[OWN, TWO]);
        assert_eq!(sb.origin_show(RULES).as_deref(), Some(rules));
        assert!(has(&sb, &["queries/new.sql"]));
    }
}

#[test]
fn a_file_made_right_after_the_rule_went_is_an_ordinary_one() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "*.local.sql\n");
    write(&w, "queries/a.local.sql", "mine\n");
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &["queries/a.local.sql"]);
    write(&w, "queries/b.local.sql", "new\n");
    stays(&sb, &w, &["queries/a.local.sql"]);
    assert!(has(&sb, &["queries/b.local.sql"]), "no rule ever hid it");
}

#[test]
fn a_rule_that_came_and_went_by_hand_pulls() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    synced(&sb, &w);
    sb.teammate(&mate, RULES, Some(HIDE));
    sb.git(&w, &["pull", "-q"]);
    write(&w, OWN, "my own\n");
    sb.teammate(&mate, RULES, Some("*.tmp\n"));
    sb.git(&w, &["pull", "-q"]);
    stays(&sb, &w, &[OWN]);
}

#[test]
fn a_rule_that_a_sync_brought_and_a_hand_pull_took() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, RULES, Some(HIDE));
    synced(&sb, &w);
    write(&w, OWN, "my own\n");
    sb.teammate(&mate, RULES, None);
    sb.git(&w, &["pull", "-q"]);
    stays(&sb, &w, &[OWN]);
}

#[test]
fn a_reader_who_may_write_later() {
    // How the rule comes and goes: by a sync or by hand.
    for (comes, goes) in [(true, true), (true, false), (false, true), (false, false)] {
        let sb = Sandbox::new();
        let w = team(&sb, &[]);
        let mate = sb.clone_as("mate");
        let pull = |by_sync: bool| {
            if by_sync {
                reads(&sb, &w);
            } else {
                sb.git(&w, &["pull", "-q"]);
            }
        };
        reads(&sb, &w);
        sb.teammate(&mate, RULES, Some(HIDE));
        pull(comes);
        write(&w, OWN, "my own\n");
        sb.teammate(&mate, RULES, None);
        pull(goes);
        let none = team_held_back(&bind(&sb, &w, "read"), &w, &sb.options());
        assert_eq!(none.unwrap(), None, "a reader is asked nothing");
        let note = read(&w, NOTE).unwrap_or_default();
        assert!(!note.contains("head "), "a reader's look judged: {note:?}");
        stays(&sb, &w, &[OWN]);
    }
}

#[test]
fn the_commit_judged_last_is_gone() {
    // By an amend, or a squash by hand, and git's own cleaning up.
    let sb = Sandbox::new();
    let w = hidden(&sb);
    write(&w, "queries/new.sql", "new\n");
    let away = (sb.path().join("origin.git"), sb.path().join("off.git"));
    fs::rename(&away.0, &away.1).unwrap();
    assert!(sync(&sb, &w, &sb.options()).is_err());
    fs::rename(&away.1, &away.0).unwrap();
    let judged = sb.rev(&w, "HEAD");
    write(&w, RULES, "*.tmp\n");
    sb.git(&w, &["commit", "-q", "--amend", "-am", "by hand"]);
    sb.git(&w, &["reflog", "expire", "--expire=now", "--all"]);
    sb.git(&w, &["gc", "-q", "--prune=now"]);
    let all = ["cat-file", "--batch-all-objects", "--batch-check"];
    assert!(!sb.git(&w, &all).contains(&judged), "it is not gone");
    write(&w, TWO, "never looked at\n");
    write(&w, "queries/more.sql", "more\n");
    stays(&sb, &w, &[OWN, TWO]);
    assert!(has(&sb, &["queries/new.sql", "queries/more.sql"]));
}

#[test]
fn joining_unsent_saves_takes_the_commit_judged_last_along() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    let away = (sb.path().join("origin.git"), sb.path().join("off.git"));
    fs::rename(&away.0, &away.1).unwrap();
    for text in ["one\n", "two\n"] {
        write(&w, A, text);
        assert!(sync(&sb, &w, &sb.options()).is_err());
    }
    fs::rename(&away.1, &away.0).unwrap();
    let before = sb.rev(&w, "HEAD");
    synced(&sb, &w);
    let head = sb.rev(&w, "HEAD");
    assert_ne!(before, head, "the two saves were not joined");
    let note = read(&w, NOTE).unwrap();
    assert!(note.contains(&format!("head {head}\0")), "{note:?}");
}

#[test]
fn the_branch_is_reset_behind_the_commit_judged_last() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    synced(&sb, &w);
    let before = sb.rev(&w, "HEAD");
    write(&w, RULES, HIDE);
    synced(&sb, &w);
    write(&w, OWN, "never looked at\n");
    sb.git(&w, &["reset", "-q", "--hard", &before]);
    sb.git(&w, &["push", "-qf", "origin", "main"]);
    stays(&sb, &w, &[OWN]);
}

#[cfg(unix)]
#[test]
fn what_was_hidden_becomes_something_else() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/x\n");
    std::os::unix::fs::symlink("/nowhere", w.join("queries/x")).unwrap();
    synced(&sb, &w);
    fs::remove_file(w.join("queries/x")).unwrap();
    write(&w, "queries/x/own.sql", "mine\n");
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &["queries/x/own.sql"]);

    let sb = Sandbox::new();
    let w = hidden(&sb);
    fs::remove_dir_all(w.join("queries/private")).unwrap();
    write(&w, "queries/private", "a file now\n");
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &["queries/private"]);
}

#[test]
fn what_was_away_while_the_rule_went() {
    for folder in ["queries/private", "queries"] {
        let sb = Sandbox::new();
        let w = hidden(&sb);
        let away = sb.path().join("away");
        fs::rename(w.join(folder), &away).unwrap();
        if folder == "queries" {
            // The team's own file has to be there.
            write(&w, A, "select 1;\n");
        }
        write(&w, RULES, "*.tmp\n");
        stays(&sb, &w, &[]);
        if folder == "queries" {
            fs::remove_dir_all(w.join(folder)).unwrap();
        }
        fs::rename(&away, w.join(folder)).unwrap();
        stays(&sb, &w, &[OWN]);
    }
}

#[test]
fn a_rule_that_moves_or_comes_back_asks_nothing_until_it_goes_for_good() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    let nested = "queries/.gitignore";
    write(&w, nested, "private/\n");
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[]);
    remove(&w, &[nested]);
    write(&w, RULES, HIDE);
    stays(&sb, &w, &[]);
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[OWN]);
    write(&w, RULES, HIDE);
    stays(&sb, &w, &[]);
    assert!(!has(&sb, &[OWN]));
}

#[test]
fn a_first_sync_judges_by_every_rule_there_ever_was() {
    // The edit is pending, or was pulled already.
    for pulled in [false, true] {
        let sb = Sandbox::new();
        let w = ruled(&sb, HIDE);
        write(&w, OWN, "my own\n");
        write(&w, "queries/new.sql", "new\n");
        if pulled {
            let mate = sb.clone_as("mate");
            sb.teammate(&mate, RULES, None);
            sb.git(&w, &["pull", "-q"]);
        } else {
            write(&w, RULES, "*.tmp\n");
        }
        stays(&sb, &w, &[OWN]);
        assert!(has(&sb, &["queries/new.sql"]));
    }
}

#[test]
fn a_rule_of_a_nested_folder_counts_from_there() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    write(&w, "queries/pg/.gitignore", "/private/\n");
    publish(&sb, &w);
    write(&w, "queries/pg/private/own.sql", "mine\n");
    write(&w, "queries/pg/deep/private/x.sql", "never hidden\n");
    write(&w, "queries/pg/.gitignore", "*.tmp\n");
    stays(&sb, &w, &["queries/pg/private/own.sql"]);
    assert!(has(&sb, &["queries/pg/deep/private/x.sql"]));
}

#[test]
fn a_file_let_through_by_a_narrower_rule_goes() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/private/*\n!queries/private/pub.sql\n");
    write(&w, OWN, "my own\n");
    write(&w, "queries/private/pub.sql", "shared\n");
    stays(&sb, &w, &[]);
    assert!(has(&sb, &["queries/private/pub.sql"]));
    write(&w, RULES, "*.tmp\n");
    write(&w, TWO, "made since\n");
    stays(&sb, &w, &[OWN, TWO]);
}

#[cfg(unix)]
#[test]
fn names_that_git_or_a_disk_could_take_for_others() {
    use std::os::unix::ffi::OsStrExt as _;
    // A folder that changes case.
    let sb = Sandbox::new();
    let w = hidden(&sb);
    fs::rename(w.join("queries/private"), w.join("queries/PRIVATE")).unwrap();
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &["queries/PRIVATE/own.sql"]);

    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/odd/*\n");
    let names = [&b"[*?.sql"[..], b"a\nb.sql", b"sp ace \".sql", b"\xffx.sql"];
    for name in names {
        write(&w, "queries/odd/x", "");
        fs::write(
            w.join("queries/odd")
                .join(std::ffi::OsStr::from_bytes(name)),
            "x\n",
        )
        .unwrap();
    }
    fs::remove_file(w.join("queries/odd/x")).unwrap();
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    // A new one beside them, that the pattern in a name would match.
    write(&w, "queries/plain.sql", "new\n");
    synced(&sb, &w);
    assert_eq!(held(&sb, &w).len(), names.len(), "{:?}", held(&sb, &w));
    let there = crate::deletes::origin(&sb);
    assert!(!there.iter().any(|path| path.contains("odd")), "{there:?}");
    assert!(has(&sb, &["queries/plain.sql"]));
}

#[test]
fn each_work_tree_has_a_note_of_its_own() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    let linked = sb.path().join("linked");
    let to = linked.to_str().unwrap();
    sb.git(&w, &["switch", "-q", "--detach"]);
    sb.git(&w, &["worktree", "add", "-q", to, "main"]);
    write(&linked, OWN, "in the other\n");
    write(&linked, RULES, "*.tmp\n");
    stays(&sb, &linked, &[OWN]);
    assert!(w.join(".git/worktrees/linked/dbento-private").is_file());
    sb.git(&w, &["pull", "-q", "origin", "main"]);
    assert_eq!(held(&sb, &w), [OWN]);
}

#[test]
fn what_i_add_by_hand_goes() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    write(&w, TWO, "two\n");
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[OWN, TWO]);
    sb.git(&w, &["add", TWO]);
    stays(&sb, &w, &[OWN]);
    assert!(has(&sb, &[TWO]));
    sb.git(&w, &["add", "-A"]);
    sb.git(&w, &["commit", "-qm", "by hand"]);
    stays(&sb, &w, &[]);
    assert!(has(&sb, &[OWN]));
}

#[test]
fn a_line_taken_out_of_the_exclude_file_asks_once() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    write(&w, ".git/info/exclude", "queries/private/\n");
    write(&w, OWN, "my own\n");
    synced(&sb, &w);
    write(&w, ".git/info/exclude", "");
    stays(&sb, &w, &[OWN]);
}

#[test]
fn a_kept_file_is_neither_sent_nor_asked_about() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[OWN]);
    let note = read(&w, NOTE).unwrap();
    write(
        &w,
        NOTE,
        &note.replace("? queries/private/", "k queries/private/"),
    );
    for n in 0..5 {
        write(&w, &format!("queries/{n}.sql"), "new\n");
        write(&w, &format!("queries/private/{n}.sql"), "mine\n");
        stays(&sb, &w, &[]);
        assert!(has(&sb, &[&format!("queries/{n}.sql")]));
        assert!(!has(&sb, &[&format!("queries/private/{n}.sql")]));
    }
    assert!(!has(&sb, &[OWN]));
}

#[test]
fn databases_keys_and_swap_files_are_not_noted() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "*.db\n*.pem\n*.swp\n*~\n*.local.sql\n");
    for rel in ["x.db", "id.pem", ".a.sql.swp", "a.sql~", "a.local.sql"] {
        write(&w, &format!("queries/{rel}"), "x\n");
    }
    write(&w, "queries/old~/in.db/x.sql", "x\n");
    write(&w, "queries/old~/a.sql", "x\n");
    synced(&sb, &w);
    let note = read(&w, NOTE).unwrap();
    let mut noted: Vec<&str> = note.split('\0').filter(|r| r.starts_with("? ")).collect();
    noted.sort_unstable();
    assert_eq!(noted, ["? queries/a.local.sql", "? queries/old~/"]);
}

#[test]
fn a_note_that_cannot_be_used_stops_the_save() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    let whole = read(&w, NOTE).unwrap();
    write(&w, RULES, "*.tmp\n");
    write(&w, "queries/new.sql", "new\n");
    let refused = |why: &NoteTrouble| {
        let got = sync(&sb, &w, &sb.options()).unwrap_err();
        let told = got.to_string();
        let SyncError::PrivateNote { path, why: found } = got else {
            panic!("{told}");
        };
        assert_eq!(&found, why);
        assert!(path.ends_with(NOTE) && told.contains(NOTE), "{told}");
        assert!(!has(&sb, &["queries/new.sql"]) && !has(&sb, &[OWN]));
    };
    for (text, why) in [
        (&whole[..whole.len() - 5], NoteTrouble::Damaged),
        ("", NoteTrouble::Damaged),
        ("2\0what\0", NoteTrouble::Newer),
    ] {
        write(&w, NOTE, text);
        refused(&why);
        assert_eq!(read(&w, NOTE).as_deref(), Some(text), "it was written over");
    }
    write(&w, NOTE, &whole);
    stays(&sb, &w, &[OWN]);
    assert!(has(&sb, &["queries/new.sql"]));
}

#[test]
fn a_note_that_cannot_be_written_stops_the_save() {
    let sb = Sandbox::new();
    let w = ruled(&sb, HIDE);
    write(&w, OWN, "my own\n");
    write(&w, "queries/new.sql", "new\n");
    // A folder stands where the note is written first.
    fs::create_dir(w.join(".git/dbento-private.tmp")).unwrap();
    let got = sync(&sb, &w, &sb.options()).unwrap_err();
    let SyncError::PrivateNote { why, .. } = &got else {
        panic!("{got:?}");
    };
    assert!(matches!(why, NoteTrouble::Unwritable(_)), "{got}");
    assert!(!has(&sb, &["queries/new.sql"]));
    fs::remove_dir(w.join(".git/dbento-private.tmp")).unwrap();
    synced(&sb, &w);
    assert!(has(&sb, &["queries/new.sql"]));
}

#[test]
fn a_question_about_a_lost_gitignore_names_no_kept_file_and_its_yes_sends_what_it_named() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/private/\nqueries/kept/\n");
    write(&w, OWN, "my own\n");
    write(&w, "queries/kept/k.sql", "kept\n");
    synced(&sb, &w);
    let note = read(&w, NOTE).unwrap();
    write(
        &w,
        NOTE,
        &note.replace("? queries/kept/", "k queries/kept/"),
    );
    remove(&w, &[RULES]);
    let asked = asks(&sb, &w, &sb.options(), &[RULES]);
    assert_eq!(asked.follows(), [OWN]);
    let yes = sb.options().delete_for_everyone(asked);
    let got = sync(&sb, &w, &yes);
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert!(has(&sb, &[OWN]) && !has(&sb, &["queries/kept/k.sql"]));
    write(&w, TWO, "an ordinary file now\n");
    stays(&sb, &w, &[]);
    assert!(has(&sb, &[TWO]) && !has(&sb, &["queries/kept/k.sql"]));
}

#[test]
fn bringing_a_lost_gitignore_back_leaves_no_question() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    remove(&w, &[RULES]);
    asks(&sb, &w, &sb.options(), &[RULES]);
    let back = bring_all_back(&sb, &w, &sb.options()).unwrap();
    assert_eq!(back.paths, [RULES]);
    stays(&sb, &w, &[]);
    assert!(!has(&sb, &[OWN]));
}

#[test]
fn a_held_file_never_passes_for_a_team_file_that_moved() {
    let sb = Sandbox::new();
    let more: Vec<String> = (0..4).map(|n| format!("queries/{n}.sql")).collect();
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    let w = team(&sb, &more);
    write(&w, RULES, HIDE);
    publish(&sb, &w);
    let all = [&more[..], &[A]].concat();
    for path in &all {
        let text = read(&w, path).unwrap();
        write(&w, &path.replace("queries/", "queries/private/"), &text);
    }
    synced(&sb, &w);
    // The rule goes by an edit, so it is not lost, and the team's files with it.
    write(&w, RULES, "*.tmp\n");
    remove(&w, &all);
    let mut sorted = all.clone();
    sorted.sort_unstable();
    let asked = asks(&sb, &w, &sb.options(), &sorted);
    assert_eq!(asked.follows(), [""; 0]);
}

#[cfg(unix)]
#[test]
fn a_sync_stopped_at_any_call_never_sends_a_private_file() {
    use crate::support::{Settled, alone_wrapped, at_every_call};
    alone_wrapped(|| {
        let ready = Sandbox::new();
        let w = hidden(&ready);
        let mate = ready.clone_as("mate");
        ready.teammate(&mate, RULES, Some("*.tmp\n"));
        write(&w, TWO, "made since\n");
        write(&w, "queries/new.sql", "new\n");
        let body = |sb: &Sandbox, at: usize, after: bool| {
            let work = if after { "\"$real\" \"$@\";" } else { "" };
            format!(
                "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1)); echo $n > \"$P/n\"\n\
                 if [ $n = {at} ]; then {work} exit 143; fi\n\
                 [ {at} != 0 ] && [ $n -gt {at} ] && exit 143\nexec \"$real\" \"$@\"",
                sb.path().display()
            )
        };
        let count = ready.copy(&["w", "mate"]);
        let got = sync(
            &count,
            &count.path().join("w"),
            &count.wrapped(&body(&count, 0, false)),
        );
        assert_eq!(got.unwrap(), SyncOutcome::Synced);
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
        assert!(calls > 20, "{calls}");
        let settled = Settled::default();
        at_every_call(calls, |at, after| {
            let sb = ready.copy(&["w", "mate"]);
            let w = sb.path().join("w");
            let _ = sync(&sb, &w, &sb.wrapped(&body(&sb, at, after)));
            assert!(!has(&sb, &[OWN]) && !has(&sb, &[TWO]), "call {at}, {after}");
            if settled.is_new(&sb, &w) {
                stays(&sb, &w, &[OWN, TWO]);
                assert!(has(&sb, &["queries/new.sql"]), "call {at}, {after}");
            }
        });
    });
}

pub(crate) mod renamed {
    use std::time::{Duration, Instant};

    use dbento_core::{Edit, EditPlan, FolderSyncError, GitOptions, Workspace, plan_edit};
    use dbento_core::{PrivateHold, team_carry_private};

    use super::*;

    pub(crate) const LITE: &str =
        "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"a.db\"\n";
    const RULE: &str = "queries/lite/private/\n";
    const OLD: &str = "queries/lite/private/own.sql";
    const NEW: &str = "queries/next/private/own.sql";

    /// A synced workspace with a connection `lite` and the private file `OLD` below its queries.
    fn lite(sb: &Sandbox, rules: &str) -> PathBuf {
        let w = ruled(sb, rules);
        write(&w, "dbento.toml", LITE);
        write(&w, "queries/lite/all.sql", "all\n");
        write(&w, OLD, "my own\n");
        synced(sb, &w);
        w
    }

    /// The rename of `lite` in `w` to `next`.
    fn plan(w: &Path) -> EditPlan {
        plan_of(w, "lite", "next")
    }

    /// The rename of the connection `old` of `w` to `new`.
    pub(crate) fn plan_of(w: &Path, old: &str, new: &str) -> EditPlan {
        let ws = Workspace::open(w).unwrap();
        let edit = Edit::PutConnection {
            previous: Some(old.into()),
            name: new.into(),
            spec: ws.connection_spec(old).unwrap(),
        };
        plan_edit(&ws, &edit).unwrap()
    }

    pub(crate) fn carry(
        sb: &Sandbox,
        w: &Path,
        plan: &EditPlan,
        opts: &GitOptions,
    ) -> Result<PrivateHold, FolderSyncError> {
        team_carry_private(&bind(sb, w, "write"), plan, opts)
    }

    fn rename(sb: &Sandbox, w: &Path) {
        rename_from(sb, w, "lite", "next");
    }

    /// Renames the connection `old` of `w` to `new`, as the app does.
    pub(crate) fn rename_from(sb: &Sandbox, w: &Path, old: &str, new: &str) {
        let plan = plan_of(w, old, new);
        let hold = carry(sb, w, &plan, &sb.options()).unwrap();
        plan.apply().unwrap();
        plan.move_queries().unwrap();
        drop(hold);
    }

    #[test]
    fn a_private_file_stays_private_under_the_new_name() {
        for noted in [true, false] {
            let sb = Sandbox::new();
            let w = lite(&sb, RULE);
            if !noted {
                fs::remove_file(w.join(NOTE)).unwrap();
            }
            rename(&sb, &w);
            stays(&sb, &w, &[NEW]);
            assert!(has(&sb, &["queries/next/all.sql"]), "the rest moves");
            assert!(!has(&sb, &["queries/lite/all.sql"]));
            // And under the next one.
            write(&w, "queries/new.sql", "new\n");
            stays(&sb, &w, &[NEW]);
        }
    }

    #[test]
    fn a_rule_gone_since_the_last_sync_still_counts() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        // Without the note, only the commits know the rule.
        fs::remove_file(w.join(NOTE)).unwrap();
        write(&w, RULES, "*.tmp\n");
        rename(&sb, &w);
        stays(&sb, &w, &[NEW]);
    }

    #[test]
    fn an_answer_goes_along() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        let note = fs::read_to_string(w.join(NOTE)).unwrap();
        fs::write(w.join(NOTE), note.replace("? ", "k ")).unwrap();
        rename(&sb, &w);
        synced(&sb, &w);
        assert_eq!(held(&sb, &w), [""; 0]);
        assert!(!has(&sb, &[NEW]) && w.join(NEW).exists());
    }

    #[test]
    fn a_no_after_a_rename_takes_back_what_a_yes_had_saved() {
        for (saved, no) in [(false, true), (true, true), (true, false)] {
            let sb = Sandbox::new();
            let w = lite(&sb, RULE);
            write(&w, RULES, "*.tmp\n");
            stays(&sb, &w, &[OLD]);
            let paths = bind(&sb, &w, "write");
            let yes = team_held_back(&paths, &w, &sb.options()).unwrap().unwrap();
            let away = offline(&sb);
            sync(&sb, &w, &sb.options().share(yes)).unwrap_err();
            assert_eq!(unsent(&sb, &w), [OLD]);
            rename(&sb, &w);
            if saved {
                sync(&sb, &w, &sb.options()).unwrap_err();
            }
            assert_eq!(unsent(&sb, &w), [NEW], "saved {saved}");
            assert_eq!(held(&sb, &w), [""; 0]);
            if no {
                team_keep_here(&paths, &w, &sb.options()).unwrap().unwrap();
                assert_eq!(unsent(&sb, &w), [""; 0]);
            }
            online(&sb, away);
            synced(&sb, &w);
            assert_eq!(has(&sb, &[NEW]), !no);
            assert!(has(&sb, &["queries/next/all.sql"]));
            assert!(!has(&sb, &["queries/lite/all.sql"]) && !has(&sb, &[OLD]));
            assert_eq!(sb.stored(&bare(&sb), "my own\n"), !no, "saved {saved}");
            assert_eq!(held(&sb, &w), [""; 0]);
            assert_eq!(read(&w, NEW).as_deref(), Some("my own\n"));
        }
    }

    #[test]
    fn a_reader_carries_as_well() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        let plan = plan(&w);
        let hold = team_carry_private(&bind(&sb, &w, "read"), &plan, &sb.options()).unwrap();
        plan.apply().unwrap();
        plan.move_queries().unwrap();
        drop(hold);
        stays(&sb, &w, &[NEW]);
    }

    #[test]
    fn without_a_note_nothing_may_move() {
        let sb = Sandbox::new();
        let w = lite(&sb, "*.tmp\n");
        write(&w, RULES, &format!("*.tmp\n{RULE}"));
        write(&w, "queries/lite/private/two.sql", "two\n");
        fs::create_dir(w.join(".git/dbento-private.tmp")).unwrap();
        let plan = plan(&w);
        let got = carry(&sb, &w, &plan, &sb.options()).unwrap_err();
        assert!(
            matches!(got, FolderSyncError::Sync(SyncError::PrivateNote { .. })),
            "{got:?}"
        );
        fs::remove_dir(w.join(".git/dbento-private.tmp")).unwrap();
        let state = StatePaths::in_dir(&sb.path().join("state"));
        fs::write(&state.team, "no team file\n").unwrap();
        let got = team_carry_private(&state, &plan, &sb.options()).unwrap_err();
        assert!(matches!(got, FolderSyncError::File(_)), "{got:?}");
    }

    #[test]
    fn a_file_of_the_team_s_in_a_private_folder_goes_along_to_the_new_name() {
        const SHARED: &str = "queries/lite/private/shared.sql";
        const THERE: &str = "queries/next/private/shared.sql";
        for kept in [true, false] {
            let sb = Sandbox::new();
            let w = lite(&sb, RULE);
            write(&w, SHARED, "the team's\n");
            write(&w, RULES, "*.tmp\n");
            stays(&sb, &w, &[OLD, SHARED]);
            if kept {
                keep(&w);
            }
            sb.git(&w, &["add", SHARED]);
            synced(&sb, &w);
            assert!(has(&sb, &[SHARED]));
            rename(&sb, &w);
            let asked: &[&str] = if kept { &[] } else { &[NEW] };
            for _ in 0..2 {
                synced(&sb, &w);
                assert_eq!(held(&sb, &w), asked);
                assert!(has(&sb, &[THERE]) && !has(&sb, &[SHARED]), "kept: {kept}");
                assert!(!has(&sb, &[NEW]));
            }
            // The way through was for that file and that once.
            sb.git(&w, &["rm", "-q", THERE]);
            synced(&sb, &w);
            write(&w, THERE, "my own\n");
            synced(&sb, &w);
            assert!(!has(&sb, &[THERE]));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_way_through_is_for_that_very_name() {
        const SHARED: &str = "queries/lite/private/OWN.sql";
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        write(&w, SHARED, "the team's\n");
        write(&w, RULES, "*.tmp\n");
        synced(&sb, &w);
        sb.git(&w, &["add", SHARED]);
        synced(&sb, &w);
        assert!(has(&sb, &[SHARED]) && !has(&sb, &[OLD]), "the set-up");
        rename(&sb, &w);
        synced(&sb, &w);
        assert!(has(&sb, &["queries/next/private/OWN.sql"]));
        assert!(!has(&sb, &[NEW]), "the private file was sent");
    }

    #[test]
    fn the_team_keeps_its_file_when_the_move_is_made_by_hand_later() {
        const SHARED: &str = "queries/lite/private/shared.sql";
        for kept in [true, false] {
            let sb = Sandbox::new();
            let w = lite(&sb, RULE);
            write(&w, SHARED, "the team's\n");
            write(&w, RULES, "*.tmp\n");
            synced(&sb, &w);
            if kept {
                keep(&w);
            }
            sb.git(&w, &["add", SHARED]);
            synced(&sb, &w);
            let plan = plan(&w);
            let hold = carry(&sb, &w, &plan, &sb.options()).unwrap();
            plan.apply().unwrap();
            drop(hold);
            synced(&sb, &w);
            fs::rename(w.join("queries/lite"), w.join("queries/next")).unwrap();
            synced(&sb, &w);
            assert!(!has(&sb, &[NEW]));
            assert!(
                has(&sb, &["queries/next/private/shared.sql"]) || has(&sb, &[SHARED]),
                "the team lost its file (kept: {kept})"
            );
        }
    }

    #[test]
    fn a_move_that_never_came_lets_no_file_of_mine_through_at_that_name() {
        const SHARED: &str = "queries/lite/private/shared.sql";
        const THERE: &str = "queries/next/private/shared.sql";
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        write(&w, SHARED, "the team's\n");
        write(&w, RULES, "*.tmp\n");
        synced(&sb, &w);
        sb.git(&w, &["add", SHARED]);
        synced(&sb, &w);
        drop(carry(&sb, &w, &plan(&w), &sb.options()).unwrap());
        // The team's file is still where it was, so this is another one.
        write(&w, THERE, "my own\n");
        stays(&sb, &w, &[OLD, THERE]);
        // Nor once that file is gone for good.
        fs::remove_file(w.join(THERE)).unwrap();
        remove(&w, &[SHARED]);
        synced(&sb, &w);
        assert!(!has(&sb, &[SHARED]));
        write(&w, THERE, "my own\n");
        stays(&sb, &w, &[OLD, THERE]);
    }

    #[test]
    fn a_second_rename_before_any_sync_takes_the_team_s_file_along() {
        const SHARED: &str = "queries/lite/private/shared.sql";
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        write(&w, SHARED, "the team's\n");
        write(&w, RULES, "*.tmp\n");
        synced(&sb, &w);
        sb.git(&w, &["add", SHARED]);
        synced(&sb, &w);
        rename(&sb, &w);
        let ws = Workspace::open(&w).unwrap();
        let edit = Edit::PutConnection {
            previous: Some("next".into()),
            name: "last".into(),
            spec: ws.connection_spec("next").unwrap(),
        };
        let again = plan_edit(&ws, &edit).unwrap();
        let hold = carry(&sb, &w, &again, &sb.options()).unwrap();
        again.apply().unwrap();
        again.move_queries().unwrap();
        drop(hold);
        stays(&sb, &w, &["queries/last/private/own.sql"]);
        assert!(has(&sb, &["queries/last/private/shared.sql"]) && !has(&sb, &[SHARED]));
    }

    #[test]
    fn a_private_folder_of_a_connection_whose_name_dbento_keeps_here_stays_private() {
        // Such a name keeps its whole folder here, so the advice to rename it frees that.
        const JOURNAL: &str = "queries/my-journal/private/own.sql";
        let sb = Sandbox::new();
        let w = ruled(&sb, "queries/my-journal/private/\n");
        write(&w, "dbento.toml", &LITE.replace(".lite]", ".my-journal]"));
        write(&w, "queries/my-journal/all.sql", "all\n");
        write(&w, JOURNAL, "my own\n");
        synced(&sb, &w);
        assert!(!has(&sb, &["queries/my-journal/all.sql"]), "the set-up");
        rename_from(&sb, &w, "my-journal", "next");
        // Nobody has said yet that the other query goes either.
        stays(&sb, &w, &["queries/next/all.sql", NEW]);
        let asked = team_held_back(&bind(&sb, &w, "write"), &w, &sb.options());
        let yes = sb.options().share(asked.unwrap().unwrap());
        sync(&sb, &w, &yes).unwrap();
        assert!(has(&sb, &["queries/next/all.sql", NEW]));
        stays(&sb, &w, &[]);
    }

    pub(crate) const SIDE: &str = "*.db\n*-journal\n*-wal\n*-shm\n";

    /// A synced workspace whose only connection is `name`, with the rules `rules`.
    pub(crate) fn called(sb: &Sandbox, rules: &str, name: &str) -> PathBuf {
        let w = ruled(sb, rules);
        write(
            &w,
            "dbento.toml",
            &LITE.replace(".lite]", &format!(".{name}]")),
        );
        synced(sb, &w);
        w
    }

    /// The files the team has in the folder `folder` of `queries/`, by their names.
    pub(crate) fn team_has(sb: &Sandbox, folder: &str) -> Vec<String> {
        let folder = format!("queries/{folder}/");
        let all = crate::deletes::origin(sb).into_iter();
        all.filter_map(|path| path.strip_prefix(&folder).map(str::to_owned))
            .collect()
    }

    #[test]
    fn what_only_the_old_name_kept_here_is_asked_about_under_the_new_one() {
        for rules in [SIDE, "*.tmp\n"] {
            for shared in [true, false] {
                let sb = Sandbox::new();
                let w = called(&sb, rules, "trade-journal");
                let old = |name: &str| format!("queries/trade-journal/{name}");
                if shared {
                    write(&w, &old("shared.sql"), "the team's\n");
                    sb.git(&w, &["add", "-f", &old("shared.sql")]);
                }
                synced(&sb, &w);
                for name in ["ledger", "notes.txt", "LEDGER.DB", "sub/new.sql", "x.db"] {
                    write(&w, &old(name), &format!("{name}\n"));
                }
                rename_from(&sb, &w, "trade-journal", "live");
                let new = |name: &str| format!("queries/live/{name}");
                let waits = ["LEDGER.DB", "ledger", "notes.txt", "sub/new.sql"].map(new);
                let waits = waits.each_ref().map(String::as_str);
                for _ in 0..2 {
                    stays(&sb, &w, &waits);
                    let team: &[&str] = if shared { &["shared.sql"] } else { &[] };
                    assert_eq!(team_has(&sb, "live"), team, "{rules}");
                    assert_eq!(team_has(&sb, "trade-journal"), [""; 0]);
                }
                // A teammate gets no more than that.
                let mate = sb.clone_as("mate");
                synced(&sb, &mate);
                assert_eq!(read(&mate, &new("shared.sql")).is_some(), shared);
                assert_eq!(read(&mate, &new("ledger")), None);
                let asked = team_held_back(&bind(&sb, &w, "write"), &w, &sb.options());
                sync(&sb, &w, &sb.options().share(asked.unwrap().unwrap())).unwrap();
                assert!(has(&sb, &waits) && !has(&sb, &[&new("x.db")]));
                stays(&sb, &w, &[]);
            }
        }
    }

    #[test]
    fn once_a_connection_is_renamed_only_what_was_there_is_asked_about() {
        for rules in [SIDE, "*.tmp\n"] {
            for shared in [true, false] {
                let sb = Sandbox::new();
                let w = called(&sb, rules, "trade-journal");
                let (old, new) = (
                    |name: &str| format!("queries/trade-journal/{name}"),
                    |name: &str| format!("queries/live/{name}"),
                );
                if shared {
                    write(&w, &old("shared.sql"), "the team's\n");
                    sb.git(&w, &["add", "-f", &old("shared.sql")]);
                }
                write(&w, &old("kept.sql"), "kept\n");
                stays(&sb, &w, &[&old("kept.sql")]);
                let paths = bind(&sb, &w, "write");
                team_keep_here(&paths, &w, &sb.options()).unwrap().unwrap();
                write(&w, &old("open.sql"), "open\n");
                stays(&sb, &w, &[&old("open.sql")]);
                rename_from(&sb, &w, "trade-journal", "live");
                write(&w, &new("later.sql"), "later\n");
                for _ in 0..2 {
                    stays(&sb, &w, &[&new("open.sql")]);
                    assert!(has(&sb, &[&new("later.sql")]), "{rules} {shared}");
                }
                let kept = dbento_core::team_kept(&paths, &w, &sb.options()).unwrap();
                assert_eq!(kept.unwrap().paths(), [new("kept.sql")]);
                assert!(!has(&sb, &[&new("kept.sql")]));
                let asked = team_held_back(&paths, &w, &sb.options()).unwrap().unwrap();
                sync(&sb, &w, &sb.options().share(asked)).unwrap();
                assert!(has(&sb, &[&new("open.sql")]));
                stays(&sb, &w, &[]);
            }
        }
    }

    #[test]
    fn a_rule_of_the_user_s_inside_such_a_folder_makes_new_files_wait_after_the_rename() {
        let own = "queries/trade-journal/private/\n";
        for (at, text) in [
            (RULES, format!("{SIDE}{own}")),
            (RULES, format!("{own}{SIDE}")),
            (".git/info/exclude", own.to_owned()),
            ("queries/.gitignore", "trade-journal/private/\n".to_owned()),
            ("queries/trade-journal/.gitignore", "private/\n".to_owned()),
        ] {
            let sb = Sandbox::new();
            let w = called(&sb, SIDE, "trade-journal");
            write(&w, at, &text);
            write(&w, "queries/trade-journal/private/own.sql", "my own\n");
            synced(&sb, &w);
            rename_from(&sb, &w, "trade-journal", "live");
            if at == "queries/trade-journal/.gitignore" {
                fs::remove_file(w.join("queries/live/.gitignore")).unwrap();
            }
            write(&w, "queries/live/private/later.sql", "my own too\n");
            synced(&sb, &w);
            for name in ["own.sql", "later.sql"] {
                let path = format!("queries/live/private/{name}");
                assert!(held(&sb, &w).contains(&path), "{at}: {name}");
                assert!(!has(&sb, &[&path]), "{at}: {name}");
            }
        }
    }

    #[test]
    fn the_team_s_files_follow_to_a_name_that_is_kept_here_and_back() {
        // Enough files that a sync would ask if they passed for deleted.
        let files: Vec<String> = (0..6).map(|n| format!("{n}.sql")).collect();
        for rules in [SIDE, "*.tmp\n"] {
            for synced_between in [true, false] {
                let sb = Sandbox::new();
                let w = called(&sb, rules, "pg");
                for name in &files {
                    write(&w, &format!("queries/pg/{name}"), &format!("{name}\n"));
                }
                synced(&sb, &w);
                let mate = sb.clone_as("mate");
                write(&w, "queries/pg/mine.sql", "mine\n");
                write(&w, "queries/pg/notes.txt", "mine too\n");
                rename_from(&sb, &w, "pg", "trade-journal");
                if synced_between {
                    for _ in 0..2 {
                        stays(&sb, &w, &["queries/trade-journal/mine.sql"]);
                        assert_eq!(team_has(&sb, "trade-journal"), files, "{rules}");
                        assert_eq!(team_has(&sb, "pg"), [""; 0]);
                    }
                    write(&w, "queries/trade-journal/0.sql", "edited\n");
                    synced(&sb, &w);
                    synced(&sb, &mate);
                    let theirs = read(&mate, "queries/trade-journal/0.sql");
                    assert_eq!(theirs.as_deref(), Some("edited\n"));
                    assert_eq!(read(&mate, "queries/pg/0.sql"), None);
                }
                rename_from(&sb, &w, "trade-journal", "pg");
                stays(&sb, &w, &["queries/pg/mine.sql", "queries/pg/notes.txt"]);
                assert_eq!(team_has(&sb, "pg"), files, "{rules}");
                assert_eq!(team_has(&sb, "trade-journal"), [""; 0]);
                synced(&sb, &mate);
                assert!(read(&mate, "queries/pg/5.sql").is_some());
                assert_eq!(read(&mate, "queries/pg/mine.sql"), None);
            }
        }
    }

    #[test]
    fn a_database_the_team_has_follows_its_connection_and_mine_beside_it_does_not() {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        write(&w, "queries/pg/seed.db", "rows\n");
        sb.git(&w, &["add", "-f", "queries/pg/seed.db"]);
        synced(&sb, &w);
        write(&w, "queries/pg/own.db", "my rows\n");
        rename_from(&sb, &w, "pg", "next");
        stays(&sb, &w, &[]);
        assert_eq!(team_has(&sb, "next"), ["seed.db"]);
        assert_eq!(team_has(&sb, "pg"), [""; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn a_second_rename_after_a_stopped_save_takes_the_team_s_files_along() {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        write(&w, "queries/pg/a.sql", "the team's\n");
        synced(&sb, &w);
        rename_from(&sb, &w, "pg", "trade-journal");
        let gone = "case \" $* \" in *' update-index --add '*) \"$real\" \"$@\"; \
                    [ -n \"$GIT_INDEX_FILE\" ] || touch \"$fake/off\"; exit 0;; esac\n\
                    [ -e \"$fake/off\" ] && exit 143\nexec \"$real\" \"$@\"";
        sync(&sb, &w, &sb.wrapped(gone)).unwrap_err();
        let staged = sb.git(&w, &["diff", "--cached", "--name-only", "--no-renames"]);
        assert!(
            staged.contains("trade-journal/a.sql"),
            "the set-up: {staged}"
        );
        rename_from(&sb, &w, "trade-journal", "other-wal");
        stays(&sb, &w, &[]);
        assert_eq!(team_has(&sb, "other-wal"), ["a.sql"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_second_rename_right_after_the_commit_takes_the_team_s_files_along() {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        write(&w, "queries/pg/a.sql", "the team's\n");
        synced(&sb, &w);
        rename_from(&sb, &w, "pg", "trade-journal");
        // The note still has the first rename.
        let gone = "case \" $* \" in *' commit '*) \"$real\" \"$@\"; touch \"$fake/off\"; exit 0;; \
                    esac\n[ -e \"$fake/off\" ] && exit 143\nexec \"$real\" \"$@\"";
        sync(&sb, &w, &sb.wrapped(gone)).unwrap_err();
        let saved = sb.git(&w, &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert!(saved.contains("trade-journal/a.sql"), "the set-up: {saved}");
        rename_from(&sb, &w, "trade-journal", "other-wal");
        stays(&sb, &w, &[]);
        assert_eq!(team_has(&sb, "other-wal"), ["a.sql"]);
    }

    #[test]
    fn my_file_under_a_name_that_a_rename_left_never_goes_unasked() {
        let mine = "queries/trade-journal/a.sql";
        for last in ["pg", "live"] {
            for (synced_between, keeps) in
                [(false, true), (false, false), (true, true), (true, false)]
            {
                let case = format!("{last}, {synced_between}, {keeps}");
                let sb = Sandbox::new();
                let w = called(&sb, SIDE, "pg");
                for name in ["a.sql", "b.sql", "c.sql"] {
                    write(&w, &format!("queries/pg/{name}"), "the team's\n");
                }
                synced(&sb, &w);
                for (from, to) in [("pg", "trade-journal"), ("trade-journal", last)] {
                    rename_from(&sb, &w, from, to);
                    if synced_between {
                        synced(&sb, &w);
                    }
                }
                write(&w, mine, "my own\n");
                stays(&sb, &w, &[mine]);
                if keeps {
                    let paths = bind(&sb, &w, "write");
                    team_keep_here(&paths, &w, &sb.options()).unwrap().unwrap();
                }
                let left: &[&str] = if keeps { &[] } else { &[mine] };
                // Then nothing is left where the team's file came from.
                for name in ["pg", "live"] {
                    let _ = fs::remove_file(w.join(format!("queries/{name}/a.sql")));
                }
                for _ in 0..2 {
                    synced(&sb, &w);
                    assert_eq!(held(&sb, &w), left, "{case}");
                    assert!(!has(&sb, &[mine]), "{case}");
                }
                assert_eq!(team_has(&sb, last), ["b.sql", "c.sql"], "{case}");
            }
        }
    }

    #[test]
    fn a_rule_of_the_user_s_holds_for_what_moves_below_it() {
        for (name, at, rules) in [
            ("scratch", RULES, "queries/scratch/\n"),
            ("scratch", ".git/info/exclude", "queries/scratch/\n"),
            ("scratch-wal", RULES, "queries/scratch-wal/\n*-wal\n"),
            ("scratch-wal", ".git/info/exclude", "queries/scratch-wal/\n"),
        ] {
            let sb = Sandbox::new();
            let w = called(&sb, SIDE, "pg");
            write(&w, at, rules);
            write(&w, "queries/pg/a.sql", "the team's\n");
            synced(&sb, &w);
            rename_from(&sb, &w, "pg", name);
            let there = format!("queries/{name}/a.sql");
            write(&w, &there, "edited in private\n");
            for _ in 0..2 {
                asks(&sb, &w, &sb.options(), &["queries/pg/a.sql"]);
                assert!(has(&sb, &["queries/pg/a.sql"]), "{at}: {name}");
                assert!(!has(&sb, &[&there]), "{at}: {name}");
            }
            let asked = asks(&sb, &w, &sb.options(), &["queries/pg/a.sql"]);
            sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
            for _ in 0..2 {
                synced(&sb, &w);
                assert!(!has(&sb, &["queries/pg/a.sql"]) && !has(&sb, &[&there]));
                assert_eq!(read(&w, &there).as_deref(), Some("edited in private\n"));
                assert!(!sb.stored(&bare(&sb), "edited in private\n"));
            }
        }
    }

    #[test]
    fn a_plain_folder_in_such_a_folder_is_not_private_after_the_rename() {
        for shared in [false, true] {
            let sb = Sandbox::new();
            let w = called(&sb, SIDE, "trade-journal");
            if shared {
                write(&w, "queries/trade-journal/shared.sql", "the team's\n");
                sb.git(&w, &["add", "-f", "queries/trade-journal/shared.sql"]);
            }
            write(&w, "queries/trade-journal/sub/own.sql", "mine\n");
            synced(&sb, &w);
            rename_from(&sb, &w, "trade-journal", "live");
            write(&w, "queries/live/sub/later.sql", "later\n");
            stays(&sb, &w, &["queries/live/sub/own.sql"]);
            assert!(has(&sb, &["queries/live/sub/later.sql"]), "{shared}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn renames_among_side_names_ask_the_same_and_lose_nothing() {
        for names in [
            &["a-journal", "b-wal"][..],
            &["a-journal", "b-wal", "c-shm"],
            &["a-journal", "a-JOURNAL"],
        ] {
            let sb = Sandbox::new();
            let w = called(&sb, SIDE, names[0]);
            let at = |name: &str, file: &str| format!("queries/{name}/{file}");
            write(&w, &at(names[0], "shared.sql"), "the team's\n");
            sb.git(&w, &["add", "-f", &at(names[0], "shared.sql")]);
            write(&w, &at(names[0], "own.sql"), "mine\n");
            write(&w, &at(names[0], "ledger"), "mine\n");
            synced(&sb, &w);
            for pair in names.windows(2) {
                rename_from(&sb, &w, pair[0], pair[1]);
            }
            let last = names[names.len() - 1];
            synced(&sb, &w);
            assert!(held(&sb, &w).contains(&at(last, "own.sql")), "{names:?}");
            assert_eq!(team_has(&sb, last), ["shared.sql"], "{names:?}");
            assert_eq!(team_has(&sb, names[0]), [""; 0]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_team_s_file_that_became_a_link_after_the_rename_is_not_followed() {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        for name in ["a.sql", "b.sql", "c.sql"] {
            write(&w, &format!("queries/pg/{name}"), "the team's\n");
        }
        synced(&sb, &w);
        rename_from(&sb, &w, "pg", "trade-journal");
        let link = w.join("queries/trade-journal/a.sql");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &link).unwrap();
        stays(&sb, &w, &[]);
        assert_eq!(team_has(&sb, "trade-journal"), ["b.sql", "c.sql"]);
        assert!(link.is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_that_fails_leaves_the_followers_for_the_next_sync() {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        write(&w, "queries/pg/a.sql", "the team's\n");
        synced(&sb, &w);
        rename_from(&sb, &w, "pg", "trade-journal");
        let body = "case \" $* \" in *' commit '*) exit 1;; esac\nexec \"$real\" \"$@\"";
        sync(&sb, &w, &sb.wrapped(body)).unwrap_err();
        let staged = sb.git(&w, &["diff", "--cached", "--name-only"]);
        assert!(!staged.contains("trade-journal"), "{staged}");
        stays(&sb, &w, &[]);
        assert_eq!(team_has(&sb, "trade-journal"), ["a.sql"]);
        assert_eq!(team_has(&sb, "pg"), [""; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_git_ends_the_rename_in_time() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        let plan = plan(&w);
        let start = Instant::now();
        let slow = sb.wrapped("sleep 0.7; exec \"$real\" \"$@\"");
        let got = carry(&sb, &w, &plan, &slow).unwrap_err();
        assert!(got.to_string().contains("try again"), "{got}");
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_folder_no_team_syncs_has_no_note() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        fs::remove_file(w.join(NOTE)).unwrap();
        let state = StatePaths::in_dir(&sb.path().join("elsewhere"));
        drop(team_carry_private(&state, &plan(&w), &sb.options()).unwrap());
        assert!(!w.join(NOTE).exists());
    }

    #[test]
    fn a_move_that_fails_leaves_the_entries_for_one_by_hand() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        let plan = plan(&w);
        let hold = carry(&sb, &w, &plan, &sb.options()).unwrap();
        plan.apply().unwrap();
        drop(hold);
        synced(&sb, &w);
        fs::rename(w.join("queries/lite"), w.join("queries/next")).unwrap();
        stays(&sb, &w, &[NEW]);
    }

    #[test]
    fn a_sync_and_a_rename_wait_for_each_other_but_not_long() {
        let sb = Sandbox::new();
        let w = lite(&sb, RULE);
        let plan = plan(&w);
        let hold = carry(&sb, &w, &plan, &sb.options()).unwrap();
        write(&w, A, "edited\n");
        let brief = sb.options().lock_wait(Duration::from_millis(200));
        let got = sync(&sb, &w, &brief).unwrap_err();
        assert!(matches!(got, SyncError::Busy { .. }), "{got:?}");
        let long = sb.options().lock_wait(Duration::from_secs(60));
        let start = Instant::now();
        let got = carry(&sb, &w, &plan, &long).unwrap_err();
        assert!(
            matches!(got, FolderSyncError::Sync(SyncError::Busy { .. })),
            "{got:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(20));
        drop(hold);
        synced(&sb, &w);
    }
}

#[cfg(unix)]
mod running {
    use std::time::Duration;

    use dbento_core::{SyncState, SyncStatus, team_sync};

    use super::*;
    use crate::live::{eventually, live, unconfirmed};

    const OFTEN: Duration = Duration::from_millis(150);

    fn names(status: &SyncStatus) -> Vec<String> {
        let held = status.held_back.as_ref();
        held.map(|held| held.paths()).unwrap_or_default()
    }

    #[test]
    fn the_status_asks_and_a_look_notes_what_is_hidden_without_a_sync() {
        let l = live("write");
        let sync = l.start(l.config().poll_every(OFTEN).silence(OFTEN));
        l.seen.wait(0, |s| s.state == SyncState::Synced);
        // Nothing tells the sync of these, and the rule never gets into a commit.
        write(&l.ws, RULES, HIDE);
        write(&l.ws, OWN, "my own\n");
        assert!(eventually(|| {
            read(&l.ws, NOTE).is_some_and(|note| note.contains("? queries/private/"))
        }));
        write(&l.ws, RULES, "*.tmp\n");
        let from = l.seen.mark();
        sync.flush();
        let got = l
            .seen
            .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
        assert_eq!(names(&got), [OWN]);
        assert_eq!(l.origin_show(OWN), None);
        team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &l.sb.options()).unwrap();
        let held = team_held_back(&l.paths, &l.ws, &l.sb.options());
        assert_eq!(held.unwrap(), got.held_back);

        // The question goes by itself once the file is moved away.
        let from = l.seen.mark();
        fs::remove_file(l.ws.join(OWN)).unwrap();
        l.seen.wait(from, |s| s.held_back.is_none());
    }

    #[test]
    fn a_conflict_is_told_even_if_the_note_is_damaged_meanwhile() {
        let l = live("write");
        l.sb.teammate(&l.mate, A, Some("theirs\n"));
        write(&l.ws, A, "mine\n");
        let body = "case \" $* \" in *' fetch '*) echo bad > .git/dbento-private;; esac\n\
                    exec \"$real\" \"$@\"";
        let git = l.sb.wrapped(body);
        let done = team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &git).unwrap();
        assert!(matches!(done.outcome, SyncOutcome::Conflicted(_)));
        // The next sync tells it, and sends nothing.
        let next = team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &git).unwrap_err();
        assert!(next.to_string().contains("is damaged"), "{next}");
    }

    #[test]
    fn one_question_at_a_time() {
        let l = live("write");
        write(&l.ws, RULES, HIDE);
        write(&l.ws, OWN, "my own\n");
        let sync = l.start(l.config());
        l.seen.wait(0, |s| s.state == SyncState::Synced);
        write(&l.ws, RULES, "*.tmp\n");
        let from = l.seen.mark();
        sync.flush();
        l.seen.wait(from, |s| names(s) == [OWN]);
        fs::remove_file(l.ws.join("dbento.toml")).unwrap();
        let from = l.seen.mark();
        sync.flush();
        let asked = l.seen.wait(from, unconfirmed);
        assert_eq!(names(&asked), [""; 0]);
        let from = l.seen.mark();
        sync.bring_back();
        let got = l
            .seen
            .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
        assert_eq!(names(&got), [OWN]);
    }
}
/// The note of `w` with every open entry as the user's own.
fn keep(w: &Path) {
    let note = read(w, NOTE).unwrap();
    write(w, NOTE, &note.replace("\0? ", "\0k "));
}

#[test]
fn a_team_file_with_the_name_of_a_private_one_leaves_that_alone_and_says_what_to_do() {
    for kept in [false, true] {
        let sb = Sandbox::new();
        let own = "queries/a.local.sql";
        let w = ruled(&sb, "*.local.sql\n");
        write(&w, own, "my own secret\n");
        synced(&sb, &w);
        let mate = sb.clone_as("mate");
        sb.teammate(&mate, RULES, Some("*.tmp\n"));
        stays(&sb, &w, &[own]);
        if kept {
            keep(&w);
        }
        sb.teammate(&mate, own, Some("theirs\n"));
        for _ in 0..2 {
            let got = sync(&sb, &w, &sb.options()).unwrap_err();
            assert!(matches!(got, SyncError::InTheWay { .. }), "{got:?}");
            let told = got.to_string();
            // Renamed inside the workspace, it would be a new file that nobody asks about.
            assert!(told.contains("Move yours out of the workspace, then sync"));
            assert!(!told.to_lowercase().contains("rename"), "{told}");
            assert_eq!(read(&w, own).as_deref(), Some("my own secret\n"));
        }
        let out = sb.path().join("mine.sql");
        fs::rename(w.join(own), &out).unwrap();
        for _ in 0..2 {
            synced(&sb, &w);
            assert_eq!(read(&w, own).as_deref(), Some("theirs\n"));
            assert_eq!(sb.origin_show(own).as_deref(), Some("theirs\n"));
            assert_eq!(held(&sb, &w), [""; 0]);
        }
        assert_eq!(fs::read_to_string(out).unwrap(), "my own secret\n");
    }
}

#[test]
fn a_private_folder_with_a_file_of_the_team_s_in_it_is_still_a_private_folder() {
    let sb = Sandbox::new();
    let w = ruled(&sb, HIDE);
    write(&w, "queries/private/shared.sql", "the team's\n");
    sb.git(&w, &["add", "-f", "queries/private/shared.sql"]);
    publish(&sb, &w);
    write(&w, OWN, "my own\n");
    synced(&sb, &w);
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, RULES, Some("*.tmp\n"));
    stays(&sb, &w, &[OWN]);
    write(&w, TWO, "saved the next day\n");
    stays(&sb, &w, &[OWN, TWO]);
}

#[cfg(unix)]
#[test]
fn a_rule_that_goes_between_the_list_and_the_commit_still_counts() {
    let sb = Sandbox::new();
    let w = ruled(&sb, HIDE);
    synced(&sb, &w);
    write(&w, RULES, "queries/private/\n*.tmp\n");
    let body = "case \" $* \" in *' commit -q --no-gpg-sign '*)\n\
                mkdir -p queries/private; echo late > queries/private/own.sql\n\
                printf '*.tmp\\n' > .gitignore;; esac\nexec \"$real\" \"$@\"";
    let got = sync(&sb, &w, &sb.wrapped(body));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(sb.origin_show(RULES).as_deref(), Some("*.tmp\n"));
    stays(&sb, &w, &[OWN]);
}
