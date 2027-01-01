//! A sync goes by the commits it saw once, right after its fetch. Whatever another program does to
//! the refs from then on, it neither undoes the team's work nor drops a commit of mine.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use dbento_core::{GitOptions, Role, StatePaths, SyncError, SyncOutcome, sync_once, unpushed};

use crate::support::{Sandbox, Settled, alone_wrapped, binding, read, write};

fn sync(sb: &Sandbox, w: &Path, opts: &GitOptions) -> Result<SyncOutcome, SyncError> {
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    sync_once(&binding(w), "plk_testtoken123", &paths, opts)
}

fn commit_all(sb: &Sandbox, dir: &Path) {
    sb.git(dir, &["add", "-A"]);
    sb.git(dir, &["commit", "-qm", "by hand"]);
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pull {
    /// Both sides have something of their own.
    Merges,
    /// My saves are what the team already has.
    CancelsOut,
    /// The team has nothing new, and I have two commits.
    UpToDate,
}

/// A clone `w` before the sync, and `mate` with one more commit it has not pushed yet.
fn ready(pull: Pull) -> Sandbox {
    let sb = Sandbox::new();
    sb.origin();
    let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
    if pull != Pull::UpToDate {
        write(&mate, "queries/t.sql", "team\n");
        commit_all(&sb, &mate);
        sb.git(&mate, &["push", "-q", "origin", "main"]);
    }
    match pull {
        Pull::Merges => write(&w, "queries/mine.sql", "mine\n"),
        Pull::CancelsOut => write(&w, "queries/t.sql", "team\n"),
        Pull::UpToDate => {
            write(&w, "queries/one.sql", "one\n");
            commit_all(&sb, &w);
            write(&w, "queries/mine.sql", "mine\n");
        }
    }
    write(&mate, "queries/late.sql", "late\n");
    commit_all(&sb, &mate);
    sb
}

/// The teammate pushes and an editor fetches; or I commit in a terminal.
const FETCH: &str = "(cd \"$P/mate\" && \"$real\" push -q origin main); \"$real\" fetch -q origin";
const COMMIT: &str = "echo hand > queries/hand.sql; \"$real\" add queries/hand.sql; \"$real\" -c \
                      user.name=T -c user.email=t@x commit -qm hand queries/hand.sql";

/// One sync during which `act` runs just before git call number `at` after the fetch, then a sound
/// one unless that settled the same disk before. Returns how many calls there were after the fetch.
fn moved_at((ready, settled): (&Sandbox, &Settled), pull: Pull, at: usize, act: &str) -> usize {
    let sb = ready.copy(&["w", "mate"]);
    let w = sb.path().join("w");
    let body = format!(
        "P='{}'\n\
         case \" $* \" in *' fetch '*) \"$real\" \"$@\"; rc=$?; [ -e \"$P/n\" ] || echo 0 > \
         \"$P/n\"; exit $rc;; esac\n\
         if [ -e \"$P/n\" ]; then read -r n < \"$P/n\"; n=$((n+1)); echo $n > \"$P/n\"\n\
         if [ $n = {at} ]; then echo \"$*\" > \"$P/which\"; (unset GIT_INDEX_FILE; {act}) \
         >&2; fi; fi\n\
         exec \"$real\" \"$@\"",
        sb.path().display()
    );
    let got = sync(&sb, &w, &sb.wrapped(&body));
    let which = read(sb.path(), "which").unwrap_or_default();
    let which = which
        .split("core.hooksPath=/dev/null")
        .last()
        .unwrap_or_default();
    let what = format!("{pull:?}, call {at}: {} got {got:?}", which.trim());
    let (late, hand) = (at > 0 && act == FETCH, at > 0 && act == COMMIT);
    let kept = |after: &str| {
        if late {
            let there = sb.origin_show("queries/late.sql");
            assert_eq!(there.as_deref(), Some("late\n"), "{what}, {after}");
        }
        if hand {
            let there = sb.git(&w, &["show", "main:queries/hand.sql"]);
            assert_eq!(there, "hand\n", "{what}, {after}");
            let here = read(&w, "queries/hand.sql");
            assert_eq!(here.as_deref(), Some("hand\n"), "{what}, {after}");
        }
    };
    kept("at once");
    let calls = read(sb.path(), "n").unwrap_or_default();
    let calls = calls.trim().parse().unwrap_or_default();
    if !settled.is_new(&sb, &w) {
        return calls;
    }
    let next = sync(&sb, &w, &sb.options());
    assert!(matches!(next, Ok(SyncOutcome::Synced)), "{what}, {next:?}");
    kept("after the next sync");
    for (name, there) in [
        ("late", late),
        ("hand", hand),
        ("t", pull != Pull::UpToDate),
        ("mine", pull != Pull::CancelsOut),
        ("one", pull == Pull::UpToDate),
    ] {
        let rel = format!("queries/{name}.sql");
        let text = there.then(|| format!("{}\n", if name == "t" { "team" } else { name }));
        assert_eq!(sb.origin_show(&rel), text, "{what}: {rel}");
        assert_eq!(read(&w, &rel), text, "{what}: {rel} here");
    }
    assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{what}");
    assert_eq!(unpushed(&binding(&w), &sb.options()).unwrap(), 0, "{what}");
    calls
}

fn at_every_call(pull: Pull) {
    let (ready, settled) = (ready(pull), Settled::default());
    let ready = (&ready, &settled);
    let calls = moved_at(ready, pull, 0, ":");
    assert!(calls >= 8, "{calls} calls");
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    let Some(act) = [FETCH, COMMIT].get(n / calls) else {
                        break;
                    };
                    moved_at(ready, pull, n % calls + 1, act);
                }
            });
        }
    });
    println!("{pull:?}: {calls} calls, {} disks", settled.len());
}

#[test]
fn a_ref_moved_during_a_pull_that_merges_loses_nothing() {
    alone_wrapped(|| at_every_call(Pull::Merges));
}

#[test]
fn a_ref_moved_during_a_pull_whose_saves_cancel_out_loses_nothing() {
    alone_wrapped(|| at_every_call(Pull::CancelsOut));
}

#[test]
fn a_ref_moved_while_two_commits_are_sent_loses_nothing() {
    alone_wrapped(|| at_every_call(Pull::UpToDate));
}

#[test]
fn a_conflict_is_still_told_when_a_later_round_of_the_same_sync_ends_it() {
    // The teammate's next commit is fetched while mine are joined, once or over and over.
    let next = "(cd ../mate; echo $$ > queries/more.sql; \"$real\" add -A; \"$real\" -c \
                user.name=T -c user.email=t@x commit -qm more; \"$real\" push -q origin main) >&2; \
                \"$real\" fetch -q origin";
    for once in [true, false] {
        let sb = Sandbox::new();
        sb.origin();
        let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
        sb.teammate(&mate, "queries/a.sql", Some("theirs\n"));
        write(&w, "queries/a.sql", "MINE\n");
        write(&w, "queries/mine.sql", "mine\n");
        let again = if once { "[ -e ../done ] ||" } else { "" };
        let body = format!(
            "case \" $* \" in *' rev-parse '*'{{tree}} '*) {again} {{ : > ../done; {next}; }};; \
             esac\nexec \"$real\" \"$@\""
        );
        let got = sync(&sb, &w, &sb.wrapped(&body)).unwrap();
        let SyncOutcome::Conflicted(files) = &got else {
            panic!("{once}: {got:?}")
        };
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "queries/a.sql");
        let sent = sb.origin_show("queries/mine.sql").is_some();
        assert_eq!(sent, once, "my other save");
        sync(&sb, &w, &sb.options()).unwrap();
        for (rel, text) in [
            ("queries/a.sql", "theirs\n"),
            ("queries/mine.sql", "mine\n"),
        ] {
            assert_eq!(sb.origin_show(rel).as_deref(), Some(text), "{rel}");
        }
        let more = read(&mate, "queries/more.sql");
        assert_eq!(read(&w, "queries/more.sql"), more, "the teammate's");
    }
}

/// A sandbox where a pull merges, and its clone `w`.
fn merging() -> (Sandbox, PathBuf) {
    let sb = ready(Pull::Merges);
    let w = sb.path().join("w");
    (sb, w)
}

#[test]
fn a_fetch_during_a_sync_changes_neither_what_is_joined_nor_what_a_reader_gets() {
    // Right before the landing, where the record of it is made already.
    let body = "case \" $* \" in *' --no-overwrite-ignore '*) cd ../mate; \"$real\" push -q origin main; \
         cd ../w; \"$real\" fetch -q origin;; esac\nexec \"$real\" \"$@\"";
    let (sb, w) = merging();
    fs::remove_file(w.join("queries/mine.sql")).unwrap();
    let seen = sb.rev(&sb.path().join("mate"), "HEAD^");
    let reader = binding(&w).with_role(Role::Read);
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let got = sync_once(&reader, "plk_testtoken123", &paths, &sb.wrapped(body));
    assert_eq!(got.unwrap(), SyncOutcome::ReadOnly);
    assert_eq!(sb.rev(&w, "HEAD"), seen, "the commit that was looked at");

    // A writer finds the newer commit when it sends, and pulls again.
    let (sb, w) = merging();
    let got = sync(&sb, &w, &sb.wrapped(body));
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
    assert_eq!(read(&w, "queries/late.sql").as_deref(), Some("late\n"));
}

#[test]
fn a_commit_that_would_undo_the_team_s_work_is_never_sent() {
    let squash = "*' -p '*' -p '*) ;; *' commit-tree '*' -m Save changes '*)";
    let old_tree = "\"$real\" commit-tree \"$(\"$real\" rev-parse \
                    'refs/heads/main^1^{tree}')\" -p refs/remotes/origin/main -m bad";
    let old_parent = "\"$real\" commit-tree \"$(\"$real\" rev-parse \
                      'refs/heads/main^{tree}')\" -p refs/remotes/origin/main~1 -m bad";
    let old_merge = "printf '%s\\0' \"$(\"$real\" rev-parse 'refs/heads/main^{tree}')\"";
    let deletes = "Sending this would delete queries/t.sql, which you did not delete. Nothing was \
                   sent. Sync again.";
    let undoes = "Sending this would undo the team's changes. Nothing was sent. Sync again.";
    for (at, bad, why) in [
        (squash, old_tree, deletes),
        (squash, old_parent, undoes),
        ("*' merge-tree '*)", old_merge, deletes),
    ] {
        let (sb, w) = merging();
        let team = |sb: &Sandbox| sb.rev(&sb.path().join("origin.git"), "main");
        let before = team(&sb);
        let identity = "export GIT_AUTHOR_NAME=T GIT_AUTHOR_EMAIL=t@x GIT_COMMITTER_NAME=T \
                        GIT_COMMITTER_EMAIL=t@x";
        let body =
            format!("{identity}\ncase \" $* \" in {at} {bad}; exit;; esac\nexec \"$real\" \"$@\"");
        // Twice, since a commit must not pass as mine once it is on the branch.
        for _ in 0..2 {
            let got = sync(&sb, &w, &sb.wrapped(&body)).map_err(|e| e.to_string());
            assert_eq!(got, Err(why.to_owned()), "{bad}");
            assert_eq!(team(&sb), before, "{bad}: nothing is sent");
        }
        assert_eq!(sync(&sb, &w, &sb.options()).unwrap(), SyncOutcome::Synced);
        for (rel, text) in [("queries/t.sql", "team\n"), ("queries/mine.sql", "mine\n")] {
            assert_eq!(sb.origin_show(rel).as_deref(), Some(text), "{bad}: {rel}");
            assert_eq!(read(&w, rel).as_deref(), Some(text), "{bad}: {rel}");
        }
    }
}

#[test]
fn what_i_delete_or_rename_is_still_sent_beside_the_team_s_changes() {
    let sb = Sandbox::new();
    sb.origin();
    let mate = sb.clone_as("mate");
    // Enough of them stay that the three deletes need no yes.
    for name in ["gone", "old", "file", "k1", "k2", "k3", "k4"] {
        write(&mate, &format!("queries/{name}"), &format!("{name}\n"));
    }
    commit_all(&sb, &mate);
    sb.git(&mate, &["push", "-q", "origin", "main"]);
    let w = sb.clone_as("w");
    write(&mate, "queries/t.sql", "team\n");
    commit_all(&sb, &mate);
    sb.git(&mate, &["push", "-q", "origin", "main"]);
    fs::remove_file(w.join("queries/gone")).unwrap();
    fs::rename(w.join("queries/old"), w.join("queries/new")).unwrap();
    fs::remove_file(w.join("queries/file")).unwrap();
    write(&w, "queries/file/x.sql", "x\n");
    // And one deleted by hand in the middle of the sync.
    let body = "case \" $* \" in *' commit-tree '*' -p '*' -p '*) ;; *' commit-tree '*) \
                [ -e ../done ] || { : > ../done; \"$real\" rm -q queries/a.sql; \"$real\" -c \
                user.name=T -c user.email=t@x commit -qm rm; } >&2;; esac\nexec \"$real\" \"$@\"";
    let got = sync(&sb, &w, &sb.wrapped(body));
    assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
    let args = ["--git-dir", "origin.git", "ls-tree", "-r", "--name-only"];
    let there = sb.git(sb.path(), &[&args[..], &["main", "queries"]].concat());
    let kept = "queries/k1\nqueries/k2\nqueries/k3\nqueries/k4\n";
    let want = format!("queries/file/x.sql\n{kept}queries/new\nqueries/t.sql\n");
    assert_eq!(there, want);
}

#[test]
fn a_branch_that_keeps_moving_is_told_with_every_commit_kept() {
    let (sb, w) = merging();
    let body = "case \" $* \" in *' update-ref '*'refs/heads/'*) echo x >> queries/hand.sql; \
                \"$real\" add queries/hand.sql; \"$real\" -c user.name=T -c user.email=t@x commit \
                -qm hand;; esac\nexec \"$real\" \"$@\"";
    let got = sync(&sb, &w, &sb.wrapped(body));
    assert!(matches!(got, Err(SyncError::Moving)), "{got:?}");
    assert_eq!(
        read(&w, "queries/hand.sql").as_deref(),
        Some("x\nx\nx\nx\n")
    );
    assert_eq!(sync(&sb, &w, &sb.options()).unwrap(), SyncOutcome::Synced);
    let hand = sb.origin_show("queries/hand.sql");
    assert_eq!(hand, read(&w, "queries/hand.sql"), "every commit is sent");
}

#[test]
fn a_branch_switched_during_a_sync_gets_neither_the_save_nor_the_pull() {
    for (at, what) in [
        ("*' diff --cached --name-only '*", "the save"),
        ("*' update-ref refs/'*landing' '*", "the pull"),
    ] {
        let (sb, w) = merging();
        sb.git(&w, &["branch", "other"]);
        let other = sb.rev(&w, "other");
        let body = format!(
            "case \" $* \" in {at}) \"$real\" symbolic-ref HEAD refs/heads/other;; esac\n\
             exec \"$real\" \"$@\""
        );
        let got = sync(&sb, &w, &sb.wrapped(&body));
        assert_eq!(sb.rev(&w, "other"), other, "{what}: {got:?}");
        assert!(
            matches!(got, Err(SyncError::WrongBranch { .. })),
            "{what}: {got:?}"
        );
        sb.git(&w, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        assert_eq!(sync(&sb, &w, &sb.options()).unwrap(), SyncOutcome::Synced);
        let mine = sb.origin_show("queries/mine.sql");
        assert_eq!(mine.as_deref(), Some("mine\n"), "{what}");
    }
}

#[test]
fn settings_for_my_own_commits_and_pushes_do_not_stop_a_sync() {
    for (key, value) in [
        ("commit.gpgSign", "true"),
        ("push.gpgSign", "true"),
        ("push.pushOption", "ci.skip"),
    ] {
        let (sb, w) = merging();
        sb.git(&w, &["config", "gpg.program", "false"]);
        sb.git(&w, &["config", key, value]);
        let got = sync(&sb, &w, &sb.options());
        assert!(matches!(got, Ok(SyncOutcome::Synced)), "{key}: {got:?}");
        let mine = sb.origin_show("queries/mine.sql");
        assert_eq!(mine.as_deref(), Some("mine\n"), "{key}");
    }
}

#[test]
fn a_file_the_team_adds_to_a_folder_i_renamed_stays_where_it_is() {
    for value in ["true", "false", "conflict"] {
        let sb = Sandbox::new();
        sb.origin();
        let mate = sb.clone_as("mate");
        for name in ["a", "b", "c"] {
            write(
                &mate,
                &format!("queries/d/{name}.sql"),
                &format!("{name}\n"),
            );
        }
        commit_all(&sb, &mate);
        sb.git(&mate, &["push", "-q", "origin", "main"]);
        let w = sb.clone_as("w");
        sb.git(&w, &["config", "merge.directoryRenames", value]);
        fs::rename(w.join("queries/d"), w.join("queries/e")).unwrap();
        write(&mate, "queries/d/new.sql", "new\n");
        commit_all(&sb, &mate);
        sb.git(&mate, &["push", "-q", "origin", "main"]);
        let got = sync(&sb, &w, &sb.options()).unwrap();
        assert_eq!(got, SyncOutcome::Synced, "{value}");
        let new = sb.origin_show("queries/d/new.sql");
        assert_eq!(new.as_deref(), Some("new\n"), "{value}");
        assert_eq!(sb.origin_show("queries/d/a.sql"), None, "{value}");
        let moved = sb.origin_show("queries/e/a.sql");
        assert_eq!(moved.as_deref(), Some("a\n"), "{value}");
    }
}
