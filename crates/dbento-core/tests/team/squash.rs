//! Joining unsent saves into one while another program works on the same repository.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use dbento_core::{
    GitOptions, StatePaths, SyncError, SyncOutcome, push, squash_unpushed, sync_once, unpushed,
};

use crate::support::{Sandbox, alone_wrapped, binding, read, write};

fn commit_all(sb: &Sandbox, dir: &std::path::Path) {
    sb.git(dir, &["add", "-A"]);
    sb.git(dir, &["commit", "-qm", "by hand"]);
}

/// My clone with two unsent commits, which may cancel out, and a teammate's with a new query that
/// is not pushed yet.
fn two_saves(cancel_out: bool) -> (Sandbox, PathBuf) {
    let sb = Sandbox::new();
    sb.origin();
    let (mate, w) = (sb.clone_as("mate"), sb.clone_as("w"));
    write(&w, "queries/mine.sql", "mine\n");
    commit_all(&sb, &w);
    if cancel_out {
        fs::remove_file(w.join("queries/mine.sql")).unwrap();
    } else {
        write(&w, "queries/more.sql", "more\n");
    }
    commit_all(&sb, &w);
    write(&mate, "queries/late.sql", "late\n");
    commit_all(&sb, &mate);
    (sb, w)
}

/// Options whose git counts its calls in `n` and runs `act` when `when` holds, before the call.
fn acting(sb: &Sandbox, when: &str, act: &str) -> GitOptions {
    let body = format!(
        "P='{}'\nn=0; [ -e \"$P/n\" ] && read -r n < \"$P/n\"; n=$((n+1))\n\
         echo $n > \"$P/n\"\nif {when}; then echo \"$*\" > \"$P/which\"; {act}; fi\n\
         exec \"$real\" \"$@\"",
        sb.path().display()
    );
    sb.wrapped(&body)
}

/// The teammate pushes and another program here fetches.
const FETCH: &str = "(cd \"$P/mate\" && \"$real\" push -q origin main; cd \"$P/w\" && \"$real\" fetch -q origin) >&2";
/// Somebody commits in a terminal.
const COMMIT: &str = "(echo $n >> queries/hand.sql; \"$real\" add queries/hand.sql; \"$real\" -c \
                      user.name=T -c user.email=t@x commit -qm hand queries/hand.sql) >&2";

/// Squashes and pushes as a sync does, with `act` just before git call number `at` of the squash,
/// then syncs, all in a twin of `ready`. Returns how many calls the squash made.
fn squash_with(ready: &Sandbox, cancel_out: bool, act: &str, at: usize) -> usize {
    let sb = ready.twin(&["mate", "w"]);
    let w = sb.path().join("w");
    let b = binding(&w);
    let opts = acting(&sb, &format!("[ $n = {at} ]"), act);
    let squashed = squash_unpushed(&b, &opts);
    let calls = read(sb.path(), "n").unwrap_or_default();
    let calls = calls.trim().parse().unwrap_or_default();
    let which = read(sb.path(), "which").unwrap_or_default();
    let which = which
        .split("core.hooksPath=/dev/null")
        .last()
        .unwrap_or_default();
    let what = format!(
        "cancel out {cancel_out}, call {at}: {} got {squashed:?}",
        which.trim()
    );
    let (late, hand) = (at > 0 && act == FETCH, at > 0 && act == COMMIT);
    let hand_text = hand.then(|| format!("{at}\n"));
    if hand {
        let there = sb.git(&w, &["show", "main:queries/hand.sql"]);
        assert_eq!(Some(there), hand_text, "{what}: still on the branch");
    }
    if squashed.is_ok() {
        push(&b, &sb.options()).unwrap();
    }
    if late {
        let there = sb.origin_show("queries/late.sql");
        assert_eq!(there.as_deref(), Some("late\n"), "{what}: on the server");
    }
    let paths = StatePaths::in_dir(&sb.path().join("state"));
    let next = sync_once(&b, "plk_testtoken123", &paths, &sb.options());
    assert!(matches!(next, Ok(SyncOutcome::Synced)), "{what}: {next:?}");
    let mine = |text: &str| (!cancel_out).then(|| text.to_owned());
    for (rel, text) in [
        ("queries/late.sql", late.then(|| "late\n".to_owned())),
        ("queries/hand.sql", hand_text),
        ("queries/mine.sql", mine("mine\n")),
        ("queries/more.sql", mine("more\n")),
    ] {
        assert_eq!(sb.origin_show(rel), text, "{what}: {rel}");
        assert_eq!(read(&w, rel), text, "{what}: {rel} here");
    }
    assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{what}");
    assert_eq!(unpushed(&b, &sb.options()).unwrap(), 0, "{what}");
    calls
}

/// Runs `squash_with` for every call of the squash and says which of them lost something.
fn at_every_call(act: &str) {
    let mut lost = Vec::new();
    for cancel_out in [false, true] {
        let ready = &two_saves(cancel_out).0;
        let calls = squash_with(ready, cancel_out, act, 0);
        assert!(calls >= 8, "{calls} calls");
        std::thread::scope(|s| {
            let runs: Vec<_> = (1..=calls)
                .map(|at| s.spawn(move || squash_with(ready, cancel_out, act, at)))
                .collect();
            for (at, run) in runs.into_iter().enumerate() {
                if run.join().is_err() {
                    lost.push((cancel_out, at + 1));
                }
            }
        });
    }
    assert!(lost.is_empty(), "lost at (cancel out, call) {lost:?}");
}

#[test]
fn a_fetch_during_the_squash_never_takes_a_teammate_s_query_away() {
    alone_wrapped(|| at_every_call(FETCH));
}

#[test]
fn a_commit_made_during_the_squash_stays_and_is_sent() {
    alone_wrapped(|| at_every_call(COMMIT));
}

/// The first look at a tree is in the middle of the squash.
const MIDWAY: &str = "case \" $* \" in *' rev-parse '*'{tree}'*) [ ! -e \"$P/which\" ];; \
                      *) false;; esac";

#[test]
fn a_sync_goes_round_again_when_a_teammate_s_commit_is_fetched_during_the_squash() {
    for cancel_out in [false, true] {
        let (sb, w) = two_saves(cancel_out);
        let paths = StatePaths::in_dir(&sb.path().join("state"));
        let opts = acting(&sb, MIDWAY, FETCH);
        let got = sync_once(&binding(&w), "plk_testtoken123", &paths, &opts);
        assert!(matches!(got, Ok(SyncOutcome::Synced)), "{got:?}");
        assert_eq!(read(&w, "queries/late.sql").as_deref(), Some("late\n"));
        let mine = sb.origin_show("queries/mine.sql");
        assert_eq!(mine.is_some(), !cancel_out, "my saves went out");
        assert!(sb.origin_show("queries/late.sql").is_some());
    }
}

/// Had the sync gone on from the older tip and then stopped, my saves would stand twice: once
/// with the team and once here, to be sent again after a teammate took them back.
#[test]
fn saves_pushed_by_hand_during_the_squash_are_not_joined_again() {
    for cancel_out in [false, true] {
        let (sb, w) = two_saves(cancel_out);
        let old = sb.rev(&w, "main");
        let push = "\"$real\" push -q origin main >&2";
        let squashed = squash_unpushed(&binding(&w), &acting(&sb, MIDWAY, push));
        assert!(!squashed.unwrap(), "nothing is left to join");
        assert_eq!(sb.rev(&w, "origin/main"), old, "the push went out");
        assert_eq!(sb.rev(&w, "main"), old, "cancel out {cancel_out}");
    }
}

#[test]
fn a_branch_that_keeps_moving_ends_the_squash_with_nothing_changed() {
    let (sb, w) = two_saves(false);
    let moves = "case \" $* \" in *' update-ref '*) true;; *) false;; esac";
    let got = squash_unpushed(&binding(&w), &acting(&sb, moves, COMMIT));
    assert!(matches!(got, Err(SyncError::Moving)), "{got:?}");
    let hand = sb.git(&w, &["show", "main:queries/hand.sql"]);
    let tries = hand.lines().count();
    assert!((2..=5).contains(&tries), "{tries} tries");
    let log = sb.git(&w, &["log", "--format=%s", "origin/main..main"]);
    let want = [vec!["hand"; tries], vec!["by hand"; 2]].concat();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        want,
        "every commit is there"
    );
    assert!(squash_unpushed(&binding(&w), &sb.options()).unwrap());
    assert_eq!(sb.git(&w, &["show", "main:queries/hand.sql"]), hand);
}

#[test]
fn a_move_that_fails_or_stops_leaves_the_branch_at_one_of_the_two_commits() {
    for (what, act) in [
        ("failed before", "exit 1"),
        ("failed after", "\"$real\" \"$@\"; exit 1"),
        ("stopped before", "exec sleep 60"),
        ("stopped after", "\"$real\" \"$@\"; exec sleep 60"),
    ] {
        let (sb, w) = two_saves(false);
        let (old, tree) = (sb.rev(&w, "main"), sb.rev(&w, "main^{tree}"));
        let moves = "case \" $* \" in *' update-ref '*) true;; *) false;; esac";
        let opts = acting(&sb, moves, act).timeout(Duration::from_secs(3));
        squash_unpushed(&binding(&w), &opts).unwrap_err();
        let now = sb.rev(&w, "main");
        if now != old {
            assert_eq!(sb.rev(&w, "main^"), sb.rev(&w, "origin/main"), "{what}");
        }
        assert_eq!(now == old, what.ends_with("before"), "{what}");
        assert_eq!(sb.rev(&w, "main^{tree}"), tree, "{what}");
        assert_eq!(sb.git(&w, &["symbolic-ref", "HEAD"]), "refs/heads/main\n");
        assert_eq!(sb.git(&w, &["status", "--porcelain"]), "", "{what}");
    }
}

#[test]
fn the_squash_leaves_what_is_staged_and_the_old_commits_can_be_found() {
    for cancel_out in [false, true] {
        let (sb, w) = two_saves(cancel_out);
        write(&w, "queries/a.sql", "staged\n");
        sb.git(&w, &["add", "queries/a.sql"]);
        write(&w, "queries/a.sql", "typed since\n");
        let look = || (sb.git(&w, &["ls-files", "-s"]), read(&w, "queries/a.sql"));
        let (before, old) = (look(), sb.rev(&w, "main"));
        assert!(squash_unpushed(&binding(&w), &sb.options()).unwrap());
        assert_eq!(look(), before);
        let status = sb.git(&w, &["status", "--porcelain"]);
        assert_eq!(status, "MM queries/a.sql\n");
        assert_eq!(sb.rev(&w, "main@{1}"), old, "the branch's log");
        assert_eq!(sb.rev(&w, "HEAD@{1}"), old, "HEAD's log");
        assert_eq!(sb.rev(&w, "HEAD"), sb.rev(&w, "main"));
    }
}
