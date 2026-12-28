//! A pull changes the disk in one step. Wherever that step or any other stops, no save is lost,
//! the folder stays on its branch and the next sync ends as if nothing had happened.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    ConflictStore, GitOptions, Pulled, Role, StatePaths, SyncError, SyncOutcome, pull_rebase,
    sync_once,
};

use crate::support::{Sandbox, binding, read, write};

const BASE: &str = "dbento = 1\n\n[connections.a]\nengine = \"sqlite\"\npath = \"a.db\"\n";

fn plus(name: &str) -> String {
    format!("{BASE}\n[connections.{name}]\nengine = \"sqlite\"\npath = \"{name}.db\"\n")
}

fn sync(sb: &Sandbox, w: &Path, opts: &GitOptions, role: Role) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let bound = binding(w).with_role(role);
    sync_once(&bound, "plk_testtoken123", &paths, opts)
}

fn synced(sb: &Sandbox, w: &Path) -> SyncOutcome {
    sync(sb, w, &sb.options(), Role::Write).expect("sync")
}

fn store(sb: &Sandbox, w: &Path) -> ConflictStore {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    ConflictStore::for_workspace(&paths, w).expect("store")
}

fn conflicts(got: &SyncOutcome) -> Vec<&str> {
    match got {
        SyncOutcome::Conflicted(files) => files.iter().map(|f| f.path.as_str()).collect(),
        _ => Vec::new(),
    }
}

/// On its branch, with no lock and nothing left of a landing or a rebase.
#[track_caller]
fn at_rest(sb: &Sandbox, w: &Path) {
    let head = sb.git(w, &["symbolic-ref", "HEAD"]);
    assert_eq!(head.trim(), "refs/heads/main", "HEAD is on the branch");
    for state in ["rebase-merge", "rebase-apply", "index.lock", "MERGE_HEAD"] {
        assert!(!w.join(".git").join(state).exists(), "{state} is left");
    }
    let landing = sb.git(w, &["for-each-ref", "refs/dbento"]);
    assert_eq!(landing, "", "no landing is left");
}

/// Commits and pushes everything in the teammate's clone.
fn push_all(sb: &Sandbox, mate: &Path) {
    sb.git(mate, &["add", "-Af"]);
    sb.git(mate, &["commit", "-qm", "team"]);
    sb.git(mate, &["push", "-q", "origin", "main"]);
}

/// A teammate's clone and mine, both holding `files`.
fn both_hold(sb: &Sandbox, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    sb.origin();
    let mate = sb.clone_as("mate");
    for (rel, text) in files {
        write(&mate, rel, text);
    }
    if !files.is_empty() {
        push_all(sb, &mate);
    }
    let w = sb.clone_as("w");
    (mate, w)
}

#[test]
fn an_edit_outside_the_synced_paths_no_longer_stops_a_pull() {
    let sb = Sandbox::new();
    let (mate, w) = both_hold(&sb, &[("README.md", "one\n")]);
    write(&w, "README.md", "edited by hand\n");
    write(&w, "staged.txt", "by hand\n");
    sb.git(&w, &["add", "staged.txt"]);
    write(&w, "queries/mine.sql", "mine\n");
    write(&mate, "queries/t.sql", "team\n");
    push_all(&sb, &mate);
    assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
    assert_eq!(read(&w, "queries/t.sql").as_deref(), Some("team\n"));
    let mine = sb.origin_show("queries/mine.sql");
    assert_eq!(mine.as_deref(), Some("mine\n"));
    assert_eq!(sb.origin_show("staged.txt"), None);
    let status = sb.git(&w, &["status", "--porcelain"]);
    assert_eq!(status, " M README.md\nA  staged.txt\n");
    at_rest(&sb, &w);
}

#[test]
fn an_unsaved_edit_of_a_file_the_team_changed_is_named_and_kept() {
    for (staged, saves) in [(false, false), (true, false), (false, true), (true, true)] {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[("README.md", "one\n")]);
        write(&w, "README.md", "edited by hand\n");
        if staged {
            // On disk as the team knows it, so only the index holds the edit.
            sb.git(&w, &["add", "README.md"]);
            write(&w, "README.md", "one\n");
        }
        if saves {
            write(&w, "queries/mine.sql", "mine\n");
        }
        let before = sb.git(&w, &["status", "--porcelain", "README.md"]);
        write(&mate, "README.md", "two\n");
        push_all(&sb, &mate);
        for _ in 0..2 {
            let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap_err();
            assert_eq!(
                got.to_string(),
                "you and the team both changed README.md, and your change is not saved yet; \
                 sync again, or commit or undo it in git"
            );
            assert_eq!(sb.git(&w, &["status", "--porcelain", "README.md"]), before);
            at_rest(&sb, &w);
        }
        assert_eq!(sb.origin_show("queries/mine.sql"), None);
    }
}

#[test]
fn a_query_deleted_ignored_and_made_again_is_not_the_pull_s_to_delete() {
    for conflict in [false, true] {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[]);
        // Two saves the team never got.
        let away = sb.path().join("away.git");
        write(&w, "queries/own.sql", "old\n");
        fs::rename(sb.path().join("origin.git"), &away).unwrap();
        sync(&sb, &w, &sb.options(), Role::Write).unwrap_err();
        fs::remove_file(w.join("queries/own.sql")).unwrap();
        if conflict {
            write(&w, "queries/a.sql", "mine\n");
        }
        sync(&sb, &w, &sb.options(), Role::Write).unwrap_err();
        fs::rename(&away, sb.path().join("origin.git")).unwrap();
        write(&w, ".git/info/exclude", "queries/own.sql\n");
        write(&w, "queries/own.sql", "PRECIOUS\n");
        write(&mate, "queries/a.sql", "theirs\n");
        push_all(&sb, &mate);
        let got = synced(&sb, &w);
        let want: &[&str] = if conflict { &["queries/a.sql"] } else { &[] };
        assert_eq!(conflicts(&got), want);
        assert_eq!(read(&w, "queries/own.sql").as_deref(), Some("PRECIOUS\n"));
        assert_eq!(sb.origin_show("queries/own.sql"), None);
        at_rest(&sb, &w);
    }
}

#[test]
fn a_file_against_a_folder_keeps_mine_in_the_store_and_takes_theirs() {
    for (mine, theirs) in [
        ("queries/d", "queries/d/t.sql"),
        ("queries/d/m.sql", "queries/d"),
    ] {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[]);
        write(&w, mine, "mine\n");
        write(&w, "queries/other.sql", "other\n");
        write(&mate, theirs, "theirs\n");
        push_all(&sb, &mate);
        let got = synced(&sb, &w);
        assert_eq!(conflicts(&got), [mine]);
        let copy = fs::read_to_string(store(&sb, &w).copy_path(mine)).unwrap();
        assert_eq!(copy, "mine\n");
        assert_eq!(read(&w, theirs).as_deref(), Some("theirs\n"));
        assert_eq!(sb.origin_show(theirs).as_deref(), Some("theirs\n"));
        let other = sb.origin_show("queries/other.sql");
        assert_eq!(other.as_deref(), Some("other\n"));
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
    }
}

#[test]
fn a_history_the_team_replaced_is_refused_and_nothing_is_lost() {
    let sb = Sandbox::new();
    let (mate, w) = both_hold(&sb, &[]);
    write(&w, "queries/mine.sql", "mine\n");
    sb.git(&mate, &["checkout", "-q", "--orphan", "new"]);
    write(&mate, "queries/a.sql", "replaced\n");
    sb.git(&mate, &["add", "-A"]);
    sb.git(&mate, &["commit", "-qm", "anew"]);
    sb.git(&mate, &["push", "-qf", "origin", "new:main"]);
    let got = sync(&sb, &w, &sb.options(), Role::Write).unwrap_err();
    assert_eq!(
        got.to_string(),
        "the team's history was replaced; join again in a new folder and copy your files over; \
         nothing was synced"
    );
    assert_eq!(read(&w, "queries/mine.sql").as_deref(), Some("mine\n"));
    let team = sb.origin_show("queries/a.sql");
    assert_eq!(team.as_deref(), Some("replaced\n"));
    at_rest(&sb, &w);
}

#[test]
fn a_pull_leaves_one_commit_on_the_server_s_tip_and_a_staged_file_staged() {
    let sb = Sandbox::new();
    let (mate, w) = both_hold(&sb, &[]);
    for n in 0..3 {
        write(&w, &format!("queries/m{n}.sql"), "mine\n");
        sb.git(&w, &["add", "queries"]);
        sb.git(&w, &["commit", "-qm", "by hand"]);
    }
    write(&w, "staged.txt", "by hand\n");
    sb.git(&w, &["add", "staged.txt"]);
    write(&mate, "queries/t.sql", "team\n");
    push_all(&sb, &mate);
    let pulled = pull_rebase(&binding(&w), &store(&sb, &w), &sb.options()).unwrap();
    assert_eq!(pulled, Pulled::Rebased);
    assert_eq!(sb.rev(&w, "HEAD^"), sb.rev(&w, "origin/main"));
    let status = sb.git(&w, &["status", "--porcelain"]);
    assert_eq!(status, "A  staged.txt\n");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use dbento_core::{CancelFlag, SAVE_MESSAGE, commit_pending, unpushed};

    /// `case` pattern of the one call that changes the disk.
    const LAND: &str = "*' --no-overwrite-ignore '*";

    /// A git that runs `act` in place of the landing.
    fn landing(sb: &Sandbox, act: &str) -> GitOptions {
        sb.wrapped(&format!(
            "case \" $* \" in {LAND}) {act};; esac\nexec \"$real\" \"$@\""
        ))
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Route {
        FastForward,
        Clean,
        Conflict,
        Reader,
    }

    impl Route {
        fn role(self) -> Role {
            if self == Route::Reader {
                Role::Read
            } else {
                Role::Write
            }
        }

        /// Clones `mate` and `w`, with the team ahead and my part of the route in `w`.
        fn set_up(self) -> Sandbox {
            let sb = Sandbox::new();
            let old = [("dbento.toml", BASE), ("queries/gone.sql", "gone\n")];
            let (mate, w) = both_hold(&sb, &old);
            write(&mate, "dbento.toml", &plus("b"));
            write(&mate, "queries/a.sql", "theirs\n");
            write(&mate, "queries/t.sql", "team\n");
            fs::remove_file(mate.join("queries/gone.sql")).unwrap();
            push_all(&sb, &mate);
            match self {
                Route::FastForward => {}
                Route::Reader => write(&w, "queries/own.sql", "own\n"),
                Route::Clean | Route::Conflict => {
                    write(&w, "dbento.toml", &plus("c"));
                    write(&w, "queries/mine.sql", "mine\n");
                }
            }
            if self == Route::Conflict {
                write(&w, "queries/a.sql", "MINE\n");
            }
            sb
        }

        /// What everyone has once the sync is through.
        fn check(self, sb: &Sandbox, w: &Path, what: &str) {
            at_rest(sb, w);
            let team = [
                ("queries/a.sql", Some("theirs\n")),
                ("queries/t.sql", Some("team\n")),
                ("queries/gone.sql", None),
            ];
            for (rel, text) in team {
                assert_eq!(sb.origin_show(rel).as_deref(), text, "{what}: {rel}");
                assert_eq!(read(w, rel).as_deref(), text, "{what}: {rel} here");
            }
            let toml = sb.origin_show("dbento.toml").unwrap();
            assert_eq!(read(w, "dbento.toml").as_ref(), Some(&toml), "{what}");
            assert!(toml.contains("connections.b"), "{what}: {toml}");
            let mut status = "";
            match self {
                Route::FastForward => {}
                Route::Reader => status = "?? queries/own.sql\n",
                Route::Clean | Route::Conflict => {
                    assert!(toml.contains("connections.c"), "{what}: {toml}");
                    let mine = sb.origin_show("queries/mine.sql");
                    assert_eq!(mine.as_deref(), Some("mine\n"), "{what}");
                }
            }
            if self == Route::Conflict {
                let copy = fs::read_to_string(store(sb, w).copy_path("queries/a.sql"));
                assert_eq!(copy.ok().as_deref(), Some("MINE\n"), "{what}");
            }
            assert_eq!(sb.git(w, &["status", "--porcelain"]), status, "{what}");
            let left = unpushed(&binding(w), &sb.options()).unwrap();
            assert_eq!(left, 0, "{what}");
        }
    }

    /// What goes wrong with one git call. A stopped call is cancelled, or times out where the
    /// sync does not listen to a cancel.
    const FAULTS: [(&str, &str); 6] = [
        ("failed before", ": > \"$P/mark\"; echo broken >&2; exit 77"),
        (
            "failed after",
            "\"$real\" \"$@\"; : > \"$P/mark\"; echo broken >&2; exit 77",
        ),
        ("cancelled before", ": > \"$P/mark\"; exec sleep 60"),
        (
            "cancelled after",
            "\"$real\" \"$@\"; : > \"$P/mark\"; exec sleep 60",
        ),
        ("timed out before", ": > \"$P/mark\"; exec sleep 60"),
        (
            "timed out after",
            "\"$real\" \"$@\"; : > \"$P/mark\"; exec sleep 60",
        ),
    ];

    /// One sync of a copy of `ready` whose call number `at` meets `fault`, then a sound one.
    /// Returns how many calls there were.
    fn one_fault(ready: &Sandbox, route: Route, at: usize, (name, act): (&str, &str)) -> usize {
        let sb = ready.copy(&["w", "mate"]);
        let w = sb.path().join("w");
        let body = format!(
            "P='{}'\nn=$(cat \"$P/n\" 2>/dev/null || echo 0); n=$((n+1)); echo $n > \"$P/n\"\n\
             if [ $n = {at} ]; then echo \"$*\" > \"$P/which\"; {act}; fi\n\
             exec \"$real\" \"$@\"",
            sb.path().display()
        );
        let flag = CancelFlag::new();
        let mut opts = sb.wrapped(&body).cancel(flag.clone());
        if !name.starts_with("failed") {
            let limit = Duration::from_millis(700);
            opts = opts.timeout(limit).network_timeout(limit);
        }
        let mark = sb.path().join("mark");
        let got = std::thread::scope(|s| {
            let run = s.spawn(|| sync(&sb, &w, &opts, route.role()));
            let until = Instant::now() + Duration::from_secs(60);
            while !run.is_finished() && Instant::now() < until {
                if name.starts_with("cancelled") && mark.exists() {
                    flag.cancel();
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            run.join().unwrap()
        });
        let which = read(sb.path(), "which").unwrap_or_default();
        let which = which.split("dbento-no-hooks").last().unwrap_or_default();
        let what = format!("{route:?}, call {at} {name}: {} got {got:?}", which.trim());
        let head = sb.git(&w, &["rev-parse", "--symbolic-full-name", "HEAD"]);
        assert_eq!(head.trim(), "refs/heads/main", "{what}");
        let next = sync(&sb, &w, &sb.options(), route.role());
        assert!(next.is_ok(), "{what}, then {next:?}");
        route.check(&sb, &w, &what);
        let calls = read(sb.path(), "n").unwrap_or_default();
        calls.trim().parse().unwrap_or_default()
    }

    /// Runs `one_fault` for every call of the route and every fault.
    fn every_call(route: Route) {
        let ready = route.set_up();
        let calls = one_fault(&ready, route, 0, FAULTS[0]);
        assert!(calls >= 10, "{calls} calls");
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst);
                        let Some(fault) = FAULTS.get(n / calls) else {
                            break;
                        };
                        one_fault(&ready, route, n % calls + 1, *fault);
                    }
                });
            }
        });
    }

    #[test]
    fn no_call_of_a_fast_forward_can_lose_anything() {
        every_call(Route::FastForward);
    }

    #[test]
    fn no_call_of_a_clean_pull_can_lose_anything() {
        every_call(Route::Clean);
    }

    #[test]
    fn no_call_of_a_conflicting_pull_can_lose_anything() {
        every_call(Route::Conflict);
    }

    #[test]
    fn no_call_of_a_reader_s_pull_can_lose_anything() {
        every_call(Route::Reader);
    }

    /// Files as both sides hold them, `HALF` as a landing stopped midway leaves them. My saved
    /// edit is in `a`, and I typed in `mine` while git was landing.
    const FILES: [&str; 6] = ["a", "missing", "empty", "cut", "mine", "same"];
    const HALF: &str = "cd queries; printf 'theirs a\\n' > a.sql; rm missing.sql; : > empty.sql; \
                        printf 'theirs c' > cut.sql; printf 'TYPED\\n' > mine.sql; \
                        printf 'theirs n' > new.sql; exit 143";

    fn half_landed(sb: &Sandbox) -> PathBuf {
        let old = FILES.map(|f| (format!("queries/{f}.sql"), format!("base {f}\n")));
        let old: Vec<(&str, &str)> = old.iter().map(|(p, t)| (&**p, &**t)).collect();
        let (mate, w) = both_hold(sb, &old);
        for f in FILES.iter().filter(|f| **f != "same").chain(&["new"]) {
            write(&mate, &format!("queries/{f}.sql"), &format!("theirs {f}\n"));
        }
        push_all(sb, &mate);
        write(&w, "queries/a.sql", "my a\n");
        w
    }

    #[track_caller]
    fn undone(w: &Path) {
        for (name, text) in [
            ("a", Some("my a\n")),
            ("missing", Some("base missing\n")),
            ("empty", Some("base empty\n")),
            ("cut", Some("base cut\n")),
            ("mine", Some("TYPED\n")),
            ("same", Some("base same\n")),
            ("new", None),
        ] {
            let got = read(w, &format!("queries/{name}.sql"));
            assert_eq!(got.as_deref(), text, "{name}");
        }
    }

    /// The next sync takes the team's side and keeps both of my edits.
    #[track_caller]
    fn both_edits_conflict(sb: &Sandbox, w: &Path) {
        let got = synced(sb, w);
        let both = ["queries/a.sql", "queries/mine.sql"];
        assert_eq!(conflicts(&got), both, "both edits conflict");
        for (name, text) in [("a", "my a\n"), ("mine", "TYPED\n")] {
            let copy = store(sb, w).copy_path(&format!("queries/{name}.sql"));
            assert_eq!(fs::read_to_string(copy).unwrap(), text, "{name}");
        }
        for name in ["a", "missing", "empty", "cut", "mine", "new"] {
            let rel = format!("queries/{name}.sql");
            let text = format!("theirs {name}\n");
            assert_eq!(read(w, &rel).as_ref(), Some(&text), "{name}");
            assert_eq!(sb.origin_show(&rel).as_ref(), Some(&text), "{name}");
        }
        at_rest(sb, w);
    }

    #[test]
    fn a_landing_that_stops_midway_is_undone_and_my_typing_kept() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        sync(&sb, &w, &landing(&sb, HALF), Role::Write).unwrap_err();
        undone(&w);
        at_rest(&sb, &w);
        both_edits_conflict(&sb, &w);
    }

    #[test]
    fn while_the_undo_fails_nothing_is_saved_and_the_next_sync_recovers() {
        // The undo resets the index, writes files, and forgets the landing, in this order.
        for step in ["' reset '", "' checkout '", "' update-ref -d '"] {
            let sb = Sandbox::new();
            let w = half_landed(&sb);
            let broken = |half: &str| {
                sb.wrapped(&format!(
                    "case \" $* \" in {LAND}) {half};; *{step}*) echo broken >&2; exit 1;; esac\n\
                     exec \"$real\" \"$@\""
                ))
            };
            sync(&sb, &w, &broken(HALF), Role::Write).unwrap_err();
            let saved = sb.rev(&w, "HEAD");
            sync(&sb, &w, &broken("exit 1"), Role::Write).unwrap_err();
            assert_eq!(sb.rev(&w, "HEAD"), saved, "{step}: nothing is saved");
            both_edits_conflict(&sb, &w);
        }
    }

    #[test]
    fn a_signed_out_save_after_a_stopped_landing_holds_only_my_edits() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        // As when the whole program ended while git was landing.
        let act = format!("touch '{}/dead'; {HALF}", sb.path().display());
        let dead = format!(
            "[ -e '{}/dead' ] && exit 1\ncase \" $* \" in {LAND}) {act};; esac\n\
             exec \"$real\" \"$@\"",
            sb.path().display()
        );
        sync(&sb, &w, &sb.wrapped(&dead), Role::Write).unwrap_err();
        assert_eq!(read(&w, "queries/a.sql").as_deref(), Some("theirs a\n"));
        assert!(commit_pending(&binding(&w), SAVE_MESSAGE, &sb.options()).unwrap());
        undone(&w);
        let saved = sb.git(&w, &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(saved, "queries/mine.sql\n");
        both_edits_conflict(&sb, &w);
    }

    #[test]
    fn a_reader_s_stopped_landing_recovers() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        write(&w, "queries/a.sql", "base a\n");
        let half = HALF.replace("printf 'TYPED\\n' > mine.sql; ", "");
        sync(&sb, &w, &landing(&sb, &half), Role::Read).unwrap_err();
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
        let got = sync(&sb, &w, &sb.options(), Role::Read).unwrap();
        assert_eq!(got, SyncOutcome::ReadOnly);
        assert_eq!(read(&w, "queries/cut.sql").as_deref(), Some("theirs cut\n"));
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
        at_rest(&sb, &w);
    }

    // A file size limit stops git itself in the middle of a file, as a full disk does.
    #[test]
    fn git_s_own_failed_landing_is_undone_whatever_the_line_ends() {
        for crlf in ["false", "true"] {
            let sb = Sandbox::new();
            let old = [("queries/b.sql", "one\ntwo\n"), ("queries/z.sql", "z\n")];
            let (mate, w) = both_hold(&sb, &old);
            sb.git(&w, &["config", "core.autocrlf", crlf]);
            for (rel, _) in old {
                fs::remove_file(w.join(rel)).unwrap();
            }
            sb.git(&w, &["checkout", "-q", "HEAD", "--", "queries"]);
            let before = fs::read(w.join("queries/b.sql")).unwrap();
            assert_eq!(before.contains(&b'\r'), crlf == "true");
            write(&mate, "queries/a.sql", "theirs\n");
            write(&mate, "queries/b.sql", &"a longer line\n".repeat(30_000));
            write(&mate, "queries/c.sql", &"another line\n".repeat(30_000));
            write(&mate, "queries/z.sql", "zz\n");
            push_all(&sb, &mate);
            write(&w, "queries/mine.sql", "mine\n");
            let act = "trap '' XFSZ; ulimit -f 100; \"$real\" \"$@\"; exit $?";
            let got = sync(&sb, &w, &landing(&sb, act), Role::Write);
            assert!(got.is_err(), "crlf {crlf}: {got:?}");
            assert_eq!(fs::read(w.join("queries/b.sql")).unwrap(), before);
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "crlf {crlf}");
            at_rest(&sb, &w);
            assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
            let long = sb.origin_show("queries/b.sql").unwrap();
            assert_eq!(long.lines().count(), 30_000);
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "crlf {crlf}");
        }
    }

    #[test]
    fn a_landing_stopped_between_a_file_and_a_folder_is_undone() {
        // The team swaps one for the other; git stops with the old gone, then with the new there.
        let to_folder = ("queries/d", "queries/d/t.sql", "rm queries/d");
        let to_file = ("queries/d/t.sql", "queries/d", "rm -r queries/d");
        for (old, new, rm) in [to_folder, to_file] {
            for own in [false, true] {
                for half in ["", "mkdir -p $(dirname NEW); printf thei > NEW; "] {
                    let sb = Sandbox::new();
                    let (mate, w) = both_hold(&sb, &[(old, "old\n")]);
                    fs::remove_file(mate.join(old)).unwrap();
                    let _ = fs::remove_dir(mate.join("queries/d"));
                    write(&mate, new, "theirs\n");
                    push_all(&sb, &mate);
                    write(&w, "queries/mine.sql", "mine\n");
                    // A file of my own made in the new folder meanwhile.
                    let own = own && new.contains("d/") && !half.is_empty();
                    let typed = if own {
                        "echo OWN > queries/d/own.sql; "
                    } else {
                        ""
                    };
                    let act = format!("{rm}; {}{typed}exit 1", half.replace("NEW", new));
                    sync(&sb, &w, &landing(&sb, &act), Role::Write).unwrap_err();
                    at_rest(&sb, &w);
                    if own {
                        let kept = read(&w, "queries/d/own.sql");
                        assert_eq!(kept.as_deref(), Some("OWN\n"), "{act}");
                        continue;
                    }
                    assert_eq!(read(&w, old).as_deref(), Some("old\n"), "{act}");
                    assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{act}");
                    assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
                    assert_eq!(read(&w, new).as_deref(), Some("theirs\n"), "{act}");
                }
            }
        }
    }

    #[test]
    fn an_undo_never_reaches_through_a_link() {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[("lib/x.txt", "old\n")]);
        let outside = sb.path().join("outside");
        write(&outside, "x.txt", "theirs\n");
        write(&outside, "new.txt", "theirs\n");
        write(&mate, "lib/x.txt", "theirs\n");
        write(&mate, "lib/new.txt", "theirs\n");
        push_all(&sb, &mate);
        let act = format!("rm -r lib; ln -s '{}' lib; exit 1", outside.display());
        sync(&sb, &w, &landing(&sb, &act), Role::Write).unwrap_err();
        assert!(w.join("lib").is_symlink(), "my link stays");
        for name in ["x.txt", "new.txt"] {
            assert_eq!(read(&outside, name).as_deref(), Some("theirs\n"), "{name}");
        }
        at_rest(&sb, &w);
    }

    #[test]
    fn a_refused_landing_touches_neither_an_empty_database_nor_a_shortened_file() {
        for role in [Role::Write, Role::Read] {
            let sb = Sandbox::new();
            let old = [(".gitignore", "*.db\n"), ("README.md", "one\ntwo\n")];
            let (mate, w) = both_hold(&sb, &old);
            write(&w, "x.db", "");
            write(&w, "README.md", "one\n");
            write(&mate, "x.db", "TEAM");
            write(&mate, "README.md", "one\ntwo\nthree\n");
            push_all(&sb, &mate);
            for _ in 0..2 {
                let got = sync(&sb, &w, &sb.options(), role);
                let blocked = matches!(got, Err(_) | Ok(SyncOutcome::ReadOnlyBlocked(_)));
                assert!(blocked, "{got:?}");
                assert_eq!(read(&w, "x.db").as_deref(), Some(""));
                assert_eq!(read(&w, "README.md").as_deref(), Some("one\n"));
                at_rest(&sb, &w);
            }
        }
    }

    #[test]
    fn a_pipe_where_the_team_has_a_file_is_named_and_kept() {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[]);
        let pipe = w.join("queries/p.sql");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        write(&mate, "queries/p.sql", "team\n");
        push_all(&sb, &mate);
        let got = sync(&sb, &w, &sb.options(), Role::Write);
        let Err(SyncError::InTheWay { paths }) = got else {
            panic!("{got:?}")
        };
        assert_eq!(paths, ["queries/p.sql"]);
        assert!(!pipe.symlink_metadata().unwrap().is_file());
        at_rest(&sb, &w);
    }

    #[test]
    fn a_commit_made_just_before_the_landing_is_kept() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        let act = "echo t > queries/term.sql; \"$real\" add queries/term.sql; \"$real\" \
                   -c user.name=T -c user.email=t@x commit -qm terminal";
        sync(&sb, &w, &landing(&sb, act), Role::Write).unwrap_err();
        let last = sb.git(&w, &["log", "-1", "--format=%s"]);
        assert_eq!(last, "terminal\n");
        assert_eq!(read(&w, "queries/a.sql").as_deref(), Some("my a\n"));
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "");
        at_rest(&sb, &w);
        assert_eq!(conflicts(&synced(&sb, &w)), ["queries/a.sql"]);
        let term = sb.origin_show("queries/term.sql");
        assert_eq!(term.as_deref(), Some("t\n"));
    }

    #[test]
    fn a_query_saved_while_the_pull_runs_is_kept_and_synced_next() {
        // Before the pull looks for unsaved work, and once git is about to land.
        for at in ["*' commit-tree '*", LAND] {
            let sb = Sandbox::new();
            let w = half_landed(&sb);
            let body = format!(
                "case \" $* \" in {at}) printf 'TYPED\\n' > queries/mine.sql;; esac\n\
                 exec \"$real\" \"$@\""
            );
            let got = sync(&sb, &w, &sb.wrapped(&body), Role::Write).unwrap_err();
            let why = "you and the team both changed queries/mine.sql, and your change is not \
                       saved yet; sync again, or commit or undo it in git";
            assert_eq!(got.to_string(), why, "{at}");
            at_rest(&sb, &w);
            both_edits_conflict(&sb, &w);
        }
    }

    #[test]
    fn a_conflict_is_told_even_when_the_squash_after_it_fails() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        let body = "case \" $* \" in *' --soft '*) exit 1;; esac\nexec \"$real\" \"$@\"";
        let got = sync(&sb, &w, &sb.wrapped(body), Role::Write).unwrap();
        assert_eq!(conflicts(&got), ["queries/a.sql"]);
        synced(&sb, &w);
        let log = sb.git(&w, &["log", "--format=%P", "-1", "origin/main"]);
        assert_eq!(log.split_whitespace().count(), 1, "no merge is pushed");
        assert_eq!(unpushed(&binding(&w), &sb.options()).unwrap(), 0);
    }

    #[test]
    fn a_link_put_at_the_workspace_file_stops_the_landing_and_is_never_written_through() {
        // With a conflict in another file too, and none.
        for (at, other) in [
            ("*' commit-tree '*", false),
            ("*' commit-tree '*", true),
            (LAND, false),
            (LAND, true),
        ] {
            let sb = Sandbox::new();
            let (mate, w) = both_hold(&sb, &[("dbento.toml", BASE)]);
            write(&mate, "dbento.toml", &plus("b"));
            write(&w, "dbento.toml", &plus("c"));
            if other {
                write(&mate, "queries/a.sql", "theirs\n");
                write(&w, "queries/a.sql", "mine\n");
            }
            push_all(&sb, &mate);
            let outside = sb.path().join("outside.toml");
            fs::write(&outside, "PRECIOUS").unwrap();
            let body = format!(
                "case \" $* \" in {at}) rm dbento.toml; ln -s '{}' dbento.toml;; esac\n\
                 exec \"$real\" \"$@\"",
                outside.display()
            );
            let got = sync(&sb, &w, &sb.wrapped(&body), Role::Write).unwrap_err();
            assert!(matches!(got, SyncError::Unsaved { .. }), "{at}: {got:?}");
            assert_eq!(fs::read_to_string(&outside).unwrap(), "PRECIOUS", "{at}");
            assert!(w.join("dbento.toml").is_symlink(), "{at}: my link stays");
            at_rest(&sb, &w);
            // With the link gone, both sides' connections are there.
            fs::remove_file(w.join("dbento.toml")).unwrap();
            sb.git(&w, &["checkout", "-q", "HEAD", "--", "dbento.toml"]);
            let want: &[&str] = if other { &["queries/a.sql"] } else { &[] };
            assert_eq!(conflicts(&synced(&sb, &w)), want);
            let toml = sb.origin_show("dbento.toml").unwrap();
            assert!(toml.contains("connections.b") && toml.contains("connections.c"));
        }
    }
}
