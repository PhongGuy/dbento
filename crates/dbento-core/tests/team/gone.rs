//! A file of the team's that a rename moved to where a rule keeps it here, and whose copy there is
//! gone as well: the team still loses nothing unasked.

use std::fs;
use std::path::Path;

use dbento_core::{SyncOutcome, TeamDeletes, team_question};

use crate::deletes::{asks, bring_back, has, question, remove, sync, synced};
use crate::moved::{EXCLUDE, MINE, NEW, OLD, force, shared, stuck};
use crate::private::renamed::{called, carry, plan_of, rename_from, team_has};
use crate::private::{NOTE, bare, bind, held};
use crate::support::{Sandbox, read, write};

/// How the question tells that the copy is gone.
pub(crate) const GONE: &str = "It had moved to queries/scratch/a.sql, where a rule kept it on this \
                               machine, and is no longer there. ";
/// The same with something else there by now.
const OTHER: &str = "It had moved to queries/scratch/a.sql, where a rule kept it on this machine. ";

/// The sync asks about [`OLD`] with `text`, and the team still has it.
#[track_caller]
fn asks_with(sb: &Sandbox, w: &Path, text: &str) -> TeamDeletes {
    let asked = asks(sb, w, &sb.options(), &[OLD]);
    let told = asked.to_string();
    assert_eq!(told.matches(text).count(), 1, "{told}");
    assert!(!told.contains("git add"), "{told}");
    assert!(has(sb, &[OLD]), "the team lost it");
    assert!(!has(sb, &[NEW]), "the private name was sent");
    asked
}

/// Takes [`OLD`] away as any file and syncs: nothing is asked.
#[track_caller]
fn a_plain_delete_goes_through(sb: &Sandbox, w: &Path, case: &str) {
    remove(w, &[OLD]);
    let got = sync(sb, w, &sb.options());
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{case}: {got:?}");
    assert!(!has(sb, &[OLD]), "{case}");
}

#[test]
fn every_answer_ends_it_and_a_later_delete_is_an_ordinary_one() {
    for asked_before in [true, false] {
        for answer in ["yes", "back", "by hand", "team edits", "team deletes"] {
            let case = format!("{answer}, asked before: {asked_before}");
            let sb = Sandbox::new();
            let w = stuck(&sb);
            if asked_before {
                question(&sb, &w, &sb.options(), &[OLD]);
            }
            remove(&w, &[NEW]);
            let asked = asks_with(&sb, &w, GONE);
            let mate = sb.clone_as("mate");
            match answer {
                "yes" => {
                    let yes = sb.options().delete_for_everyone(asked);
                    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
                    assert!(!has(&sb, &[OLD]));
                    write(&w, OLD, "again\n");
                    synced(&sb, &w);
                }
                // No sync comes between this and the delete.
                "back" => assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [OLD]),
                "by hand" => {
                    write(&w, OLD, "the team's\n");
                    synced(&sb, &w);
                }
                "team edits" => {
                    sb.teammate(&mate, OLD, Some("theirs\n"));
                    let got = sync(&sb, &w, &sb.options()).unwrap();
                    assert!(matches!(got, SyncOutcome::Conflicted(_)), "{got:?}");
                    assert_eq!(sb.origin_show(OLD).as_deref(), Some("theirs\n"));
                    synced(&sb, &w);
                }
                _ => {
                    sb.teammate(&mate, OLD, None);
                    synced(&sb, &w);
                    write(&w, OLD, "again\n");
                    synced(&sb, &w);
                }
            }
            assert!(has(&sb, &[OLD]) && w.join(OLD).exists(), "{case}");
            a_plain_delete_goes_through(&sb, &w, &case);
        }
    }
}

#[test]
fn a_folder_or_a_link_in_its_place_is_no_copy() {
    type Put<'a> = &'a dyn Fn(&Path);
    let folder = |at: &Path| fs::create_dir(at).unwrap();
    let mut kinds: Vec<(&str, Put<'_>)> = vec![("a folder", &folder)];
    #[cfg(unix)]
    let link = |at: &Path| std::os::unix::fs::symlink("/etc/hostname", at).unwrap();
    #[cfg(unix)]
    kinds.push(("a link", &link));
    for (kind, put) in kinds {
        for asked_before in [true, false] {
            let sb = Sandbox::new();
            let w = stuck(&sb);
            if asked_before {
                question(&sb, &w, &sb.options(), &[OLD]);
            }
            remove(&w, &[NEW]);
            put(&w.join(NEW));
            for _ in 0..2 {
                asks_with(&sb, &w, OTHER);
            }
            assert!(w.join(NEW).symlink_metadata().is_ok(), "{kind}");
        }
    }
}

#[test]
fn a_rule_that_went_with_the_copy_still_counts_once_it_was_seen() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    question(&sb, &w, &sb.options(), &[OLD]);
    remove(&w, &[NEW]);
    write(&w, EXCLUDE, "");
    for _ in 0..2 {
        asks_with(&sb, &w, GONE);
    }
}

#[test]
fn another_file_at_that_name_later_is_not_the_team_s() {
    for answered in [true, false] {
        let sb = Sandbox::new();
        let w = stuck(&sb);
        // With the rule seen, the question outlives that too.
        question(&sb, &w, &sb.options(), &[OLD]);
        remove(&w, &[NEW]);
        let asked = asks_with(&sb, &w, GONE);
        if answered {
            let yes = sb.options().delete_for_everyone(asked);
            sync(&sb, &w, &yes).unwrap();
        }
        write(&w, NEW, "quite another\n");
        if answered {
            synced(&sb, &w);
        } else {
            asks_with(&sb, &w, OTHER);
        }
        write(&w, EXCLUDE, "");
        let _ = sync(&sb, &w, &sb.options());
        assert_eq!(held(&sb, &w), [NEW], "answered: {answered}");
        assert_eq!(has(&sb, &[OLD]), !answered);
        assert!(!has(&sb, &[NEW]) && !sb.stored(&bare(&sb), "quite another\n"));
    }
}

#[test]
fn a_copy_that_went_unseen_goes_by_the_rules_of_the_day() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    remove(&w, &[NEW]);
    for _ in 0..2 {
        asks_with(&sb, &w, GONE);
    }
    write(&w, EXCLUDE, "");
    synced(&sb, &w);
    assert!(!has(&sb, &[OLD]));
}

#[test]
fn a_move_that_nothing_new_hides_leaves_an_ordinary_file() {
    for synced_between in [true, false] {
        // Without a rule.
        let sb = Sandbox::new();
        let w = shared(&sb, "*.tmp\n");
        rename_from(&sb, &w, "pg", "scratch");
        if synced_between {
            synced(&sb, &w);
        }
        remove(&w, &[NEW]);
        synced(&sb, &w);
        assert!(!has(&sb, &[OLD]) && !has(&sb, &[NEW]), "{synced_between}");

        // Below the one that hid it before.
        let sb = Sandbox::new();
        let w = called(&sb, "*.local.sql\n", "pg");
        force(&sb, &w, "queries/pg/a.local.sql", "the team's\n");
        rename_from(&sb, &w, "pg", "scratch");
        if synced_between {
            synced(&sb, &w);
        }
        remove(&w, &["queries/scratch/a.local.sql"]);
        synced(&sb, &w);
        for folder in ["pg", "scratch"] {
            assert_eq!(team_has(&sb, folder), [""; 0], "{synced_between}");
        }
    }
}

#[test]
fn a_second_rename_to_a_plain_name_takes_it_along_though_it_was_asked_about() {
    let sb = Sandbox::new();
    let w = stuck(&sb);
    question(&sb, &w, &sb.options(), &[OLD]);
    rename_from(&sb, &w, "scratch", "live");
    // What was private below the old name would wait for an answer, but this is the team's.
    synced(&sb, &w);
    assert_eq!(team_has(&sb, "live"), ["a.sql"]);
    assert!(!has(&sb, &[OLD]));
    remove(&w, &["queries/live/a.sql"]);
    synced(&sb, &w);
    assert_eq!(team_has(&sb, "live"), [""; 0]);
}

/// Puts the file back where it was, as a user who thinks better of the rename.
fn move_back(w: &Path) {
    fs::create_dir_all(w.join("queries/pg")).unwrap();
    fs::rename(w.join(NEW), w.join(OLD)).unwrap();
}

/// Whether the note of `w` still has a move or a question about one.
fn has_moves(w: &Path) -> bool {
    read(w, NOTE)
        .unwrap()
        .split('\0')
        .any(|r| r.starts_with("m "))
}

/// A private file that takes the name [`NEW`] while [`OLD`] is deleted stays here when the rule goes.
#[track_caller]
fn a_private_file_there_stays(sb: &Sandbox, w: &Path, case: &str) {
    remove(w, &[OLD]);
    write(w, NEW, "quite another\n");
    synced(sb, w);
    assert!(!has(sb, &[OLD]), "{case}");
    write(w, EXCLUDE, "");
    let _ = sync(sb, w, &sb.options());
    assert_eq!(held(sb, w), [NEW], "{case}");
    assert!(!sb.stored(&bare(sb), "quite another\n"), "{case}: sent");
}

#[test]
fn a_file_that_is_back_has_not_moved_any_more() {
    for looked in [true, false] {
        for how in ["moved back", "brought back"] {
            for synced_after in [true, false] {
                for private in [true, false] {
                    let case = format!("{how}, looked {looked}, {synced_after}, {private}");
                    let sb = Sandbox::new();
                    let w = stuck(&sb);
                    if looked {
                        question(&sb, &w, &sb.options(), &[OLD]);
                    }
                    if how == "moved back" {
                        move_back(&w);
                        let open = team_question(&bind(&sb, &w, "write"), &w, &sb.options());
                        assert!(matches!(open, Ok(None)), "{case}: {open:?}");
                    } else {
                        remove(&w, &[NEW]);
                        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [OLD]);
                    }
                    if synced_after || how == "moved back" {
                        synced(&sb, &w);
                        assert!(!has_moves(&w), "{case}");
                    }
                    if private {
                        a_private_file_there_stays(&sb, &w, &case);
                    } else {
                        a_plain_delete_goes_through(&sb, &w, &case);
                    }
                }
            }
        }
    }
}

/// Renames `pg` of `w` to `scratch`, stopped after the note was written, and with `moved` after the
/// folder has moved too: what comes after that never happens.
fn stopped_rename(sb: &Sandbox, w: &Path, moved: bool) {
    stopped(sb, w, ("pg", "scratch"), moved);
}

/// The same for the connection `old` and its name `new`.
fn stopped(sb: &Sandbox, w: &Path, (old, new): (&str, &str), moved: bool) {
    let plan = plan_of(w, old, new);
    let hold = carry(sb, w, &plan, &sb.options()).unwrap();
    let note = fs::read(w.join(NOTE)).unwrap();
    plan.apply().unwrap();
    if moved {
        plan.move_queries().unwrap();
    }
    drop(hold);
    fs::write(w.join(NOTE), note).unwrap();
}

#[test]
fn a_rename_stopped_before_the_folder_moved_may_be_done_by_hand() {
    let sb = Sandbox::new();
    let w = shared(&sb, "*.tmp\n");
    stopped_rename(&sb, &w, false);
    write(&w, EXCLUDE, "queries/scratch/\n");
    // Another file at the new name is none of the team's while its own has not moved.
    write(&w, NEW, "quite another\n");
    synced(&sb, &w);
    assert!(has(&sb, &[OLD]) && !has(&sb, &[NEW]));
    write(&w, EXCLUDE, "");
    let _ = sync(&sb, &w, &sb.options());
    assert_eq!(held(&sb, &w), [NEW]);
    assert!(!sb.stored(&bare(&sb), "quite another\n"));

    for hides in [true, false] {
        let sb = Sandbox::new();
        let w = shared(&sb, "*.tmp\n");
        stopped_rename(&sb, &w, false);
        for _ in 0..2 {
            synced(&sb, &w);
        }
        assert!(has(&sb, &[OLD]), "it has not moved yet");
        fs::rename(w.join("queries/pg"), w.join("queries/scratch")).unwrap();
        if hides {
            write(&w, EXCLUDE, "queries/scratch/\n");
            question(&sb, &w, &sb.options(), &[OLD]);
            move_back(&w);
            synced(&sb, &w);
            assert!(!has_moves(&w));
            a_private_file_there_stays(&sb, &w, "by hand");
        } else {
            synced(&sb, &w);
            assert_eq!(team_has(&sb, "scratch"), ["a.sql"]);
            assert!(!has(&sb, &[OLD]));
        }
    }
}

/// Nobody saw the team's file arrive at the new name, so a text of its own there is the user's.
#[test]
fn a_private_file_below_a_rule_is_not_sent_for_one_whose_rename_was_stopped() {
    for share in [false, true] {
        let sb = Sandbox::new();
        let w = shared(&sb, "*.tmp\n");
        stopped_rename(&sb, &w, false);
        remove(&w, &[OLD]);
        write(&w, EXCLUDE, "queries/scratch/\n");
        write(&w, NEW, "quite another\n");
        question(&sb, &w, &sb.options(), &[OLD]);
        write(&w, EXCLUDE, "");
        for _ in 0..2 {
            let asked = sync(&sb, &w, &sb.options());
            assert!(!sb.stored(&bare(&sb), "quite another\n"), "sent: {asked:?}");
            assert!(has(&sb, &[OLD]), "deleted: {asked:?}");
        }
        assert_eq!(held(&sb, &w), [NEW]);
        // Each file has an answer of its own.
        if share {
            assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [OLD]);
            synced(&sb, &w);
        } else {
            let asked = question(&sb, &w, &sb.options(), &[OLD]);
            sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
        }
        assert_eq!(has(&sb, &[OLD]), share);
        assert_eq!(held(&sb, &w), [NEW]);
        assert!(!sb.stored(&bare(&sb), "quite another\n"));
    }
}

/// The first rename saw the team's file arrive, which says nothing of the second one's new name.
#[test]
fn a_private_file_is_not_sent_where_the_second_rename_was_stopped() {
    let (last, rule) = ("queries/last/a.sql", "queries/last/\n");
    let sb = Sandbox::new();
    let w = shared(&sb, "*.tmp\n");
    rename_from(&sb, &w, "pg", "scratch");
    stopped(&sb, &w, ("scratch", "last"), false);
    remove(&w, &[NEW]);
    write(&w, EXCLUDE, rule);
    write(&w, last, "quite another\n");
    question(&sb, &w, &sb.options(), &[OLD]);
    write(&w, EXCLUDE, "");
    for _ in 0..2 {
        let asked = sync(&sb, &w, &sb.options());
        assert!(!sb.stored(&bare(&sb), "quite another\n"), "sent: {asked:?}");
        assert!(has(&sb, &[OLD]), "deleted: {asked:?}");
    }
    assert_eq!(held(&sb, &w), [last]);

    // Where both were done, the user's own edit goes along once no rule hides it.
    let sb = Sandbox::new();
    let w = shared(&sb, "*.tmp\n");
    rename_from(&sb, &w, "pg", "scratch");
    rename_from(&sb, &w, "scratch", "last");
    write(&w, EXCLUDE, rule);
    write(&w, last, MINE);
    question(&sb, &w, &sb.options(), &[OLD]);
    write(&w, EXCLUDE, "");
    synced(&sb, &w);
    assert_eq!(sb.origin_show(last).as_deref(), Some(MINE));
    assert!(!has(&sb, &[OLD]));
}

/// As after a rename that an older version did: the note does not tell that the file has come.
#[test]
fn an_edited_file_that_nobody_saw_arrive_is_asked_about_once() {
    let sb = Sandbox::new();
    // The same rule hides it under both names, so it would go along.
    let w = shared(&sb, "a.sql\n");
    stopped_rename(&sb, &w, true);
    write(&w, NEW, MINE);
    let asked = asks(&sb, &w, &sb.options(), &[OLD]);
    assert!(!sb.stored(&bare(&sb), MINE));
    sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
    for _ in 0..2 {
        synced(&sb, &w);
        assert!(!has(&sb, &[OLD]) && !has(&sb, &[NEW]));
    }
    assert_eq!(read(&w, NEW).as_deref(), Some(MINE));
}

#[test]
fn a_rename_stopped_after_the_folder_moved_loses_and_sends_nothing() {
    for then in ["stays", "goes", "comes back"] {
        let sb = Sandbox::new();
        let w = shared(&sb, "*.tmp\n");
        stopped_rename(&sb, &w, true);
        write(&w, EXCLUDE, "queries/scratch/\n");
        write(&w, NEW, MINE);
        match then {
            "stays" => drop(question(&sb, &w, &sb.options(), &[OLD])),
            "goes" => {
                remove(&w, &[NEW]);
                asks_with(&sb, &w, GONE);
            }
            _ => {
                question(&sb, &w, &sb.options(), &[OLD]);
                move_back(&w);
                synced(&sb, &w);
                a_private_file_there_stays(&sb, &w, then);
                continue;
            }
        }
        assert!(has(&sb, &[OLD]) && !has(&sb, &[NEW]), "{then}");
        assert!(!sb.stored(&bare(&sb), MINE), "{then}");
    }
}

#[test]
fn a_second_rename_after_the_copy_went_still_knows_the_rule() {
    for asked_before in [true, false] {
        for at in [EXCLUDE, "queries/scratch/.gitignore"] {
            for next in ["live", "pg"] {
                let sb = Sandbox::new();
                let w = shared(&sb, "*.tmp\n");
                rename_from(&sb, &w, "pg", "scratch");
                let hides = if at == EXCLUDE {
                    "queries/scratch/\n"
                } else {
                    "*.sql\n"
                };
                write(&w, at, hides);
                if asked_before {
                    question(&sb, &w, &sb.options(), &[OLD]);
                }
                remove(&w, &[NEW]);
                rename_from(&sb, &w, "scratch", next);
                let got = sync(&sb, &w, &sb.options());
                let case = format!("{at}, {next}, asked before: {asked_before}: {got:?}");
                assert!(has(&sb, &[OLD]), "{case}");
                question(&sb, &w, &sb.options(), &[OLD]);
            }
        }
    }
}

/// Commits the repository `rel` of its own into `w` and gives it to the team.
pub(crate) fn repository(sb: &Sandbox, w: &Path, rel: &str) {
    let at = w.join(rel);
    fs::create_dir_all(&at).unwrap();
    sb.git(&at, &["init", "-q"]);
    write(&at, "x.sql", "x\n");
    sb.git(&at, &["add", "-A"]);
    sb.git(&at, &["commit", "-qm", "x"]);
    sb.git(w, &["add", "-f", rel]);
    sb.git(w, &["commit", "-qm", "repository"]);
    sb.git(w, &["push", "-q", "origin", "main"]);
}

#[test]
fn a_repository_in_a_renamed_folder_blocks_no_sync() {
    for how in ["there", "empty", "gone"] {
        for hides in [true, false] {
            let case = format!("{how}, hidden: {hides}");
            let sb = Sandbox::new();
            let w = called(&sb, "*.tmp\n", "pg");
            repository(&sb, &w, "queries/pg/repo");
            synced(&sb, &w);
            assert_eq!(team_has(&sb, "pg"), ["repo"], "the set-up");
            if how == "empty" {
                fs::remove_dir_all(w.join("queries/pg/repo")).unwrap();
                fs::create_dir(w.join("queries/pg/repo")).unwrap();
            }
            rename_from(&sb, &w, "pg", "scratch");
            if hides {
                write(&w, EXCLUDE, "queries/scratch/\n");
            }
            if how == "gone" {
                fs::remove_dir_all(w.join("queries/scratch")).unwrap();
            }
            for _ in 0..3 {
                let got = sync(&sb, &w, &sb.options());
                assert!(matches!(got, Ok(SyncOutcome::Synced)), "{case}: {got:?}");
            }
            // A sync adds no repository, so the new name is the user's to add.
            for folder in ["pg", "scratch"] {
                assert_eq!(team_has(&sb, folder), [""; 0], "{case}");
            }
            let open = team_question(&bind(&sb, &w, "write"), &w, &sb.options());
            assert!(matches!(open, Ok(None)), "{case}: {open:?}");
            assert!(!read(&w, NOTE).unwrap().contains(".git/dbento-"), "{case}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_link_of_the_team_s_is_not_lost_unasked_below_a_rule() {
    for hides in [true, false] {
        for gone in [true, false] {
            let sb = Sandbox::new();
            let w = called(&sb, "*.tmp\n", "pg");
            fs::create_dir_all(w.join("queries/pg")).unwrap();
            std::os::unix::fs::symlink("b.sql", w.join(OLD)).unwrap();
            sb.git(&w, &["add", "-f", OLD]);
            sb.git(&w, &["commit", "-qm", "link"]);
            sb.git(&w, &["push", "-q", "origin", "main"]);
            synced(&sb, &w);
            rename_from(&sb, &w, "pg", "scratch");
            if hides {
                write(&w, EXCLUDE, "queries/scratch/\n");
            }
            if gone {
                fs::remove_file(w.join(NEW)).unwrap();
            }
            if !hides {
                // A sync sends no new link, so one that moves is one less.
                synced(&sb, &w);
                assert!(!has(&sb, &[OLD]) && !has(&sb, &[NEW]));
                continue;
            }
            let asked = asks_with(&sb, &w, if gone { GONE } else { OTHER });
            if gone {
                assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [OLD]);
                // Dbento writes no links, only their text.
                assert_eq!(read(&w, OLD).as_deref(), Some("b.sql"));
            } else {
                let yes = sb.options().delete_for_everyone(asked);
                assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
            }
            synced(&sb, &w);
            assert_eq!(has(&sb, &[OLD]), gone);
        }
    }
}

#[cfg(unix)]
mod at_any_call {
    use dbento_core::GitOptions;

    use super::*;
    use crate::private::renamed::SIDE;
    use crate::support::{alone_wrapped, at_every_call};

    /// The note's mark of a file that a rule was seen to keep here.
    const SEEN: &str = "m .git/dbento-kept/";

    /// A git that counts its calls and takes `what` of the workspace away right before or after call
    /// `at` does its work, with the note as it is then put aside; with 0 it only counts.
    fn taking(sb: &Sandbox, w: &Path, what: &str, at: usize, after: bool) -> GitOptions {
        let take = format!(
            "{{ cp '{0}/{NOTE}' \"$P/note\" 2>/dev/null; rm -rf '{0}/{what}'; }}",
            w.display()
        );
        let (first, then) = if after { (":", &*take) } else { (&*take, ":") };
        sb.wrapped(&format!(
            "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1)); echo $n > \"$P/n\"\n\
             if [ $n = {at} ]; then {first}; \"$real\" \"$@\"; r=$?; {then}; exit $r; fi\n\
             exec \"$real\" \"$@\"",
            sb.path().display()
        ))
    }

    /// Runs `work` on a copy of `ready` for every call that it makes, before and after each, with
    /// `what` gone from there on. `check` is given the copy.
    fn everywhere<T>(
        ready: &Sandbox,
        what: &str,
        work: impl Fn(&Sandbox, &Path, &GitOptions) -> T + Sync,
        check: impl Fn(&Sandbox, &Path, T, &str) + Sync,
    ) {
        let count = ready.copy(&["w"]);
        let w = count.path().join("w");
        work(&count, &w, &taking(&count, &w, what, 0, false));
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
        assert!(calls > 10, "{calls}");
        // All failures count, as each of them is a file lost.
        let failed = std::sync::Mutex::new(Vec::new());
        at_every_call(calls, |at, after| {
            let sb = ready.copy(&["w"]);
            let w = sb.path().join("w");
            let call = format!("call {at} of {calls}, after: {after}");
            let got = work(&sb, &w, &taking(&sb, &w, what, at, after));
            assert!(!w.join(what).exists(), "{call}: it is still there");
            let checked = std::panic::AssertUnwindSafe(|| check(&sb, &w, got, &call));
            if std::panic::catch_unwind(checked).is_err() {
                failed.lock().unwrap().push(call);
            }
        });
        let failed = failed.into_inner().unwrap();
        assert!(failed.is_empty(), "{} failed: {failed:#?}", failed.len());
    }

    #[test]
    fn a_copy_that_goes_during_a_sync_costs_the_team_nothing() {
        alone_wrapped(|| {
            let ready = Sandbox::new();
            stuck(&ready);
            everywhere(
                &ready,
                NEW,
                |sb, w, opts| drop(sync(sb, w, opts)),
                |sb, w, (), call| {
                    assert!(has(sb, &[OLD]), "{call}: the team lost it");
                    asks_with(sb, w, GONE);
                },
            );
        });
    }

    #[test]
    fn a_copy_that_goes_during_a_look_at_the_question_leaves_it_open() {
        alone_wrapped(|| {
            let ready = Sandbox::new();
            stuck(&ready);
            let ask = |sb: &Sandbox, w: &Path, opts: &GitOptions| {
                team_question(&bind(sb, w, "write"), w, opts)
            };
            everywhere(&ready, NEW, ask, |_, _, got, call| {
                assert!(!matches!(got, Ok(None)), "{call}: nothing to ask");
            });
        });
    }

    /// The rule is in the folder that goes. Dbento's own patterns hide the second name as well.
    fn with_its_rule(rules: &str, name: &str) -> (Sandbox, String) {
        let ready = Sandbox::new();
        let w = shared(&ready, rules);
        rename_from(&ready, &w, "pg", name);
        let folder = format!("queries/{name}");
        write(&w, &format!("{folder}/.gitignore"), "*.sql\n");
        write(&w, &format!("{folder}/a.sql"), MINE);
        (ready, folder)
    }

    #[test]
    fn a_copy_that_goes_with_its_rule_after_a_question_costs_the_team_nothing() {
        alone_wrapped(|| {
            for (rules, name) in [("*.tmp\n", "scratch"), (SIDE, "scratch-journal")] {
                let (ready, folder) = with_its_rule(rules, name);
                question(&ready, &ready.path().join("w"), &ready.options(), &[OLD]);
                everywhere(
                    &ready,
                    &folder,
                    |sb, w, opts| drop(sync(sb, w, opts)),
                    |sb, w, (), call| {
                        assert!(has(sb, &[OLD]), "{call}: the team lost it");
                        let told = question(sb, w, &sb.options(), &[OLD]).to_string();
                        assert!(told.contains("and is no longer there. "), "{told}");
                    },
                );
            }
        });
    }

    #[test]
    fn a_copy_that_goes_with_its_rule_is_asked_about_once_the_note_has_it() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        alone_wrapped(|| {
            for (rules, name) in [("*.tmp\n", "scratch"), (SIDE, "scratch-journal")] {
                let (ready, folder) = with_its_rule(rules, name);
                let seen = AtomicUsize::new(0);
                everywhere(
                    &ready,
                    &folder,
                    |sb, w, opts| drop(sync(sb, w, opts)),
                    |sb, w, (), call| {
                        if read(sb.path(), "note").is_some_and(|note| note.contains(SEEN)) {
                            seen.fetch_add(1, SeqCst);
                            assert!(has(sb, &[OLD]), "{call}: the team lost it");
                            question(sb, w, &sb.options(), &[OLD]);
                        }
                    },
                );
                assert!(seen.into_inner() > 10, "{name}: the note never had it");
            }
        });
    }
}

#[cfg(unix)]
pub(crate) mod running {
    use std::time::Duration;

    use dbento_core::{FolderSyncError, SyncError, SyncState, SyncStatus, team_sync};

    use super::*;
    use crate::live::{Live, eventually, live, unconfirmed};
    use crate::moved::running::{OFTEN, open_with};

    /// Waits for the first status after `from` that `is_it` accepts and for more after that. All the
    /// while the question stands and the team has its file.
    #[track_caller]
    pub(crate) fn settles(l: &Live, from: usize, is_it: impl Fn(&SyncStatus) -> bool) {
        let ended = |s: &SyncStatus| is_it(s) || s.state == SyncState::Synced;
        l.seen.wait(from, ended);
        std::thread::sleep(OFTEN * 6);
        let all = l.seen.since(from);
        let others: Vec<&SyncState> = all
            .iter()
            .filter(|s| !unconfirmed(s))
            .map(|s| &s.state)
            .collect();
        let left = l.origin_show(OLD);
        assert!(others.is_empty(), "came: {others:?}, the team has {left:?}");
        assert!(left.is_some(), "the team lost it");
        assert!(is_it(&l.seen.last()), "{:?}", l.seen.last());
    }

    fn tells_gone(s: &SyncStatus) -> bool {
        matches!(&s.state, SyncState::Unconfirmed(asked) if asked.to_string().contains(GONE))
    }

    #[test]
    fn a_copy_that_goes_in_the_middle_of_a_look_leaves_the_question() {
        let l = live("write");
        let (armed, taken) = (l.sb.path().join("armed"), l.sb.path().join("taken"));
        // While the question stands, only a look at it gets to this call: after it has told which
        // files are missing, and before it reads the note once more.
        let git = l.sb.wrapped(&format!(
            "case \" $* \" in *' rev-parse --git-path index '*) if [ -e '{}' ] && [ ! -e '{taken}' ]\n\
             then rm -f '{}'; : > '{taken}'; fi;; esac\nexec \"$real\" \"$@\"",
            armed.display(),
            l.ws.join(NEW).display(),
            taken = taken.display(),
        ));
        let config = l.config().poll_every(OFTEN).silence(OFTEN).git(git);
        let (_sync, _) = open_with(&l, config);
        let from = l.seen.mark();
        fs::write(&armed, "").unwrap();
        assert!(eventually(|| taken.exists()), "no look came");
        settles(&l, from, tells_gone);
    }

    /// A copy that is gone is asked about when a sync comes, which `by` sets off.
    fn asks_once_it_syncs(by: &str) {
        let l = live("write");
        // No look of its own comes in between.
        let long = Duration::from_secs(600);
        let (sync, _) = open_with(&l, l.config().poll_every(long).silence(long));
        let mut sync = Some(sync);
        if matches!(by, "restart" | "one shot") {
            sync = None;
        }
        fs::remove_file(l.ws.join(NEW)).unwrap();
        let from = l.seen.mark();
        match (by, &sync) {
            ("restart", _) => sync = Some(l.start(l.config())),
            ("flush", Some(sync)) => sync.flush(),
            ("changed", Some(sync)) => sync.changed(),
            _ => sync = None,
        }
        if sync.is_some() {
            let ends = |s: &SyncStatus| tells_gone(s) || s.state == SyncState::Synced;
            l.seen.wait(from, ends);
        }
        drop(sync);
        let all = l.seen.since(from);
        let states: Vec<&SyncState> = all.iter().map(|s| &s.state).collect();
        let left = l.origin_show(OLD);
        assert!(left.is_some(), "{by}: the team lost it; {states:?}");
        assert!(!states.contains(&&SyncState::Synced), "{by}: {states:?}");
        let got = team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &l.sb.options());
        let left = l.origin_show(OLD);
        assert!(left.is_some(), "{by}: the team lost it; {got:?}");
        let Err(FolderSyncError::Sync(SyncError::Unconfirmed { deletes, .. })) = &got else {
            panic!("{by}: nothing was asked: {got:?}");
        };
        assert!(deletes.to_string().contains(GONE), "{by}: {deletes}");
    }

    #[test]
    fn a_copy_that_is_gone_is_asked_about_after_a_restart() {
        asks_once_it_syncs("restart");
    }

    #[test]
    fn a_copy_that_is_gone_is_asked_about_by_a_flush() {
        asks_once_it_syncs("flush");
    }

    #[test]
    fn a_copy_that_is_gone_is_asked_about_when_the_folder_changed() {
        asks_once_it_syncs("changed");
    }

    #[test]
    fn a_copy_that_is_gone_is_asked_about_by_the_sync_of_a_stop() {
        asks_once_it_syncs("stop");
    }

    #[test]
    fn a_copy_that_is_gone_is_asked_about_by_a_sync_of_the_command_line() {
        asks_once_it_syncs("one shot");
    }
}
