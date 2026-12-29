//! A sync that would empty many of the team's files, or take its `.gitignore` away, asks as it does
//! before it deletes them.

use std::fs;
use std::path::Path;

use dbento_core::{SyncError, SyncOutcome};

use crate::deletes::{
    A, B, C, D, E, FIVE, TOML, all_back, asks, bring_back, five, has, origin, publish, question,
    remove, sync, synced, team,
};
use crate::support::{Sandbox, read, write};

const RULES: &str = ".gitignore";
const OWN: &str = "queries/private/own.sql";

/// Leaves `paths` without a byte.
fn blank(w: &Path, paths: &[&str]) {
    for path in paths {
        write(w, path, "");
    }
}

/// The team's files as `mate`, a clone of its own, sees them after a pull.
fn pulled(sb: &Sandbox, mate: &Path) {
    sb.git(mate, &["pull", "-q"]);
}

/// Five queries, a `.gitignore` that hides `queries/private/` and a query and a database in there.
fn with_rules(sb: &Sandbox) -> std::path::PathBuf {
    let w = five(sb);
    write(&w, RULES, "queries/private/\n");
    publish(sb, &w);
    write(&w, OWN, "my own\n");
    write(&w, "queries/private/data.db", "rows\n");
    write(&w, "queries/private/id.pem", "secret\n");
    w
}

/// Loses the `.gitignore` of `w`, by deleting or by emptying it.
fn lose_rules(w: &Path, by_emptying: bool) {
    if by_emptying {
        blank(w, &[RULES]);
    } else {
        remove(w, &[RULES]);
    }
}

/// Whether git in `w` has stored the text that `rel` has on disk.
fn is_stored(sb: &Sandbox, w: &Path, rel: &str) -> bool {
    let id = sb.git(w, &["hash-object", rel]);
    let all = ["cat-file", "--batch-all-objects", "--batch-check"];
    sb.git(w, &all).contains(id.trim())
}

#[test]
fn many_emptied_files_ask_and_the_yes_empties_them() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    blank(&w, &FIVE);
    asks(&sb, &w, &sb.options(), &FIVE);
    let asked = asks(&sb, &w, &sb.options(), &FIVE);
    assert_eq!(
        asked.to_string(),
        "5 files are empty here, and syncing would empty them for the whole team: queries/a.sql, \
         queries/b.sql, queries/c.sql and 2 more. Nothing was sent. Empty them for everyone, or \
         bring their text back?"
    );
    assert_eq!(asked.emptied(), FIVE);
    assert!(!asked.only_deletes());
    let got = sync(&sb, &w, &sb.options().delete_for_everyone(asked));
    assert_eq!(got.unwrap(), SyncOutcome::Synced);
    synced(&sb, &w);
    pulled(&sb, &mate);
    for path in FIVE {
        assert_eq!(read(&mate, path).as_deref(), Some(""), "{path}");
    }
}

#[test]
fn bringing_back_the_text_of_emptied_files_ends_the_question() {
    // By hand: how many of the five are committed as empty before the rest are.
    for committed in [0, 2, 5] {
        let sb = Sandbox::new();
        let w = five(&sb);
        let mate = sb.clone_as("mate");
        blank(&w, &FIVE[..committed]);
        if committed > 0 {
            sb.git(&w, &["commit", "-qam", "by hand"]);
        }
        blank(&w, &FIVE[committed..]);
        asks(&sb, &w, &sb.options(), &FIVE);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{committed}");
        all_back(&sb, &w, &FIVE);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [""; 0]);
        pulled(&sb, &mate);
        assert_eq!(read(&mate, A).as_deref(), Some("select 1;\n"));
        assert_eq!(read(&mate, B).as_deref(), Some("select 'queries/b.sql';\n"));
    }
}

#[test]
fn emptied_and_deleted_files_add_up() {
    let more: Vec<String> = (0..9).map(|n| format!("queries/{n}.sql")).collect();
    let more: Vec<&str> = [
        &FIVE[1..],
        &more.iter().map(String::as_str).collect::<Vec<_>>(),
    ]
    .concat();
    let sb = Sandbox::new();
    let w = team(&sb, &more);
    remove(&w, &[A, B]);
    blank(&w, &[C, D]);
    synced(&sb, &w);
    assert_eq!(sb.origin_show(C).as_deref(), Some(""), "four of 14 go");

    let sb = Sandbox::new();
    let w = team(&sb, &more);
    remove(&w, &[A, B]);
    blank(&w, &[C, D, E]);
    let asked = asks(&sb, &w, &sb.options(), &FIVE);
    assert_eq!(
        asked.to_string(),
        "Syncing would delete 2 files and empty 3 for the whole team: queries/a.sql, \
         queries/b.sql, queries/c.sql and 2 more. Nothing was sent. Sync anyway, or bring them \
         back?"
    );
    assert_eq!(asked.emptied(), [C, D, E]);
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
    assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");

    let sb = Sandbox::new();
    let w = team(&sb, &FIVE[1..4]);
    blank(&w, &[A, B]);
    asks(&sb, &w, &sb.options(), &[A, B]);
}

#[test]
fn edits_and_files_the_team_has_empty_never_ask() {
    let sb = Sandbox::new();
    let w = five(&sb);
    blank(&w, &[A]);
    synced(&sb, &w);
    assert_eq!(sb.origin_show(A).as_deref(), Some(""), "one goes");
    for path in &FIVE[1..] {
        write(&w, path, "\n");
    }
    write(&w, TOML, " ");
    synced(&sb, &w);
    assert_eq!(sb.origin_show(B).as_deref(), Some("\n"));

    // With all but one empty at the team already, one more is one.
    let sb = Sandbox::new();
    let w = five(&sb);
    blank(&w, &FIVE[1..]);
    write(&w, RULES, "");
    publish(&sb, &w);
    blank(&w, &[A]);
    remove(&w, &[RULES]);
    synced(&sb, &w);
    assert!(!has(&sb, &[RULES]), "there were no rules to lose");
}

#[test]
fn files_the_team_has_emptied_meanwhile_need_no_question() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    blank(&w, &FIVE);
    asks(&sb, &w, &sb.options(), &FIVE);
    blank(&mate, &FIVE);
    publish(&sb, &mate);
    synced(&sb, &w);
}

#[test]
fn the_workspace_file_asks_alone_when_it_is_empty() {
    let sb = Sandbox::new();
    let w = five(&sb);
    blank(&w, &[TOML]);
    let asked = asks(&sb, &w, &sb.options(), &[TOML]);
    assert_eq!(
        asked.to_string(),
        "dbento.toml is empty here, and syncing would empty it for the whole team. With an empty \
         dbento.toml the team cannot open this workspace. Nothing was sent. Empty it for everyone, \
         or bring its text back?"
    );
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [TOML]);
    all_back(&sb, &w, &[TOML]);
    assert_eq!(sb.origin_show(TOML).as_deref(), Some("name = \"seed\"\n"));
}

#[test]
fn a_file_whose_text_moved_is_not_missed() {
    let sb = Sandbox::new();
    let w = five(&sb);
    for path in FIVE {
        let text = read(&w, path).unwrap();
        write(&w, &path.replace("queries/", "queries/sub/"), &text);
    }
    blank(&w, &FIVE);
    synced(&sb, &w);
    assert_eq!(origin(&sb).len(), 11);
}

#[test]
fn a_yes_covers_the_files_as_they_were_shown() {
    // Gone instead of empty is the same loss.
    let sb = Sandbox::new();
    let w = five(&sb);
    blank(&w, &FIVE);
    let asked = asks(&sb, &w, &sb.options(), &FIVE);
    remove(&w, &[A, B]);
    let now = question(&sb, &w, &sb.options(), &FIVE);
    assert_eq!(now.code(), asked.code());
    let yes = sb.options().delete_for_everyone(asked);
    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
    assert!(!has(&sb, &[A]) && has(&sb, &[C]));

    // A file with text again is another question.
    let sb = Sandbox::new();
    let w = five(&sb);
    blank(&w, &FIVE);
    let asked = asks(&sb, &w, &sb.options(), &FIVE);
    write(&w, A, "text\n");
    let yes = sb.options().delete_for_everyone(asked);
    asks(&sb, &w, &yes, &FIVE[1..]);
}

#[test]
fn emptied_files_the_team_changed_since_stay_as_the_team_has_them() {
    let sb = Sandbox::new();
    let w = five(&sb);
    let mate = sb.clone_as("mate");
    blank(&w, &FIVE);
    asks(&sb, &w, &sb.options(), &FIVE);
    sb.teammate(&mate, B, Some("theirs\n"));
    let asked = asks(&sb, &w, &sb.options(), &[A, C, D, E]);
    assert_eq!(
        asked.to_string(),
        "5 files are empty here. Syncing would empty 4 files for the whole team: queries/a.sql, \
         queries/c.sql, queries/d.sql and 1 more. The other one was changed or deleted by the team \
         and stays as the team has it. Nothing was sent. Empty them for everyone, or bring the \
         files back?"
    );
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
    all_back(&sb, &w, &FIVE);
    assert_eq!(read(&w, B).as_deref(), Some("theirs\n"));
}

#[test]
fn a_lost_gitignore_asks_alone_and_names_what_it_kept_here() {
    for by_emptying in [false, true] {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        let mate = sb.clone_as("mate");
        lose_rules(&w, by_emptying);
        let asked = asks(&sb, &w, &sb.options(), &[RULES]);
        let gone = if by_emptying { "empty" } else { "gone" };
        assert_eq!(
            asked.to_string(),
            format!(
                ".gitignore is {gone} here, and syncing would remove its rules for the whole team. \
                 queries/private/own.sql, which it kept on this machine, would be sent too. \
                 Nothing was sent. Sync anyway, or bring it back?"
            )
        );
        assert_eq!(asked.follows(), [OWN]);
        for rel in [OWN, "queries/private/data.db", "queries/private/id.pem"] {
            assert!(!is_stored(&sb, &w, rel), "{rel} was stored for a question");
        }

        // One more file than was named is one too many.
        write(&w, "queries/private/two.sql", "more\n");
        let yes = sb.options().delete_for_everyone(asked.clone());
        let more = asks(&sb, &w, &yes, &[RULES]);
        assert_ne!(more.code(), asked.code());
        assert_eq!(more.follows(), [OWN, "queries/private/two.sql"]);
        assert!(!is_stored(&sb, &w, OWN));
        // One less is fine.
        remove(&w, &["queries/private/two.sql"]);
        let got = sync(&sb, &w, &sb.options().delete_for_everyone(more));
        assert_eq!(got.unwrap(), SyncOutcome::Synced);
        synced(&sb, &w);
        pulled(&sb, &mate);
        assert_eq!(read(&mate, RULES).is_some(), by_emptying);
        assert_eq!(read(&mate, OWN).as_deref(), Some("my own\n"));
        assert!(!has(&sb, &["queries/private/data.db"]), "databases stay");
        assert!(!has(&sb, &["queries/private/id.pem"]), "keys stay");
    }
}

#[test]
fn a_lost_gitignore_comes_back_and_its_files_stay_here() {
    for (by_emptying, committed) in [(false, false), (true, false), (false, true), (true, true)] {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        lose_rules(&w, by_emptying);
        if committed {
            sb.git(&w, &["commit", "-qam", "by hand"]);
        }
        asks(&sb, &w, &sb.options(), &[RULES]);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES]);
        assert_eq!(read(&w, RULES).as_deref(), Some("queries/private/\n"));
        all_back(&sb, &w, &[RULES]);
        assert!(!has(&sb, &[OWN]), "{by_emptying} {committed}");
        assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"));
    }
}

#[test]
fn files_a_yes_saved_offline_are_named_again_and_stay_here_after_all() {
    for back in [false, true] {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        remove(&w, &[RULES]);
        let asked = asks(&sb, &w, &sb.options(), &[RULES]);
        let away = sb.path().join("off.git");
        fs::rename(sb.path().join("origin.git"), &away).unwrap();
        let yes = sb.options().delete_for_everyone(asked.clone());
        let got = sync(&sb, &w, &yes);
        assert!(matches!(got, Err(SyncError::Git(_))), "{got:?}");
        assert_eq!(sb.git(&w, &["ls-files", OWN]).trim(), OWN, "it is saved");
        fs::rename(&away, sb.path().join("origin.git")).unwrap();
        let again = asks(&sb, &w, &sb.options(), &[RULES]);
        assert_eq!(again, asked);
        if back {
            assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES]);
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
        } else {
            let yes = sb.options().delete_for_everyone(again);
            assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
        }
        synced(&sb, &w);
        assert_eq!(has(&sb, &[OWN]), !back);
        assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"));
        assert_eq!(sb.origin_objects().contains(OWN), !back);
    }
}

#[test]
fn a_gitignore_missed_with_other_files_is_told_apart() {
    let sb = Sandbox::new();
    let w = with_rules(&sb);
    remove(&w, &[RULES, A, B, C]);
    let asked = asks(&sb, &w, &sb.options(), &[RULES, A, B, C]);
    assert_eq!(
        asked.to_string(),
        "Syncing would delete 4 files for the whole team: .gitignore, queries/a.sql, queries/b.sql \
         and 1 more. Without .gitignore its rules are gone for the whole team. \
         queries/private/own.sql, which it kept on this machine, would be sent too. Nothing was \
         sent. Sync anyway, or bring them back?"
    );
    let yes = sb.options().delete_for_everyone(asked);
    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
    synced(&sb, &w);
    assert_eq!(origin(&sb), [TOML, D, E, OWN]);
}

#[test]
fn a_gitignore_the_team_changed_meanwhile_still_names_what_it_kept_here() {
    let sb = Sandbox::new();
    let w = with_rules(&sb);
    let mate = sb.clone_as("mate");
    remove(&w, &[RULES]);
    asks(&sb, &w, &sb.options(), &[RULES]);
    sb.teammate(&mate, RULES, Some("queries/private/\n*.tmp\n"));
    let asked = asks(&sb, &w, &sb.options(), &[]);
    assert_eq!(
        asked.to_string(),
        ".gitignore is missing here. The team changed or deleted it since, so syncing deletes \
         nothing and keeps the team's version. queries/private/own.sql, which .gitignore kept on \
         this machine, would be sent too. Nothing was sent. Sync anyway, or bring the file back?"
    );
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES]);
    all_back(&sb, &w, &[RULES]);
    assert!(!has(&sb, &[OWN]));
    assert_eq!(
        read(&w, RULES).as_deref(),
        Some("queries/private/\n*.tmp\n")
    );
}

#[test]
fn new_databases_and_keys_never_go_and_tracked_ones_do() {
    let own = ["queries/own.db", "queries/own.pem", "snippets/own.sqlite"];
    for rules in ["", "!*.db\n!*.pem\n!*.sqlite\n"] {
        let sb = Sandbox::new();
        let w = five(&sb);
        write(&w, RULES, "*.db\n*.pem\n*.sqlite\n");
        write(&w, "queries/shared.db", "one\n");
        sb.git(&w, &["add", "-f", "queries/shared.db"]);
        publish(&sb, &w);
        for path in own {
            write(&w, path, "mine\n");
        }
        write(&w, "queries/shared.db", "two\n");
        if rules.is_empty() {
            // By a teammate, so nobody asks here.
            let mate = sb.clone_as("mate");
            sb.teammate(&mate, RULES, None);
            synced(&sb, &w);
            assert_eq!(read(&w, RULES), None);
        } else {
            write(&w, RULES, rules);
        }
        synced(&sb, &w);
        synced(&sb, &w);
        for path in own {
            assert!(!has(&sb, &[path]), "{path} was sent");
        }
        assert_eq!(
            sb.origin_show("queries/shared.db").as_deref(),
            Some("two\n")
        );
    }
}

#[test]
fn a_file_with_text_or_a_log_beside_it_is_in_the_way() {
    let sb = Sandbox::new();
    let w = team(&sb, &FIVE[1..]);
    write(&w, "queries/x.db3", "data\n");
    sb.git(&w, &["add", "-f", "queries/x.db3"]);
    publish(&sb, &w);
    let gone = [&FIVE[..], &["queries/x.db3"]].concat();
    blank(&w, &gone);
    write(&w, "queries/x.db3-wal", "log\n");
    asks(&sb, &w, &sb.options(), &gone);
    let got = bring_back(&sb, &w, &sb.options()).unwrap_err();
    assert!(
        matches!(&got, SyncError::BackBlocked { paths } if paths[..] == ["queries/x.db3-wal"]),
        "{got:?}"
    );
    assert_eq!(read(&w, A).as_deref(), Some(""), "nothing was changed");
    remove(&w, &["queries/x.db3-wal"]);
    // What has text again is not asked about, nor touched.
    write(&w, A, "sel");
    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), gone[1..]);
    assert_eq!(read(&w, A).as_deref(), Some("sel"));
    synced(&sb, &w);
    assert_eq!(sb.origin_show(A).as_deref(), Some("sel"));
    assert_eq!(sb.origin_show("queries/x.db3").as_deref(), Some("data\n"));
}

#[cfg(unix)]
mod unix {
    use super::*;

    #[test]
    fn a_text_written_while_files_come_back_stays_and_is_told() {
        // The one is the start of the old text, as if git had been stopped in the middle of it.
        for (text, at) in [
            ("sel", "commit-tree"),
            ("other\n", "commit-tree"),
            ("sel", "ls-files -v"),
            ("other\n", "ls-files -v"),
        ] {
            let sb = Sandbox::new();
            let w = five(&sb);
            blank(&w, &FIVE);
            asks(&sb, &w, &sb.options(), &FIVE);
            let mark = sb.path().join("record");
            // The second of the two comes once the record of the way back is there.
            let body = format!(
                "case \" $* \" in *' update-ref refs/worktree/'*) : > '{0}';; esac\n\
                 case \" $* \" in *' {at} '*) [ '{at}' = commit-tree ] || [ -e '{0}' ] && \
                 printf '{text}' > queries/a.sql;; esac\nexec \"$real\" \"$@\"",
                mark.display()
            );
            let got = bring_back(&sb, &w, &sb.wrapped(&body)).unwrap_err();
            assert_eq!(
                got.to_string(),
                "queries/a.sql is in the way of the files to bring back. Move or rename it, then \
                 try again. Nothing was overwritten.",
                "{text:?} at {at}"
            );
            assert_eq!(read(&w, A).as_deref(), Some(text));
            assert_eq!(read(&w, B).as_deref(), Some("select 'queries/b.sql';\n"));
            fs::rename(w.join(A), w.join("queries/mine.sql")).unwrap();
            assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [A]);
            all_back(&sb, &w, &FIVE);
        }
    }

    #[test]
    fn rules_that_vanish_during_the_save_are_asked_about_before_anything_goes() {
        for lose in ["rm -f .gitignore", ": > .gitignore"] {
            let sb = Sandbox::new();
            let w = with_rules(&sb);
            write(&w, A, "edited\n");
            let once = sb.path().join("once");
            let body = format!(
                "case \" $* \" in *' add -u '*) [ -e '{0}' ] || {{ : > '{0}'; {lose}; }};; esac\n\
                 exec \"$real\" \"$@\"",
                once.display()
            );
            let asked = question(&sb, &w, &sb.wrapped(&body), &[RULES]);
            assert_eq!(asked.follows(), [OWN], "{lose}");
            assert!(!is_stored(&sb, &w, OWN), "{lose}");
            assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES]);
            all_back(&sb, &w, &[RULES]);
            assert!(!has(&sb, &[OWN]));
            assert_eq!(sb.origin_show(A).as_deref(), Some("edited\n"));
        }
    }

    #[test]
    fn a_private_file_made_after_the_yes_is_asked_about() {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        remove(&w, &[RULES]);
        let asked = asks(&sb, &w, &sb.options(), &[RULES]);
        let body = "case \" $* \" in *' add -u '*) [ -n \"$GIT_INDEX_FILE\" ] || \
                    echo two > queries/private/two.sql;; esac\nexec \"$real\" \"$@\"";
        let yes = sb.wrapped(body).delete_for_everyone(asked);
        let more = question(&sb, &w, &yes, &[RULES]);
        assert_eq!(more.follows(), [OWN, "queries/private/two.sql"]);
        assert!(!has(&sb, &[OWN]) && has(&sb, &[RULES]), "nothing was sent");
        let yes = sb.options().delete_for_everyone(more);
        assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
        synced(&sb, &w);
    }

    #[test]
    fn files_emptied_during_the_save_are_asked_about_before_the_push() {
        let sb = Sandbox::new();
        let w = five(&sb);
        let body = "case \" $* \" in *' add -u '*) [ -n \"$GIT_INDEX_FILE\" ] || \
                    for f in queries/*.sql; do : > $f; done;; esac\nexec \"$real\" \"$@\"";
        question(&sb, &w, &sb.wrapped(body), &FIVE);
        assert_eq!(sb.origin_show(A).as_deref(), Some("select 1;\n"));
        asks(&sb, &w, &sb.options(), &FIVE);
        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), FIVE);
        all_back(&sb, &w, &FIVE);
        assert_eq!(sb.origin_show(A).as_deref(), Some("select 1;\n"));
    }

    #[test]
    fn bringing_text_back_stopped_at_any_call_loses_nothing() {
        let ready = Sandbox::new();
        let w = with_rules(&ready);
        remove(&w, &[RULES]);
        blank(&w, &[A, B]);
        ready.git(&w, &["add", "-A", "queries/private/own.sql"]);
        ready.git(&w, &["commit", "-qam", "by hand"]);
        blank(&w, &FIVE);
        let gone = [&[RULES][..], &FIVE].concat();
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
        let back = bring_back(&count, &count.path().join("w"), &opts);
        assert_eq!(back.unwrap(), gone);
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
        let (mut asked, mut finished) = (0, 0);
        for at in 1..=calls {
            for after in [false, true] {
                let what = format!("call {at} of {calls}, after {after}");
                let sb = ready.copy(&["w"]);
                let w = sb.path().join("w");
                let _ = bring_back(&sb, &w, &gone_from(&sb, at, after));
                match sync(&sb, &w, &sb.options()) {
                    Err(SyncError::Unconfirmed { .. }) => {
                        asked += 1;
                        assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), gone, "{what}");
                        synced(&sb, &w);
                    }
                    Ok(SyncOutcome::Synced) => finished += 1,
                    got => panic!("{what}: {got:?}"),
                }
                assert!(has(&sb, &gone), "{what}");
                assert_eq!(sb.origin_show(A).as_deref(), Some("select 1;\n"), "{what}");
                assert!(!has(&sb, &[OWN]), "{what}");
                assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"), "{what}");
                assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{what}");
            }
        }
        assert!(
            asked > 0 && finished > 0,
            "{asked} asked, {finished} finished"
        );
    }
}
