//! A pull changes the disk in one step. Wherever that step or any other stops, no save is lost,
//! the folder stays on its branch and the next sync ends as if nothing had happened.

use std::fs;
use std::path::{Path, PathBuf};

use dbento_core::{
    GitOptions, Pulled, ReadBlock, Resolution, Role, Settle, StatePaths, SyncError, SyncOutcome,
    pull_rebase, sync_once,
};

use crate::support::{
    Sandbox, binding, open_conflicts, read, saved, saved_text, settle, store, write,
};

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
    let unmerged = sb.git(w, &["ls-files", "-u"]);
    assert_eq!(unmerged, "", "no file is left with a conflict");
    let landing = sb.git(w, &["for-each-ref", "refs/worktree"]);
    assert_eq!(landing, "", "no landing is left");
}

/// Commits and pushes everything in the teammate's clone.
fn push_all(sb: &Sandbox, mate: &Path) {
    sb.git(mate, &["add", "-Af"]);
    sb.git(mate, &["commit", "-qm", "team"]);
    sb.git(mate, &["push", "-q", "origin", "main"]);
}

/// What a sync put back and where it kept the rest.
#[track_caller]
fn put_back(got: Result<SyncOutcome, SyncError>) -> (Vec<String>, PathBuf) {
    match got {
        Err(SyncError::PutBack { paths, kept, .. }) => (paths, kept),
        got => panic!("nothing was put back: {got:?}"),
    }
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
            let why = if staged {
                "README.md is staged or flagged in git, and the team changed it too. Commit it, \
                 or undo that in git, then sync again."
            } else {
                "You and the team both changed README.md, which Dbento does not sync. Move \
                 yours out of the workspace, then sync again to get the team's. Your saved queries \
                 are sent after that."
            };
            assert_eq!(got.to_string(), why);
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
        let copy = saved_text(&sb, &w, mine);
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

/// The team replaces `one`, which is in conflict, by `two`, and that conflicts as well.
fn across_file_and_folder(one: &str, two: &str, first_deleted: bool, then_deleted: bool) {
    let what = format!("{one} {first_deleted}, {two} {then_deleted}");
    let sb = Sandbox::new();
    let (mate, w) = both_hold(&sb, &[(one, "old\n")]);
    let clash = |rel: &str, deleted: bool| {
        write(&mate, rel, "theirs\n");
        push_all(&sb, &mate);
        if deleted {
            fs::remove_file(w.join(rel)).unwrap();
        } else {
            write(&w, rel, &format!("mine {rel}\n"));
        }
    };
    clash(one, first_deleted);
    assert_eq!(conflicts(&synced(&sb, &w)), [one], "{what}");
    // The team swaps the file for a folder, or back.
    fs::remove_file(mate.join(one)).unwrap();
    let _ = fs::remove_dir(mate.join("queries/d"));
    write(&mate, two, "new\n");
    push_all(&sb, &mate);
    assert_eq!(synced(&sb, &w), SyncOutcome::Synced, "{what}");
    clash(two, then_deleted);
    write(&w, "queries/more.sql", "more\n");
    // The first conflict is still open, and stops nothing.
    assert_eq!(conflicts(&synced(&sb, &w)), [two], "{what}");
    let more = sb.origin_show("queries/more.sql");
    assert_eq!(more.as_deref(), Some("more\n"), "{what}");
    for (rel, deleted) in [(one, first_deleted), (two, then_deleted)] {
        let mine = (!deleted).then(|| format!("mine {rel}\n"));
        assert_eq!(saved(&sb, &w, rel), [mine], "{what}: {rel}");
        settle(&sb, &w, rel, Settle::new(Resolution::TakeTheirs)).unwrap();
    }
    assert!(
        open_conflicts(&sb, &w).is_empty(),
        "{what}: nothing is left"
    );
}

#[test]
fn an_unsettled_conflict_is_never_replaced_across_file_and_folder() {
    std::thread::scope(|s| {
        for (one, two) in [("queries/d", "queries/d/x"), ("queries/d/x", "queries/d")] {
            for (first, then) in [(false, false), (true, true), (false, true), (true, false)] {
                s.spawn(move || across_file_and_folder(one, two, first, then));
            }
        }
    });
}

#[test]
fn an_edit_git_was_told_to_ignore_is_named_and_kept() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        for text in ["one\n", "", "other\n"] {
            for role in [Role::Write, Role::Read] {
                let sb = Sandbox::new();
                let (mate, w) = both_hold(&sb, &[("README.md", "one\ntwo\n")]);
                sb.git(&w, &["update-index", flag, "README.md"]);
                write(&w, "README.md", text);
                write(&mate, "README.md", "one\ntwo\nthree\n");
                push_all(&sb, &mate);
                let named = match sync(&sb, &w, &sb.options(), role) {
                    Err(SyncError::NotSynced { paths }) => paths,
                    Ok(SyncOutcome::ReadOnlyBlocked(ReadBlock::Edits(paths))) => paths,
                    got => panic!("{flag} {text:?}: {got:?}"),
                };
                assert_eq!(named, ["README.md"]);
                assert_eq!(read(&w, "README.md").as_deref(), Some(text), "{flag}");
                at_rest(&sb, &w);
            }
        }
    }
}

#[test]
fn line_ends_git_would_change_are_no_edit_of_mine() {
    // Both sides hold a file with line ends the team's new attributes no longer allow.
    for role in [Role::Write, Role::Read] {
        for (rel, rule) in [
            ("queries/b.sql", "*.sql text eol=crlf\n"),
            ("queries/b.sql", "*.sql text\n"),
            ("README.md", "*.md text\n"),
            ("queries/b.sql", "* text=auto\n"),
        ] {
            let sb = Sandbox::new();
            let (mate, w) = both_hold(&sb, &[(rel, "one\r\ntwo\r\n")]);
            // Older than the index, so that git trusts it to be unchanged.
            let file = fs::File::options().write(true).open(w.join(rel)).unwrap();
            let hour = std::time::Duration::from_secs(3600);
            file.set_modified(std::time::SystemTime::now() - hour)
                .unwrap();
            sb.git(&w, &["update-index", "--refresh"]);
            write(&mate, ".gitattributes", rule);
            sb.git(&mate, &["add", ".gitattributes"]);
            sb.git(&mate, &["commit", "-qm", "attributes"]);
            sb.git(&mate, &["push", "-q", "origin", "main"]);
            sync(&sb, &w, &sb.options(), role).unwrap();
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{rule}");
            write(&mate, rel, "one\r\ntwo\r\nthree\r\n");
            push_all(&sb, &mate);
            let got = sync(&sb, &w, &sb.options(), role).unwrap();
            let want = match role {
                Role::Read => SyncOutcome::ReadOnly,
                _ => SyncOutcome::Synced,
            };
            assert_eq!(got, want, "{rule}");
            let text = read(&w, rel).unwrap();
            assert!(text.lines().eq(["one", "two", "three"]), "{rule}: {text:?}");
            at_rest(&sb, &w);
        }
    }
}

#[test]
fn a_file_a_sparse_checkout_leaves_out_stops_nothing() {
    let sb = Sandbox::new();
    let (mate, w) = both_hold(&sb, &[("README.md", "one\n")]);
    sb.git(&w, &["update-index", "--skip-worktree", "README.md"]);
    fs::remove_file(w.join("README.md")).unwrap();
    write(&mate, "README.md", "two\n");
    push_all(&sb, &mate);
    assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
    at_rest(&sb, &w);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use dbento_core::{CancelFlag, SAVE_MESSAGE, commit_pending, unpushed};

    use crate::support::{Settled, alone_wrapped};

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
        /// As `Conflict`, with an earlier conflict on the same query still open.
        Second,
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
            if self == Route::Second {
                sb.teammate(&mate, "queries/a.sql", Some("first\n"));
                write(&w, "queries/a.sql", "MINE FIRST\n");
                let first = synced(&sb, &w);
                assert_eq!(conflicts(&first), ["queries/a.sql"], "the earlier one");
            }
            write(&mate, "dbento.toml", &plus("b"));
            write(&mate, "queries/a.sql", "theirs\n");
            write(&mate, "queries/t.sql", "team\n");
            fs::remove_file(mate.join("queries/gone.sql")).unwrap();
            push_all(&sb, &mate);
            match self {
                Route::FastForward => {}
                Route::Reader => write(&w, "queries/own.sql", "own\n"),
                Route::Clean | Route::Conflict | Route::Second => {
                    write(&w, "dbento.toml", &plus("c"));
                    write(&w, "queries/mine.sql", "mine\n");
                }
            }
            if matches!(self, Route::Conflict | Route::Second) {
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
                Route::Clean | Route::Conflict | Route::Second => {
                    assert!(toml.contains("connections.c"), "{what}: {toml}");
                    let mine = sb.origin_show("queries/mine.sql");
                    assert_eq!(mine.as_deref(), Some("mine\n"), "{what}");
                }
            }
            if self == Route::Conflict {
                let copy = saved_text(sb, w, "queries/a.sql");
                assert_eq!(copy, "MINE\n", "{what}");
            }
            if self == Route::Second {
                let all = ["MINE\n", "MINE FIRST\n"].map(|t| Some(t.to_owned()));
                assert_eq!(saved(sb, w, "queries/a.sql"), all, "{what}");
            }
            assert_eq!(sb.git(w, &["status", "--porcelain"]), status, "{what}");
            let left = unpushed(&binding(w), &sb.options()).unwrap();
            assert_eq!(left, 0, "{what}");
        }
    }

    /// Git commands that only read, which `calls_of` proves for each call. `diff-cached` stands for
    /// `diff --cached`: any other `diff` may write the file times it saw to the index.
    const READS: [&str; 12] = [
        "cat-file",
        "config",
        "diff-cached",
        "diff-tree",
        "for-each-ref",
        "ls-files",
        "ls-tree",
        "merge-base",
        "rev-list",
        "rev-parse",
        "status",
        "symbolic-ref",
    ];

    /// What goes wrong with one git call.
    #[derive(Debug, Clone, Copy)]
    enum Fault {
        Failed,
        /// Cancelled. A call that does not listen goes on for a second, leaves `survived` and
        /// fails.
        Cancelled,
        /// Stopped once this long has passed, which holds for every call of the sync.
        TimedOut(Duration),
        /// For the landing: stopped once it wrote one file and took the next one away.
        HalfLanded,
    }

    /// How a sync with a faulted call went.
    struct Met {
        /// Whether the sync got to the faulted call.
        hit: bool,
        /// How many git calls the sync made.
        calls: usize,
        /// Whether the faulted call was still there a second after the cancel.
        survived: bool,
    }

    /// One sync of a copy of `ready` whose call number `at` meets `fault` before or after it did
    /// its work, then a sound sync unless one settled the same disk before.
    fn one_fault(
        (ready, settled): (&Sandbox, &Settled),
        route: Route,
        at: usize,
        fault: Fault,
        after: bool,
    ) -> Met {
        let sb = ready.copy(&["w", "mate"]);
        let w = sb.path().join("w");
        let work = if after { "\"$real\" \"$@\";" } else { "" };
        let act = match fault {
            Fault::Failed => "echo broken >&2; exit 77",
            Fault::Cancelled => "sleep 1; : > \"$P/survived\"; exit 143",
            Fault::TimedOut(_) => "exec sleep 60",
            Fault::HalfLanded => {
                "for to; do :; done; \"$real\" cat-file blob \"$to:dbento.toml\" > dbento.toml; \
                 rm queries/a.sql; exit 143"
            }
        };
        let body = format!(
            "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1)); echo $n > \"$P/n\"\n\
             if [ $n = {at} ]; then echo \"$*\" > \"$P/which\"; {work} : > \"$P/mark\"; {act}; fi\n\
             exec \"$real\" \"$@\"",
            sb.path().display()
        );
        let flag = CancelFlag::new();
        let mut opts = sb.wrapped(&body).cancel(flag.clone());
        if let Fault::TimedOut(limit) = fault {
            opts = opts.timeout(limit).network_timeout(limit);
        }
        let mark = sb.path().join("mark");
        let got = std::thread::scope(|s| {
            let run = s.spawn(|| sync(&sb, &w, &opts, route.role()));
            let until = Instant::now() + Duration::from_secs(60);
            while !run.is_finished() && Instant::now() < until {
                if matches!(fault, Fault::Cancelled) && mark.exists() {
                    flag.cancel();
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            run.join().unwrap()
        });
        let which = read(sb.path(), "which").unwrap_or_default();
        let which = which
            .split("core.hooksPath=/dev/null")
            .last()
            .unwrap_or_default();
        let when = if after { "after" } else { "before" };
        let what = format!(
            "{route:?}, call {at} {fault:?} {when}: {} got {got:?}",
            which.trim()
        );
        let head = sb.git(&w, &["rev-parse", "--symbolic-full-name", "HEAD"]);
        assert_eq!(head.trim(), "refs/heads/main", "{what}");
        if settled.is_new(&sb, &w) {
            let next = sync(&sb, &w, &sb.options(), route.role());
            assert!(next.is_ok(), "{what}, then {next:?}");
            route.check(&sb, &w, &what);
        }
        let calls = read(sb.path(), "n").unwrap_or_default();
        let hit = mark.exists();
        let timed = matches!(fault, Fault::TimedOut(_));
        assert!(hit || timed, "{what}: there was no such call");
        Met {
            hit,
            // Empty when a later call was stopped while it counted itself.
            calls: calls.trim().parse().unwrap_or(usize::MAX),
            survived: sb.path().join("survived").exists(),
        }
    }

    /// One git call of a sound sync.
    struct Call {
        /// Its arguments, with the names of temporary files left out.
        args: String,
        /// Whether it only reads.
        reads: bool,
    }

    /// The calls of a sound sync of a copy of `ready`, once it is shown that those of `READS`
    /// leave every file as it was.
    fn calls_of(ready: &Sandbox, route: Route) -> Vec<Call> {
        let sb = ready.copy(&["w", "mate"]);
        let w = sb.path().join("w");
        let seen = tempfile::TempDir::new().unwrap();
        let body = format!(
            "L='{}'; P='{}'\nsub=; skip=\n\
             for a; do if [ \"$skip\" ]; then skip=; continue; fi\n\
             case $a in -c) skip=1;; -*) ;; *) sub=$a; break;; esac; done\n\
             case \"$sub $* \" in 'diff '*' --cached '*) sub=diff-cached;; esac\n\
             printf '%s\\t%s\\n' \"$sub\" \"$*\" >> \"$L/calls\"\n\
             case ' {} ' in *\" $sub \"*) ;; *) exec \"$real\" \"$@\";; esac\n\
             all() {{ (cd \"$P\" && find . -exec ls -ld {{}} + && find . -type f -exec cksum {{}} +); }}\n\
             all > \"$L/old\"; \"$real\" \"$@\"; code=$?; all > \"$L/new\"\n\
             cmp -s \"$L/old\" \"$L/new\" || {{ echo \"$*\"; diff \"$L/old\" \"$L/new\"; }} >> \"$L/wrote\"\nexit $code",
            seen.path().display(),
            sb.path().display(),
            READS.join(" "),
        );
        sync(&sb, &w, &sb.wrapped(&body), route.role()).unwrap();
        route.check(&sb, &w, "every call sound");
        assert_eq!(read(seen.path(), "wrote"), None, "a read changed the disk");
        let calls = read(seen.path(), "calls").unwrap();
        let calls = calls.lines().filter_map(|line| line.split_once('\t'));
        calls
            .map(|(sub, args)| {
                let args = args.split(' ').map(|arg| match arg.split_once("/.tmp") {
                    Some((start, _)) => start,
                    None => arg,
                });
                Call {
                    args: args.collect::<Vec<_>>().join(" "),
                    reads: READS.contains(&sub),
                }
            })
            .collect()
    }

    /// The files of a workspace, git's own left out.
    fn files(w: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut folders = vec![w.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if !path.is_dir() {
                    let rel = path.strip_prefix(w).unwrap().to_owned();
                    found.insert(rel, fs::read(&path).unwrap());
                } else if !path.ends_with(".git") {
                    folders.push(path);
                }
            }
        }
        found
    }

    /// How many calls, up to the fetch, the conflicting pull shares with the clean one. They act
    /// on the same files but for one saved query, so the clean pull's faults stand for both.
    fn shared(ready: &Sandbox, calls: &[Call]) -> usize {
        let clean = Route::Clean.set_up();
        let mut mine = files(&ready.path().join("w"));
        let mut theirs = files(&clean.path().join("w"));
        let query = Path::new("queries/a.sql");
        let (my, other) = (mine.remove(query), theirs.remove(query));
        assert_ne!(my, other, "the one saved query");
        assert_eq!(mine, theirs, "the other files");
        let clean = calls_of(&clean, Route::Clean);
        let fetch = |calls: &[Call]| calls.iter().position(|c| c.args.contains(" fetch "));
        let fetch = (fetch(calls).unwrap(), fetch(&clean).unwrap());
        let same = calls.iter().zip(&clean).take(fetch.0.min(fetch.1));
        same.take_while(|(a, b)| a.args == b.args).count()
    }

    /// Runs `one_fault` for every call of the route and every fault that is not another one's
    /// repeat:
    /// - a call that only reads leaves the same disk before and after its work;
    /// - nothing tells a time-out from a cancel but the calls that follow, so a call that listens
    ///   to the cancel and ends the sync needs the cancel only.
    ///
    /// The landing, the one call that changes several files, is also stopped among them.
    fn every_call(route: Route) {
        let ready = route.set_up();
        let calls = calls_of(&ready, route);
        assert!(calls.len() >= 10, "{} calls", calls.len());
        let lands = |call: &Call| call.args.contains(" --no-overwrite-ignore ");
        assert!(calls.iter().any(lands), "{route:?} never lands");
        let skipped = match route {
            Route::Conflict => shared(&ready, &calls),
            // Up to where the copies are written, `Conflict` stands for both.
            Route::Second => {
                let built = calls.iter().position(|c| c.args.contains(" commit-tree "));
                built.expect("a commit of both sides") + 1
            }
            Route::FastForward | Route::Clean | Route::Reader => 0,
        };
        let (next, runs) = (AtomicUsize::new(skipped), AtomicUsize::new(0));
        let settled = Settled::default();
        let run = |at, fault, after| {
            runs.fetch_add(1, Ordering::SeqCst);
            one_fault((&ready, &settled), route, at, fault, after)
        };
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst);
                        let Some(call) = calls.get(n) else {
                            break;
                        };
                        let at = n + 1;
                        if lands(call) {
                            run(at, Fault::HalfLanded, false);
                        }
                        for after in [false, true] {
                            if after && call.reads {
                                continue;
                            }
                            let failed = run(at, Fault::Failed, after);
                            let cancelled = run(at, Fault::Cancelled, after);
                            let goes_on = failed.calls > at || cancelled.calls > at;
                            if cancelled.survived || goes_on {
                                // On a busy machine a short limit stops an earlier call.
                                let mut limit = Duration::from_millis(700);
                                while !run(at, Fault::TimedOut(limit), after).hit {
                                    limit *= 2;
                                    assert!(limit.as_secs() < 60, "call {at} is never reached");
                                }
                            }
                        }
                    }
                });
            }
        });
        let runs = runs.into_inner();
        println!(
            "{route:?}: {runs} runs for {} calls, {skipped} shared, {} disks",
            calls.len(),
            settled.len()
        );
    }

    #[test]
    fn no_call_of_a_fast_forward_can_lose_anything() {
        alone_wrapped(|| every_call(Route::FastForward));
    }

    #[test]
    fn no_call_of_a_clean_pull_can_lose_anything() {
        alone_wrapped(|| every_call(Route::Clean));
    }

    #[test]
    fn no_call_of_a_conflicting_pull_can_lose_anything() {
        alone_wrapped(|| every_call(Route::Conflict));
    }

    #[test]
    fn no_call_of_a_second_conflict_on_a_file_can_lose_either_text() {
        alone_wrapped(|| every_call(Route::Second));
    }

    #[test]
    fn no_call_of_a_reader_s_pull_can_lose_anything() {
        alone_wrapped(|| every_call(Route::Reader));
    }

    /// Files as both sides hold them, `HALF` as a landing stopped midway leaves them. My saved
    /// edit is in `a`, and I typed in `mine` while git was landing.
    const FILES: [&str; 6] = ["a", "missing", "empty", "cut", "mine", "same"];
    const HALF: &str = "cd queries; printf 'theirs a\\n' > a.sql; rm missing.sql; : > empty.sql; \
                        printf 'theirs c' > cut.sql; printf 'TYPED\\n' > mine.sql; \
                        printf 'theirs n' > new.sql; exit 143";

    /// What `HALF` leaves that may as well be a file I shortened.
    const CUT: [&str; 3] = ["queries/cut.sql", "queries/empty.sql", "queries/new.sql"];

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

    /// The sync that ended as `got` took the team's side and kept both of my edits.
    #[track_caller]
    fn both_edits_conflict(sb: &Sandbox, w: &Path, got: &SyncOutcome) {
        let both = ["queries/a.sql", "queries/mine.sql"];
        assert_eq!(conflicts(got), both, "both edits conflict");
        for (name, text) in [("a", "my a\n"), ("mine", "TYPED\n")] {
            let copy = saved_text(sb, w, &format!("queries/{name}.sql"));
            assert_eq!(copy, text, "{name}");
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
        let got = sync(&sb, &w, &landing(&sb, HALF), Role::Write);
        let (paths, kept) = put_back(got);
        assert_eq!(paths, CUT);
        for (rel, text) in CUT.iter().zip(["theirs c", "", "theirs n"]) {
            assert_eq!(read(&kept, rel).as_deref(), Some(text), "{rel}");
        }
        assert!(kept.starts_with(fs::canonicalize(w.join(".git/dbento-kept")).unwrap()));
        undone(&w);
        at_rest(&sb, &w);
        both_edits_conflict(&sb, &w, &synced(&sb, &w));
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn nobody_else_can_read_what_an_undo_kept() {
        let name = "nobody_else_can_read_what_an_undo_kept";
        crate::support::alone_with_umask("022", module_path!(), name, || {
            let sb = Sandbox::new();
            let w = half_landed(&sb);
            let (paths, kept) = put_back(sync(&sb, &w, &landing(&sb, HALF), Role::Write));
            let files = paths.iter().map(|rel| mode(&kept.join(rel)));
            let files: Vec<u32> = files.collect();
            assert_eq!(
                (mode(&kept), files),
                (0o700, vec![0o600; CUT.len()]),
                "the folder and the files in it"
            );
        });
    }

    /// Makes the folder `at`, open to others, with a file in it.
    fn open_folder(at: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        write(at, "queries/a.sql", "typed\n");
        fs::set_permissions(at, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_sync_closes_what_earlier_undos_left_open_and_deletes_none_of_it() {
        let sb = Sandbox::new();
        sb.origin();
        let w = sb.clone_as("w");
        let (all, other) = (w.join(".git/dbento-kept"), sb.path().join("other"));
        let old = all.join("pull-Old123");
        open_folder(&old);
        open_folder(&other);
        let link = all.join("pull-Link12");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        synced(&sb, &w);
        assert_eq!(mode(&old), 0o700, "it is still open");
        let text = read(&old, "queries/a.sql");
        assert_eq!(text.as_deref(), Some("typed\n"), "it was deleted");
        assert_eq!(fs::read_link(&link).unwrap(), other, "the link");
        assert_eq!(mode(&other), 0o755, "what the link leads to");
    }

    #[test]
    fn a_sync_closes_no_folder_with_another_name() {
        let sb = Sandbox::new();
        sb.origin();
        let w = sb.clone_as("w");
        let all = w.join(".git/dbento-kept");
        let names = [
            "mine",
            "pull-",
            "pull-notes",
            "pull-letters",
            "pull-my-old",
            "Pull-Old123",
        ];
        for name in names {
            open_folder(&all.join(name));
        }
        synced(&sb, &w);
        let closed = names.iter().filter(|name| mode(&all.join(name)) != 0o755);
        assert_eq!(closed.collect::<Vec<_>>(), [&""; 0], "closed");
    }

    #[test]
    fn a_sync_closes_nothing_where_a_link_leads() {
        let sb = Sandbox::new();
        sb.origin();
        let (w, other) = (sb.clone_as("w"), sb.path().join("other"));
        let old = other.join("pull-Old123");
        open_folder(&old);
        std::os::unix::fs::symlink(&other, w.join(".git/dbento-kept")).unwrap();
        synced(&sb, &w);
        assert_eq!(mode(&old), 0o755, "it was closed");
    }

    /// A git whose landing runs `half`, and which from then on fails every call like `step`.
    fn broken(sb: &Sandbox, half: &str, step: &str) -> GitOptions {
        sb.wrapped(&format!(
            "begun='{}/begun'\ncase \" $* \" in {LAND}) : > \"$begun\"; {half};; esac\n\
             [ -e \"$begun\" ] && case \" $* \" in {step} echo broken >&2; exit 1;; esac\n\
             exec \"$real\" \"$@\"",
            sb.path().display()
        ))
    }

    #[test]
    fn while_the_undo_fails_nothing_is_saved_and_the_next_sync_recovers() {
        // The undo compares, resets the index, writes files and forgets the landing. Once it
        // writes files, what it kept has to be told whatever fails.
        let restore = "*' --work-tree='*) ;; *' checkout '*)";
        for (step, told) in [
            ("*' --work-tree='*)", false),
            ("*' reset '*)", false),
            (restore, true),
            ("*' update-ref -d '*)", true),
        ] {
            let sb = Sandbox::new();
            let w = half_landed(&sb);
            let got = sync(&sb, &w, &broken(&sb, HALF, step), Role::Write);
            if told {
                let (paths, kept) = put_back(got);
                assert_eq!(paths, CUT, "{step}");
                assert_eq!(read(&kept, CUT[0]).as_deref(), Some("theirs c"), "{step}");
            } else {
                assert!(matches!(got, Err(SyncError::Git(_))), "{step}: {got:?}");
                let kept = fs::read_dir(w.join(".git/dbento-kept"));
                assert_eq!(
                    kept.map_or(0, Iterator::count),
                    0,
                    "{step}: no copy is left"
                );
            }
            let saved = sb.rev(&w, "HEAD");
            let again = broken(&sb, "exit 1", step);
            sync(&sb, &w, &again, Role::Write).unwrap_err();
            assert_eq!(sb.rev(&w, "HEAD"), saved, "{step}: nothing is saved");
            if step != "*' update-ref -d '*)" {
                put_back(sync(&sb, &w, &sb.options(), Role::Write));
            }
            both_edits_conflict(&sb, &w, &synced(&sb, &w));
        }
    }

    #[test]
    fn an_undo_that_cannot_keep_a_copy_changes_nothing() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        write(&w, ".git/dbento-kept", "in the way");
        for _ in 0..2 {
            sync(&sb, &w, &landing(&sb, HALF), Role::Write).unwrap_err();
            assert_eq!(read(&w, "queries/a.sql").as_deref(), Some("theirs a\n"));
            assert_eq!(read(&w, "queries/cut.sql").as_deref(), Some("theirs c"));
            assert_eq!(read(&w, "queries/missing.sql"), None);
            let journal = sb.git(&w, &["for-each-ref", "refs/worktree"]);
            assert!(!journal.is_empty(), "the landing is still known");
        }
        fs::remove_file(w.join(".git/dbento-kept")).unwrap();
        put_back(sync(&sb, &w, &sb.options(), Role::Write));
        undone(&w);
        both_edits_conflict(&sb, &w, &synced(&sb, &w));
    }

    #[test]
    fn a_file_shortened_just_before_the_landing_is_kept_beside_the_old_text() {
        for role in [Role::Write, Role::Read] {
            for text in ["one;\n", ""] {
                let sb = Sandbox::new();
                let (mate, w) = both_hold(&sb, &[("queries/q.sql", "one;\ntwo;\n")]);
                write(&mate, "queries/q.sql", "zero;\none;\ntwo;\n");
                push_all(&sb, &mate);
                let act = format!("printf '{text}' > queries/q.sql; \"$real\" \"$@\"; exit $?");
                let got = sync(&sb, &w, &landing(&sb, &act), role);
                let said = format!("{got:?}");
                let (paths, kept) = put_back(got);
                assert_eq!(paths, ["queries/q.sql"], "{said}");
                let copy = kept.join("queries/q.sql");
                assert_eq!(fs::read_to_string(&copy).unwrap(), text, "{said}");
                let old = read(&w, "queries/q.sql");
                assert_eq!(old.as_deref(), Some("one;\ntwo;\n"), "{said}");
                at_rest(&sb, &w);
                sync(&sb, &w, &sb.options(), role).unwrap();
                let new = read(&w, "queries/q.sql");
                assert_eq!(new.as_deref(), Some("zero;\none;\ntwo;\n"));
                assert_eq!(fs::read_to_string(&copy).unwrap(), text, "the copy stays");
            }
        }
    }

    #[test]
    fn a_file_put_back_after_an_earlier_round_met_a_conflict_is_told() {
        let sb = Sandbox::new();
        let old = "one;\ntwo;\n";
        let (mate, w) = both_hold(&sb, &[("queries/q.sql", old)]);
        write(&mate, "queries/a.sql", "theirs\n");
        push_all(&sb, &mate);
        write(&w, "queries/a.sql", "MINE\n");
        write(&w, "queries/mine.sql", "mine\n");
        write(&mate, "queries/q.sql", "zero;\none;\ntwo;\n");
        sb.git(&mate, &["commit", "-qam", "late"]);
        // The first round's push comes too late, and I shorten a query as the second one lands.
        let body = format!(
            "case \" $* \" in *' push '*) [ -e ../pushed ] || {{ : > ../pushed; (cd ../mate; \
             \"$real\" push -q origin main) >&2; }};; {LAND}) [ -e ../pushed ] && \
             printf 'one;\\n' > queries/q.sql;; esac\nexec \"$real\" \"$@\""
        );
        let got = sync(&sb, &w, &sb.wrapped(&body), Role::Write);
        let said = got
            .as_ref()
            .map_err(ToString::to_string)
            .unwrap_err()
            .clone();
        let (paths, kept) = put_back(got);
        assert_eq!(paths, ["queries/q.sql"]);
        assert_eq!(read(&kept, "queries/q.sql").as_deref(), Some("one;\n"));
        // True as well when one side deleted the file.
        let conflict = " Sync again. There is also a conflict on queries/a.sql: here it is now as \
                        the team has it, and your side is kept. dbento team status says how \
                        to settle it.";
        assert!(said.ends_with(conflict), "{said}");
        assert_eq!(read(&w, "queries/q.sql").as_deref(), Some(old));
        assert_eq!(open_conflicts(&sb, &w).len(), 1);
        let copy = saved_text(&sb, &w, "queries/a.sql");
        assert_eq!(copy, "MINE\n", "the conflict is still in the store");
        synced(&sb, &w);
        let mine = sb.origin_show("queries/mine.sql");
        assert_eq!(mine.as_deref(), Some("mine\n"));
    }

    #[test]
    fn a_cut_file_is_known_by_the_line_ends_of_the_commit_it_came_from() {
        // The landing brings the attributes, or takes them away.
        for added in [true, false] {
            let sb = Sandbox::new();
            let rule = (".gitattributes", "*.sql text eol=crlf\n");
            let b = ("queries/b.sql", "one\ntwo\n");
            let old = if added { vec![b] } else { vec![rule, b] };
            let (mate, w) = both_hold(&sb, &old);
            let mine = if added { "MY WORK\n" } else { "MY WORK\r\n" };
            write(&w, "queries/b.sql", mine);
            if added {
                write(&mate, rule.0, rule.1);
            } else {
                fs::remove_file(mate.join(rule.0)).unwrap();
            }
            write(&mate, "queries/b.sql", &"a longer line\n".repeat(30_000));
            push_all(&sb, &mate);
            let act = "trap '' XFSZ; ulimit -f 100; \"$real\" \"$@\"; exit $?";
            let got = sync(&sb, &w, &landing(&sb, act), Role::Write);
            let copy = || saved_text(&sb, &w, "queries/b.sql");
            assert_eq!(put_back(got).0, ["queries/b.sql"], "{added}");
            assert_eq!(read(&w, "queries/b.sql").as_deref(), Some(mine), "{added}");
            assert_eq!(copy(), "MY WORK\n", "{added}");
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{added}");
            at_rest(&sb, &w);
            assert_eq!(conflicts(&synced(&sb, &w)), ["queries/b.sql"]);
            assert_eq!(copy(), "MY WORK\n", "{added}");
        }
    }

    #[test]
    fn a_cut_file_larger_than_git_may_print_is_undone() {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[]);
        let big = fs::File::create(mate.join("big.csv")).unwrap();
        big.set_len(68_000_000).unwrap();
        push_all(&sb, &mate);
        let act = "head -c 1000 /dev/zero > big.csv; exit 143";
        let got = sync(&sb, &w, &landing(&sb, act), Role::Write);
        assert_eq!(put_back(got).0, ["big.csv"]);
        assert!(!w.join("big.csv").exists());
        at_rest(&sb, &w);
        assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
        assert_eq!(w.join("big.csv").metadata().unwrap().len(), 68_000_000);
    }

    /// A git that is gone from the landing on, once that has run `act`.
    fn dies(sb: &Sandbox, act: &str) -> GitOptions {
        let dead = format!("{}/dead", sb.path().display());
        sb.wrapped(&format!(
            "[ -e '{dead}' ] && exit 1\ncase \" $* \" in {LAND}) : > '{dead}'; {act}; exit 1;; \
             esac\nexec \"$real\" \"$@\""
        ))
    }

    #[test]
    fn what_i_shorten_after_a_landing_that_did_finish_is_my_edit() {
        for commit in [false, true] {
            let sb = Sandbox::new();
            let w = half_landed(&sb);
            let _ = sync(&sb, &w, &dies(&sb, "\"$real\" \"$@\""), Role::Write);
            let journal = sb.git(&w, &["for-each-ref", "refs/worktree"]);
            assert!(!journal.is_empty(), "the landing is still known");
            if commit {
                write(&w, "note.txt", "by hand\n");
                sb.git(&w, &["add", "note.txt"]);
                sb.git(&w, &["commit", "-qm", "by hand"]);
            }
            write(&w, "queries/cut.sql", "theirs");
            assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
            let cut = sb.origin_show("queries/cut.sql");
            assert_eq!(cut.as_deref(), Some("theirs"));
            at_rest(&sb, &w);
        }
    }

    #[test]
    fn a_commit_made_after_a_stopped_landing_keeps_its_paths() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        let _ = sync(
            &sb,
            &w,
            &dies(&sb, &HALF.replace("; exit 143", "")),
            Role::Write,
        );
        // The start of the old text, so only the commit tells that it is mine.
        write(&w, "queries/same.sql", "base");
        write(&w, "queries/mine.sql", "base");
        sb.git(&w, &["add", "queries/same.sql", "queries/mine.sql"]);
        sb.git(&w, &["commit", "-qm", "by hand"]);
        let (paths, _) = put_back(sync(&sb, &w, &sb.options(), Role::Write));
        assert_eq!(paths, CUT);
        assert_eq!(read(&w, "queries/a.sql").as_deref(), Some("my a\n"));
        for name in ["same", "mine"] {
            let text = read(&w, &format!("queries/{name}.sql"));
            assert_eq!(text.as_deref(), Some("base"), "{name}");
        }
        at_rest(&sb, &w);
        let got = synced(&sb, &w);
        assert_eq!(conflicts(&got), ["queries/a.sql", "queries/mine.sql"]);
        let same = sb.origin_show("queries/same.sql");
        assert_eq!(same.as_deref(), Some("base"));
    }

    #[test]
    fn a_stopped_landing_is_forgotten_once_the_branch_is_elsewhere() {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[]);
        write(&w, "queries/mine.sql", "MINE\n");
        write(&mate, "queries/t.sql", "team\n");
        push_all(&sb, &mate);
        sync(&sb, &w, &dies(&sb, ":"), Role::Write).unwrap_err();
        // By hand: the team's state, then my query again.
        sb.git(&w, &["reset", "-q", "--hard", "origin/main"]);
        write(&w, "queries/mine.sql", "MINE\n");
        assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
        assert_eq!(read(&w, "queries/mine.sql").as_deref(), Some("MINE\n"));
        let mine = sb.origin_show("queries/mine.sql");
        assert_eq!(mine.as_deref(), Some("MINE\n"));
        at_rest(&sb, &w);
    }

    #[test]
    fn a_damaged_record_of_a_landing_stops_a_sync_before_it_saves() {
        for damage in ["empty", "garbage", "missing", "one parent"] {
            let sb = Sandbox::new();
            let (_, w) = both_hold(&sb, &[]);
            let head = sb.rev(&w, "HEAD");
            let text = match damage {
                "empty" => String::new(),
                "garbage" => "garbage\n".to_owned(),
                "missing" => format!("{}\n", "12".repeat(20)),
                _ => {
                    let made = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "x"];
                    sb.git(&w, &made)
                }
            };
            write(&w, ".git/refs/worktree/dbento-landing", &text);
            write(&w, "queries/mine.sql", "mine\n");
            for role in [Role::Write, Role::Read] {
                let got = sync(&sb, &w, &sb.options(), role).unwrap_err();
                let SyncError::BrokenRecord { path } = &got else {
                    panic!("{damage}: {got:?}")
                };
                let why = format!(
                    "the record of a stopped sync cannot be read; check your files with git \
                     status, delete {}, then sync again; nothing was synced",
                    path.display()
                );
                assert_eq!(got.to_string(), why);
                let file = fs::canonicalize(path).unwrap();
                let made = w.join(".git/refs/worktree/dbento-landing");
                assert_eq!(file, fs::canonicalize(made).unwrap(), "{damage}");
            }
            assert_eq!(sb.rev(&w, "HEAD"), head, "{damage}: nothing is saved");
            fs::remove_file(w.join(".git/refs/worktree/dbento-landing")).unwrap();
            assert_eq!(synced(&sb, &w), SyncOutcome::Synced, "{damage}");
            let mine = sb.origin_show("queries/mine.sql");
            assert_eq!(mine.as_deref(), Some("mine\n"));
        }
    }

    #[test]
    fn a_signed_out_save_after_a_stopped_landing_holds_only_my_edits() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        // As when the whole program ended while git was landing.
        let act = HALF.replace("; exit 143", "");
        sync(&sb, &w, &dies(&sb, &act), Role::Write).unwrap_err();
        assert_eq!(read(&w, "queries/a.sql").as_deref(), Some("theirs a\n"));
        let save = || commit_pending(&binding(&w), SAVE_MESSAGE, &sb.options());
        let got = save();
        assert!(matches!(got, Err(SyncError::PutBack { .. })), "{got:?}");
        undone(&w);
        assert!(save().unwrap(), "my typing is saved");
        let saved = sb.git(&w, &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(saved, "queries/mine.sql\n");
        both_edits_conflict(&sb, &w, &synced(&sb, &w));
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
    fn a_query_saved_while_the_pull_runs_is_kept_and_synced_too() {
        // Before the pull looks for unsaved work, and once git is about to land.
        for at in ["*' commit-tree '*", LAND] {
            let sb = Sandbox::new();
            let w = half_landed(&sb);
            let body = format!(
                "case \" $* \" in {at}) printf 'TYPED\\n' > queries/mine.sql;; esac\n\
                 exec \"$real\" \"$@\""
            );
            // The first pull stops at it, and the next one of the same sync has it saved.
            let got = sync(&sb, &w, &sb.wrapped(&body), Role::Write).unwrap();
            both_edits_conflict(&sb, &w, &got);
        }
    }

    #[test]
    fn a_conflict_is_told_even_when_the_squash_after_it_fails() {
        let sb = Sandbox::new();
        let w = half_landed(&sb);
        let body = "case \" $* \" in *' update-ref '*' refs/heads/'*) exit 1;; esac\nexec \"$real\" \"$@\"";
        let got = sync(&sb, &w, &sb.wrapped(body), Role::Write).unwrap();
        assert_eq!(conflicts(&got), ["queries/a.sql"]);
        synced(&sb, &w);
        let log = sb.git(&w, &["log", "--format=%P", "-1", "origin/main"]);
        assert_eq!(log.split_whitespace().count(), 1, "no merge is pushed");
        assert_eq!(unpushed(&binding(&w), &sb.options()).unwrap(), 0);
    }

    #[test]
    fn a_submodule_the_team_moves_on_stops_nobody() {
        for (role, hidden) in [
            (Role::Write, false),
            (Role::Write, true),
            (Role::Read, false),
            (Role::Read, true),
        ] {
            let what = format!("{role:?}, ignored {hidden}");
            let sb = Sandbox::new();
            sb.origin();
            sb.git(sb.path(), &["init", "-q", "-b", "main", "lib"]);
            let lib = sb.path().join("lib");
            let moved = |n: u32| {
                write(&lib, "a", &format!("{n}\n"));
                sb.git(&lib, &["add", "-A"]);
                sb.git(&lib, &["commit", "-qm", "next"]);
            };
            moved(1);
            let mate = sb.clone_as("mate");
            let from = lib.to_str().unwrap();
            let file = ["-c", "protocol.file.allow=always", "submodule"];
            sb.git(&mate, &[&file[..], &["add", "-q", from, "vendor"]].concat());
            if hidden {
                let ignore = [
                    "config",
                    "-f",
                    ".gitmodules",
                    "submodule.vendor.ignore",
                    "all",
                ];
                sb.git(&mate, &ignore);
            }
            push_all(&sb, &mate);
            let w = sb.clone_as("w");
            sb.git(&w, &[&file[..], &["update", "-q", "--init"]].concat());
            let vendor = mate.join("vendor");
            let team_moves = |n: u32| {
                moved(n);
                sb.git(&mate, &["pull", "-q", "--rebase", "origin", "main"]);
                sb.git(&vendor, &["pull", "-q", "origin", "main"]);
                write(&mate, "queries/t.sql", &format!("{n}\n"));
                // Git's own add may skip a submodule that is ignored.
                let entry = format!("160000,{},vendor", sb.rev(&lib, "main"));
                sb.git(&mate, &["update-index", "--cacheinfo", &entry]);
                push_all(&sb, &mate);
                let there = sb.rev(&mate, "origin/main:vendor");
                assert_eq!(there, sb.rev(&lib, "main"), "the team moved it");
            };
            for n in 2..4 {
                team_moves(n);
                if role == Role::Write {
                    write(&w, "queries/mine.sql", &format!("mine {n}\n"));
                }
                sync(&sb, &w, &sb.options(), role).unwrap();
                let there = read(&w, "queries/t.sql");
                assert_eq!(there, Some(format!("{n}\n")), "{what}");
            }
            if role == Role::Write {
                let mine = sb.origin_show("queries/mine.sql");
                assert_eq!(mine.as_deref(), Some("mine 3\n"), "{what}");
            }
            // A pointer I staged by hand is mine, and still in the way.
            let first = sb.rev(&lib, "main~2");
            let entry = format!("160000,{first},vendor");
            sb.git(&w, &["update-index", "--cacheinfo", &entry]);
            team_moves(4);
            let got = sync(&sb, &w, &sb.options(), role);
            let refused = matches!(got, Err(_) | Ok(SyncOutcome::ReadOnlyBlocked(_)));
            let staged = sb.git(&w, &["ls-files", "-s", "vendor"]);
            let named = format!("{got:?}").contains("vendor");
            assert!(refused && named, "{what}: {got:?}, {staged}");
            assert!(staged.contains(&first), "{what}: {staged}");
        }
    }

    #[test]
    fn a_landing_stopped_in_a_sparse_checkout_is_undone_and_leaves_the_rest_out() {
        // Stopped with the index as it was, and once git had written the new one.
        let real = "\"$real\" \"$@\"; \"$real\" update-ref refs/heads/main main@{1};";
        for half in ["printf 'bb\\n' > queries/b.sql;", "", real] {
            let sb = Sandbox::new();
            let old = [
                ("docs/x.md", "one\n"),
                ("docs/gone.md", "one\n"),
                ("queries/b.sql", "b\n"),
            ];
            let (mate, w) = both_hold(&sb, &old);
            sb.git(&w, &["sparse-checkout", "set", "queries"]);
            write(&mate, "docs/x.md", "two\n");
            write(&mate, "docs/new.md", "two\n");
            write(&mate, "queries/b.sql", "bb\n");
            fs::remove_file(mate.join("docs/gone.md")).unwrap();
            push_all(&sb, &mate);
            write(&w, "queries/mine.sql", "mine\n");
            let act = format!("{half} exit 1");
            sync(&sb, &w, &landing(&sb, &act), Role::Write).unwrap_err();
            at_rest(&sb, &w);
            let look = || (read(&w, "queries/b.sql"), w.join("docs").exists());
            assert_eq!(look(), (Some("b\n".to_owned()), false), "{half}");
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{half}");
            assert_eq!(synced(&sb, &w), SyncOutcome::Synced, "{half}");
            assert_eq!(look(), (Some("bb\n".to_owned()), false), "{half}");
            assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{half}");
            let mine = sb.origin_show("queries/mine.sql");
            assert_eq!(mine.as_deref(), Some("mine\n"), "{half}");
            let docs = sb.origin_show("docs/x.md");
            assert_eq!(docs.as_deref(), Some("two\n"), "{half}");
        }
    }

    #[test]
    fn what_i_save_while_a_landing_is_undone_is_kept() {
        let sb = Sandbox::new();
        let names = ["b", "cut", "new"].map(|n| format!("queries/{n}.sql"));
        let old = [
            ("queries/b.sql", "base b\n"),
            ("queries/cut.sql", "base cut\n"),
            ("queries/half.sql", "base half\n"),
        ];
        let (mate, w) = both_hold(&sb, &old);
        for name in ["b", "cut", "half", "new"] {
            write(
                &mate,
                &format!("queries/{name}.sql"),
                &format!("theirs {name}\n"),
            );
        }
        push_all(&sb, &mate);
        // Every file is judged by the time the index is reset.
        let body = format!(
            "begun='{}/begun'\ncase \" $* \" in\n{LAND}) : > \"$begun\"; cd queries; \
             echo 'theirs b' > b.sql; echo 'theirs new' > new.sql; printf thei > cut.sql; \
             printf thei > half.sql; exit 1;;\n\
             *' reset -q HEAD '*) [ -e \"$begun\" ] && for f in b cut new; do echo TYPED > \
             queries/$f.sql; done;; esac\nexec \"$real\" \"$@\"",
            sb.path().display()
        );
        let (paths, _) = put_back(sync(&sb, &w, &sb.wrapped(&body), Role::Write));
        assert_eq!(paths, ["queries/half.sql"], "only that was replaced");
        for rel in &names {
            assert_eq!(read(&w, rel).as_deref(), Some("TYPED\n"), "{rel}");
        }
        let half = read(&w, "queries/half.sql");
        assert_eq!(half.as_deref(), Some("base half\n"));
        at_rest(&sb, &w);
        assert_eq!(conflicts(&synced(&sb, &w)), names);
        for rel in &names {
            let copy = saved_text(&sb, &w, rel);
            assert_eq!(copy, "TYPED\n", "{rel}");
        }
    }

    #[test]
    fn two_worktrees_of_one_repository_keep_their_own_landing() {
        let sb = Sandbox::new();
        let (mate, w) = both_hold(&sb, &[("queries/b.sql", "base\n")]);
        let origin = sb.path().join("origin.git");
        sb.git(&origin, &["branch", "other", "main"]);
        sb.git(&w, &["fetch", "-q", "origin"]);
        let add = [
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            "../w2",
            "origin/other",
        ];
        sb.git(&w, &add);
        write(&mate, "queries/b.sql", "theirs\n");
        push_all(&sb, &mate);
        let stopped = dies(&sb, "rm queries/b.sql");
        sync(&sb, &w, &stopped, Role::Write).unwrap_err();
        let paths = StatePaths::in_dir(&sb.path().join("state"));
        let url = crate::support::PUBLIC_URL;
        let other = dbento_core::Binding::new(sb.path().join("w2"), url, "other");
        let other = other.account(url, "ada");
        let got = sync_once(&other, "plk_testtoken123", &paths, &sb.options());
        assert_eq!(got.unwrap(), SyncOutcome::Synced);
        assert_eq!(synced(&sb, &w), SyncOutcome::Synced);
        assert_eq!(read(&w, "queries/b.sql").as_deref(), Some("theirs\n"));
        let there = sb.origin_show("queries/b.sql");
        assert_eq!(there.as_deref(), Some("theirs\n"), "nobody deleted it");
        at_rest(&sb, &w);
    }

    #[test]
    fn merge_options_of_the_branch_do_not_stop_a_landing() {
        for options in [
            "--squash",
            "--no-commit",
            "--no-ff",
            "--strategy=ours",
            "--bogus",
        ] {
            let sb = Sandbox::new();
            let (mate, w) = both_hold(&sb, &[]);
            sb.git(&w, &["config", "branch.main.mergeOptions", options]);
            write(&mate, "queries/t.sql", "team\n");
            push_all(&sb, &mate);
            write(&w, "queries/mine.sql", "mine\n");
            let got = sync(&sb, &w, &sb.options(), Role::Write);
            assert!(matches!(got, Ok(SyncOutcome::Synced)), "{options}: {got:?}");
            assert_eq!(read(&w, "queries/t.sql").as_deref(), Some("team\n"));
            at_rest(&sb, &w);
        }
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
            assert!(matches!(got, SyncError::LinkedFile { .. }), "{at}: {got:?}");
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
