//! A sync that would empty many of the team's files, or take its `.gitignore` away, asks as it does
//! before it deletes them.

use std::fs;
use std::path::Path;

use dbento_core::{GitOptions, SyncError, SyncOutcome};

use crate::deletes::{
    A, B, C, D, E, FIVE, TOML, all_back, asks, bring_all_back, bring_back, five, has, origin,
    publish, question, remove, sync, synced, team,
};
use crate::support::{Sandbox, read, write};

const RULES: &str = ".gitignore";
const INNER: &str = "queries/.gitignore";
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

/// Answers the question about the lost `.gitignore` of `w` with yes while origin is out of reach, so
/// that `follows` are saved but not sent.
fn yes_offline(sb: &Sandbox, w: &Path, paths: &[&str], follows: &[&str]) {
    let asked = asks(sb, w, &sb.options(), paths);
    assert_eq!(asked.follows(), follows, "{asked}");
    let yes = sb.options().delete_for_everyone(asked);
    offline(sb, w, &yes);
    for path in follows {
        assert_eq!(sb.git(w, &["ls-files", path]).trim(), *path, "it is saved");
    }
}

/// A sync that saves and then does not reach origin.
fn offline(sb: &Sandbox, w: &Path, opts: &GitOptions) {
    let (origin, away) = (sb.path().join("origin.git"), sb.path().join("off.git"));
    fs::rename(&origin, &away).unwrap();
    let got = sync(sb, w, opts);
    fs::rename(&away, &origin).unwrap();
    assert!(matches!(got, Err(SyncError::Git(_))), "{got:?}");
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

#[test]
fn a_private_file_lost_after_an_offline_yes_has_its_text_here_and_nowhere_else() {
    for now in [None, Some(""), Some("newer\n")] {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        remove(&w, &[RULES]);
        yes_offline(&sb, &w, &[RULES], &[OWN]);
        match now {
            None => remove(&w, &[OWN]),
            Some(text) => write(&w, OWN, text),
        }
        asks(&sb, &w, &sb.options(), &[RULES]);
        let edited = now.is_some_and(|text| !text.is_empty());
        let back: &[&str] = if edited { &[RULES] } else { &[RULES, OWN] };
        let told = bring_all_back(&sb, &w, &sb.options()).unwrap();
        assert_eq!(told.paths, back, "{now:?}");
        assert_eq!(told.kept_here, [OWN], "{now:?}");
        let text = if edited { "newer\n" } else { "my own\n" };
        assert_eq!(read(&w, OWN).as_deref(), Some(text), "{now:?}");
        assert_eq!(sb.git(&w, &["ls-files", OWN]), "", "{now:?}: still shared");
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{now:?}");
        synced(&sb, &w);
        synced(&sb, &w);
        assert!(has(&sb, &[RULES]) && !has(&sb, &[OWN]), "{now:?}");
        assert!(!sb.origin_objects().contains(OWN), "{now:?}");
        assert_eq!(read(&w, OWN).as_deref(), Some(text), "{now:?}");
    }
}

#[test]
fn a_file_shared_on_purpose_outside_the_synced_paths_stays_shared() {
    let sb = Sandbox::new();
    let w = five(&sb);
    write(&w, RULES, "queries/private/\nnotes/\n");
    publish(&sb, &w);
    write(&w, OWN, "my own\n");
    write(&w, "notes/x.txt", "for all\n");
    sb.git(&w, &["add", "-f", "notes/x.txt"]);
    sb.git(&w, &["commit", "-qm", "by hand"]);
    remove(&w, &[RULES]);
    yes_offline(&sb, &w, &[RULES], &[OWN]);
    asks(&sb, &w, &sb.options(), &[RULES]);
    let told = bring_all_back(&sb, &w, &sb.options()).unwrap();
    assert_eq!(told.paths, [RULES]);
    assert_eq!(told.kept_here, [OWN]);
    synced(&sb, &w);
    assert!(has(&sb, &[RULES, "notes/x.txt"]) && !has(&sb, &[OWN]));
    assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"));
}

/// A `.gitignore` in `queries` that keeps `queries/private/` here, and none at the top.
fn with_inner_rules(sb: &Sandbox) -> std::path::PathBuf {
    let w = five(sb);
    write(&w, INNER, "private/\n");
    publish(sb, &w);
    write(&w, OWN, "my own\n");
    w
}

#[test]
fn a_lost_gitignore_further_down_names_what_it_kept_here() {
    for by_emptying in [false, true] {
        for more in [&[][..], &FIVE[..4]] {
            for back in [false, true] {
                let sb = Sandbox::new();
                let w = with_inner_rules(&sb);
                let gone = [&[INNER][..], more].concat();
                if by_emptying {
                    blank(&w, &gone);
                } else {
                    remove(&w, &gone);
                }
                let asked = asks(&sb, &w, &sb.options(), &gone);
                assert_eq!(asked.follows(), [OWN], "{asked}");
                assert!(!is_stored(&sb, &w, OWN), "{asked}");
                if more.is_empty() {
                    let lost = if by_emptying {
                        "queries/.gitignore is empty here, and syncing would empty it"
                    } else {
                        "Syncing would delete queries/.gitignore"
                    };
                    let back = if by_emptying { "its text" } else { "it" };
                    let says = format!(
                        "{lost} for the whole team. queries/private/own.sql, which it kept on this \
                         machine, would be sent too. Nothing was sent. Sync anyway, or bring {back} \
                         back?"
                    );
                    assert_eq!(asked.to_string(), says);
                }
                if back {
                    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), gone);
                    all_back(&sb, &w, &gone);
                } else {
                    let yes = sb.options().delete_for_everyone(asked);
                    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
                }
                synced(&sb, &w);
                assert_eq!(has(&sb, &[OWN]), !back);
                assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"));
            }
        }
    }
}

#[test]
fn a_lost_gitignore_further_down_that_kept_nothing_here_goes() {
    let sb = Sandbox::new();
    let w = with_inner_rules(&sb);
    remove(&w, &[INNER, OWN]);
    synced(&sb, &w);
    assert!(!has(&sb, &[INNER]));
}

#[test]
fn files_only_a_lost_gitignore_kept_here_ask_though_the_team_loses_nothing() {
    enum Team {
        NeverHadIt,
        Deleted,
        Emptied,
    }
    for team in [Team::NeverHadIt, Team::Deleted, Team::Emptied] {
        for saved in [false, true] {
            for back in [false, true] {
                let sb = Sandbox::new();
                let w = if matches!(team, Team::NeverHadIt) {
                    // Known to the branch alone. Once that has lost it too, nobody can tell.
                    if saved {
                        continue;
                    }
                    let w = five(&sb);
                    write(&w, RULES, "queries/private/\n");
                    write(&w, OWN, "my own\n");
                    offline(&sb, &w, &sb.options());
                    w
                } else {
                    with_rules(&sb)
                };
                let mate = sb.clone_as("mate");
                // An empty one and none are a conflict, which is not what this is about.
                if matches!(team, Team::Deleted) {
                    remove(&w, &[RULES]);
                } else {
                    blank(&w, &[RULES]);
                }
                if saved {
                    yes_offline(&sb, &w, &[RULES], &[OWN]);
                }
                let says = match team {
                    Team::NeverHadIt => {
                        ".gitignore is empty here. queries/private/own.sql, which it kept on this \
                         machine, would be sent. Nothing was sent. Sync anyway, or bring it back?"
                    }
                    Team::Deleted => {
                        asks(&sb, &w, &sb.options(), &[RULES]);
                        sb.teammate(&mate, RULES, None);
                        ".gitignore is missing here. The team changed or deleted it since, so \
                         syncing deletes nothing and keeps the team's version. \
                         queries/private/own.sql, which .gitignore kept on this machine, would be \
                         sent too. Nothing was sent. Sync anyway, or bring the file back?"
                    }
                    Team::Emptied => {
                        asks(&sb, &w, &sb.options(), &[RULES]);
                        sb.teammate(&mate, RULES, Some(""));
                        ".gitignore is empty here. queries/private/own.sql, which it kept on this \
                         machine, would be sent. Nothing was sent. Sync anyway, or bring it back?"
                    }
                };
                let asked = asks(&sb, &w, &sb.options(), &[]);
                assert_eq!(asked.to_string(), says);
                assert_eq!(asked.follows(), [OWN]);
                assert_eq!(asked.missing(), 1);
                assert!(!asked.only_deletes());
                assert!(!has(&sb, &[OWN]));
                if back {
                    assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES]);
                    assert_eq!(read(&w, RULES).as_deref(), Some("queries/private/\n"));
                } else {
                    let yes = sb.options().delete_for_everyone(asked);
                    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
                }
                synced(&sb, &w);
                assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"));
                if !back {
                    assert!(has(&sb, &[OWN]));
                } else if matches!(team, Team::NeverHadIt) {
                    assert!(has(&sb, &[RULES]) && !has(&sb, &[OWN]));
                }
            }
        }
    }
}

#[test]
fn a_file_another_gitignore_let_through_is_not_said_to_be_kept_here() {
    let sb = Sandbox::new();
    let w = five(&sb);
    write(&w, INNER, "!*.sql\n");
    publish(&sb, &w);
    write(&w, RULES, "*.sql\n*.txt\n");
    publish(&sb, &w);
    write(&w, "queries/new.sql", "new\n");
    write(&w, "queries/mine.txt", "mine\n");
    remove(&w, &[RULES]);
    let asked = asks(&sb, &w, &sb.options(), &[RULES]);
    assert_eq!(asked.follows(), ["queries/mine.txt"]);
}

/// The git commands `said` tells the user to run.
fn told_commands(said: &str) -> Vec<&str> {
    let parts = said.split('"').skip(1).step_by(2);
    parts.filter(|part| part.starts_with("git ")).collect()
}

#[test]
fn a_lost_gitignore_git_does_not_look_at_stops_the_sync_until_the_flag_is_off() {
    let (assumed, skipped) = ("assume-unchanged", "skip-worktree");
    for (flags, by_emptying) in [
        (&[assumed][..], false),
        (&[assumed], true),
        (&[skipped], true),
        (&[assumed, skipped], true),
    ] {
        for back in [false, true] {
            let sb = Sandbox::new();
            let w = with_rules(&sb);
            for flag in flags {
                sb.git(&w, &["update-index", &format!("--{flag}"), RULES]);
            }
            lose_rules(&w, by_emptying);
            write(&w, A, "edited\n");
            let off: Vec<String> = flags
                .iter()
                .map(|flag| format!("git update-index --no-{flag} .gitignore"))
                .collect();
            // Bringing back cannot help either, and the sync after it ends in the same words.
            for _ in 0..2 {
                let said = sync(&sb, &w, &sb.options()).unwrap_err().to_string();
                assert!(
                    said.starts_with(".gitignore is gone or empty here"),
                    "{said}"
                );
                assert!(said.contains(&flags.join(" and ")), "{said}");
                assert!(said.contains(OWN), "{said}");
                assert_eq!(told_commands(&said), off, "{said}");
                assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [""; 0]);
            }
            assert!(!is_stored(&sb, &w, OWN));
            assert_eq!(sb.origin_show(A).as_deref(), Some("select 1;\n"));
            for command in &off {
                let args: Vec<&str> = command.split(' ').skip(1).collect();
                sb.git(&w, &args);
            }
            let asked = asks(&sb, &w, &sb.options(), &[RULES]);
            assert_eq!(asked.follows(), [OWN]);
            if back {
                assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES]);
            } else {
                let yes = sb.options().delete_for_everyone(asked);
                assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
            }
            synced(&sb, &w);
            assert_eq!(has(&sb, &[OWN]), !back);
            assert_eq!(sb.origin_show(A).as_deref(), Some("edited\n"));
        }
    }
}

#[test]
fn a_flagged_gitignore_that_is_lost_stops_nothing_where_it_keeps_nothing_or_still_works() {
    // Git takes the rules of a file a sparse checkout left out from its index.
    let sb = Sandbox::new();
    let w = with_rules(&sb);
    sb.git(&w, &["update-index", "--skip-worktree", RULES]);
    lose_rules(&w, false);
    synced(&sb, &w);
    assert!(!has(&sb, &[OWN]) && has(&sb, &[RULES]));
    // Another one that is lost is asked about as ever.
    write(&w, INNER, "own/\n");
    write(&w, "queries/own/x.sql", "x\n");
    synced(&sb, &w);
    remove(&w, &[INNER]);
    let asked = asks(&sb, &w, &sb.options(), &[INNER]);
    assert_eq!(asked.follows(), ["queries/own/x.sql"]);

    for by_emptying in [false, true] {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        fs::remove_dir_all(w.join("queries/private")).unwrap();
        sb.git(&w, &["update-index", "--assume-unchanged", RULES]);
        lose_rules(&w, by_emptying);
        synced(&sb, &w);
        assert!(has(&sb, &[RULES]), "the team keeps its rules");
    }
}

const MOVED: &str = "queries/private/a.sql";

/// A query moved in between the private files, and then the rules that hide these were lost.
fn moved_among_private(sb: &Sandbox) -> std::path::PathBuf {
    let w = with_rules(sb);
    fs::rename(w.join(A), w.join(MOVED)).unwrap();
    lose_rules(&w, false);
    w
}

#[test]
fn one_yes_is_enough_where_a_query_moved_among_the_private_files() {
    let sb = Sandbox::new();
    let w = moved_among_private(&sb);
    let asked = asks(&sb, &w, &sb.options(), &[RULES, A]);
    assert_eq!(asked.follows(), [MOVED, OWN]);
    let yes = sb.options().delete_for_everyone(asked);
    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
    synced(&sb, &w);
    assert!(has(&sb, &[MOVED, OWN]) && !has(&sb, &[A]));
}

#[test]
fn a_moved_query_saved_after_a_yes_asks_the_same_again_and_either_answer_ends_it() {
    for back in [false, true] {
        let sb = Sandbox::new();
        let w = moved_among_private(&sb);
        yes_offline(&sb, &w, &[RULES, A], &[MOVED, OWN]);
        let asked = asks(&sb, &w, &sb.options(), &[RULES, A]);
        assert_eq!(asked.follows(), [MOVED, OWN]);
        if back {
            assert_eq!(bring_back(&sb, &w, &sb.options()).unwrap(), [RULES, A]);
        } else {
            let yes = sb.options().delete_for_everyone(asked);
            assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
        }
        synced(&sb, &w);
        assert_eq!(has(&sb, &[MOVED]), !back);
        assert_eq!(has(&sb, &[A]), back);
        assert_eq!(read(&w, MOVED).as_deref(), Some("select 1;\n"));
    }
}

#[test]
fn one_yes_is_enough_where_only_rules_the_team_never_had_hid_the_moved_query() {
    let sb = Sandbox::new();
    let w = with_rules(&sb);
    write(&w, INNER, "mine/\n");
    offline(&sb, &w, &sb.options());
    fs::create_dir_all(w.join("queries/mine")).unwrap();
    fs::rename(w.join(A), w.join("queries/mine/a.sql")).unwrap();
    remove(&w, &[RULES, INNER]);
    let asked = asks(&sb, &w, &sb.options(), &[RULES, A]);
    assert_eq!(asked.follows(), ["queries/mine/a.sql", OWN]);
    let yes = sb.options().delete_for_everyone(asked);
    assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
    synced(&sb, &w);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::support::{Settled, alone_wrapped, at_every_call};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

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
                "queries/a.sql is in the way of the files to bring back. Move it out of the workspace, then \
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
    fn rules_further_down_that_vanish_during_the_save_are_asked_about_too() {
        let sb = Sandbox::new();
        let w = with_inner_rules(&sb);
        write(&w, A, "edited\n");
        let once = sb.path().join("once");
        let body = format!(
            "case \" $* \" in *' add -u '*) [ -e '{0}' ] || {{ : > '{0}'; rm -f {INNER}; }};; esac\n\
             exec \"$real\" \"$@\"",
            once.display()
        );
        let asked = question(&sb, &w, &sb.wrapped(&body), &[INNER]);
        assert_eq!(asked.follows(), [OWN]);
        assert!(!is_stored(&sb, &w, OWN));
    }

    #[test]
    fn a_file_git_does_not_tell_about_counts_as_kept_here() {
        // On a disk that folds case, git gives two spellings of a folder back as one.
        let blind = "case \" $* \" in *' --work-tree='*) exit 0;; esac\nexec \"$real\" \"$@\"";
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        remove(&w, &[RULES]);
        let asked = question(&sb, &w, &sb.wrapped(blind), &[RULES]);
        assert_eq!(asked.follows(), [OWN]);
        assert!(!is_stored(&sb, &w, OWN));
        // The same for one that is in the index already.
        sb.git(&w, &["add", OWN]);
        let asked = question(&sb, &w, &sb.wrapped(blind), &[RULES]);
        assert_eq!(asked.follows(), [OWN]);
    }

    #[test]
    fn a_private_file_made_after_the_yes_stays_here() {
        let sb = Sandbox::new();
        let w = with_rules(&sb);
        remove(&w, &[RULES]);
        let asked = asks(&sb, &w, &sb.options(), &[RULES]);
        let body = "case \" $* \" in *' add -u '*) [ -n \"$GIT_INDEX_FILE\" ] || \
                    echo two > queries/private/two.sql;; esac\nexec \"$real\" \"$@\"";
        let yes = sb.wrapped(body).delete_for_everyone(asked);
        assert_eq!(sync(&sb, &w, &yes).unwrap(), SyncOutcome::Synced);
        assert!(
            has(&sb, &[OWN]) && !has(&sb, &[RULES]),
            "the yes was to that"
        );
        for _ in 0..2 {
            assert!(!has(&sb, &["queries/private/two.sql"]));
            assert_eq!(crate::private::held(&sb, &w), ["queries/private/two.sql"]);
            synced(&sb, &w);
        }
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
        alone_wrapped(|| stopped_at_any_call(false));
    }

    #[test]
    fn a_private_text_coming_back_is_safe_wherever_it_stops() {
        alone_wrapped(|| stopped_at_any_call(true));
    }

    /// Bringing back five emptied files and a `.gitignore`, and with `own` the emptied file that
    /// this kept here, cut off before and after each git call.
    fn stopped_at_any_call(own: bool) {
        let ready = Sandbox::new();
        let w = with_rules(&ready);
        remove(&w, &[RULES]);
        blank(&w, &[A, B]);
        ready.git(&w, &["add", "-A", "queries/private/own.sql"]);
        ready.git(&w, &["commit", "-qam", "by hand"]);
        blank(&w, &FIVE);
        if own {
            blank(&w, &[OWN]);
        }
        let gone = [&[RULES][..], &FIVE].concat();
        // The text of the private file may be there from the first try.
        let shared = |back: Vec<String>| -> Vec<String> {
            back.into_iter().filter(|path| path != OWN).collect()
        };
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
        assert_eq!(shared(back.unwrap()), gone, "in one go");
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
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
                    let back = bring_back(&sb, &w, &sb.options()).unwrap();
                    assert_eq!(shared(back), gone, "{what}");
                    synced(&sb, &w);
                }
                Ok(SyncOutcome::Synced) => {
                    finished.fetch_add(1, SeqCst);
                }
                got => panic!("{what}: {got:?}"),
            }
            assert!(has(&sb, &gone), "{what}");
            assert_eq!(sb.origin_show(A).as_deref(), Some("select 1;\n"), "{what}");
            assert!(!has(&sb, &[OWN]), "{what}");
            assert_eq!(read(&w, OWN).as_deref(), Some("my own\n"), "{what}");
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{what}");
        });
        let (asked, finished) = (asked.into_inner(), finished.into_inner());
        assert!(
            asked > 0 && finished > 0,
            "{asked} asked, {finished} finished"
        );
    }
}
