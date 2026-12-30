//! What becomes of the files that stay here once the user has answered: kept for good, or sent.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    HeldBack, KeptHere, SyncError, SyncOutcome, team_held_back, team_keep_here, team_kept,
    team_unsent,
};

use crate::deletes::{A, has, sync, synced, team};
use crate::private::{
    HIDE, NOTE, OWN, RULES, TWO, bare, bind, held, hidden, offline, online, ruled, stays, unsent,
};
use crate::support::{Sandbox, read, write};

/// Answers the question about `w` with no.
fn keep(sb: &Sandbox, w: &Path) -> Option<KeptHere> {
    team_keep_here(&bind(sb, w, "write"), w, &sb.options()).unwrap()
}

/// The same, and what that says.
#[track_caller]
fn kept(sb: &Sandbox, w: &Path) -> String {
    keep(sb, w).expect("something waits").to_string()
}

#[track_caller]
fn question(sb: &Sandbox, w: &Path) -> HeldBack {
    let held = team_held_back(&bind(sb, w, "write"), w, &sb.options());
    held.unwrap().expect("a question")
}

/// The files that `w` tells it keeps.
fn told_kept(sb: &Sandbox, w: &Path) -> Vec<String> {
    let kept = team_kept(&bind(sb, w, "write"), w, &sb.options()).unwrap();
    kept.map(|kept| kept.paths()).unwrap_or_default()
}

/// Syncs `w` with a yes to `held`.
fn share(sb: &Sandbox, w: &Path, held: HeldBack) -> Result<SyncOutcome, SyncError> {
    sync(sb, w, &sb.options().share(held))
}

/// A workspace whose rule is gone, so that it asks about [`OWN`] and [`TWO`].
fn asking(sb: &Sandbox) -> PathBuf {
    let w = hidden(sb);
    write(&w, TWO, "two\n");
    write(&w, RULES, "*.tmp\n");
    stays(sb, &w, &[OWN, TWO]);
    w
}

#[test]
fn a_folder_of_my_own_is_kept_for_good() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let said = "Kept here. New files in queries/private/ stay here too.";
    assert_eq!(kept(&sb, &w), said);
    assert_eq!(keep(&sb, &w), None, "nothing waits any more");
    for n in 0..3 {
        write(&w, &format!("queries/private/deep/{n}.sql"), "mine\n");
        write(&w, &format!("queries/{n}.sql"), "new\n");
        stays(&sb, &w, &[]);
        assert!(has(&sb, &[&format!("queries/{n}.sql")]));
    }
    assert_eq!(told_kept(&sb, &w).len(), 5);
    assert!(!has(&sb, &[OWN]) && !has(&sb, &[TWO]));
    assert!(!has(&sb, &["queries/private/deep/0.sql"]));
}

const CONNECTIONS: &str = "dbento = 1\n\n[connections.pg]\nengine = \"sqlite\"\npath = \"a.db\"\n\n\
     [connections.srv]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n\
     databases = [\"app\"]\n";

#[test]
fn where_dbento_puts_queries_only_the_files_that_are_there_are_kept() {
    for folder in [
        "queries",
        "snippets",
        "queries/pg",
        "queries/PG",
        "queries/srv",
        "queries/srv/app",
    ] {
        let sb = Sandbox::new();
        let w = ruled(&sb, &format!("{folder}/\n*.local.sql\n"));
        write(&w, "dbento.toml", CONNECTIONS);
        let (own, next) = (format!("{folder}/own.sql"), format!("{folder}/next.sql"));
        let other = format!("{folder}/x.local.sql");
        write(&w, &own, "my own\n");
        write(&w, &other, "hidden by another rule too\n");
        synced(&sb, &w);
        write(&w, RULES, "*.local.sql\n");
        stays(&sb, &w, &[&own]);
        let said = "Kept here. New files go to the team.";
        assert_eq!(kept(&sb, &w), said);
        write(&w, &next, "next month's\n");
        stays(&sb, &w, &[]);
        assert!(has(&sb, &[&next]), "{folder}");
        assert!(!has(&sb, &[&own]), "{folder}");
        assert_eq!(told_kept(&sb, &w), [own.as_str()]);
        // What the other rule still hid has an entry of its own.
        write(&w, RULES, "*.tmp\n");
        stays(&sb, &w, &[&other]);
        assert_eq!(kept(&sb, &w), said);
        stays(&sb, &w, &[]);
    }
}

#[test]
fn both_kinds_at_once_say_both() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/private/\n*.local.sql\n");
    write(&w, OWN, "my own\n");
    write(&w, "queries/a.local.sql", "mine\n");
    write(&w, "queries/b.local.sql", "mine\n");
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    stays(
        &sb,
        &w,
        &["queries/a.local.sql", "queries/b.local.sql", OWN],
    );
    assert_eq!(
        kept(&sb, &w),
        "Kept here. New files in queries/private/ stay here too; other new files go to the team."
    );
}

#[test]
fn a_kept_folder_that_a_connection_gets_later_is_asked_about_once_more() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    kept(&sb, &w);
    stays(&sb, &w, &[]);
    let private = CONNECTIONS.replace("[connections.pg]", "[connections.Private]");
    write(&w, "dbento.toml", &private);
    stays(&sb, &w, &[OWN, TWO]);
    let said = "Kept here. New files go to the team.";
    assert_eq!(kept(&sb, &w), said);
    write(&w, "queries/private/next.sql", "next\n");
    stays(&sb, &w, &[]);
    assert!(has(&sb, &["queries/private/next.sql"]));
}

#[test]
fn without_a_readable_dbento_toml_only_the_roots_are_common() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/pg/\nsnippets/\n");
    write(&w, "dbento.toml", CONNECTIONS);
    write(&w, "queries/pg/own.sql", "my own\n");
    write(&w, "snippets/own.sql", "my own\n");
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &["queries/pg/own.sql", "snippets/own.sql"]);
    write(&w, "dbento.toml", "not [ toml\n");
    assert_eq!(
        kept(&sb, &w),
        "Kept here. New files in queries/pg/ stay here too; other new files go to the team."
    );
    write(&w, "queries/pg/next.sql", "mine too\n");
    write(&w, "snippets/next.sql", "next\n");
    stays(&sb, &w, &[]);
    assert!(has(&sb, &["snippets/next.sql"]));
    write(&w, "dbento.toml", CONNECTIONS);
    stays(&sb, &w, &["queries/pg/next.sql", "queries/pg/own.sql"]);
}

#[test]
fn a_yes_sends_what_it_named_and_later_files_go_by_themselves() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/private/\n*.local.sql\n");
    write(&w, OWN, "my own\n");
    let other = "queries/private/x.local.sql";
    write(&w, other, "hidden by another rule too\n");
    synced(&sb, &w);
    write(&w, RULES, "*.local.sql\n");
    stays(&sb, &w, &[OWN]);
    let yes = question(&sb, &w);
    // The text may change after the yes, as it is about the files.
    write(&w, OWN, "edited since\n");
    assert_eq!(share(&sb, &w, yes).unwrap(), SyncOutcome::Synced);
    assert_eq!(sb.origin_show(OWN).as_deref(), Some("edited since\n"));
    assert!(!has(&sb, &[other]));
    write(&w, TWO, "later\n");
    stays(&sb, &w, &[]);
    assert!(has(&sb, &[TWO]));
    write(&w, OWN, "edited again\n");
    synced(&sb, &w);
    assert_eq!(sb.origin_show(OWN).as_deref(), Some("edited again\n"));
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[other]);
}

#[test]
fn a_yes_to_other_files_sends_none_and_the_question_stands() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let old = question(&sb, &w);
    write(&w, "queries/private/three.sql", "three\n");
    write(&w, "queries/new.sql", "new\n");
    assert_eq!(share(&sb, &w, old.clone()).unwrap(), SyncOutcome::Synced);
    stays(&sb, &w, &[OWN, "queries/private/three.sql", TWO]);
    assert!(has(&sb, &["queries/new.sql"]));
    fs::remove_file(w.join("queries/private/three.sql")).unwrap();
    fs::remove_file(w.join(TWO)).unwrap();
    assert_eq!(share(&sb, &w, old).unwrap(), SyncOutcome::Synced);
    stays(&sb, &w, &[OWN]);
    // One that the yes would free in the same sync is another set as well.
    let yes = question(&sb, &w);
    write(&w, RULES, "queries/hidden.sql\n");
    write(&w, "queries/hidden.sql", "mine\n");
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    assert_eq!(share(&sb, &w, yes).unwrap(), SyncOutcome::Synced);
    stays(&sb, &w, &["queries/hidden.sql", OWN]);
}

#[test]
fn what_was_kept_can_still_be_shared_all_or_one() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    kept(&sb, &w);
    let mine = team_kept(&bind(&sb, &w, "write"), &w, &sb.options());
    let mine = mine.unwrap().unwrap();
    assert_eq!(mine.to_string(), "kept here by you: 2 files");
    let code = mine.code();
    assert!(code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit()));
    sb.git(&w, &["add", TWO]);
    stays(&sb, &w, &[]);
    assert!(has(&sb, &[TWO]) && !has(&sb, &[OWN]));
    // A yes to both no longer fits.
    share(&sb, &w, mine).unwrap();
    assert!(!has(&sb, &[OWN]));
    assert_eq!(told_kept(&sb, &w), [OWN]);
    let one = team_kept(&bind(&sb, &w, "write"), &w, &sb.options());
    let one = one.unwrap().unwrap();
    assert_eq!(one.to_string(), "kept here by you: 1 file");
    share(&sb, &w, one).unwrap();
    assert!(has(&sb, &[OWN]));
    assert_eq!(told_kept(&sb, &w), [""; 0]);
    stays(&sb, &w, &[]);
}

#[test]
fn a_reader_has_nothing_to_answer() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let note = read(&w, NOTE);
    let paths = bind(&sb, &w, "read");
    assert_eq!(team_keep_here(&paths, &w, &sb.options()).unwrap(), None);
    assert_eq!(team_kept(&paths, &w, &sb.options()).unwrap(), None);
    assert_eq!(read(&w, NOTE), note);
}

#[test]
fn offline_a_yes_is_saved_and_told_until_it_goes() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let (yes, away) = (question(&sb, &w), offline(&sb));
    share(&sb, &w, yes.clone()).unwrap_err();
    assert_eq!(held(&sb, &w), [""; 0], "answered");
    let paths = bind(&sb, &w, "write");
    let told = team_unsent(&paths, &w, &sb.options()).unwrap().unwrap();
    assert_eq!(told.code(), yes.code());
    let said = format!(
        "2 files are saved for the team, but not sent yet: {OWN}, {TWO}. They go with the next sync."
    );
    assert_eq!(told.to_string(), said);
    let reader = team_unsent(&bind(&sb, &w, "read"), &w, &sb.options());
    assert_eq!(reader.unwrap(), None);
    // Once more without the server, and a file that is new since then is asked about.
    let late = "queries/private/late.sql";
    write(&w, late, "late\n");
    sync(&sb, &w, &sb.options()).unwrap_err();
    assert_eq!(unsent(&sb, &w), [OWN, TWO]);
    assert_eq!(held(&sb, &w), [late]);
    online(&sb, away);
    stays(&sb, &w, &[late]);
    assert!(has(&sb, &[OWN, TWO]));
    assert_eq!(unsent(&sb, &w), [""; 0]);
}

#[test]
fn a_no_takes_what_was_not_sent_yet_out_of_the_save() {
    for refused in [false, true] {
        let sb = Sandbox::new();
        let w = asking(&sb);
        let yes = question(&sb, &w);
        let hook = sb.path().join("origin.git/hooks/pre-receive");
        let away = if refused {
            fs::create_dir_all(hook.parent().unwrap()).unwrap();
            fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            }
            None
        } else {
            Some(offline(&sb))
        };
        write(&w, "queries/new.sql", "new\n");
        let got = share(&sb, &w, yes);
        assert!(!matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
        assert_eq!(unsent(&sb, &w), [OWN, TWO]);
        write(&w, OWN, "edited since\n");
        let said = "Kept here. New files in queries/private/ stay here too.";
        assert_eq!(kept(&sb, &w), said);
        assert_eq!(unsent(&sb, &w), [""; 0]);
        assert_eq!(told_kept(&sb, &w), [OWN, TWO]);
        assert_eq!(keep(&sb, &w), None);
        assert_eq!(read(&w, OWN).as_deref(), Some("edited since\n"));
        match away {
            Some(away) => online(&sb, away),
            None => fs::remove_file(&hook).unwrap(),
        }
        write(&w, "queries/private/later.sql", "mine\n");
        stays(&sb, &w, &[]);
        assert!(has(&sb, &["queries/new.sql"]), "the rest of the save goes");
        assert!(
            !has(&sb, &[OWN]) && !has(&sb, &[TWO]) && !has(&sb, &["queries/private/later.sql"])
        );
        for text in ["my own\n", "two\n", "edited since\n"] {
            assert!(!sb.stored(&bare(&sb), text), "{text:?} is in what was sent");
        }
        // And changing one's mind once more.
        let mine = team_kept(&bind(&sb, &w, "write"), &w, &sb.options());
        share(&sb, &w, mine.unwrap().unwrap()).unwrap();
        assert_eq!(sb.origin_show(OWN).as_deref(), Some("edited since\n"));
    }
}

/// One step of [`every_order_of_answers_does_what_they_say_and_no_more`].
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Keep,
    Share,
    New,
    Offline,
    Online,
}

/// Every order of the steps in which the server goes before it comes back.
#[cfg(unix)]
fn orders() -> Vec<Vec<Step>> {
    let mut all = vec![Vec::new()];
    for step in [
        Step::Keep,
        Step::Share,
        Step::New,
        Step::Offline,
        Step::Online,
    ] {
        let longer = all.iter().flat_map(|order: &Vec<Step>| {
            (0..=order.len()).map(move |at| {
                let mut order = order.clone();
                order.insert(at, step);
                order
            })
        });
        all = longer.collect();
    }
    let at = |order: &[Step], step| order.iter().position(|s| *s == step);
    all.retain(|order| at(order, Step::Offline) < at(order, Step::Online));
    all
}

/// Where a file stands in [`Model`].
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq)]
enum At {
    Asked,
    Kept,
    /// Shared, but not sent.
    Saved,
    /// With the team, or on its way there as any new file.
    Sent,
}

/// What the answers come to, by the words of the question alone.
#[cfg(unix)]
struct Model {
    /// Whether the folder is the user's own rather than a connection's.
    is_own: bool,
    /// What becomes of a new file in the folder.
    folder: At,
    files: std::collections::BTreeMap<String, At>,
}

#[cfg(unix)]
impl Model {
    fn those(&self, at: At) -> Vec<String> {
        let those = self.files.iter().filter(|(_, is)| **is == at);
        those.map(|(path, _)| path.clone()).collect()
    }

    fn turn(&mut self, from: At, to: At) {
        for at in self.files.values_mut().filter(|at| **at == from) {
            *at = to;
        }
    }

    fn keep(&mut self) {
        if self.those(At::Asked).is_empty() && self.those(At::Saved).is_empty() {
            return;
        }
        self.turn(At::Asked, At::Kept);
        self.turn(At::Saved, At::Kept);
        if self.folder == At::Asked {
            self.folder = if self.is_own { At::Kept } else { At::Sent };
        }
    }

    fn share(&mut self) {
        let none_asked = self.those(At::Asked).is_empty();
        self.turn(if none_asked { At::Kept } else { At::Asked }, At::Saved);
    }

    /// A sync got through, so a yes ends the question about the folder.
    fn synced(&mut self) {
        if self.folder == At::Asked && !self.those(At::Saved).is_empty() {
            self.folder = At::Sent;
        }
        self.turn(At::Saved, At::Sent);
    }
}

#[cfg(unix)]
#[test]
fn every_order_of_answers_does_what_they_say_and_no_more() {
    crate::support::alone(|| {
        for (is_own, folder) in [(true, "queries/private"), (false, "queries/pg")] {
            let ready = Sandbox::new();
            let w = ruled(&ready, &format!("{folder}/\n"));
            write(&w, "dbento.toml", CONNECTIONS);
            let path = |name: &str| format!("{folder}/{name}.sql");
            write(&w, &path("one"), "one\n");
            write(&w, &path("two"), "two\n");
            synced(&ready, &w);
            write(&w, RULES, "*.tmp\n");
            stays(&ready, &w, &[&path("one"), &path("two")]);
            let orders = orders();
            assert_eq!(orders.len(), 60);
            crate::support::at_every_call(orders.len() / 2, |n, after| {
                let order = &orders[2 * (n - 1) + usize::from(after)];
                let sb = ready.copy(&["w"]);
                let w = sb.path().join("w");
                let files = ["one", "two"].map(|name| (path(name), At::Asked));
                let mut model = Model {
                    is_own,
                    folder: At::Asked,
                    files: files.into(),
                };
                let mut away = None;
                let check = |model: &Model, is_online: bool, step: &str| {
                    let what = format!("{folder}, {order:?}, {step}");
                    assert_eq!(held(&sb, &w), model.those(At::Asked), "asked, {what}");
                    assert_eq!(told_kept(&sb, &w), model.those(At::Kept), "kept, {what}");
                    assert_eq!(unsent(&sb, &w), model.those(At::Saved), "saved, {what}");
                    if is_online {
                        let list = [
                            "ls-tree",
                            "-r",
                            "--name-only",
                            "main",
                            &format!("{folder}/"),
                        ];
                        let sent = sb.git(&bare(&sb), &list);
                        let sent: Vec<&str> = sent.lines().collect();
                        assert_eq!(sent, model.those(At::Sent), "sent, {what}");
                    }
                };
                for step in order {
                    match step {
                        Step::Keep => {
                            model.keep();
                            keep(&sb, &w);
                        }
                        Step::Share => {
                            model.share();
                            let paths = bind(&sb, &w, "write");
                            let asked = team_held_back(&paths, &w, &sb.options()).unwrap();
                            let kept = || team_kept(&paths, &w, &sb.options()).unwrap();
                            if let Some(yes) = asked.or_else(kept) {
                                let _ = share(&sb, &w, yes);
                            }
                        }
                        Step::New => {
                            write(&w, &path("new"), "new\n");
                            model.files.insert(path("new"), model.folder);
                        }
                        Step::Offline => away = Some(offline(&sb)),
                        Step::Online => online(&sb, away.take().unwrap()),
                    }
                    let _ = sync(&sb, &w, &sb.options());
                    if away.is_none() {
                        model.synced();
                    }
                    check(&model, away.is_none(), &format!("{step:?}"));
                }
                write(&w, &path("last"), "last\n");
                model.files.insert(path("last"), model.folder);
                for again in ["at the end", "and again"] {
                    synced(&sb, &w);
                    check(&model, true, again);
                }
            });
        }
    });
}

#[test]
fn without_the_team_s_branch_a_yes_still_goes_and_can_be_taken_back() {
    for no in [false, true] {
        let sb = Sandbox::new();
        let w = asking(&sb);
        let (yes, away) = (question(&sb, &w), offline(&sb));
        share(&sb, &w, yes).unwrap_err();
        sb.git(&w, &["update-ref", "-d", "refs/remotes/origin/main"]);
        assert_eq!(unsent(&sb, &w), [OWN, TWO]);
        if no {
            kept(&sb, &w);
        }
        online(&sb, away);
        stays(&sb, &w, &[]);
        assert_eq!(has(&sb, &[OWN, TWO]), !no);
    }
}

#[test]
fn a_no_leaves_the_text_in_none_of_dbento_s_own_unsent_saves() {
    for by_hand in [false, true] {
        let sb = Sandbox::new();
        let w = asking(&sb);
        let (yes, away) = (question(&sb, &w), offline(&sb));
        write(&w, "queries/new.sql", "new\n");
        share(&sb, &w, yes).unwrap_err();
        write(&w, "queries/more.sql", "more\n");
        sync(&sb, &w, &sb.options()).unwrap_err();
        if by_hand {
            write(&w, A, "by hand\n");
            sb.git(&w, &["commit", "-qam", "my own words"]);
        }
        kept(&sb, &w);
        let log = sb.git(&w, &["log", "--format=%s", "origin/main.."]);
        assert_eq!(log.contains("my own words"), by_hand, "{log}");
        let saved = sb.git(&w, &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert!(saved.contains("queries/new.sql") && saved.contains("queries/more.sql"));
        let objects = sb.git(&w, &["rev-list", "--objects", "origin/main..HEAD"]);
        // A commit made by hand is the user's, so the saves below it stay as they are.
        assert_eq!(objects.contains(OWN), by_hand, "{objects}");
        online(&sb, away);
        stays(&sb, &w, &[]);
        assert!(has(&sb, &["queries/new.sql", "queries/more.sql"]) && !has(&sb, &[OWN]));
        assert!(!sb.stored(&bare(&sb), "my own\n"));
    }
}

#[test]
fn one_added_by_itself_is_told_and_taken_back_too() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    kept(&sb, &w);
    for back in [true, false] {
        sb.git(&w, &["add", TWO]);
        let away = offline(&sb);
        sync(&sb, &w, &sb.options()).unwrap_err();
        assert_eq!(unsent(&sb, &w), [TWO]);
        assert_eq!(told_kept(&sb, &w), [OWN]);
        if back {
            kept(&sb, &w);
            assert_eq!(told_kept(&sb, &w), [OWN, TWO]);
        }
        online(&sb, away);
        stays(&sb, &w, &[]);
        assert_eq!(has(&sb, &[TWO]), !back);
    }
    // One added by itself is no yes for the folder, whose answer stands.
    write(&w, "queries/private/later.sql", "mine\n");
    stays(&sb, &w, &[]);
    assert_eq!(told_kept(&sb, &w), ["queries/private/later.sql", OWN]);
}

#[test]
fn one_added_by_itself_ends_no_question() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    sb.git(&w, &["add", TWO]);
    stays(&sb, &w, &[OWN]);
    assert!(has(&sb, &[TWO]));
    let late = "queries/private/late.sql";
    write(&w, late, "late\n");
    stays(&sb, &w, &[late, OWN]);
}

#[test]
fn one_that_is_still_in_the_save_when_the_question_ends_is_asked_about_if_it_leaves_that() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let mate = sb.clone_as("mate");
    let start = sb.rev(&w, "HEAD");
    let away = offline(&sb);
    sb.git(&w, &["add", TWO]);
    sync(&sb, &w, &sb.options()).unwrap_err();
    let yes = question(&sb, &w);
    assert_eq!(yes.paths(), [OWN]);
    share(&sb, &w, yes).unwrap_err();
    // The team gets the file of the yes from somebody else, which ends the question.
    online(&sb, away);
    sb.teammate(&mate, OWN, Some("my own\n"));
    sb.git(&w, &["fetch", "-q", "origin"]);
    let away = offline(&sb);
    sync(&sb, &w, &sb.options()).unwrap_err();
    assert_eq!(unsent(&sb, &w), [TWO]);
    sb.git(&w, &["reset", "-q", &start]);
    assert_eq!(held(&sb, &w), [TWO]);
    sync(&sb, &w, &sb.options()).unwrap_err();
    let saved = sb.git(&w, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert!(!saved.contains(TWO), "{saved}");
    drop(away);
}

#[test]
fn one_that_is_gone_or_was_sent_by_hand_is_no_longer_on_its_way() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let (yes, away) = (question(&sb, &w), offline(&sb));
    share(&sb, &w, yes).unwrap_err();
    fs::remove_file(w.join(TWO)).unwrap();
    assert_eq!(unsent(&sb, &w), [OWN]);
    online(&sb, away);
    sb.git(&w, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    assert_eq!(unsent(&sb, &w), [""; 0]);
    assert_eq!(keep(&sb, &w), None, "the team has it");
    synced(&sb, &w);
    assert!(has(&sb, &[OWN]) && !has(&sb, &[TWO]));
}

#[cfg(unix)]
#[test]
fn a_no_stopped_at_any_call_leaves_no_file_untold() {
    crate::support::alone(|| {
        let ready = Sandbox::new();
        let w = asking(&ready);
        let (yes, away) = (question(&ready, &w), offline(&ready));
        share(&ready, &w, yes).unwrap_err();
        let gone_from = |sb: &Sandbox, at: usize, after: bool| {
            let work = if after { "\"$real\" \"$@\";" } else { "" };
            sb.wrapped(&format!(
                "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1)); \
                 echo $n > \"$P/n\"\n[ $n -gt {at} ] && exit 1\n\
                 [ $n = {at} ] && {{ {work} exit 1; }}\nexec \"$real\" \"$@\"",
                sb.path().display()
            ))
        };
        online(&ready, away);
        let no = |sb: &Sandbox, w: &Path, opts| team_keep_here(&bind(sb, w, "write"), w, &opts);
        let count = ready.copy(&["w"]);
        let opts = gone_from(&count, usize::MAX >> 1, false);
        no(&count, &count.path().join("w"), opts).unwrap().unwrap();
        let calls: usize = read(count.path(), "n").unwrap().trim().parse().unwrap();
        assert!(calls > 10, "{calls}");
        crate::support::at_every_call(calls, |at, after| {
            let what = format!("call {at} of {calls}, after {after}");
            let sb = ready.copy(&["w"]);
            let w = sb.path().join("w");
            let done = no(&sb, &w, gone_from(&sb, at, after)).is_ok();
            let told = [unsent(&sb, &w), held(&sb, &w), told_kept(&sb, &w)];
            assert_eq!(told.concat(), [OWN, TWO], "{what}: {told:?}");
            assert!(!done || told[2].len() == 2, "{what}: {told:?}");
            synced(&sb, &w);
            let sent = !told[0].is_empty();
            assert_eq!(has(&sb, &[OWN, TWO]), sent, "{what}");
            assert_eq!(sb.stored(&bare(&sb), "my own\n"), sent, "{what}");
        });
    });
}

#[cfg(unix)]
#[test]
fn a_sync_stopped_right_after_its_push_is_done_with_the_yes() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let yes = question(&sb, &w);
    let body = "case \" $* \" in *' push '*) \"$real\" \"$@\"; s=$?; touch \"${0%/*}/off\"; exit $s;; esac\n\
                [ -e \"${0%/*}/off\" ] && exit 143\nexec \"$real\" \"$@\"";
    let _ = sync(&sb, &w, &sb.wrapped(body).share(yes));
    assert!(has(&sb, &[OWN, TWO]));
    assert_eq!(unsent(&sb, &w), [""; 0]);
    let next = "queries/private/next.sql";
    write(&w, next, "next\n");
    // Nobody knows yet whether that one came before the team had the others.
    stays(&sb, &w, &[next]);
}

#[cfg(unix)]
#[test]
fn a_yes_whose_commit_fails_leaves_the_question() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let yes = question(&sb, &w);
    let body = "case \" $* \" in *' commit '*) exit 1;; esac\nexec \"$real\" \"$@\"";
    sync(&sb, &w, &sb.wrapped(body).share(yes.clone())).unwrap_err();
    assert_eq!(question(&sb, &w), yes);
    synced(&sb, &w);
    assert_eq!(question(&sb, &w), yes);
    assert!(!has(&sb, &[OWN]) && !has(&sb, &[TWO]));
    share(&sb, &w, yes).unwrap();
    assert!(has(&sb, &[OWN, TWO]));
    stays(&sb, &w, &[]);
}

#[cfg(unix)]
#[test]
fn a_yes_stopped_right_after_its_commit_is_a_yes() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    let yes = question(&sb, &w);
    let body = "case \" $* \" in *' commit '*) \"$real\" \"$@\"; touch \"${0%/*}/off\"; exit 0;; esac\n\
                [ -e \"${0%/*}/off\" ] && exit 143\nexec \"$real\" \"$@\"";
    sync(&sb, &w, &sb.wrapped(body).share(yes)).unwrap_err();
    synced(&sb, &w);
    assert!(has(&sb, &[OWN, TWO]));
    assert_eq!(held(&sb, &w), [""; 0]);
}

#[test]
fn a_no_and_a_yes_at_the_same_time_end_as_one_of_them() {
    for _ in 0..4 {
        let sb = Sandbox::new();
        let w = asking(&sb);
        let yes = question(&sb, &w);
        let paths = bind(&sb, &w, "write");
        std::thread::scope(|s| {
            s.spawn(|| team_keep_here(&paths, &w, &sb.options()).unwrap());
            s.spawn(|| share(&sb, &w, yes).unwrap());
        });
        // Where the no came first, the yes is one to change one's mind.
        assert!(has(&sb, &[OWN, TWO]));
        stays(&sb, &w, &[]);
    }
}

#[test]
fn a_file_with_the_name_of_a_kept_folder_and_the_other_way_round_is_asked_about() {
    let sb = Sandbox::new();
    let w = ruled(&sb, "queries/x.sql\n");
    write(&w, "queries/x.sql", "mine\n");
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &["queries/x.sql"]);
    kept(&sb, &w);
    fs::remove_file(w.join("queries/x.sql")).unwrap();
    write(&w, "queries/x.sql/own.sql", "mine too\n");
    stays(&sb, &w, &["queries/x.sql/own.sql"]);
    let said = kept(&sb, &w);
    assert!(said.starts_with("Kept here"), "{said}");
    stays(&sb, &w, &[]);
}

#[test]
fn each_of_two_people_is_asked_about_their_own_files_and_answers_for_themselves() {
    let sb = Sandbox::new();
    let w = hidden(&sb);
    let mate = sb.clone_as("mate");
    let theirs = "queries/private/theirs.sql";
    write(&mate, theirs, "the mate's own\n");
    synced(&sb, &mate);
    // I take the rule out, and the other one only pulls.
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[OWN]);
    stays(&sb, &mate, &[theirs]);
    assert_eq!(read(&mate, RULES).as_deref(), Some("*.tmp\n"));
    kept(&sb, &w);
    let yes = question(&sb, &mate);
    share(&sb, &mate, yes).unwrap();
    for n in 0..3 {
        write(&w, A, &format!("select {n};\n"));
        for repo in [&w, &mate] {
            stays(&sb, repo, &[]);
            assert_eq!(read(repo, A), Some(format!("select {n};\n")));
        }
    }
    assert_eq!(read(&w, theirs).as_deref(), Some("the mate's own\n"));
    assert_eq!(read(&mate, OWN), None);
    assert!(has(&sb, &[theirs]) && !has(&sb, &[OWN]));
}

#[test]
fn a_rule_that_comes_back_does_not_undo_an_answer() {
    let sb = Sandbox::new();
    let w = asking(&sb);
    kept(&sb, &w);
    write(&w, RULES, HIDE);
    stays(&sb, &w, &[]);
    assert_eq!(told_kept(&sb, &w), [""; 0], "the rule keeps them");
    write(&w, RULES, "*.tmp\n");
    stays(&sb, &w, &[]);
    assert_eq!(told_kept(&sb, &w), [OWN, TWO]);
    // Without any `.gitignore` the delete question comes first, and names no kept file.
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    synced(&sb, &w);
    assert_eq!(keep(&sb, &w), None);
}

#[cfg(unix)]
mod running {
    use std::sync::Arc;

    use dbento_core::{MemoryTokenStore, ServerUrl, SyncState, SyncStatus, TeamAccount, TeamSync};
    use dbento_core::{TokenStore as _, team_sync};

    use super::*;
    use crate::live::{Live, live};

    fn names(status: &SyncStatus) -> Vec<String> {
        let held = status.held_back.as_ref();
        held.map(|held| held.paths()).unwrap_or_default()
    }

    /// A running sync that asks about [`OWN`].
    fn asking() -> (Live, TeamSync, HeldBack) {
        let l = live("write");
        write(&l.ws, RULES, HIDE);
        write(&l.ws, OWN, "my own\n");
        team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &l.sb.options()).unwrap();
        write(&l.ws, RULES, "*.tmp\n");
        let sync = l.start(l.config());
        let asked = l.seen.wait(0, |s| {
            s.state == SyncState::Synced && !s.waiting && names(s) == [OWN]
        });
        (l, sync, asked.held_back.unwrap())
    }

    #[test]
    fn a_no_tells_what_it_means_until_the_next_question() {
        let (l, sync, _) = asking();
        let from = l.seen.mark();
        sync.keep_here();
        let got = l.seen.wait(from, |s| s.held_back.is_none());
        let said = "Kept here. New files in queries/private/ stay here too.";
        assert_eq!(
            got.kept_here.map(|kept| kept.to_string()),
            Some(said.into())
        );
        write(&l.ws, "queries/new.sql", "new\n");
        let from = l.seen.mark();
        sync.flush();
        let got = l
            .seen
            .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
        assert!(got.held_back.is_none() && got.kept_here.is_some());
        assert!(l.origin_show("queries/new.sql").is_some());
        assert_eq!(l.origin_show(OWN), None);
        write(&l.ws, RULES, "queries/x.sql\n");
        write(&l.ws, "queries/x.sql", "mine\n");
        let from = l.seen.mark();
        sync.flush();
        l.seen
            .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
        write(&l.ws, RULES, "*.tmp\n");
        sync.flush();
        let got = l.seen.wait(from, |s| s.held_back.is_some());
        assert_eq!(names(&got), ["queries/x.sql"]);
        assert_eq!(got.kept_here, None);
    }

    #[test]
    fn a_yes_syncs_at_once_and_one_to_other_files_asks_again() {
        let (l, sync, asked) = asking();
        write(&l.ws, TWO, "two\n");
        let from = l.seen.mark();
        sync.share(asked);
        let got = l.seen.wait(from, |s| {
            s.state == SyncState::Synced && names(s).len() == 2
        });
        assert_eq!(l.origin_show(OWN), None);
        let from = l.seen.mark();
        sync.share(got.held_back.unwrap());
        l.seen.wait(from, |s| {
            s.state == SyncState::Synced && s.held_back.is_none()
        });
        assert_eq!(l.origin_show(OWN).as_deref(), Some("my own\n"));
        assert_eq!(l.origin_show(TWO).as_deref(), Some("two\n"));
    }

    #[test]
    fn a_yes_without_the_server_is_told_until_it_goes_and_can_be_taken_back() {
        for no in [false, true] {
            let (l, sync, asked) = asking();
            let away = l.sb.path().join("off.git");
            fs::rename(&l.bare, &away).unwrap();
            let paths = |s: &SyncStatus| s.unsent.as_ref().map(HeldBack::paths);
            let from = l.seen.mark();
            sync.share(asked);
            let got = l
                .seen
                .wait(from, |s| paths(s) == Some(vec![OWN.to_owned()]));
            assert!(got.held_back.is_none() && got.kept_here.is_none());
            if no {
                let from = l.seen.mark();
                sync.keep_here();
                l.seen
                    .wait(from, |s| s.unsent.is_none() && s.kept_here.is_some());
            }
            fs::rename(&away, &l.bare).unwrap();
            let from = l.seen.mark();
            sync.retry();
            let got = l
                .seen
                .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
            assert_eq!(got.unsent, None);
            assert_eq!(l.origin_show(OWN).is_some(), !no);
            assert_eq!(l.sb.stored(&l.bare, "my own\n"), !no);
        }
    }

    #[test]
    fn both_answers_count_while_signed_out() {
        for share in [true, false] {
            let (l, sync, asked) = asking();
            let account = TeamAccount::new(ServerUrl::parse(l.stub.uri()).unwrap(), "ada");
            let token = l.tokens.get(&account).unwrap().unwrap();
            let tokens: &Arc<MemoryTokenStore> = &l.tokens;
            tokens.delete(&account).unwrap();
            let from = l.seen.mark();
            write(&l.ws, A, "edited\n");
            sync.flush();
            l.seen.wait(from, |s| s.state == SyncState::SignedOut);
            let from = l.seen.mark();
            if share {
                sync.share(asked);
            } else {
                sync.keep_here();
            }
            l.seen.wait(from, |s| {
                s.state == SyncState::SignedOut && s.held_back.is_none()
            });
            tokens.set(&account, &token).unwrap();
            let from = l.seen.mark();
            sync.retry();
            l.seen
                .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
            assert_eq!(l.origin_show(OWN).is_some(), share);
        }
    }
}
