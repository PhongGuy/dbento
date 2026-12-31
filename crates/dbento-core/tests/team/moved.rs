//! A file of the team's that a rename moves to where a rule of the user's hides it: it goes along if
//! that rule hid it before, and otherwise the sync asks before the team loses it.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{ConflictKind, GitOptions, SyncOutcome, TeamDeletes};

use crate::deletes::{asks, bring_back, has, question, sync, synced};
use crate::private::renamed::{LITE, SIDE, called, carry, plan_of, rename_from, team_has};
use crate::private::{NOTE, RULES, bare, held, reads, stays};
use crate::support::{Sandbox, read, write};

pub(crate) const EXCLUDE: &str = ".git/info/exclude";
/// Stands for the file that `core.excludesFile` names.
const GLOBAL: &str = "global";
pub(crate) const OLD: &str = "queries/pg/a.sql";
pub(crate) const NEW: &str = "queries/scratch/a.sql";
pub(crate) const MINE: &str = "edited in private\n";

/// Puts `text` into the rules `at` of `w`.
fn rule(sb: &Sandbox, w: &Path, at: &str, text: &str) {
    if at.starts_with("home/") {
        return write(sb.path(), at, text);
    }
    if at != GLOBAL {
        return write(w, at, text);
    }
    write(sb.path(), GLOBAL, text);
    let file = sb.path().join(GLOBAL);
    sb.configure(&format!(
        "[core]\n\texcludesFile = \"{}\"\n",
        file.to_str().unwrap().replace('\\', "/")
    ));
}

/// Gives the team `path` from `w`, whatever hides it.
pub(crate) fn force(sb: &Sandbox, w: &Path, path: &str, text: &str) {
    write(w, path, text);
    sb.git(w, &["add", "-f", path]);
    synced(sb, w);
    assert_eq!(sb.origin_show(path).as_deref(), Some(text), "the set-up");
}

/// A synced workspace of the connection `pg` with the team's file [`OLD`].
pub(crate) fn shared(sb: &Sandbox, rules: &str) -> PathBuf {
    let w = called(sb, rules, "pg");
    force(sb, &w, OLD, "the team's\n");
    w
}

/// The same after `pg` became `scratch`, which a new rule hides, and the file was edited there.
pub(crate) fn stuck(sb: &Sandbox) -> PathBuf {
    let w = shared(sb, "*.tmp\n");
    rename_from(sb, &w, "pg", "scratch");
    write(&w, EXCLUDE, "queries/scratch/\n");
    write(&w, NEW, MINE);
    w
}

/// The sync asks about [`OLD`] and tells where it is now, and the server has nothing of that.
#[track_caller]
fn asks_about(sb: &Sandbox, w: &Path, now: &str) -> TeamDeletes {
    let asked = asks(sb, w, &sb.options(), &[OLD]);
    let told = asked.to_string();
    assert!(told.contains(&format!("It is now {now}, where")), "{told}");
    assert!(has(sb, &[OLD]) && !has(sb, &[now]), "{now}");
    assert!(!sb.stored(&bare(sb), MINE), "the private text was sent");
    asked
}

/// Nothing is asked any more, the team lost its file and the private one is as it was.
#[track_caller]
fn stays_mine(sb: &Sandbox, w: &Path, now: &str) {
    for _ in 0..2 {
        synced(sb, w);
        assert!(!has(sb, &[OLD]) && !has(sb, &[now]), "{now}");
        assert_eq!(read(w, now).as_deref(), Some(MINE), "{now}");
        assert!(!sb.stored(&bare(sb), MINE), "the private text was sent");
    }
}

#[test]
fn a_file_goes_along_where_the_same_rule_hid_it_before() {
    for name in ["next", "trade-journal"] {
        for at in [RULES, EXCLUDE, GLOBAL, "queries/pg/.gitignore"] {
            let sb = Sandbox::new();
            let w = called(&sb, SIDE, "pg");
            let text = if at == RULES { SIDE } else { "" };
            rule(&sb, &w, at, &format!("{text}*.local.sql\n"));
            synced(&sb, &w);
            force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
            let mate = sb.clone_as("mate");
            write(&w, "queries/pg/own.local.sql", "mine\n");
            rename_from(&sb, &w, "pg", name);
            let new = format!("queries/{name}/a.local.sql");
            synced(&sb, &w);
            assert!(has(&sb, &[&new]), "{at}: {name}");
            assert!(!has(&sb, &["queries/pg/a.local.sql"]), "{at}: {name}");
            write(&w, &new, "edited\n");
            synced(&sb, &w);
            synced(&sb, &mate);
            assert_eq!(read(&mate, &new).as_deref(), Some("edited\n"), "{at}");
            assert!(!has(&sb, &[&format!("queries/{name}/own.local.sql")]));
        }
    }
}

#[test]
fn a_file_that_comes_below_a_new_rule_is_asked_about_and_a_yes_leaves_it_here() {
    for rules in [SIDE, "*.tmp\n"] {
        for name in ["scratch", "scratch-journal"] {
            let whole = format!("queries/{name}/\n");
            for (at, text) in [
                (RULES, format!("{rules}{whole}")),
                (RULES, format!("{whole}{rules}")),
                ("queries/.gitignore", format!("{name}/\n")),
                (&*format!("queries/{name}/.gitignore"), "*.sql\n".to_owned()),
                (EXCLUDE, whole.clone()),
                (GLOBAL, whole.clone()),
            ] {
                let sb = Sandbox::new();
                let w = shared(&sb, rules);
                rename_from(&sb, &w, "pg", name);
                rule(&sb, &w, at, &text);
                let new = format!("queries/{name}/a.sql");
                write(&w, &new, MINE);
                asks_about(&sb, &w, &new);
                let asked = asks_about(&sb, &w, &new);
                let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
                assert_eq!(got.unwrap(), SyncOutcome::Synced, "{at}: {name}");
                stays_mine(&sb, &w, &new);
            }
        }
    }
}

#[test]
fn another_rule_than_the_one_before_asks() {
    let sb = Sandbox::new();
    let w = called(&sb, "*.local.sql\n", "pg");
    force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
    write(&w, RULES, "*.local.sql\nqueries/scratch/\n");
    rename_from(&sb, &w, "pg", "scratch");
    write(&w, "queries/scratch/a.local.sql", MINE);
    asks(&sb, &w, &sb.options(), &["queries/pg/a.local.sql"]);
    assert!(!sb.stored(&bare(&sb), MINE));
}

#[test]
fn a_file_hidden_by_its_old_name_alone_asks_below_a_rule() {
    let sb = Sandbox::new();
    let w = called(&sb, SIDE, "a-journal");
    force(&sb, &w, "queries/a-journal/a.sql", "the team's\n");
    write(&w, EXCLUDE, "queries/scratch/\n");
    rename_from(&sb, &w, "a-journal", "scratch");
    asks(&sb, &w, &sb.options(), &["queries/a-journal/a.sql"]);
}

#[test]
fn bringing_it_back_leaves_the_private_copy_where_it_is() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    asks_about(&sb, &w, NEW);
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [OLD]);
    for _ in 0..2 {
        synced(&sb, &w);
        assert_eq!(read(&w, OLD).as_deref(), Some("the team's\n"));
        assert_eq!(read(&w, NEW).as_deref(), Some(MINE));
        assert!(has(&sb, &[OLD]) && !has(&sb, &[NEW]));
        assert!(!sb.stored(&bare(&sb), MINE));
    }
}

#[test]
fn adding_it_by_force_or_taking_the_rule_away_moves_it_for_the_team() {
    for by_force in [true, false] {
        let sb = Sandbox::new();
        let w = stuck(&sb);
        asks_about(&sb, &w, NEW);
        if by_force {
            sb.git(&w, &["add", "-f", NEW]);
        } else {
            write(&w, EXCLUDE, "");
        }
        synced(&sb, &w);
        assert!(!has(&sb, &[OLD]), "by force: {by_force}");
        assert_eq!(sb.origin_show(NEW).as_deref(), Some(MINE));
        synced(&sb, &w);
        assert_eq!(held(&sb, &w), [""; 0]);
    }
}

#[test]
fn there_and_back_again_asks_nothing() {
    let sb = Sandbox::new();
    let w = shared(&sb, "queries/scratch/\n");
    rename_from(&sb, &w, "pg", "scratch");
    rename_from(&sb, &w, "scratch", "pg");
    synced(&sb, &w);
    assert_eq!(team_has(&sb, "pg"), ["a.sql"]);
    assert_eq!(team_has(&sb, "scratch"), [""; 0]);
}

#[test]
fn two_renames_are_judged_by_where_the_file_was_at_first() {
    // Through a hidden folder to a plain one.
    let sb = Sandbox::new();
    let w = shared(&sb, "queries/scratch/\n");
    rename_from(&sb, &w, "pg", "scratch");
    rename_from(&sb, &w, "scratch", "live");
    synced(&sb, &w);
    assert_eq!(team_has(&sb, "live"), ["a.sql"]);
    assert_eq!(team_has(&sb, "pg"), [""; 0]);

    // And the other way round.
    let sb = Sandbox::new();
    let w = shared(&sb, "queries/scratch/\n");
    rename_from(&sb, &w, "pg", "live");
    rename_from(&sb, &w, "live", "scratch");
    asks_about(&sb, &w, NEW);
}

#[test]
fn a_folder_moved_by_hand_after_the_rename_goes_by_the_same_rules() {
    for hidden in [true, false] {
        let sb = Sandbox::new();
        let rules = if hidden {
            "queries/scratch/\n"
        } else {
            "*.tmp\n"
        };
        let w = shared(&sb, rules);
        let plan = plan_of(&w, "pg", "scratch");
        let hold = carry(&sb, &w, &plan, &sb.options()).unwrap();
        plan.apply().unwrap();
        drop(hold);
        synced(&sb, &w);
        assert!(has(&sb, &[OLD]), "it has not moved yet");
        fs::rename(w.join("queries/pg"), w.join("queries/scratch")).unwrap();
        if hidden {
            asks_about(&sb, &w, NEW);
        } else {
            synced(&sb, &w);
            assert!(has(&sb, &[NEW]) && !has(&sb, &[OLD]));
        }
    }
}

#[test]
fn a_rule_that_lets_a_file_through_counts_only_where_it_still_does() {
    // In the folder itself it moves along.
    let sb = Sandbox::new();
    let w = shared(&sb, "*.tmp\n");
    write(&w, "queries/pg/.gitignore", "*.sql\n!a.sql\n");
    synced(&sb, &w);
    rename_from(&sb, &w, "pg", "scratch");
    synced(&sb, &w);
    assert!(has(&sb, &[NEW]) && !has(&sb, &[OLD]));

    // One at the top names the old folder.
    let sb = Sandbox::new();
    let w = shared(&sb, "queries/*/a.sql\n!queries/pg/a.sql\n");
    rename_from(&sb, &w, "pg", "scratch");
    asks_about(&sb, &w, NEW);
}

#[test]
fn a_rule_file_in_the_folder_counts_for_the_old_name_only_once_it_is_saved() {
    for saved in [true, false] {
        let sb = Sandbox::new();
        let w = called(&sb, "*.tmp\n", "pg");
        force(&sb, &w, OLD, "the team's\n");
        write(&w, "queries/pg/.gitignore", "*.sql\n");
        if saved {
            synced(&sb, &w);
        }
        rename_from(&sb, &w, "pg", "scratch");
        if saved {
            synced(&sb, &w);
            assert!(has(&sb, &[NEW]) && !has(&sb, &[OLD]));
        } else {
            asks_about(&sb, &w, NEW);
        }
    }
}

#[test]
fn what_the_team_did_to_the_file_since_stands_and_mine_stays_here() {
    for theirs in [Some("theirs\n"), None] {
        for fetched in [true, false] {
            let sb = Sandbox::new();
            let w = stuck(&sb);
            let mate = sb.clone_as("mate");
            sb.teammate(&mate, OLD, theirs);
            if fetched {
                sb.git(&w, &["fetch", "-q"]);
            }
            let case = format!("{theirs:?}, fetched: {fetched}");
            // One that asks looks at what the team has by now first.
            match (theirs, sync(&sb, &w, &sb.options()).unwrap()) {
                (Some(_), SyncOutcome::Conflicted(files)) => {
                    assert_eq!(files[0].kind, ConflictKind::DeletedLocally, "{case}");
                }
                (None, SyncOutcome::Synced) => {}
                (_, got) => panic!("{case}: {got:?}"),
            }
            for _ in 0..2 {
                assert_eq!(sb.origin_show(OLD).as_deref(), theirs, "{case}");
                assert_eq!(read(&w, OLD).as_deref(), theirs, "{case}");
                assert_eq!(read(&w, NEW).as_deref(), Some(MINE), "{case}");
                assert!(!has(&sb, &[NEW]) && !sb.stored(&bare(&sb), MINE), "{case}");
                synced(&sb, &w);
            }
        }
    }
}

#[test]
fn an_edit_of_the_team_s_outlives_a_yes_that_did_not_know_it() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    let asked = asks_about(&sb, &w, NEW);
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, OLD, Some("theirs\n"));
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
    assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
    assert_eq!(sb.origin_show(OLD).as_deref(), Some("theirs\n"));
    assert_eq!(read(&w, OLD).as_deref(), Some("theirs\n"));
    assert_eq!(read(&w, NEW).as_deref(), Some(MINE));
    assert!(!sb.stored(&bare(&sb), MINE));
}

#[test]
fn a_reader_is_asked_nothing() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    reads(&sb, &w);
    assert!(has(&sb, &[OLD]) && !has(&sb, &[NEW]));
}

#[test]
fn the_lines_of_a_join_in_the_exclude_file_cover_up_no_rule_of_the_user_s() {
    let own = "queries/scratch-wal/\n";
    for (exclude, global) in [
        (format!("{own}{SIDE}"), ""),
        (format!("{SIDE}{own}"), ""),
        (SIDE.to_owned(), own),
    ] {
        let sb = Sandbox::new();
        let w = shared(&sb, SIDE);
        write(&w, EXCLUDE, &exclude);
        rule(&sb, &w, GLOBAL, global);
        rename_from(&sb, &w, "pg", "scratch-wal");
        write(&w, "queries/scratch-wal/a.sql", MINE);
        asks_about(&sb, &w, "queries/scratch-wal/a.sql");
    }
    // Where they are all there is, the file goes along, and so it does below one rule for both names.
    for (exclude, global) in [
        (SIDE.to_owned(), ""),
        (format!("*.local.sql\n{SIDE}"), ""),
        (SIDE.to_owned(), "*.local.sql\n"),
    ] {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        write(&w, EXCLUDE, &exclude);
        rule(&sb, &w, GLOBAL, global);
        force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
        rename_from(&sb, &w, "pg", "scratch-wal");
        synced(&sb, &w);
        assert_eq!(team_has(&sb, "scratch-wal"), ["a.local.sql"], "{exclude}");
        assert_eq!(team_has(&sb, "pg"), [""; 0]);
    }
}

#[test]
fn another_file_of_the_same_text_does_not_stand_for_the_hidden_one() {
    let sb = Sandbox::new();
    let w = called(&sb, "*.tmp\n", "pg");
    for folder in ["x", "y"] {
        force(&sb, &w, &format!("queries/pg/{folder}/a.sql"), "same\n");
    }
    write(&w, EXCLUDE, "queries/scratch/x/\n");
    rename_from(&sb, &w, "pg", "scratch");
    let asked = asks(&sb, &w, &sb.options(), &["queries/pg/x/a.sql"]);
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(team_has(&sb, "scratch"), ["y/a.sql"]);
    assert_eq!(team_has(&sb, "pg"), [""; 0]);
}

#[test]
fn many_hidden_files_take_one_yes() {
    let sb = Sandbox::new();
    let w = called(&sb, "queries/scratch/x/\n", "pg");
    for folder in ["x", "y"] {
        for n in 0..6 {
            let path = format!("queries/pg/{folder}/{n}.sql");
            write(&w, &path, &format!("{n}\n"));
        }
    }
    synced(&sb, &w);
    rename_from(&sb, &w, "pg", "scratch");
    let gone: Vec<String> = (0..6).map(|n| format!("queries/pg/x/{n}.sql")).collect();
    let gone: Vec<&str> = gone.iter().map(String::as_str).collect();
    let asked = asks(&sb, &w, &sb.options(), &gone);
    let told = asked.to_string();
    assert!(
        told.contains("6 of them moved to where a rule keeps them on this machine, such as "),
        "{told}"
    );
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    assert_eq!(team_has(&sb, "scratch").len(), 6);
    assert_eq!(team_has(&sb, "pg"), [""; 0]);
}

#[test]
fn a_kept_answer_about_the_folder_changes_nothing_for_the_team_s_file() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    asks_about(&sb, &w, NEW);
    let note = read(&w, NOTE).unwrap();
    write(&w, NOTE, &note.replace("\0? ", "\0k "));
    asks_about(&sb, &w, NEW);
}

#[test]
fn a_file_the_team_never_got_is_not_asked_about() {
    let sb = Sandbox::new();
    let w = called(&sb, "queries/scratch/\n", "pg");
    write(&w, OLD, MINE);
    sb.git(&w, &["add", OLD]);
    sb.git(&w, &["commit", "-qm", "by hand"]);
    rename_from(&sb, &w, "pg", "scratch");
    synced(&sb, &w);
    assert!(!has(&sb, &[OLD]) && !has(&sb, &[NEW]));
    assert_eq!(read(&w, NEW).as_deref(), Some(MINE));
}

/// Asks about the forced `a.local.sql` of `pg` after its folder became `scratch`.
#[track_caller]
fn asks_about_local(sb: &Sandbox, w: &Path, case: &str) {
    rename_from(sb, w, "pg", "scratch");
    write(w, "queries/scratch/a.local.sql", MINE);
    asks(sb, w, &sb.options(), &["queries/pg/a.local.sql"]);
    assert!(!sb.stored(&bare(sb), MINE), "{case}: it was sent");
}

#[test]
fn a_rule_about_the_new_folder_asks_though_the_old_rule_covers_it_up() {
    let both = "queries/scratch/*\n*.local.sql\n";
    for saved in [true, false] {
        let sb = Sandbox::new();
        let w = called(&sb, if saved { both } else { "*.local.sql\n" }, "pg");
        force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
        write(&w, RULES, both);
        asks_about_local(&sb, &w, &format!("saved: {saved}"));
    }
    // Any shared rule outranks those of this machine.
    for at in [EXCLUDE, GLOBAL] {
        for folder in ["queries/scratch/*\n", "queries/scratch/**\n"] {
            let sb = Sandbox::new();
            let w = called(&sb, "*.local.sql\n", "pg");
            force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
            rule(&sb, &w, at, folder);
            asks_about_local(&sb, &w, &format!("{at}: {folder}"));
        }
    }
    // Whether one about both folders is news cannot be told.
    let sb = Sandbox::new();
    let w = called(&sb, "queries/*/*\n*.local.sql\n", "pg");
    force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
    asks_about_local(&sb, &w, "both folders");
}

/// Shares `a.local.sql` past the rules `shared`, puts `text` into the rules `at` and renames.
#[track_caller]
fn asks_below(shared: &str, at: &str, text: &str) {
    let sb = Sandbox::new();
    let w = called(&sb, shared, "pg");
    force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
    rule(&sb, &w, at, text);
    asks_about_local(&sb, &w, &format!("{shared:?}, {at}: {text:?}"));
}

#[test]
fn any_other_rule_that_the_common_one_covers_up_asks() {
    let common = "*.local.sql\n";
    for other in [
        "queries/scratch/a*\n",
        "queries/scratch/*.local.sql\n",
        "a.*\n",
    ] {
        let both = format!("{other}{common}");
        asks_below(&both, RULES, &both);
        asks_below(common, RULES, &both);
        for at in [EXCLUDE, GLOBAL, "home/.config/git/ignore"] {
            asks_below(common, at, other);
        }
        // One who has been a reader.
        asks_below(common, EXCLUDE, &format!("{other}{SIDE}"));
    }
    // The common one is on this machine alone, too.
    for at in [EXCLUDE, GLOBAL, "home/.config/git/ignore"] {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        rule(&sb, &w, at, &format!("queries/scratch/a*\n{common}"));
        force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
        asks_about_local(&sb, &w, at);
    }
}

#[test]
fn a_line_that_lets_files_through_frees_none_that_another_rule_hides() {
    let between = "queries/scratch/a*\n!*.sql\n*.local.sql\n";
    asks_below(between, RULES, between);
    // The team lets in what the user keeps here.
    for lets in ["!*.sql\n*.local.sql\n", "!queries/*/\n*.local.sql\n"] {
        for at in [EXCLUDE, GLOBAL] {
            asks_below(lets, at, "queries/scratch/\nqueries/scratch/a*\n");
        }
    }
    let sb = Sandbox::new();
    let w = shared(&sb, &format!("{SIDE}!queries/*/\n*-wal\n"));
    write(&w, EXCLUDE, "queries/scratch-wal/\n");
    rename_from(&sb, &w, "pg", "scratch-wal");
    write(&w, "queries/scratch-wal/a.sql", MINE);
    asks(&sb, &w, &sb.options(), &[OLD]);
    assert!(!sb.stored(&bare(&sb), MINE), "it was sent");
}

#[test]
fn a_file_goes_along_past_lines_that_do_not_hide_it() {
    for at in [RULES, EXCLUDE, GLOBAL, "home/.config/git/ignore"] {
        let sb = Sandbox::new();
        let w = called(&sb, SIDE, "pg");
        let first = if at == RULES { SIDE } else { "" };
        rule(
            &sb,
            &w,
            at,
            &format!("{first}queries/scratch/b*\n!*.sql\n*.local.sql\n!x\n"),
        );
        synced(&sb, &w);
        force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
        rename_from(&sb, &w, "pg", "scratch");
        synced(&sb, &w);
        assert_eq!(team_has(&sb, "scratch"), ["a.local.sql"], "{at}");
        assert_eq!(team_has(&sb, "pg"), [""; 0], "{at}");
    }
}

/// Renames `pg` to `scratch-wal`, which a rule hides in the file `mine` beside the workspace, once
/// `set` has told git of it. Dbento's own pattern alone would let the file go along.
#[track_caller]
fn asks_with(exclude: &str, case: &str, set: impl Fn(&Sandbox, &Path)) {
    let sb = Sandbox::new();
    let w = shared(&sb, SIDE);
    write(&w, EXCLUDE, exclude);
    write(sb.path(), "mine", "queries/scratch-wal/\n");
    write(
        sb.path(),
        "more.cfg",
        &format!("[core]\n\texcludesFile = \"{}\"\n", slashed(&sb, "mine")),
    );
    set(&sb, &w);
    rename_from(&sb, &w, "pg", "scratch-wal");
    let new = "queries/scratch-wal/a.sql";
    write(&w, new, MINE);
    let got = sync(&sb, &w, &sb.options());
    assert!(!sb.stored(&bare(&sb), MINE), "{case}: sent, {got:?}");
    asks_about(&sb, &w, new);
}

fn slashed(sb: &Sandbox, rel: &str) -> String {
    let path = sb.path().join(rel);
    path.to_str().unwrap().replace('\\', "/")
}

#[test]
fn a_file_of_rules_counts_however_git_s_config_names_it() {
    for exclude in ["", SIDE] {
        asks_with(exclude, "a relative path", |sb, w| {
            sb.git(w, &["config", "core.excludesFile", "../mine"]);
        });
        asks_with(exclude, "a path from the home folder", |sb, w| {
            write(sb.path(), "home/mine", "queries/scratch-wal/\n");
            sb.git(w, &["config", "core.excludesFile", "~/mine"]);
        });
        asks_with(exclude, "an include for this repository", |sb, _| {
            sb.configure(&format!(
                "[includeIf \"gitdir:{}/\"]\n\tpath = \"{}\"\n",
                slashed(sb, "w"),
                slashed(sb, "more.cfg")
            ));
        });
        asks_with(exclude, "a relative include", |sb, w| {
            sb.git(w, &["config", "include.path", "../../more.cfg"]);
        });
        asks_with(exclude, "the config of the work tree", |sb, w| {
            sb.git(w, &["config", "extensions.worktreeConfig", "true"]);
            let mine = slashed(sb, "mine");
            sb.git(w, &["config", "--worktree", "core.excludesFile", &mine]);
        });
        for ignores in ["ignoreCase = true", "ignoreCase"] {
            asks_with(exclude, ignores, |sb, w| {
                write(sb.path(), "mine", "queries/SCRATCH-wal/\n");
                let mine = slashed(sb, "mine");
                sb.git(w, &["config", "core.excludesFile", &mine]);
                let config = read(w, ".git/config").unwrap();
                write(w, ".git/config", &format!("{config}[core]\n\t{ignores}\n"));
            });
        }
    }
}

#[test]
fn a_linked_work_tree_goes_by_the_same_rules() {
    let linked = |sb: &Sandbox, rules: &str| {
        let main = shared(sb, rules);
        sb.git(&main, &["checkout", "-q", "--detach"]);
        sb.git(&main, &["worktree", "add", "-q", "../linked", "main"]);
        (main, sb.path().join("linked"))
    };
    let new = "queries/scratch-wal/a.sql";
    for exclude in ["queries/scratch-wal/\n", ""] {
        for join in [SIDE, ""] {
            let sb = Sandbox::new();
            let (main, w) = linked(&sb, SIDE);
            write(&main, EXCLUDE, &format!("{exclude}{join}"));
            if exclude.is_empty() {
                write(sb.path(), "mine", "queries/scratch-wal/\n");
                sb.git(&main, &["config", "extensions.worktreeConfig", "true"]);
                sb.git(
                    &w,
                    &["config", "--worktree", "core.excludesFile", "../mine"],
                );
            }
            rename_from(&sb, &w, "pg", "scratch-wal");
            write(&w, new, MINE);
            question(&sb, &w, &sb.options(), &[OLD]);
            let case = format!("{exclude:?} {join:?}");
            assert!(!sb.stored(&bare(&sb), MINE), "{case}: it was sent");
        }
    }
    let sb = Sandbox::new();
    let (main, w) = linked(&sb, SIDE);
    write(&main, EXCLUDE, SIDE);
    rename_from(&sb, &w, "pg", "scratch-wal");
    synced(&sb, &w);
    assert!(has(&sb, &[new]) && !has(&sb, &[OLD]));
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_no_text_is_judged_like_any_other() {
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::OsStr::from_bytes(b"\xffa.local.sql");
    for asked in [true, false] {
        let sb = Sandbox::new();
        let w = called(&sb, "*.local.sql\n", "pg");
        write(&w, "queries/pg/b.sql", "b\n");
        fs::write(w.join("queries/pg").join(name), "the team's\n").unwrap();
        sb.git(&w, &["add", "-f", "queries/pg"]);
        synced(&sb, &w);
        // As git writes such a name.
        let [old, new] = ["pg", "scratch"].map(|at| format!("\"queries/{at}/\\377a.local.sql\""));
        assert!(has(&sb, &[&old]), "the set-up");
        if asked {
            write(
                &w,
                EXCLUDE,
                "queries/scratch/*.sql\n!queries/scratch/b.sql\n",
            );
        }
        rename_from(&sb, &w, "pg", "scratch");
        fs::write(w.join("queries/scratch").join(name), MINE).unwrap();
        if asked {
            let lossy = "queries/pg/\u{fffd}a.local.sql";
            let yes = asks(&sb, &w, &sb.options(), &[lossy]);
            assert!(!sb.stored(&bare(&sb), MINE), "it was sent");
            sync(&sb, &w, &sb.options().delete_for_everyone(yes)).unwrap();
            assert!(!has(&sb, &[&old]) && !has(&sb, &[&new]));
            assert!(!sb.stored(&bare(&sb), MINE), "it was sent");
        } else {
            synced(&sb, &w);
            assert!(has(&sb, &[&new]) && !has(&sb, &[&old]));
        }
    }
}

#[cfg(unix)]
#[test]
fn settings_that_git_does_not_tell_make_it_ask() {
    // Only one who has been a reader needs the second.
    for (exclude, key) in [
        ("", "excludesFile"),
        (SIDE, "excludesFile"),
        (SIDE, "ignoreCase"),
    ] {
        let sb = Sandbox::new();
        let w = shared(&sb, SIDE);
        write(&w, EXCLUDE, exclude);
        rename_from(&sb, &w, "pg", "scratch-wal");
        let mute = format!(
            "case \" $* \" in *\" config \"*{key}*) exit 128;; esac\nexec \"$real\" \"$@\""
        );
        question(&sb, &w, &sb.wrapped(&mute), &[OLD]);
        assert!(has(&sb, &[OLD]), "{key}");
        synced(&sb, &w);
        assert!(
            has(&sb, &["queries/scratch-wal/a.sql"]) && !has(&sb, &[OLD]),
            "{key}"
        );
    }
}

/// Looks into the folder of every call that gets a work tree of its own.
#[cfg(unix)]
#[test]
fn what_git_is_given_to_judge_rules_is_the_user_s_alone_and_holds_no_config() {
    let sb = Sandbox::new();
    let w = shared(&sb, SIDE);
    write(&w, EXCLUDE, &format!("queries/scratch-wal/\n{SIDE}"));
    sb.git(&w, &["config", "http.extraHeader", "a-secret-token"]);
    let look = sb.wrapped(&format!(
        "for a in \"$@\"; do case \"$a\" in --work-tree=*)\n\
         d=$(dirname \"${{a#--work-tree=}}\"); command ls -ld \"$d\" >> '{0}/seen'\n\
         grep -r a-secret-token \"$d\" >> '{0}/leaked';; esac; done\nexec \"$real\" \"$@\"",
        sb.path().display()
    ));
    rename_from(&sb, &w, "pg", "scratch-wal");
    question(&sb, &w, &look, &[OLD]);
    // Rules that are lost are looked at in such a folder too.
    fs::remove_file(w.join(RULES)).unwrap();
    question(&sb, &w, &look, &[RULES, OLD]);
    let seen = read(sb.path(), "seen").unwrap();
    assert!(seen.lines().count() > 2, "{seen}");
    assert!(seen.lines().all(|l| l.starts_with("drwx------")), "{seen}");
    assert_eq!(read(sb.path(), "leaked").as_deref(), Some(""));
}

#[cfg(unix)]
mod stopped {
    use super::*;
    use crate::support::{Settled, alone_wrapped, at_every_call};

    #[test]
    fn a_rule_written_during_the_save_is_asked_about_before_anything_goes() {
        for name in ["scratch", "scratch-journal"] {
            let sb = Sandbox::new();
            let w = shared(&sb, SIDE);
            rename_from(&sb, &w, "pg", name);
            let new = format!("queries/{name}/a.sql");
            write(&w, &new, MINE);
            let late = sb.wrapped(&format!(
                "case \" $* \" in *' add -u '*) [ -n \"$GIT_INDEX_FILE\" ] || \
                 echo 'queries/{name}/' > .git/info/exclude;; esac\nexec \"$real\" \"$@\""
            ));
            question(&sb, &w, &late, &[OLD]);
            asks_about(&sb, &w, &new);
        }
    }

    /// A git that counts its calls and is gone from call `at` on, before or after that did its work;
    /// with 0 it only counts.
    fn gone_from(sb: &Sandbox, at: usize, after: bool) -> GitOptions {
        let work = if after { "\"$real\" \"$@\";" } else { "" };
        sb.wrapped(&format!(
            "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1)); echo $n > \"$P/n\"\n\
             if [ $n = {at} ]; then {work} exit 143; fi\n\
             [ {at} != 0 ] && [ $n -gt {at} ] && exit 143\nexec \"$real\" \"$@\"",
            sb.path().display()
        ))
    }

    /// Stops the sync of a copy of `ready` with `opts` at every call. `check` looks at each disk that
    /// this leaves, and is told whether it is a new one.
    fn stop_everywhere(
        ready: &Sandbox,
        opts: impl Fn(GitOptions) -> GitOptions + Sync,
        check: impl Fn(&Sandbox, &Path, bool, &str) + Sync,
    ) {
        let count = ready.copy(&["w"]);
        let _ = sync(
            &count,
            &count.path().join("w"),
            &opts(gone_from(&count, 0, false)),
        );
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
        assert!(calls > 20, "{calls}");
        let settled = Settled::default();
        at_every_call(calls, |at, after| {
            let sb = ready.copy(&["w"]);
            let w = sb.path().join("w");
            let _ = sync(&sb, &w, &opts(gone_from(&sb, at, after)));
            let is_new = settled.is_new(&sb, &w);
            check(&sb, &w, is_new, &format!("call {at}, {after}"));
        });
    }

    #[test]
    fn a_sync_stopped_at_any_call_loses_no_file_that_goes_along() {
        alone_wrapped(|| {
            let ready = Sandbox::new();
            let w = called(&ready, "*.local.sql\n", "pg");
            let old = "queries/pg/a.local.sql";
            let new = "queries/next/a.local.sql";
            force(&ready, &w, old, "the team's\n");
            rename_from(&ready, &w, "pg", "next");
            write(&w, new, "edited\n");
            stop_everywhere(
                &ready,
                |opts| opts,
                |sb, w, is_new, call| {
                    assert!(has(sb, &[old]) != has(sb, &[new]), "{call}");
                    if is_new {
                        synced(sb, w);
                        assert!(!has(sb, &[old]), "{call}");
                        assert_eq!(sb.origin_show(new).as_deref(), Some("edited\n"), "{call}");
                    }
                },
            );
        });
    }

    #[test]
    fn a_sync_stopped_at_any_call_loses_and_sends_no_file_that_asks() {
        alone_wrapped(|| {
            let ready = Sandbox::new();
            stuck(&ready);
            stop_everywhere(
                &ready,
                |opts| opts,
                |sb, w, is_new, call| {
                    assert!(has(sb, &[OLD]), "{call}");
                    if is_new {
                        asks_about(sb, w, NEW);
                    }
                },
            );
        });
    }

    #[test]
    fn a_yes_stopped_at_any_call_never_sends_the_private_text() {
        alone_wrapped(|| {
            let ready = Sandbox::new();
            let w = stuck(&ready);
            let asked = asks_about(&ready, &w, NEW);
            stop_everywhere(
                &ready,
                |opts| opts.delete_for_everyone(asked.clone()),
                |sb, w, is_new, call| {
                    assert!(!sb.stored(&bare(sb), MINE), "{call}");
                    assert_eq!(read(w, NEW).as_deref(), Some(MINE), "{call}");
                    if is_new {
                        let yes = sb.options().delete_for_everyone(asked.clone());
                        assert_eq!(sync(sb, w, &yes).unwrap(), SyncOutcome::Synced, "{call}");
                        stays_mine(sb, w, NEW);
                    }
                },
            );
        });
    }
}

/// The question as the app has it, which nothing but its own looks and polls can end.
#[cfg(unix)]
pub(crate) mod running {
    use std::time::Duration;

    use dbento_core::{SyncConfig, SyncState, SyncStatus, TeamSync, team_carry_private};

    use super::*;
    use crate::gone::GONE;
    use crate::live::{Live, live, unconfirmed};

    pub(crate) const OFTEN: Duration = Duration::from_millis(150);

    fn open(l: &Live) -> (TeamSync, TeamDeletes) {
        open_with(l, l.config().poll_every(OFTEN).silence(OFTEN))
    }

    /// A running sync that asks about [`OLD`], which is at [`NEW`] below a rule.
    pub(crate) fn open_with(l: &Live, config: SyncConfig) -> (TeamSync, TeamDeletes) {
        write(&l.ws, "dbento.toml", &LITE.replace(".lite]", ".pg]"));
        write(&l.ws, OLD, "the team's\n");
        l.sb.git(&l.ws, &["add", "-A"]);
        l.sb.git(&l.ws, &["commit", "-qm", "by hand"]);
        l.sb.git(&l.ws, &["push", "-q", "origin", "main"]);
        let plan = plan_of(&l.ws, "pg", "scratch");
        let hold = team_carry_private(&l.paths, &plan, &l.sb.options()).unwrap();
        plan.apply().unwrap();
        plan.move_queries().unwrap();
        drop(hold);
        write(&l.ws, EXCLUDE, "queries/scratch/\n");
        write(&l.ws, NEW, MINE);
        let sync = l.start(config);
        let SyncState::Unconfirmed(asked) = l.seen.wait(0, unconfirmed).state else {
            unreachable!()
        };
        assert_eq!(asked.paths(), [OLD], "asked about");
        (sync, asked)
    }

    #[test]
    fn the_question_stays_until_it_is_answered_and_every_answer_ends_it() {
        for answer in ["yes", "back", "force", "rule"] {
            let l = live("write");
            let (sync, asked) = open(&l);
            let from = l.seen.mark();
            std::thread::sleep(OFTEN * 6);
            assert_eq!(l.seen.count(from, |s| !unconfirmed(s)), 0, "it was lost");
            assert!(l.origin_show(OLD).is_some());
            let from = l.seen.mark();
            match answer {
                "yes" => sync.delete_for_everyone(asked),
                "back" => sync.bring_back(),
                "force" => drop(l.sb.git(&l.ws, &["add", "-f", NEW])),
                _ => write(&l.ws, EXCLUDE, ""),
            }
            l.seen.wait(from, |s| s.state == SyncState::Synced);
            let from = l.seen.mark();
            std::thread::sleep(OFTEN * 6);
            assert_eq!(l.seen.count(from, unconfirmed), 0, "{answer}: asked again");
            let moves = matches!(answer, "force" | "rule");
            assert_eq!(l.origin_show(OLD).is_some(), answer == "back", "{answer}");
            assert_eq!(l.origin_show(NEW).as_deref(), moves.then_some(MINE));
            assert_eq!(read(&l.ws, NEW).as_deref(), Some(MINE), "{answer}");
        }
    }

    #[test]
    fn deleting_the_private_copy_is_no_answer() {
        let l = live("write");
        let (sync, _) = open(&l);
        let from = l.seen.mark();
        fs::remove_file(l.ws.join(NEW)).unwrap();
        // The question says so once a look has found it gone, and no later look ends it.
        let told = |s: &SyncStatus| matches!(&s.state, SyncState::Unconfirmed(q) if q.to_string().contains(GONE));
        crate::gone::running::settles(&l, from, told);
        drop(sync);
        assert!(l.origin_show(OLD).is_some(), "the last sync deleted it");
    }
}

#[test]
fn once_the_rule_goes_after_a_yes_the_private_file_is_asked_about() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    let asked = asks_about(&sb, &w, NEW);
    sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
    write(&w, EXCLUDE, "");
    stays(&sb, &w, &[NEW]);
}
