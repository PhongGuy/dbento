//! Open conflicts and the last failure stay in view beside whatever else the sync is doing.
#![cfg(unix)]

use crate::live::{Live, asked, eventually, live, unconfirmed};
use crate::potluck::fresh_token;
use crate::stub::Reply;
use crate::support::{open_conflicts, read, write};
use dbento_core::{
    BindingRecord, Resolution, ServerUrl, Settle, SyncOutcome, SyncState, SyncStatus, TeamAccount,
    TeamDeletes, TeamFile, TeamSync, TokenStore, repo_lock, team_resolve, team_sync,
};
use std::time::{Duration, SystemTime};

const A: &str = "queries/a.sql";

fn account(l: &Live) -> TeamAccount {
    TeamAccount::new(ServerUrl::parse(l.stub.uri()).unwrap(), "ada")
}

fn record(l: &Live) -> BindingRecord {
    let data = TeamFile::new(&l.paths.team).load().unwrap();
    data.binding_for(&l.ws).unwrap().1
}

fn synced(l: &Live) {
    l.seen.wait(0, |s| s.state == SyncState::Synced);
}

/// Both sides change `queries/a.sql`, and the next sync finds it.
fn clash(l: &Live, sync: &TeamSync, mine: &str, theirs: &str) {
    let from = l.seen.mark();
    let before = l.seen.last().conflicts.len();
    l.sb.git(&l.mate, &["pull", "-q", "--rebase"]);
    l.sb.teammate(&l.mate, A, Some(theirs));
    write(&l.ws, A, mine);
    sync.flush();
    l.seen.wait(from, |s| s.conflicts.len() == before + 1);
}

/// The server refuses every push from now on.
fn refuse(l: &Live) -> std::path::PathBuf {
    let hook = l.bare.join("hooks/pre-receive");
    l.sb.script(&hook, "cat >/dev/null\necho 'potluck-reject secret_value refs/heads/main dbento.toml password' >&2\nexit 1");
    hook
}

/// Puts the sync through each state it can be in for a while, and hands `check` every status.
fn through_every_state(l: &Live, sync: &TeamSync, check: &dyn Fn(&str, &SyncStatus)) {
    let look = |what: &str, from: usize, there: &dyn Fn(&SyncState) -> bool| {
        l.seen.wait(from, |s| there(&s.state));
        for status in l.seen.since(from) {
            check(what, &status);
        }
    };

    let held = repo_lock(&l.ws, &l.sb.options()).unwrap();
    let from = l.seen.mark();
    sync.retry();
    look("busy", from, &|s| *s == SyncState::Busy);
    drop(held);

    let away = l.sb.path().join("off.git");
    std::fs::rename(&l.bare, &away).unwrap();
    let me = ("GET", "/api/v1/me");
    l.stub.reply(me.0, me.1, Reply::HangUp);
    let from = l.seen.mark();
    sync.retry();
    look("offline", from, &|s| *s == SyncState::Offline);
    std::fs::rename(&away, &l.bare).unwrap();
    l.stub
        .reply(me.0, me.1, Reply::Json(200, crate::live::me_json()));

    l.tokens.delete(&account(l)).unwrap();
    let from = l.seen.mark();
    sync.retry();
    look("signed out", from, &|s| *s == SyncState::SignedOut);
    l.tokens.set(&account(l), &fresh_token()).unwrap();

    let toml = l.ws.join("dbento.toml");
    let text = std::fs::read(&toml).unwrap();
    std::fs::remove_file(&toml).unwrap();
    let from = l.seen.mark();
    sync.retry();
    look("a question", from, &|s| {
        matches!(s, SyncState::Unconfirmed(_))
    });
    std::fs::write(&toml, text).unwrap();
}

fn short_waits(l: &Live) -> TeamSync {
    let git = l.sb.options().lock_wait(Duration::from_millis(200));
    l.start(l.config().git(git))
}

#[test]
fn a_conflict_stays_in_view_whatever_the_sync_does_and_after_a_restart() {
    let l = live("write");
    let sync = short_waits(&l);
    synced(&l);
    clash(&l, &sync, "mine\n", "theirs\n");
    let open = l.seen.last().conflicts;
    assert_eq!(open[0].path, A);
    let copy = open[0].copy.as_deref().unwrap();
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "mine\n");
    through_every_state(&l, &sync, &|what, status| {
        assert_eq!(status.conflicts, open, "{what}: {status:?}");
    });
    drop(sync);
    let from = l.seen.mark();
    let sync = short_waits(&l);
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    for status in l.seen.since(from) {
        assert_eq!(status.conflicts, open, "restarted: {status:?}");
    }
    let from = l.seen.mark();
    sync.settle(A, Settle::new(Resolution::TakeTheirs));
    l.seen.wait(from, |s| s.conflicts.is_empty());
}

#[test]
fn a_failure_stays_in_view_until_a_sync_ends_well_and_survives_a_restart() {
    let l = live("write");
    let sync = short_waits(&l);
    synced(&l);
    let hook = refuse(&l);
    let before = SystemTime::now();
    let from = l.seen.mark();
    write(&l.ws, A, "select 2;\n");
    sync.flush();
    let failed = l.seen.wait(from, |s| s.failed.is_some()).failed.unwrap();
    assert!(failed.text.contains("dbento.toml"), "{failed:?}");
    assert!(failed.text.starts_with("the server refused the push"));
    let rule = &failed.refusal.as_ref().unwrap().findings[0].rule;
    assert_eq!(rule, "password");
    assert!(failed.at + Duration::from_secs(1) >= before, "{failed:?}");
    through_every_state(&l, &sync, &|what, status| {
        let kept = status.failed.as_ref().map(|f| &f.text);
        assert_eq!(kept, Some(&failed.text), "{what}: {status:?}");
    });
    drop(sync);
    let stored = record(&l).failed.unwrap();
    assert_eq!(stored.text, failed.text);

    std::fs::remove_file(hook).unwrap();
    let from = l.seen.mark();
    let _sync = short_waits(&l);
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && s.failed.is_none());
    let since = l.seen.since(from);
    let first = since[0].failed.as_ref().unwrap();
    assert_eq!(first.text, failed.text);
    let at = first.at.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(at.as_secs(), stored.at);
    // Until the new cycle ends well, every status has it.
    let gone = since.iter().position(|s| s.failed.is_none()).unwrap();
    assert_eq!(since[gone].state, SyncState::Synced, "{since:?}");
    assert_eq!(record(&l).failed, None);
}

#[test]
fn a_failure_is_tried_again_by_a_poll_that_reaches_the_server() {
    let l = live("write");
    let often = Duration::from_millis(300);
    let sync = l.start(l.config().poll_every(often).silence(often));
    synced(&l);
    let away = l.sb.path().join("off.git");
    std::fs::rename(&l.bare, &away).unwrap();
    let from = l.seen.mark();
    sync.retry();
    l.seen.wait(from, |s| s.failed.is_some());
    let from = l.seen.mark();
    std::fs::rename(&away, &l.bare).unwrap();
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && s.failed.is_none());
}

/// A sync that polls often, but never while the server's stream, which is open, is alive.
fn on_a_live_stream(l: &Live) -> TeamSync {
    let often = Duration::from_millis(300);
    let git = l.sb.options().lock_wait(Duration::from_millis(200));
    let sync = l.start(
        l.config()
            .git(git)
            .poll_every(often)
            .silence(Duration::from_secs(600)),
    );
    synced(l);
    l.role_checked();
    std::thread::sleep(2 * often);
    sync
}

#[test]
fn a_conflict_settled_elsewhere_leaves_the_list_while_the_stream_is_alive() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    clash(&l, &sync, "mine\n", "theirs\n");
    l.seen.wait(0, |s| {
        s.state == SyncState::Synced && !s.conflicts.is_empty()
    });
    let from = l.seen.mark();
    let how = Settle::new(Resolution::TakeTheirs);
    team_resolve(l.tokens.as_ref(), &l.paths, &l.ws, A, &how, &l.sb.options()).unwrap();
    l.seen.wait(from, |s| s.conflicts.is_empty());
}

#[test]
fn a_failure_whose_cause_is_gone_ends_while_the_stream_is_alive() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    l.sb.git(&l.ws, &["switch", "-q", "-c", "other"]);
    let from = l.seen.mark();
    sync.flush();
    let failed = l.seen.wait(from, |s| s.failed.is_some()).failed.unwrap();
    std::thread::sleep(Duration::from_secs(1));
    // The retries show the same failure all along.
    let since = l.seen.since(from);
    let first = since.iter().position(|s| s.failed.is_some()).unwrap();
    for status in &since[first..] {
        let text = status.failed.as_ref().map(|f| &f.text);
        assert_eq!(text, Some(&failed.text), "{status:?}");
    }
    l.sb.git(&l.ws, &["switch", "-q", "main"]);
    l.seen.wait(from + first, |s| {
        s.state == SyncState::Synced && s.failed.is_none()
    });
}

#[test]
fn a_busy_sync_goes_on_once_the_lock_is_free_while_the_stream_is_alive() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    let held = repo_lock(&l.ws, &l.sb.options()).unwrap();
    write(&l.ws, A, "select 2;\n");
    let from = l.seen.mark();
    sync.flush();
    l.seen.wait(from, |s| s.state == SyncState::Busy);
    let busy = l.seen.mark();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(l.seen.since(busy), [], "the retries that fail show nothing");
    drop(held);
    l.seen.wait(busy, |s| s.state == SyncState::Synced);
    assert_eq!(l.origin_show(A).as_deref(), Some("select 2;\n"));
}

#[test]
fn a_question_goes_once_the_files_are_back_while_the_stream_is_alive() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    asked(&l, &sync);
    let (from, head) = (l.seen.mark(), l.sb.rev(&l.ws, "HEAD"));
    let polls = l.stub.hits("GET", "/api/v1/workspaces");
    std::thread::sleep(Duration::from_secs(1));
    // Somebody else at work in the folder does not take it out of view either.
    let held = repo_lock(&l.ws, &l.sb.options()).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    drop(held);
    assert_eq!(l.seen.since(from), [], "a look shows nothing new");
    assert_eq!(l.sb.rev(&l.ws, "HEAD"), head);
    assert_eq!(l.stub.hits("GET", "/api/v1/workspaces"), polls);
    assert!(l.origin_show(A).is_some());

    // The folder watcher tells nothing here.
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    let next = l.seen.wait(from, |s| !unconfirmed(s));
    assert_eq!(next.state, SyncState::Synced);
    assert!(l.origin_show(A).is_some());
    assert!(l.origin_show("queries/b.sql").is_some());
}

const B: &str = "queries/b.sql";

/// Some of the files an open question names are back, one of them without its text, which no
/// folder watcher told. Nothing but an answer may go on from here.
fn half_back(l: &Live, sync: &TeamSync) -> TeamDeletes {
    let asked = asked(l, sync);
    let (from, head) = (l.seen.mark(), l.sb.rev(&l.ws, "HEAD"));
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", A]);
    std::thread::sleep(Duration::from_secs(1));
    write(&l.ws, B, "");
    std::thread::sleep(Duration::from_secs(1));
    std::fs::remove_file(l.ws.join(B)).unwrap();
    assert_eq!(l.seen.since(from), [], "the question stays");
    assert_eq!(l.sb.rev(&l.ws, "HEAD"), head, "nothing is saved");
    let theirs = l.origin_show(B);
    assert_eq!(theirs.as_deref(), Some("select 2;\n"), "nothing is sent");
    asked
}

#[test]
fn a_question_stays_until_all_its_files_are_back_and_can_be_answered_meanwhile() {
    let often = Duration::from_millis(300);
    // With the stream alive only looks run, and with one that is silent polls.
    for alive in [true, false] {
        for delete in [true, false] {
            let l = live("write");
            let sync = if alive {
                on_a_live_stream(&l)
            } else {
                l.start(l.config().poll_every(often).silence(often))
            };
            let asked = half_back(&l, &sync);
            let from = l.seen.mark();
            if delete {
                sync.delete_for_everyone(asked);
            } else {
                sync.bring_back();
            }
            l.seen.wait(from, |s| s.state == SyncState::Synced);
            assert_eq!(l.origin_show(B).is_some(), !delete, "alive: {alive}");
            assert_eq!(l.ws.join(B).exists(), !delete, "alive: {alive}");
            assert!(l.origin_show(A).is_some());
        }
    }
}

#[test]
fn a_question_stops_naming_a_private_file_that_was_moved_away() {
    let often = Duration::from_millis(300);
    let (own, two) = ("queries/private/own.sql", "queries/private/two.sql");
    for rules in [".gitignore", "queries/.gitignore"] {
        for alive in [true, false] {
            let l = live("write");
            l.sb.teammate(&l.mate, rules, Some("private/\n"));
            l.sb.git(&l.ws, &["pull", "-q"]);
            write(&l.ws, own, "my own\n");
            write(&l.ws, two, "two\n");
            let sync = if alive {
                on_a_live_stream(&l)
            } else {
                l.start(l.config().poll_every(often).silence(often))
            };
            l.seen.wait(0, |s| s.state == SyncState::Synced);
            let from = l.seen.mark();
            std::fs::remove_file(l.ws.join(rules)).unwrap();
            sync.changed();
            let names = |s: &SyncStatus, own: &[&str]| matches!(&s.state, SyncState::Unconfirmed(asked) if asked.follows() == own);
            let first = l.seen.wait(from, |s| names(s, &[own, two]));

            // The folder watcher tells nothing here.
            let from = l.seen.mark();
            std::fs::rename(l.ws.join(own), l.sb.path().join("own.sql")).unwrap();
            l.seen.wait(from, |s| names(s, &[two]));
            std::fs::rename(l.ws.join(two), l.sb.path().join("two.sql")).unwrap();
            let last = l.seen.wait(from, |s| names(s, &[]));
            let SyncState::Unconfirmed(asked) = last.state else {
                unreachable!()
            };
            assert_eq!(asked.paths(), [rules]);
            assert!(asked.lost_rules().is_empty());
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(l.seen.count(from, |s| s.state == SyncState::Synced), 0);
            assert!(l.origin_show(rules).is_some(), "nobody said yes");

            // An older yes covers no file that was not named.
            let three = "queries/private/three.sql";
            write(&l.ws, three, "three\n");
            let SyncState::Unconfirmed(old) = first.state else {
                unreachable!()
            };
            let from = l.seen.mark();
            sync.delete_for_everyone(old);
            let next = l.seen.wait(from, |s| names(s, &[three]));
            assert_eq!(l.origin_show(three), None);
            let SyncState::Unconfirmed(now) = next.state else {
                unreachable!()
            };
            sync.delete_for_everyone(now);
            l.seen.wait(from, |s| s.state == SyncState::Synced);
            assert_eq!(l.origin_show(rules), None);
            assert!(l.origin_show(three).is_some());
        }
    }
}

#[test]
fn a_question_that_a_busy_sync_hid_is_back_before_anything_is_deleted() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    let question = asked(&l, &sync);
    let held = repo_lock(&l.ws, &l.sb.options()).unwrap();
    let from = l.seen.mark();
    sync.retry();
    l.seen.wait(from, |s| s.state == SyncState::Busy);
    let from = l.seen.mark();
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", A]);
    drop(held);
    let shown = l.seen.wait(from, |s| s.state != SyncState::Busy);
    assert_eq!(shown.state, SyncState::Unconfirmed(question));
    std::thread::sleep(Duration::from_secs(1));
    assert!(l.origin_show(B).is_some(), "nobody said yes");
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", B]);
    l.seen.wait(from, |s| s.state == SyncState::Synced);
}

#[test]
fn a_question_another_process_answered_goes_while_the_stream_is_alive() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    let question = asked(&l, &sync);
    let from = l.seen.mark();
    let yes = l.sb.options().delete_for_everyone(question);
    let done = team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &yes).unwrap();
    assert_eq!(done.outcome, SyncOutcome::Synced);
    let next = l.seen.wait(from, |s| !unconfirmed(s));
    assert_eq!(next.state, SyncState::Synced);
}

#[test]
fn a_question_that_a_save_got_past_never_returns_when_the_server_was_away() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    asked(&l, &sync);
    let away = l.sb.path().join("off.git");
    std::fs::rename(&l.bare, &away).unwrap();
    let me = ("GET", "/api/v1/me");
    l.stub.reply(me.0, me.1, Reply::HangUp);
    // Both files are there under other names, so nothing is lost.
    let from = l.seen.mark();
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    for (old, new) in [(A, "queries/c.sql"), (B, "queries/d.sql")] {
        std::fs::rename(l.ws.join(old), l.ws.join(new)).unwrap();
    }
    sync.changed();
    l.seen.wait(from, |s| s.state == SyncState::Offline);
    let from = l.seen.mark();
    l.stub
        .reply(me.0, me.1, Reply::Json(200, crate::live::me_json()));
    std::fs::rename(&away, &l.bare).unwrap();
    l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(l.seen.count(from, unconfirmed), 0, "it was answered");
    assert_eq!(l.origin_show(A), None);
    assert!(l.origin_show("queries/d.sql").is_some(), "it is sent");
}

#[test]
fn a_poll_that_finds_the_team_deleted_the_files_too_ends_the_question() {
    let l = live("write");
    let often = Duration::from_millis(300);
    let sync = l.start(l.config().poll_every(often).silence(often));
    asked(&l, &sync);
    let from = l.seen.mark();
    for file in [A, B] {
        l.sb.teammate(&l.mate, file, None);
    }
    let next = l.seen.wait(from, |s| !unconfirmed(s));
    assert_eq!(next.state, SyncState::Synced);
    assert!(!l.ws.join(A).exists(), "it stays deleted");
}

#[test]
fn a_blocked_bring_back_goes_once_the_files_are_back_and_not_before() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    asked(&l, &sync);
    let from = l.seen.mark();
    write(&l.ws, "queries/a.sql/own.db3", "mine\n");
    sync.bring_back();
    let blocked = |s: &SyncStatus| matches!(s.state, SyncState::BackBlocked { .. });
    l.seen.wait(from, blocked);
    let from = l.seen.mark();
    write(&l.ws, B, "select 2;\n");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(l.seen.since(from), []);
    assert!(l.origin_show(A).is_some(), "nobody said yes");
    std::fs::remove_dir_all(l.ws.join(A)).unwrap();
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", A]);
    let next = l.seen.wait(from, |s| !blocked(s));
    assert_eq!(next.state, SyncState::Synced);
}

#[test]
fn a_question_about_a_file_that_was_always_empty_goes_once_it_is_back() {
    let l = live("write");
    l.sb.teammate(&l.mate, "queries/empty.sql", Some(""));
    let sync = on_a_live_stream(&l);
    let from = l.seen.mark();
    std::fs::remove_dir_all(l.ws.join("queries")).unwrap();
    sync.changed();
    l.seen.wait(from, unconfirmed);
    l.sb.git(&l.ws, &["checkout", "-q", "HEAD", "--", "queries"]);
    let next = l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert_eq!(next.failed, None);
    assert!(l.origin_show("queries/empty.sql").is_some(), "kept");
}

#[test]
fn a_save_that_meets_the_lock_while_signed_out_is_committed_once_that_is_free() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    l.tokens.delete(&account(&l)).unwrap();
    let from = l.seen.mark();
    sync.retry();
    l.seen.wait(from, |s| s.state == SyncState::SignedOut);
    let (from, head) = (l.seen.mark(), l.sb.rev(&l.ws, "HEAD"));
    let held = repo_lock(&l.ws, &l.sb.options()).unwrap();
    write(&l.ws, A, "select 3;\n");
    sync.changed();
    std::thread::sleep(Duration::from_secs(1));
    let since = l.seen.since(from);
    assert!(
        since.iter().all(|s| s.state == SyncState::SignedOut),
        "{since:?}"
    );
    assert!(since.last().is_some_and(|s| s.waiting), "{since:?}");
    drop(held);
    assert!(
        eventually(|| l.sb.rev(&l.ws, "HEAD") != head),
        "it is committed"
    );
    l.seen.wait(from, |s| s.state == SyncState::Committing);
    l.seen
        .wait(from, |s| s.state == SyncState::SignedOut && !s.waiting);
}

#[test]
fn a_reader_s_folder_follows_again_by_itself_once_nothing_is_in_the_way() {
    let l = live("read");
    write(&l.ws, A, "mine\n");
    l.sb.teammate(&l.mate, A, Some("theirs\n"));
    let often = Duration::from_millis(300);
    let _sync = l.start(
        l.config()
            .poll_every(often)
            .silence(Duration::from_secs(600)),
    );
    l.seen
        .wait(0, |s| s.state == SyncState::ReadOnly && s.failed.is_some());
    let from = l.seen.mark();
    l.sb.git(&l.ws, &["checkout", "-q", "--", A]);
    l.seen.wait(from, |s| {
        s.state == SyncState::ReadOnly && s.failed.is_none()
    });
    assert_eq!(read(&l.ws, A).as_deref(), Some("theirs\n"));
}

#[test]
fn a_damaged_conflict_is_a_failure_beside_the_others() {
    let l = live("write");
    let sync = on_a_live_stream(&l);
    clash(&l, &sync, "mine\n", "theirs\n");
    let settled = l.seen.wait(0, |s| {
        s.state == SyncState::Synced && !s.conflicts.is_empty()
    });
    let entry = l.ws.join(".git/dbento-conflicts/7");
    let from = l.seen.mark();
    std::fs::create_dir(&entry).unwrap();
    let got = l.seen.wait(from, |s| s.failed.is_some());
    let why = got.failed.unwrap().text;
    assert!(why.contains(entry.to_str().unwrap()), "{why}");
    assert_eq!(got.conflicts, settled.conflicts);

    // The others can be settled, and what is kept is sent.
    sync.settle(A, Settle::new(Resolution::KeepMine));
    assert!(eventually(|| l.origin_show(A).as_deref() == Some("mine\n")));
    assert!(open_conflicts(&l.sb, &l.ws).is_empty());
    let from = l.seen.mark();
    std::fs::remove_dir(&entry).unwrap();
    l.seen
        .wait(from, |s| s.state == SyncState::Synced && s.failed.is_none());
}

#[test]
fn files_put_back_are_not_kept_as_a_failure_once_the_sync_went_on() {
    let l = live("write");
    l.sb.teammate(&l.mate, "queries/q.sql", Some("one;\ntwo;\n"));
    l.sb.git(&l.ws, &["pull", "-q"]);
    l.sb.teammate(&l.mate, "queries/q.sql", Some("zero;\none;\ntwo;\n"));
    let body = "case \" $* \" in *' --no-overwrite-ignore '*) [ -e ../cut ] || \
                { : > ../cut; printf 'one;\\n' > queries/q.sql; exit 1; };; esac\n\
                exec \"$real\" \"$@\"";
    let sync = l.start(l.config().git(l.sb.wrapped(body)));
    l.seen.wait(0, |s| s.failed.is_some());
    let from = l.seen.mark();
    sync.changed();
    let on = l
        .seen
        .wait(from, |s| s.state == SyncState::Synced && !s.waiting);
    assert!(on.failed.is_some(), "the user has not seen it: {on:?}");
    drop(sync);
    let stored = record(&l);
    assert!(stored.last_synced.is_some());
    assert_eq!(stored.failed, None);
}

#[test]
fn a_sync_clears_a_failure_another_process_recorded_meanwhile() {
    let l = live("write");
    l.sb.teammate(&l.mate, A, Some("theirs\n"));
    write(&l.ws, A, "mine\n");
    let team = l.paths.team.to_str().unwrap().to_owned();
    let clean = std::fs::read_to_string(&team).unwrap();
    let mut data: serde_json::Value = serde_json::from_str(&clean).unwrap();
    for binding in data["bindings"].as_object_mut().unwrap().values_mut() {
        binding["failed"] = serde_json::json!({"at": 1, "text": "boom"});
    }
    std::fs::write(format!("{team}.held"), data.to_string()).unwrap();
    // The other process writes while this one is with git.
    let body = format!(
        "[ -e ../cut ] || {{ : > ../cut; cp '{team}.held' '{team}'; }}\nexec \"$real\" \"$@\""
    );
    let git = l.sb.wrapped(&body);
    let done = team_sync(l.tokens.as_ref(), &l.paths, &l.ws, &git).unwrap();
    assert!(matches!(done.outcome, SyncOutcome::Conflicted(_)));
    assert!(l.sb.path().join("cut").exists() || l.ws.join("../cut").exists());
    assert_eq!(record(&l).failed, None);
}

#[test]
fn files_put_back_and_a_new_conflict_are_both_told_until_the_user_has_seen_them() {
    let l = live("write");
    l.sb.teammate(&l.mate, "queries/q.sql", Some("one;\ntwo;\n"));
    l.sb.git(&l.ws, &["pull", "-q"]);
    write(&l.mate, "queries/q.sql", "zero;\none;\ntwo;\n");
    l.sb.teammate(&l.mate, A, Some("theirs\n"));
    write(&l.ws, A, "MINE\n");
    let body = "case \" $* \" in *' --no-overwrite-ignore '*) [ -e ../cut ] || \
                { : > ../cut; printf 'one;\\n' > queries/q.sql; };; esac\n\
                exec \"$real\" \"$@\"";
    let sync = l.start(l.config().git(l.sb.wrapped(body)));
    let told = |s: &SyncStatus| {
        let why = s.failed.as_ref().map(|f| f.text.as_str());
        why.is_some_and(|why| why.starts_with("The last sync was"))
    };
    l.seen.wait(0, told);
    let from = l.seen.mark();
    // As the watcher does over what the undo wrote.
    sync.changed();
    let both = l.seen.wait(from, |s| s.state == SyncState::Synced);
    assert!(told(&both), "{both:?}");
    assert_eq!(both.conflicts.len(), 1, "{both:?}");
    assert!(read(&l.ws, "queries/q.sql").is_some_and(|q| q.starts_with("zero")));
    let from = l.seen.mark();
    sync.retry();
    let seen = l.seen.wait(from, |s| s.failed.is_none());
    assert_eq!(seen.conflicts.len(), 1, "{seen:?}");
    assert!(eventually(|| record(&l).failed.is_none()));
}

#[test]
fn a_reader_who_cannot_follow_is_told_beside_read_only() {
    let l = live("read");
    write(&l.ws, A, "mine\n");
    l.sb.teammate(&l.mate, A, Some("theirs\n"));
    let sync = l.start(l.config());
    let got = l.seen.wait(0, |s| s.state == SyncState::ReadOnly);
    let failed = got.failed.unwrap();
    assert_eq!(Some(&failed.text), got.note.as_ref());
    write(&l.ws, A, "select 1;\n");
    let from = l.seen.mark();
    sync.changed();
    let got = l.seen.wait(from, |s| s.failed.is_none());
    assert_eq!(got.state, SyncState::ReadOnly);
}

#[test]
fn a_choice_that_fails_is_told_on_its_row_until_the_next_one() {
    let l = live("write");
    let sync = l.start(l.config());
    synced(&l);
    clash(&l, &sync, "first\n", "theirs\n");
    clash(&l, &sync, "second\n", "their second\n");
    let open = l.seen.last().conflicts;
    write(&l.ws, A, "newer\n");
    let from = l.seen.mark();
    let older = &open[1].code;
    sync.settle(A, Settle::new(Resolution::KeepMine).copy(older));
    let got = l
        .seen
        .wait(from, |s| s.conflicts.iter().any(|c| c.why.is_some()));
    assert_eq!(got.conflicts[0].why, None, "the other row says nothing");
    let why = got.conflicts[1].why.as_deref().unwrap();
    assert!(why.contains("changed again"), "{why}");
    assert!(got.conflicts[1].changed, "listed anew: {got:?}");
    assert_eq!(got.failed, None, "a choice is no sync");
    assert_eq!(read(&l.ws, A).as_deref(), Some("newer\n"));

    let from = l.seen.mark();
    sync.changed();
    l.seen
        .wait(from, |s| s.conflicts.iter().all(|c| c.why.is_none()));
    let from = l.seen.mark();
    sync.settle(A, Settle::new(Resolution::KeepBoth).copy(older));
    l.seen.wait(from, |s| s.conflicts.len() == 1 && !s.waiting);
    assert!(eventually(|| l
        .origin_show("queries/a_mine.sql")
        .as_deref()
        == Some("first\n")));
}

#[test]
fn a_change_no_sync_has_saved_yet_is_waiting() {
    let l = live("write");
    let sync = l.start(l.config().debounce(Duration::from_millis(400)));
    synced(&l);
    assert!(!l.seen.last().waiting);
    let from = l.seen.mark();
    write(&l.ws, "queries/b.sql", "select 2;\n");
    sync.changed();
    let got = l.seen.wait(from, |s| s.waiting);
    assert_eq!(got.state, SyncState::Synced);
    l.seen
        .wait(from + 1, |s| s.state == SyncState::Synced && !s.waiting);
    assert!(l.origin_show("queries/b.sql").is_some());
}
