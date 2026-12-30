//! A sync that leaves files of the user's on this machine says which and why, and stays quiet about
//! those that are meant to stay.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dbento_core::{
    BindingRecord, FolderSyncError, Found, GitOptions, LeftOut, LeftOutWhy, StatePaths, SyncError,
    SyncState, SyncStatus, TeamFile, TeamSync, team_kept_here, team_left_out,
};

use crate::deletes::{publish, question, sync, synced, team};
#[cfg(feature = "watch")]
use crate::live::eventually;
use crate::live::{Live, live};
use crate::stub::Reply;
use crate::support::{Sandbox, read, write};

const RULES: &str = ".gitignore";
const EXCLUDE: &str = ".git/info/exclude";
const NEW: &str = "queries/new.sql";

/// The team file with `w` bound for a member with `role`.
fn bound(sb: &Sandbox, w: &Path, role: &str) -> StatePaths {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let at = "https://potluck.test";
    let record = BindingRecord::new(at, at, "ada", "t", "w", "main", role);
    let file = TeamFile::new(&paths.team);
    file.update(|d| d.put_binding(w, record)).unwrap().unwrap();
    paths
}

fn look(sb: &Sandbox, w: &Path, opts: &GitOptions) -> Result<Vec<LeftOut>, FolderSyncError> {
    team_left_out(&bound(sb, w, "write"), w, opts)
}

fn told(sb: &Sandbox, w: &Path) -> Vec<LeftOut> {
    look(sb, w, &sb.options()).unwrap()
}

/// What `status` tells beyond that.
fn only_in_status(sb: &Sandbox, w: &Path) -> Vec<String> {
    let news = told(sb, w);
    let mut all = team_kept_here(&bound(sb, w, "write"), w, &sb.options()).unwrap();
    all.retain(|left| !news.contains(left));
    all.iter().map(ToString::to_string).collect()
}

/// The one thing told.
#[track_caller]
fn only(sb: &Sandbox, w: &Path) -> LeftOut {
    let mut all = told(sb, w);
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

/// A clone `w` of a team whose `.gitignore`, at `file`, holds `rules`, and a teammate's clone.
fn with_rules(sb: &Sandbox, file: &str, rules: &str) -> (PathBuf, PathBuf) {
    let w = team(sb, &[]);
    write(&w, file, rules);
    sb.git(&w, &["add", "-f", file]);
    publish(sb, &w);
    (w, sb.clone_as("mate"))
}

fn pulled(sb: &Sandbox, mate: &Path) {
    sb.git(mate, &["pull", "-q"]);
}

#[test]
fn a_rule_of_a_teammate_that_hides_new_queries_is_told_with_them() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    sb.teammate(&mate, RULES, Some("*.tmp\nqueries/\n"));
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), [], "nothing is hidden yet");

    write(&w, NEW, "new\n");
    synced(&sb, &w);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, NEW), None);
    let left = only(&sb, &w);
    assert_eq!(left.paths, [NEW]);
    assert_eq!(
        left.why,
        LeftOutWhy::Rule {
            file: RULES.to_owned(),
            line: 2,
            pattern: "queries/".to_owned(),
            narrow: false,
        }
    );
    assert_eq!(
        left.to_string(),
        "1 file stays on this machine: queries/new.sql. Line 2 of .gitignore, \"queries/\", hides new \
         files like it. To share it, run git add -f on it, then sync. To share all such files, \
         remove the line. Dbento then asks about the ones here, but it can also send files it hides \
         for teammates with an older Dbento. To keep such files to yourself, add \"queries/\" to .git/info/exclude."
    );
    for n in 1..5 {
        write(&w, &format!("queries/{n}.sql"), "new\n");
    }
    let said = only(&sb, &w).to_string();
    let start = "5 files stay on this machine: queries/1.sql, queries/2.sql, queries/3.sql and 2 \
                 more. Line 2 of .gitignore, \"queries/\", hides new files like these. To share \
                 them, run git add -f on each, then sync. To share all such files, remove the line. ";
    assert!(said.starts_with(start), "{said}");
}

#[test]
fn removing_the_line_ends_the_note_and_leaves_the_file_to_be_asked_about() {
    for (rules, after) in [("*.tmp\nqueries/\n", "*.tmp\n"), ("queries/\n", "")] {
        let sb = Sandbox::new();
        let (w, mate) = with_rules(&sb, RULES, rules);
        write(&w, NEW, "new\n");
        synced(&sb, &w);
        only(&sb, &w);
        write(&w, RULES, after);
        if after.is_empty() {
            // An empty file asks first, and names what goes with the yes.
            let asked = question(&sb, &w, &sb.options(), &[RULES]);
            assert_eq!(asked.follows(), [NEW]);
            sync(&sb, &w, &sb.options().delete_for_everyone(asked)).unwrap();
        } else {
            synced(&sb, &w);
            assert_eq!(crate::private::held(&sb, &w), [NEW]);
        }
        assert_eq!(told(&sb, &w), []);
        pulled(&sb, &mate);
        let sent = after.is_empty().then_some("new\n");
        assert_eq!(read(&mate, NEW).as_deref(), sent);
        assert_eq!(read(&mate, RULES).as_deref(), Some(after));
    }
}

#[test]
fn adding_one_by_force_sends_it_alone_and_no_file_of_another_kind_is_told() {
    let sb = Sandbox::new();
    let (w, mate) = with_rules(&sb, RULES, "*.db\nqueries/\n");
    for path in [
        "new.sql",
        ".env",
        "x.db",
        "id.key",
        "x.sqlite-wal",
        ".dbento-export-1",
    ] {
        write(&w, &format!("queries/{path}"), "mine\n");
    }
    write(&w, "queries/customers.csv", "mine\n");
    assert_eq!(only(&sb, &w).paths, [NEW]);

    sb.git(&w, &["add", "-f", NEW]);
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, NEW).as_deref(), Some("mine\n"));
    assert_eq!(read(&mate, "queries/.env"), None);
}

#[test]
fn files_that_come_and_go_beside_an_open_one_change_nothing() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/\n");
    write(&w, NEW, "mine\n");
    let before = only(&sb, &w);
    for name in [
        ".new.sql.swp",
        ".new.sql.swo",
        "deep/.new.sql.swx",
        "new.sql~",
        ".dbento-export-1",
        ".dbento-link-1",
        ".dbento.toml.edit.tmp",
    ] {
        write(&w, &format!("queries/{name}"), "x\n");
    }
    assert_eq!(only(&sb, &w), before);
}

/// Says yes to the question about `paths`.
#[track_caller]
fn share_all(sb: &Sandbox, w: &Path, paths: &[&str]) {
    let at = crate::private::bind(sb, w, "write");
    let asked = dbento_core::team_held_back(&at, w, &sb.options()).unwrap();
    let asked = asked.expect("a question");
    assert_eq!(asked.paths(), paths, "the question lists these files");
    sync(sb, w, &sb.options().share(asked)).unwrap();
}

/// Follows what a note of `left` advises for whoever wants no note.
fn silence(w: &Path, left: &LeftOut) {
    let said = left.to_string();
    let line = said.rsplit_once(" add ").unwrap().1;
    let line = line.split('"').nth(1).unwrap();
    let before = read(w, EXCLUDE).unwrap_or_default();
    write(w, EXCLUDE, &format!("{before}{line}\n"));
}

#[test]
fn the_printed_line_silences_every_reason_whatever_the_team_lets_through() {
    type Make<'a> = &'a dyn Fn(&Sandbox, &Path);
    let set: [(&str, &str, Make); 6] = [
        ("a link", "queries/*\n!queries/*.sql\n", &|_, w| {
            symlink("/nowhere", w.join("queries/l.sql")).unwrap();
        }),
        ("a staged link", "", &|sb, w| {
            symlink("/nowhere", w.join("queries/l.sql")).unwrap();
            sb.git(w, &["add", "queries/l.sql"]);
        }),
        ("a repository", "queries/*\n!queries/nest\n", &|sb, w| {
            write(&w.join("queries/nest"), "n.sql", "x\n");
            sb.git(&w.join("queries/nest"), &["init", "-q"]);
        }),
        ("a linked folder", "snippets\n!snippets\n", &|sb, w| {
            symlink(sb.path(), w.join("snippets")).unwrap();
        }),
        ("a rule", "!queries/a*.sql\nqueries/*\n", &|_, w| {
            write(w, "queries/a1.sql", "x\n");
            write(w, NEW, "x\n");
        }),
        (
            "a rule and its exception",
            "!queries/*.js\nqueries/\n",
            &|_, w| {
                write(w, "queries/a.js", "x\n");
            },
        ),
    ];
    for (what, rules, make) in set {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, &format!("*.tmp\n{rules}"));
        make(&sb, &w);
        synced(&sb, &w);
        let left = only(&sb, &w);
        // A new clone may have no such file at all.
        let _ = fs::remove_file(w.join(EXCLUDE));
        assert_eq!(only(&sb, &w), left, "{what}");
        silence(&w, &left);
        assert_eq!(told(&sb, &w), [], "{what}: {left}");
        assert_eq!(only_in_status(&sb, &w), [""; 0], "{what}: {left}");
        let before = sb.origin_show("queries/a1.sql");
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), [], "{what}");
        assert_eq!((before, sb.origin_show("queries/a1.sql")), (None, None));
    }
}

#[test]
fn a_kept_file_is_in_no_note_even_if_a_rule_hides_it_again() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/\n");
    write(&w, NEW, "mine\n");
    synced(&sb, &w);
    write(&w, RULES, "*.tmp\n");
    synced(&sb, &w);
    assert_eq!(crate::private::held(&sb, &w), [NEW]);
    assert_eq!(told(&sb, &w), [], "the question tells of it");
    let paths = crate::private::bind(&sb, &w, "write");
    let kept = dbento_core::team_keep_here(&paths, &w, &sb.options());
    assert!(kept.unwrap().is_some());
    assert_eq!(told(&sb, &w), []);
    write(&w, RULES, "queries/\n");
    write(&w, "queries/later.sql", "mine\n");
    synced(&sb, &w);
    assert_eq!(only(&sb, &w).paths, ["queries/later.sql"]);
}

#[test]
fn a_silent_file_leaves_the_others_told() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/\n");
    for path in ["a.sql", "b.sql"] {
        write(&w, &format!("queries/{path}"), "x\n");
    }
    write(&w, EXCLUDE, "queries/a.sql\n");
    let left = only(&sb, &w);
    assert_eq!(left.paths, ["queries/b.sql"]);
}

#[test]
fn a_rule_that_hides_every_connection_s_folder_is_told() {
    for rule in ["queries/*/", "queries/*/*.sql", "/queries/*/*"] {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, &format!("{rule}\n"));
        write(&w, "queries/app-prod/r.sql", "x\n");
        write(&w, NEW, "x\n");
        synced(&sb, &w);
        assert_eq!(only(&sb, &w).paths, ["queries/app-prod/r.sql"], "{rule}");
        assert!(sb.origin_show(NEW).is_some(), "{rule}");
    }
}

#[test]
fn a_link_or_a_repository_staged_by_hand_is_told_until_its_text_is_followed() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    let (link, nest) = (w.join("queries/l.sql"), w.join("queries/nest"));
    symlink("/nowhere", &link).unwrap();
    write(&nest, "n.sql", "nested\n");
    sb.git(&nest, &["init", "-q"]);
    sb.git(&nest, &["add", "-A"]);
    sb.git(&nest, &["commit", "-qm", "first"]);
    sb.git(&w, &["add", "queries/l.sql", "queries/nest"]);
    synced(&sb, &w);
    let left = told(&sb, &w);
    let paths: Vec<_> = left.iter().map(|l| (&l.why, l.paths[0].as_str())).collect();
    assert_eq!(
        paths,
        [
            (&LeftOutWhy::Link, "queries/l.sql"),
            (&LeftOutWhy::Repository, "queries/nest")
        ]
    );
    fs::remove_file(&link).unwrap();
    fs::write(&link, "own\n").unwrap();
    fs::rename(nest.join("n.sql"), w.join("queries/n.sql")).unwrap();
    fs::remove_dir_all(&nest).unwrap();
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, "queries/l.sql").as_deref(), Some("own\n"));
    assert_eq!(read(&mate, "queries/n.sql").as_deref(), Some("nested\n"));
}

#[test]
fn adding_the_line_to_the_exclude_file_ends_the_note_and_keeps_the_file_here() {
    let sb = Sandbox::new();
    let (w, mate) = with_rules(&sb, RULES, "*.tmp\nqueries/\n");
    write(&w, NEW, "new\n");
    let before = only(&sb, &w);
    silence(&w, &before);
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    assert_eq!(only_in_status(&sb, &w), [""; 0]);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, NEW), None, "it is private");
    let rules = read(&mate, RULES);
    assert_eq!(
        rules.as_deref(),
        Some("*.tmp\nqueries/\n"),
        "the team's rule stays"
    );
}

#[test]
fn every_rule_that_hides_an_ordinary_name_is_told() {
    for rule in [
        "queries/",
        "queries",
        "/queries/*",
        "queries/**",
        "*.sql",
        "*",
        "/queries/*.sql",
    ] {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, &format!("{rule}\n"));
        write(&w, NEW, "new\n");
        // Neither of these is a file Dbento uses, or one that stays here.
        write(&w, "queries/notes.txt", "text\n");
        write(&w, "queries/data.db", "rows\n");
        let left = only(&sb, &w);
        assert_eq!(left.paths, [NEW], "{rule}");
        assert!(left.to_string().contains(&format!("\"{rule}\"")), "{left}");
    }
}

#[test]
fn each_kind_of_file_dbento_uses_counts_where_dbento_uses_it() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/\nsnippets/\n");
    let used = [
        "queries/a/b.js",
        "queries/c.surql",
        "queries/d.redis",
        "queries/e.partiql",
        "queries/f.s3",
        "queries/g.SQL",
    ];
    for path in used {
        write(&w, path, "x\n");
    }
    write(&w, "snippets/s.sql", "x\n");
    for path in [
        "snippets/s.js",
        "snippets/deep/s.sql",
        "queries/.dbento-export-1.sql",
        "queries/.sql",
    ] {
        write(&w, path, "x\n");
    }
    let told = told(&sb, &w);
    let paths: Vec<&[String]> = told.iter().map(|l| l.paths.as_slice()).collect();
    assert_eq!(
        paths,
        [&used.map(str::to_owned)[..], &["snippets/s.sql".to_owned()]]
    );
}

#[test]
fn a_rule_is_judged_for_each_extension_by_itself() {
    let sb = Sandbox::new();
    let (w, mate) = with_rules(&sb, RULES, "queries/*\n!queries/*.sql\n");
    write(&w, NEW, "new\n");
    synced(&sb, &w);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, NEW).as_deref(), Some("new\n"));
    assert_eq!(told(&sb, &w), []);
    write(&w, "queries/new.js", "db.t.find()\n");
    write(&w, "queries/private/own.sql", "own\n");
    // No query in any folder there gets through.
    let left = only(&sb, &w);
    assert_eq!(left.paths, ["queries/new.js", "queries/private/own.sql"]);
}

#[test]
fn files_that_are_meant_to_stay_are_never_news() {
    let quiet = |what: &str, set: &dyn Fn(&Sandbox, &Path)| {
        let sb = Sandbox::new();
        let w = team(&sb, &[]);
        set(&sb, &w);
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), [], "{what}");
    };
    quiet("a folder with rules that hide themselves", &|_, w| {
        write(w, "queries/.gitignore", "*\n");
        write(w, NEW, "mine\n");
    });
    quiet("my own exclude file", &|_, w| {
        write(w, EXCLUDE, "queries/\n");
        write(w, NEW, "mine\n");
        symlink("new.sql", w.join("queries/l.sql")).unwrap();
        symlink("queries", w.join("snippets")).unwrap();
        write(w, EXCLUDE, "queries/\nsnippets\n");
    });
    quiet("my own excludes for every folder", &|sb, w| {
        let mine = sb.path().join("ignore");
        fs::write(&mine, "queries/\n").unwrap();
        sb.git(w, &["config", "core.excludesFile", mine.to_str().unwrap()]);
        write(w, NEW, "mine\n");
    });
    quiet("databases, keys and files Dbento does not use", &|_, w| {
        for path in ["x.db", "x.db-wal", "id.pem", "notes.txt"] {
            write(w, &format!("queries/{path}"), "x\n");
        }
        symlink("notes.txt", w.join("queries/link.txt")).unwrap();
        write(w, "elsewhere/x.sql", "x\n");
    });
    quiet("an empty folder", &|_, w| {
        fs::create_dir(w.join("queries/empty")).unwrap();
    });
    quiet("a file added by hand", &|sb, w| {
        write(w, RULES, "queries/\n");
        write(w, NEW, "new\n");
        sb.git(w, &["add", "-f", RULES, NEW]);
        sb.git(w, &["commit", "-qm", "both"]);
    });
}

#[test]
fn a_narrow_rule_of_the_team_is_told_by_the_status_alone() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/private/\nscratch-*.sql\n");
    for path in [
        "private/a.sql",
        "private/b.sql",
        "private/x.db",
        "scratch-1.sql",
    ] {
        write(&w, &format!("queries/{path}"), "x\n");
    }
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    assert_eq!(
        only_in_status(&sb, &w),
        [
            "kept here by .gitignore: 2 files, such as queries/private/a.sql (line 1, \
             \"queries/private/\")",
            "kept here by .gitignore: queries/scratch-1.sql (line 2, \"scratch-*.sql\")",
        ]
    );
}

#[test]
fn what_dbento_keeps_here_by_itself_is_told_by_the_status_until_it_is_added() {
    let sb = Sandbox::new();
    let (w, mate) = with_rules(&sb, RULES, "*.db\n!seed.db\n");
    let seed = "queries/seed.db";
    write(&w, seed, "rows\n");
    write(&w, "queries/other.db", "rows\n");
    write(&w, "queries/.dbento-export-1", "half\n");
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    assert_eq!(
        only_in_status(&sb, &w),
        [
            "kept here by Dbento: queries/seed.db, as databases and keys never go by themselves. \
             \"git add -f\" shares it."
        ]
    );
    sb.git(&w, &["add", "-f", seed]);
    synced(&sb, &w);
    assert_eq!(only_in_status(&sb, &w), [""; 0]);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, seed).as_deref(), Some("rows\n"));
}

#[test]
fn a_new_link_is_told_until_a_copy_takes_its_place_or_it_is_excluded() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    let outside = sb.path().join("own.sql");
    fs::write(&outside, "own\n").unwrap();
    // As it stands, this name would be a rule for another file.
    let odd = "queries/a[1]*\u{e9}\u{202e}.sql";
    for (name, line) in [
        ("queries/l.sql", "queries/l.sql"),
        ("snippets/l.sql", "snippets/l.sql"),
        (odd, "queries/a?1]?\u{e9}???.sql"),
    ] {
        let at = w.join(name);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        symlink(&outside, &at).unwrap();
        synced(&sb, &w);
        let left = only(&sb, &w);
        assert_eq!(
            (&left.why, &left.paths[..]),
            (&LeftOutWhy::Link, &[name.to_owned()][..])
        );
        let name = dbento_core::display_key(name);
        assert_eq!(
            left.to_string(),
            format!(
                "{name} is a link, so it stays on this machine. To share it, put a copy of what \
                 it points to in its place. To keep it here without this note, add the line \"{line}\" to \
                 .git/info/exclude."
            )
        );
        write(&w, EXCLUDE, &format!("{line}\n"));
        assert_eq!(told(&sb, &w), [], "{name}");
        write(&w, EXCLUDE, "");
        fs::remove_file(&at).unwrap();
        fs::copy(&outside, &at).unwrap();
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), [], "{name}");
    }
    pulled(&sb, &mate);
    assert_eq!(read(&mate, "queries/l.sql").as_deref(), Some("own\n"));
    assert_eq!(read(&mate, odd).as_deref(), Some("own\n"));

    for n in 1..6 {
        symlink(&outside, w.join(format!("queries/{n}.sql"))).unwrap();
    }
    assert_eq!(
        only(&sb, &w).to_string(),
        "queries/1.sql, queries/2.sql, queries/3.sql and 2 more are links, so they stay on this \
         machine. To share them, put copies of what they point to in their place. To keep them here \
         without this note, add a line for each to .git/info/exclude, such as \"queries/1.sql\"."
    );
}

#[test]
fn a_repository_among_the_queries_is_told_until_its_files_are_moved_out() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    let nest = w.join("queries/nest");
    write(&nest, "n.sql", "nested\n");
    sb.git(&nest, &["init", "-q"]);
    synced(&sb, &w);
    let left = only(&sb, &w);
    assert_eq!(left.why, LeftOutWhy::Repository);
    assert_eq!(
        left.to_string(),
        "queries/nest is a git repository of its own, so its files stay on this machine. To share \
         them, move the files to share out of it. To keep them here without this note, add the line \
         \"queries/nest\" to .git/info/exclude."
    );
    write(&w, EXCLUDE, "queries/nest\n");
    assert_eq!(told(&sb, &w), []);
    write(&w, EXCLUDE, "");
    fs::rename(nest.join("n.sql"), w.join("queries/n.sql")).unwrap();
    fs::remove_dir_all(&nest).unwrap();
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, "queries/n.sql").as_deref(), Some("nested\n"));
}

#[test]
fn a_folder_that_is_something_else_is_told_unless_the_team_has_files_there() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let mate = sb.clone_as("mate");
    let (away, at) = (sb.path().join("away"), w.join("snippets"));
    write(&away, "s.sql", "mine\n");
    symlink(&away, &at).unwrap();
    synced(&sb, &w);
    let left = only(&sb, &w);
    assert_eq!(left.why, LeftOutWhy::Root(Found::Link));
    assert_eq!(
        left.to_string(),
        "snippets is a link, so nothing in it is synced. To share its files, put a real folder \
         there. To keep it as it is without this note, add the line \"/snippets\" to \
         .git/info/exclude."
    );
    write(&w, EXCLUDE, "/snippets\n");
    assert_eq!(told(&sb, &w), []);
    write(&w, EXCLUDE, "");
    fs::remove_file(&at).unwrap();
    fs::rename(&away, &at).unwrap();
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    pulled(&sb, &mate);
    assert_eq!(read(&mate, "snippets/s.sql").as_deref(), Some("mine\n"));

    // Now the sync itself stops and says so.
    fs::rename(&at, &away).unwrap();
    symlink(&away, &at).unwrap();
    let got = sync(&sb, &w, &sb.options());
    assert!(
        matches!(got, Err(SyncError::UnusableFolder { .. })),
        "{got:?}"
    );
    assert_eq!(told(&sb, &w), []);

    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    write(&w, "snippets", "text\n");
    synced(&sb, &w);
    let said = only(&sb, &w).to_string();
    assert!(
        said.starts_with("snippets is a file, so nothing is synced there. "),
        "{said}"
    );
}

#[test]
fn a_folder_that_cannot_be_read_is_told_until_it_can() {
    use std::os::unix::fs::PermissionsExt as _;

    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    write(&w, "snippets/s.sql", "mine\n");
    let at = w.join("snippets");
    let allow = |mode| fs::set_permissions(&at, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o000);
    if at.read_dir().is_ok() {
        // Root reads everything, so there is nothing to tell.
        return allow(0o755);
    }
    synced(&sb, &w);
    let left = told(&sb, &w);
    allow(0o755);
    assert_eq!(
        left.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "snippets cannot be read, so nothing in it is synced. Allow access to it, then sync \
             again."
        ]
    );
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    assert!(sb.origin_show("snippets/s.sql").is_some());
}

#[test]
fn a_folder_below_that_cannot_be_read_is_told_unless_a_rule_hides_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/mine/\n");
    let allow = |mode| {
        for name in ["app/deep", "mine"] {
            let at = w.join("queries").join(name);
            fs::set_permissions(&at, fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    write(&w, "queries/app/deep/a.sql", "x\n");
    write(&w, "queries/mine/a.sql", "x\n");
    allow(0o000);
    if w.join("queries/mine").read_dir().is_ok() {
        // Root reads everything, so there is nothing to tell.
        return allow(0o755);
    }
    let synced_well = sync(&sb, &w, &sb.options()).is_ok();
    let left = told(&sb, &w);
    allow(0o755);
    assert!(synced_well);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].why, LeftOutWhy::Unreadable);
    assert_eq!(
        left[0].to_string(),
        "queries/app/deep cannot be read, so nothing in it is synced. Allow access to it, then \
         sync again."
    );
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    assert!(sb.origin_show("queries/app/deep/a.sql").is_some());
}

/// Two links, one to a file and one to a folder of queries, and a repository.
fn odd_ones(sb: &Sandbox, w: &Path) {
    write(sb.path(), "own/o.sql", "own\n");
    write(&w.join("queries/nest"), "n.sql", "nested\n");
    sb.git(&w.join("queries/nest"), &["init", "-q"]);
    symlink(sb.path().join("own/o.sql"), w.join("queries/l.sql")).unwrap();
    symlink(sb.path().join("own"), w.join("queries/app")).unwrap();
}

#[test]
fn links_and_repositories_are_told_as_such_also_behind_a_rule_that_hides_all() {
    let link = |paths: &[&str]| (LeftOutWhy::Link, paths.join(" "));
    let nest = || (LeftOutWhy::Repository, "queries/nest".to_owned());
    for rule in ["*.tmp", "queries/", "*.sql", "*"] {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, &format!("{rule}\n"));
        fs::create_dir_all(w.join("queries")).unwrap();
        odd_ones(&sb, &w);
        synced(&sb, &w);
        let left = told(&sb, &w);
        let got: Vec<_> = left
            .iter()
            .map(|l| (l.why.clone(), l.paths.join(" ")))
            .collect();
        assert_eq!(
            got,
            [link(&["queries/app", "queries/l.sql"]), nest()],
            "{rule}"
        );
        write(&w, EXCLUDE, "queries/app\nqueries/l.sql\nqueries/nest\n");
        assert_eq!(told(&sb, &w), [], "{rule}");
    }
}

#[test]
fn adding_a_query_by_force_does_not_end_the_note_about_a_link_beside_it() {
    let sb = Sandbox::new();
    let (w, mate) = with_rules(&sb, RULES, "queries/\n");
    write(&w, NEW, "mine\n");
    symlink("/nowhere", w.join("queries/l.sql")).unwrap();
    synced(&sb, &w);
    assert_eq!(told(&sb, &w).len(), 2);
    sb.git(&w, &["add", "-f", NEW]);
    synced(&sb, &w);
    let left = only(&sb, &w);
    assert_eq!(
        (&left.why, &left.paths[..]),
        (&LeftOutWhy::Link, &["queries/l.sql".to_owned()][..])
    );
    pulled(&sb, &mate);
    assert_eq!(read(&mate, NEW).as_deref(), Some("mine\n"));
}

#[test]
fn links_and_repositories_behind_a_rule_of_a_choice_are_no_news() {
    for (file, rules) in [
        (RULES, "queries/nest/\nqueries/l.sql\nqueries/app\n"),
        (EXCLUDE, "queries/\n"),
    ] {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, "*.tmp\n");
        write(&w, file, rules);
        fs::create_dir_all(w.join("queries")).unwrap();
        odd_ones(&sb, &w);
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), [], "{file}");
    }
}

#[test]
fn a_query_kept_here_by_a_name_of_dbento_s_own_is_for_the_question_alone() {
    let path = "queries/trade-journal/a.sql";
    let held = |sb: &Sandbox, w: &Path| crate::private::held(sb, w);
    for rules in ["*.tmp\n", "*.db\n*-journal\n"] {
        let sb = Sandbox::new();
        let (w, mate) = with_rules(&sb, RULES, rules);
        let unnamed = |what: &str| {
            assert_eq!(told(&sb, &w), [], "{what}, {rules}");
            let status = only_in_status(&sb, &w);
            assert!(
                !status.iter().any(|said| said.contains(".sql")),
                "{status:?}"
            );
        };
        write(&w, path, "mine\n");
        write(&w, "queries/trade-journal/x.db", "rows\n");
        write(&w, "queries/y.db-journal", "rows\n");
        synced(&sb, &w);
        assert_eq!(sb.origin_show(path), None);
        assert_eq!(held(&sb, &w), [path], "{rules}");
        unnamed("asked about");
        write(&w, EXCLUDE, &format!("{path}\n"));
        assert_eq!(held(&sb, &w), [""; 0], "{rules}");
        unnamed("excluded");
        write(&w, EXCLUDE, "");

        // By force it goes, and so does every later edit of it.
        for text in ["mine\n", "edited\n"] {
            write(&w, path, text);
            if text == "mine\n" {
                sb.git(&w, &["add", "-f", path]);
            }
            synced(&sb, &w);
            unnamed("shared");
            pulled(&sb, &mate);
            assert_eq!(read(&mate, path).as_deref(), Some(text), "{rules}");
        }

        let more = ["queries/trade-journal/b.sql", "queries/trade-journal/c.sql"];
        for name in more {
            write(&w, name, "x\n");
        }
        synced(&sb, &w);
        assert_eq!(held(&sb, &w), more);
        let paths = crate::private::bind(&sb, &w, "write");
        dbento_core::team_keep_here(&paths, &w, &sb.options()).unwrap();
        unnamed("kept");
        let kept = dbento_core::team_kept(&paths, &w, &sb.options()).unwrap();
        assert_eq!(kept.unwrap().paths(), more, "told once");
        fs::rename(w.join("queries/trade-journal"), w.join("queries/trades")).unwrap();
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), [], "{rules}");
        assert!(sb.origin_show("queries/trades/b.sql").is_some(), "{rules}");
    }
}

#[test]
fn a_query_kept_here_by_such_a_name_in_a_folder_s_own_rules_is_told_by_the_status() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, "queries/.gitignore", "*-journal\n");
    write(&w, "queries/trade-journal/a.sql", "mine\n");
    synced(&sb, &w);
    assert_eq!(crate::private::held(&sb, &w), [""; 0]);
    let status = only_in_status(&sb, &w);
    assert_eq!(status.len(), 1, "{status:?}");
    assert!(
        status[0].contains("queries/trade-journal/a.sql (line 1"),
        "{status:?}"
    );
}

#[test]
fn a_root_folder_that_is_a_repository_is_told_how_to_be_one_no_more() {
    for rules in ["*.tmp\n", "snippets/\n"] {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, rules);
        write(&w, "snippets/s.sql", "mine\n");
        sb.git(&w.join("snippets"), &["init", "-q"]);
        synced(&sb, &w);
        let left = only(&sb, &w);
        assert!(matches!(&left.why, LeftOutWhy::RootRepository { staged } if staged.is_empty()));
        assert_eq!(
            left.to_string(),
            "snippets is a git repository of its own, so its files stay on this machine. To share \
             them, move its .git folder out of the workspace. To keep them here without this note, \
             add the line \"/snippets\" to .git/info/exclude."
        );
        write(&w, EXCLUDE, "/snippets\n");
        assert_eq!(told(&sb, &w), []);
        write(&w, EXCLUDE, "");
        fs::rename(w.join("snippets/.git"), sb.path().join("away")).unwrap();
        synced(&sb, &w);
        if rules == "*.tmp\n" {
            assert_eq!(told(&sb, &w), []);
            assert_eq!(sb.origin_show("snippets/s.sql"), None, "asked about first");
            share_all(&sb, &w, &["snippets/s.sql"]);
            assert!(sb.origin_show("snippets/s.sql").is_some());
        } else {
            // Now the rule is all that is left to tell.
            assert_eq!(only(&sb, &w).paths, ["snippets/s.sql"]);
        }
    }
}

#[test]
fn the_advice_for_a_staged_root_repository_shares_its_files_when_followed() {
    // The roots that are repositories, those of them that are staged, and what the text says of it.
    for (roots, staged, moved) in [
        (&["snippets"][..], &["snippets"][..], "its .git folder"),
        (
            &["queries", "snippets"],
            &["queries", "snippets"],
            "their .git folders",
        ),
        (&["queries", "snippets"], &["queries"], "their .git folders"),
    ] {
        let sb = Sandbox::new();
        let (w, mate) = with_rules(&sb, RULES, "*.tmp\n");
        // Git takes a folder that the team has files in for a part of this repository.
        fs::remove_dir_all(w.join("queries")).unwrap();
        publish(&sb, &w);
        for root in roots {
            write(&w, &format!("{root}/own.sql"), "mine\n");
            let at = w.join(root);
            sb.git(&at, &["init", "-q"]);
            sb.git(&at, &["add", "."]);
            sb.git(&at, &["commit", "-qm", "own"]);
        }
        for root in staged {
            sb.git(&w, &["add", root]);
        }
        synced(&sb, &w);
        let left = only(&sb, &w);
        assert_eq!(left.paths, roots);
        let reset = [&["reset", "--"], staged].concat();
        let how = format!(
            "To share them, move {moved} out of the workspace and run git {}. To keep",
            reset.join(" ")
        );
        assert!(left.to_string().contains(&how), "{left}");

        for root in roots {
            let away = sb.path().join(format!("away-{root}"));
            fs::rename(w.join(root).join(".git"), away).unwrap();
        }
        sb.git(&w, &reset);
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), []);
        // One that was never staged is asked about first.
        if roots.len() > staged.len() {
            share_all(&sb, &w, &["snippets/own.sql"]);
        }
        pulled(&sb, &mate);
        for root in roots {
            let own = read(&mate, &format!("{root}/own.sql"));
            assert_eq!(own.as_deref(), Some("mine\n"), "{root}");
        }
    }
}

#[test]
fn a_rule_about_one_first_letter_is_a_choice() {
    for letter in ["q", "z"] {
        let sb = Sandbox::new();
        let (w, _) = with_rules(&sb, RULES, &format!("queries/{letter}*\n"));
        write(&w, &format!("queries/{letter}.sql"), "x\n");
        assert_eq!(told(&sb, &w), [], "{letter}");
        assert_eq!(only_in_status(&sb, &w).len(), 1, "{letter}");
    }
}

#[test]
fn a_shared_rule_in_a_folder_is_told_with_the_line_that_keeps_its_files_here() {
    // The line for the exclude file counts from the top folder, not from its own.
    for (rule, line) in [
        ("*.sql", "/queries/**/*.sql"),
        ("/*.sql", "/queries/*.sql"),
        ("*", "/queries/**/*"),
    ] {
        let sb = Sandbox::new();
        let file = "queries/.gitignore";
        let rest = "!.gitignore\n*.tmp\n";
        let (w, _) = with_rules(&sb, file, &format!("{rule}\n{rest}"));
        write(&w, NEW, "new\n");
        let said = only(&sb, &w).to_string();
        let end = format!("To keep such files to yourself, add \"{line}\" to .git/info/exclude.");
        assert!(said.ends_with(&end), "{said}");
        write(&w, EXCLUDE, &format!("{line}\n"));
        synced(&sb, &w);
        assert_eq!(told(&sb, &w), [], "{rule}");
        assert_eq!(sb.origin_show(NEW), None, "{rule}");
        write(&w, "snippets/s.sql", "shared\n");
        synced(&sb, &w);
        assert!(sb.origin_show("snippets/s.sql").is_some(), "{rule}");
    }
}

#[test]
fn hidden_characters_in_names_and_rules_are_shown_as_codes() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "quer*\u{202e}\nqueries/*\u{1b}*\nqueries/\n");
    write(&w, "queries/a\u{1b}[2J\n.sql", "x\n");
    let said = only(&sb, &w).to_string();
    assert!(said.contains("queries/a\\u{1b}[2J\\u{a}.sql"), "{said}");
    assert!(!said.contains(['\u{1b}', '\n']), "{said:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn the_line_for_a_name_that_is_no_text_hides_that_name_alone() {
    use std::os::unix::ffi::OsStrExt as _;

    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let name = std::ffi::OsStr::from_bytes(b"\xe2\x82.sql");
    fs::create_dir_all(w.join("queries")).unwrap();
    symlink("/nowhere", w.join("queries").join(name)).unwrap();
    let left = only(&sb, &w);
    assert!(left.to_string().contains("\"queries/??.sql\""), "{left}");
    silence(&w, &left);
    assert_eq!(told(&sb, &w), []);
    write(&w, "queries/later.sql", "x\n");
    synced(&sb, &w);
    assert!(sb.origin_show("queries/later.sql").is_some());
}

#[test]
fn a_linked_work_tree_names_its_own_exclude_file() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/\n");
    sb.git(&w, &["switch", "-qc", "other"]);
    let tree = sb.path().join("tree");
    sb.git(
        &w,
        &["worktree", "add", "-q", tree.to_str().unwrap(), "main"],
    );
    write(&tree, NEW, "new\n");
    let left = only(&sb, &tree);
    let exclude = w.join(EXCLUDE);
    let end = format!(" to {}.", exclude.canonicalize().unwrap().display());
    assert!(left.to_string().ends_with(&end), "{left}");
}

#[test]
fn a_repository_not_ahead_of_the_team_s_is_told_by_the_status_alone() {
    let sb = Sandbox::new();
    let w = team(&sb, &[]);
    let lib = w.join("queries/lib");
    write(&lib, "in.sql", "1\n");
    sb.git(&lib, &["init", "-q"]);
    sb.git(&lib, &["add", "-A"]);
    sb.git(&lib, &["commit", "-qm", "first"]);
    sb.git(&w, &["add", "queries/lib"]);
    sb.git(&w, &["commit", "-qm", "add it"]);
    synced(&sb, &w);
    assert_eq!(only_in_status(&sb, &w), [""; 0]);
    sb.git(&lib, &["commit", "-q", "--amend", "-m", "another"]);
    synced(&sb, &w);
    assert_eq!(told(&sb, &w), []);
    assert_eq!(
        only_in_status(&sb, &w),
        [
            "kept here: the commit checked out in queries/lib, as it does not build on the one the \
             team has"
        ]
    );
}

/// Options whose git notes each call in the sandbox's `calls`.
fn counting(sb: &Sandbox) -> GitOptions {
    let log = sb.path().join("calls");
    sb.wrapped(&format!(
        "echo \"$*\" >> '{}'\nexec \"$real\" \"$@\"",
        log.display()
    ))
}

#[test]
fn a_look_that_finds_nothing_costs_two_calls_and_a_reader_s_none() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/private/\n*.db\n");
    write(&w, "queries/private/a.sql", "x\n");
    write(&w, "queries/x.db", "x\n");
    write(&w, "snippets/s.sql", "x\n");
    synced(&sb, &w);
    let opts = counting(&sb);
    assert_eq!(look(&sb, &w, &opts).unwrap(), []);
    let calls = read(sb.path(), "calls").unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");

    write(&w, RULES, "queries/\n");
    let paths = bound(&sb, &w, "read");
    assert_eq!(team_left_out(&paths, &w, &opts).unwrap(), []);
    assert_eq!(team_kept_here(&paths, &w, &opts).unwrap(), []);
    assert_eq!(
        read(sb.path(), "calls").unwrap(),
        calls,
        "a reader sends nothing"
    );
}

#[test]
fn a_look_that_fails_at_any_call_is_an_error() {
    let sb = Sandbox::new();
    let (w, _) = with_rules(&sb, RULES, "queries/\n");
    write(&w, NEW, "new\n");
    look(&sb, &w, &counting(&sb)).unwrap();
    let calls = read(sb.path(), "calls").unwrap().lines().count();
    assert!(calls > 2, "{calls}");
    for at in 1..=calls {
        fs::write(sb.path().join("n"), "").unwrap();
        let n = sb.path().join("n");
        let body = format!(
            "echo x >> '{0}'\n[ $(wc -l < '{0}') -eq {at} ] && exit 3\nexec \"$real\" \"$@\"",
            n.display()
        );
        let got = look(&sb, &w, &sb.wrapped(&body));
        assert!(
            matches!(got, Err(FolderSyncError::Sync(_))),
            "call {at}: {got:?}"
        );
    }
}

/// How often the running sync of these tests looks by itself.
const OFTEN: Duration = Duration::from_millis(300);

/// A running sync of a folder whose team has `rules`, with a query and a note about it if those
/// hide it. The server's stream is open, so that nothing but a look comes by itself.
fn running(l: &Live, rules: &str, opts: GitOptions) -> TeamSync {
    l.sb.teammate(&l.mate, RULES, Some(rules));
    l.sb.git(&l.ws, &["pull", "-q"]);
    write(&l.ws, NEW, "new\n");
    let config = l.config().poll_every(OFTEN).git(opts);
    let sync = l.start(config.silence(Duration::from_secs(600)));
    l.seen.wait(0, |s| s.state == SyncState::Synced);
    l.role_checked();
    sync
}

fn names(status: &SyncStatus) -> Vec<&str> {
    let paths = status.left_out.iter().flat_map(|left| &left.paths);
    paths.map(String::as_str).collect()
}

#[test]
fn the_status_has_the_files_in_every_later_state_and_after_a_restart() {
    let l = live("write");
    let sync = running(&l, "*.tmp\nqueries/\n", l.sb.options());
    let first = l.seen.wait(0, |s| s.state == SyncState::Synced);
    assert_eq!(names(&first), [NEW]);
    let from = l.seen.mark();
    write(&l.ws, "snippets/s.sql", "x\n");
    sync.flush();
    l.seen.wait(from, |s| s.state == SyncState::Pushing);
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
    for status in l.seen.since(from) {
        assert_eq!(names(&status), [NEW], "{status:?}");
    }
    drop(sync);
    let from = l.seen.mark();
    let _sync = l.start(l.config());
    let again = l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(names(&again), [NEW]);
}

#[cfg(feature = "watch")]
#[test]
fn a_rule_that_goes_ends_the_note_and_the_file_is_asked_about_by_itself() {
    let l = live("write");
    let sync = std::sync::Arc::new(running(&l, "*.tmp\nqueries/\n", l.sb.options()));
    let watching = crate::live::watched(&l.ws, &sync);
    let from = l.seen.mark();
    write(&l.ws, RULES, "*.tmp\n");
    assert!(eventually(
        || l.origin_show(RULES).as_deref() == Some("*.tmp\n")
    ));
    let end = l.seen.wait(from, |s| {
        s.held_back.is_some() && s.state == SyncState::Synced && !s.waiting
    });
    assert!(end.left_out.is_empty(), "{end:?}");
    assert_eq!(end.held_back.unwrap().paths(), [NEW]);
    for status in l.seen.since(from) {
        let both = status.held_back.is_some() && !status.left_out.is_empty();
        assert!(!both, "told twice: {status:?}");
    }
    assert_eq!(l.origin_show(NEW), None);
    drop(watching);
}

#[test]
fn a_line_added_to_the_exclude_file_ends_the_note_without_a_sync() {
    let l = live("write");
    let sync = running(&l, "*.tmp\n", noted(&l));
    let link = "queries/link.sql";
    symlink("/nowhere", l.ws.join(link)).unwrap();
    let from = l.seen.mark();
    sync.flush();
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && names(s) == [link]);
    let before = read(l.sb.path(), "calls").unwrap().lines().count();
    let from = l.seen.mark();
    write(&l.ws, EXCLUDE, &format!("{link}\n"));
    l.seen.wait(from, |s| s.left_out.is_empty());
    std::thread::sleep(3 * OFTEN);
    let calls = read(l.sb.path(), "calls").unwrap();
    let mut since = calls.lines().skip(before);
    assert!(!since.any(|call| call.contains("fetch")), "{calls}");
    for status in l.seen.since(from) {
        assert_eq!(status.state, SyncState::Synced);
    }
}

/// The options of `l` whose git notes each call.
fn noted(l: &Live) -> GitOptions {
    counting(&l.sb).lock_wait(Duration::from_millis(200))
}

#[test]
fn nothing_looks_by_itself_while_nothing_is_left_out() {
    let calls = |rules: &str| {
        let l = live("write");
        let sync = running(&l, rules, noted(&l));
        std::thread::sleep(OFTEN);
        let before = read(l.sb.path(), "calls").unwrap().lines().count();
        std::thread::sleep(4 * OFTEN);
        let after = read(l.sb.path(), "calls").unwrap();
        drop(sync);
        after
            .lines()
            .skip(before)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(calls("*.tmp\n"), [""; 0]);
    let looks = calls("*.tmp\nqueries/\n");
    assert!(
        looks.iter().any(|call| call.contains("check-ignore")),
        "{looks:?}"
    );
    let syncs = looks.iter().filter(|call| call.contains("fetch"));
    assert_eq!(syncs.count(), 0, "a look is no sync: {looks:?}");
}

#[test]
fn a_look_that_fails_is_told_as_that_alone_and_keeps_the_last_list() {
    let l = live("write");
    let stop = l.sb.path().join("stop");
    let body = format!(
        "case \" $* \" in *\" check-ignore \"*) [ -e '{}' ] && exit 3;; esac\nexec \"$real\" \"$@\"",
        stop.display()
    );
    let sync = running(&l, "*.tmp\nqueries/\n", l.sb.wrapped(&body));
    fs::write(&stop, "").unwrap();
    let from = l.seen.mark();
    sync.flush();
    let got = l.seen.wait(from, |s| s.failed.is_some());
    let failed = got.failed.clone().unwrap();
    assert!(
        failed
            .text
            .starts_with("cannot tell which files stay on this machine: "),
        "{failed:?}"
    );
    assert!(failed.look, "the sync itself went well");
    assert_eq!(names(&got), [NEW]);
    std::thread::sleep(3 * OFTEN);
    let from = l.seen.mark();
    fs::remove_file(&stop).unwrap();
    // A look clears it without a sync.
    l.seen.wait(from, |s| s.failed.is_none());
    for status in l.seen.since(0) {
        assert!(!matches!(status.state, SyncState::Failed(_)), "{status:?}");
    }
}

#[test]
fn a_member_who_becomes_a_reader_has_no_note() {
    let l = live("write");
    let sync = running(&l, "*.tmp\nqueries/\n", l.sb.options());
    let from = l.seen.mark();
    l.push_to_stub(Reply::Status(403));
    let listed = Reply::Json(200, l.listed("read"));
    l.stub.reply("GET", "/api/v1/workspaces", listed);
    write(&l.ws, "snippets/s.sql", "x\n");
    sync.flush();
    let got = l.seen.wait(from, |s| s.state == SyncState::ReadOnly);
    assert_eq!(names(&got), [""; 0]);
}
