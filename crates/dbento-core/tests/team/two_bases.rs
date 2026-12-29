//! Syncs after both sides merged the same branches by hand, so that they share several last
//! commits instead of one.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    ConflictFile, ConflictKind, ConflictStore, StatePaths, SyncError, SyncOutcome, sync_once,
};

use crate::support::{Sandbox, binding, read, write};

fn sync(sb: &Sandbox, w: &Path) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    sync_once(&binding(w), "plk_testtoken123", &paths, &sb.options())
}

/// Files as a branch leaves them, `None` for one it deletes.
type Files<'a> = &'a [(&'a str, Option<&'a str>)];

fn put(dir: &Path, files: Files<'_>) {
    for (rel, text) in files {
        if let Some(text) = text {
            write(dir, rel, text);
        } else {
            fs::remove_file(dir.join(rel)).unwrap();
            // An emptied folder may make room for a file.
            let _ = fs::remove_dir(dir.join(rel).parent().unwrap());
        }
    }
}

fn commit(sb: &Sandbox, dir: &Path) {
    sb.git(dir, &["add", "-A"]);
    sb.git(dir, &["commit", "-q", "--allow-empty", "-m", "by hand"]);
}

/// Merges `from` into `dir` by hand. Files that conflict are replaced by the tree of `settled`.
fn merge(sb: &Sandbox, dir: &Path, from: &str, settled: Option<&str>) {
    // With the same text and date, both sides would make the very same commit.
    let says = format!("in {}", dir.display());
    let says = says.as_str();
    let Some(settled) = settled else {
        // A file one branch adds follows the folder the other renamed, as the user may have settled.
        let follow = "merge.directoryRenames=true";
        let merge = ["-c", follow, "merge", "-q", "--no-ff", "-m", says, from];
        sb.git(dir, &merge);
        return;
    };
    sb.git(
        dir,
        &["merge", "-q", "-s", "ours", "--no-ff", "-m", says, from],
    );
    sb.git(dir, &["rm", "-rq", "."]);
    sb.git(dir, &["checkout", settled, "--", "."]);
    sb.git(dir, &["commit", "-q", "--amend", "-m", says]);
}

/// The clones `mate` and `w` after `main` and each of `features` changed `old` and both merged them
/// all, I in the other order when `turned`. With `settle`, I took the tree of the first feature
/// and the team that of `main`.
fn crossed(
    sb: &Sandbox,
    old: Files<'_>,
    main: Files<'_>,
    features: &[Files<'_>],
    turned: bool,
    settle: bool,
) -> (PathBuf, PathBuf) {
    sb.origin();
    let mate = sb.clone_as("mate");
    put(&mate, old);
    commit(sb, &mate);
    sb.git(&mate, &["push", "-q", "origin", "main"]);
    let w = sb.clone_as("w");
    let mut tips = vec!["main".to_owned()];
    for (n, feature) in features.iter().enumerate() {
        let name = format!("f{n}");
        sb.git(&mate, &["checkout", "-qb", &name, "origin/main"]);
        put(&mate, feature);
        commit(sb, &mate);
        sb.git(&mate, &["push", "-q", "origin", &name]);
        tips.push(name);
    }
    sb.git(&mate, &["checkout", "-q", "main"]);
    put(&mate, main);
    commit(sb, &mate);
    sb.git(&mate, &["push", "-q", "origin", "main"]);
    sb.git(&w, &["fetch", "-q", "origin"]);
    if turned {
        tips.reverse();
    }
    let first = format!("origin/{}", tips.remove(0));
    sb.git(&w, &["merge", "-q", "--ff-only", &first]);
    for tip in &tips {
        merge(
            sb,
            &w,
            &format!("origin/{tip}"),
            settle.then_some("origin/f0"),
        );
    }
    for n in 0..features.len() {
        merge(sb, &mate, &format!("f{n}"), settle.then_some("origin/main"));
    }
    sb.git(&mate, &["push", "-q", "origin", "main"]);
    sb.git(&mate, &["fetch", "-q", "../w", "main"]);
    let bases = sb.git(&mate, &["merge-base", "--all", "main", "FETCH_HEAD"]);
    assert_eq!(bases.lines().count(), features.len() + 1, "{bases}");
    (mate, w)
}

fn team(sb: &Sandbox, mate: &Path, files: Files<'_>) {
    put(mate, files);
    commit(sb, mate);
    sb.git(mate, &["push", "-q", "origin", "main"]);
}

fn conflicts(got: Result<SyncOutcome, SyncError>) -> Vec<(String, ConflictKind)> {
    match got {
        Ok(SyncOutcome::Conflicted(files)) => files
            .into_iter()
            .map(|ConflictFile { path, kind, .. }| (path, kind))
            .collect(),
        got => panic!("{got:?}"),
    }
}

/// Both sides hold these texts, `None` for no file.
#[track_caller]
fn both_hold(sb: &Sandbox, w: &Path, files: Files<'_>, what: &str) {
    for (rel, text) in files {
        assert_eq!(sb.origin_show(rel).as_deref(), *text, "{what}: {rel} there");
        assert_eq!(read(w, rel).as_deref(), *text, "{what}: {rel} here");
    }
}

const T: &str = "queries/t.sql";
const F: &str = "queries/f.sql";
const G: &str = "queries/g.sql";
const A: &str = "queries/a.sql";
const C: &str = "queries/c.sql";

#[test]
fn a_query_i_delete_is_deleted_whichever_branch_brought_it() {
    for turned in [false, true] {
        for mine in [T, F, G] {
            for conflict in [false, true] {
                let what = format!("turned {turned}, {mine}, conflict {conflict}");
                let sb = Sandbox::new();
                let features: [Files<'_>; 2] = [&[(F, Some("f\n"))], &[(G, Some("g\n"))]];
                let old = [(C, Some("c\n"))];
                let (mate, w) = crossed(&sb, &old, &[(T, Some("t\n"))], &features, turned, false);
                fs::remove_file(w.join(mine)).unwrap();
                if conflict {
                    team(&sb, &mate, &[(C, Some("theirs\n"))]);
                    write(&w, C, "mine\n");
                    let want = vec![(C.to_owned(), ConflictKind::BothChanged)];
                    assert_eq!(conflicts(sync(&sb, &w)), want, "{what}");
                } else {
                    let got = sync(&sb, &w).map_err(|e| e.to_string());
                    assert_eq!(got, Ok(SyncOutcome::Synced), "{what}");
                }
                for (rel, text) in [(T, "t\n"), (F, "f\n"), (G, "g\n")] {
                    let text = (rel != mine).then_some(text);
                    both_hold(&sb, &w, &[(rel, text)], &what);
                }
            }
        }
    }
}

#[test]
fn what_the_team_deletes_or_puts_back_stays_so_beside_a_conflict() {
    for turned in [false, true] {
        for gone in [T, F] {
            let what = format!("turned {turned}, {gone}");
            let sb = Sandbox::new();
            let feature: Files<'_> = &[(F, Some("f\n")), (A, Some("feature a\n"))];
            let old = [(C, Some("c\n"))];
            let main = [(T, Some("t\n")), ("queries/b.sql", Some("main b\n"))];
            let (mate, w) = crossed(&sb, &old, &main, &[feature], turned, false);
            let back = [
                (A, Some("select 1;\n")),
                ("queries/b.sql", None),
                (gone, None),
            ];
            team(&sb, &mate, &back);
            team(&sb, &mate, &[(C, Some("theirs\n"))]);
            write(&w, C, "mine\n");
            let want = vec![(C.to_owned(), ConflictKind::BothChanged)];
            assert_eq!(conflicts(sync(&sb, &w)), want, "{what}");
            both_hold(&sb, &w, &back, &what);
        }
    }
}

#[test]
fn my_new_query_in_a_folder_a_merged_branch_renamed_is_not_lost_unsaid() {
    new_query_in_a_renamed_folder(true);
}

#[test]
fn a_new_query_of_the_team_in_a_folder_a_merged_branch_renamed_stays() {
    new_query_in_a_renamed_folder(false);
}

/// One branch adds a query to a folder the other renames, and later I, or the team when not `mine`,
/// add a new one at that path. Git would let it follow the folder, onto the first one.
fn new_query_in_a_renamed_folder(mine: bool) {
    const NEW: &str = "queries/old/new.sql";
    const THERE: &str = "queries/moved/new.sql";
    let old: Files<'_> = &[("queries/old/p.sql", Some("p\n")), (C, Some("c\n"))];
    let adds: Files<'_> = &[(NEW, Some("from a branch\n"))];
    let renames: Files<'_> = &[
        ("queries/old/p.sql", None),
        ("queries/moved/p.sql", Some("p\n")),
    ];
    for (main, feature) in [(adds, renames), (renames, adds)] {
        for turned in [false, true] {
            let what = format!("main {main:?}, turned {turned}, mine {mine}");
            let sb = Sandbox::new();
            let (mate, w) = crossed(&sb, old, main, &[feature], turned, false);
            both_hold(&sb, &w, &[(NEW, None)], &what);
            let (kind, end) = if mine {
                team(&sb, &mate, &[(C, Some("theirs\n"))]);
                write(&w, NEW, "new\n");
                (ConflictKind::DeletedRemotely, None)
            } else {
                team(&sb, &mate, &[(NEW, Some("new\n"))]);
                write(&w, C, "mine\n");
                (ConflictKind::DeletedLocally, Some("new\n"))
            };
            let got = conflicts(sync(&sb, &w));
            assert_eq!(got, [(NEW.to_owned(), kind)], "{what}");
            let c = if mine { "theirs\n" } else { "mine\n" };
            let there = Some("from a branch\n");
            let all = [(NEW, end), (THERE, there), (C, Some(c))];
            both_hold(&sb, &w, &all, &what);
            if mine {
                let paths = StatePaths::in_dir(&sb.path().join("state"));
                let store = ConflictStore::for_workspace(&paths, &w).unwrap();
                let copy = fs::read_to_string(store.copy_path(NEW)).unwrap();
                assert_eq!(copy, "new\n", "{what}: mine is kept");
            }
        }
    }
}

const TOML: &str = "dbento.toml";

/// A workspace whose connections `a` and `b` have these paths, with more text at the end.
fn toml(b: &str, a: &str, end: &str) -> String {
    let entry = |name: &str, path: &str| {
        format!("\n[connections.{name}]\nengine = \"sqlite\"\npath = \"{path}\"\n")
    };
    // Far enough apart for git to merge by line.
    let apart = |l: char| -> String { (0..4).map(|n| entry(&format!("{l}{n}"), "x.db")).collect() };
    let (b, a) = (entry("b", b), entry("a", a));
    format!("dbento = 1\n{b}{}{a}{}{end}", apart('k'), apart('m'))
}

#[test]
fn an_entry_the_team_puts_back_stays_so_when_i_change_another() {
    let more = "\n[connections.z]\nengine = \"sqlite\"\npath = \"z.db\"\n";
    for turned in [false, true] {
        let sb = Sandbox::new();
        let (old, main) = (toml("b.db", "a.db", ""), toml("b.db", "a.db", more));
        let feature = toml("b.db", "f.db", "");
        let feature: Files<'_> = &[(TOML, Some(&feature))];
        let (old, main) = ([(TOML, Some(&*old))], [(TOML, Some(&*main))]);
        let (mate, w) = crossed(&sb, &old, &main, &[feature], turned, false);
        team(&sb, &mate, &[(TOML, Some(&toml("b.db", "a.db", "")))]);
        write(&w, TOML, &toml("mine.db", "f.db", more));
        let got = sync(&sb, &w).map_err(|e| e.to_string());
        assert_eq!(got, Ok(SyncOutcome::Synced), "turned {turned}");
        let want = toml("mine.db", "a.db", "");
        both_hold(&sb, &w, &[(TOML, Some(&want))], &format!("turned {turned}"));
    }
}

/// The branches did not fit together, and we settled that differently: nobody's answer goes unsaid.
#[test]
fn a_file_the_branches_disagree_on_is_a_conflict() {
    use ConflictKind::{BothChanged, DeletedLocally, DeletedRemotely};
    let d = "queries/d";
    let x = "queries/d/x.sql";
    type Case<'a> = (
        &'a str,
        Files<'a>,
        Files<'a>,
        Files<'a>,
        &'a [(&'a str, ConflictKind)],
    );
    let cases: [Case<'_>; 5] = [
        (
            "two texts",
            &[(F, Some("old\n"))],
            &[(F, Some("main\n"))],
            &[(F, Some("feature\n"))],
            &[(F, BothChanged)],
        ),
        (
            "main deletes",
            &[(F, Some("old\n"))],
            &[(F, None)],
            &[(F, Some("feature\n"))],
            &[(F, DeletedRemotely)],
        ),
        (
            "the feature deletes",
            &[(F, Some("old\n"))],
            &[(F, Some("main\n"))],
            &[(F, None)],
            &[(F, DeletedLocally)],
        ),
        (
            "a folder on main",
            &[],
            &[(x, Some("main\n"))],
            &[(d, Some("feature\n"))],
            &[(d, BothChanged), (x, DeletedLocally)],
        ),
        (
            "a folder on the feature",
            &[],
            &[(d, Some("main\n"))],
            &[(x, Some("feature\n"))],
            // The team's file is new next to the branches, so only my folder is in question.
            &[(x, BothChanged)],
        ),
    ];
    for turned in [false, true] {
        for (name, old, main, feature, want) in cases {
            let what = format!("{name}, turned {turned}");
            let sb = Sandbox::new();
            let old = [old, &[(C, Some("c\n"))]].concat();
            let (mate, w) = crossed(&sb, &old, main, &[feature], turned, true);
            // A conflict elsewhere, or git may settle all of it on its own.
            team(&sb, &mate, &[(C, Some("theirs\n"))]);
            write(&w, C, "mine\n");
            let got = conflicts(sync(&sb, &w));
            let mut want: Vec<_> = want.iter().map(|(p, k)| ((*p).to_owned(), *k)).collect();
            want.push((C.to_owned(), BothChanged));
            want.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(got, want, "{what}");
            both_hold(&sb, &w, main, &what);
            let paths = StatePaths::in_dir(&sb.path().join("state"));
            let store = ConflictStore::for_workspace(&paths, &w).unwrap();
            for (rel, text) in feature.iter().filter_map(|(rel, t)| Some((rel, (*t)?))) {
                let copy = fs::read_to_string(store.copy_path(rel)).unwrap();
                assert_eq!(copy, text, "{what}: my {rel}");
            }
        }
    }
}
