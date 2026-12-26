//! Waiting calls: answers peeked without claiming, filings bound by their time, withdrawal,
//! and the markers a waiting call leaves for the app.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbento_core::{
    ApprovalError, ApprovalRequest, ApprovalStore, ApprovalTarget, Claim, Decision, Verdict,
    Withdraw, Workspace, Writes,
};
use serde_json::{Value, json};

const W: &str = "/w";

fn lite() -> ApprovalTarget {
    let text = "dbento = 1\n[connections.lite]\nengine = \"postgres\"\nhost = \"db\"\nuser = \"app\"\ndatabase = \"a.db\"\n";
    let ws =
        Workspace::from_text(PathBuf::from(W), &Path::new(W).join("dbento.toml"), text).unwrap();
    ApprovalTarget::of(&ws.declared("lite").unwrap().clone())
}

/// The call `INSERT INTO t VALUES (n)` on `lite`, filed now.
fn call(n: u32) -> ApprovalRequest {
    ApprovalRequest::new(
        Path::new(W),
        "lite",
        lite(),
        &format!("INSERT INTO t VALUES ({n})"),
        Writes::Yes,
        vec![],
    )
}

fn store() -> (tempfile::TempDir, ApprovalStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = ApprovalStore::open(&dir.path().join("approvals")).unwrap();
    (dir, store)
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn inbox(store: &ApprovalStore, id: &str) -> PathBuf {
    store.dir().join("inbox").join(format!("{id}.json"))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn answered_is_false_until_an_answer_and_refuses_an_invalid_id() {
    let (_d, store) = store();
    let r = call(1);
    assert!(!store.answered(r.id()).unwrap());
    store.request(&r).unwrap();
    assert!(
        !store.answered(r.id()).unwrap(),
        "a filed request is not an answer"
    );
    assert!(matches!(
        store.answered("../x"),
        Err(ApprovalError::InvalidId { .. })
    ));
}

#[test]
fn answered_sees_a_live_grant_or_denial_without_taking_it() {
    let (_d, store) = store();
    let r = call(1);
    store.request(&r).unwrap();
    store.decide(r.id(), Decision::Approve).unwrap();
    assert!(store.answered(r.id()).unwrap());
    assert!(
        store.answered(r.id()).unwrap(),
        "peeking twice takes nothing"
    );
    assert_eq!(store.claim(r.id()).unwrap(), Claim::Granted);
    assert!(!store.answered(r.id()).unwrap(), "a claimed grant is gone");
    let d = call(2);
    store.request(&d).unwrap();
    store
        .decide_with_reason(d.id(), Decision::Deny, Some("no"))
        .unwrap();
    assert!(store.answered(d.id()).unwrap());
    assert_eq!(
        store.claim_with_reason(d.id()).unwrap(),
        (Claim::Denied, Some("no".to_owned()))
    );
}

#[test]
fn an_expired_grant_is_not_an_answer_and_stays_on_disk() {
    let (_d, store) = store();
    let r = call(1);
    let grant = store.dir().join("grants").join(format!("{}.json", r.id()));
    let old = SystemTime::now() - Duration::from_secs(3601);
    std::fs::write(
        &grant,
        json!({"v": 2, "id": r.id(), "at_ms": ms(old)}).to_string(),
    )
    .unwrap();
    assert!(!store.answered(r.id()).unwrap());
    assert!(grant.exists(), "answered never deletes");
}

#[test]
fn a_waiting_request_carries_the_flag_outside_its_id() {
    let (_d, store) = store();
    let plain = call(1);
    let waiting = plain.clone().waiting();
    assert_eq!(plain.id(), waiting.id());
    assert!(waiting.waits() && !plain.waits());
    store.request(&waiting).unwrap();
    assert_eq!(read_json(&inbox(&store, waiting.id()))["waits"], true);
    assert!(store.pending()[0].waits());
    let other = call(2);
    store.request(&other).unwrap();
    assert!(
        read_json(&inbox(&store, other.id())).get("waits").is_none(),
        "absent when false"
    );
}

#[test]
fn file_request_returns_the_time_of_the_live_filing() {
    let (_d, store) = store();
    let first = call(1).with_time(SystemTime::now() - Duration::from_secs(10));
    assert_eq!(ms(store.file_request(&first).unwrap()), ms(first.time()));
    let kept = store.file_request(&call(1)).unwrap();
    assert_eq!(
        ms(kept),
        ms(first.time()),
        "a live filing is kept and its time returned"
    );
    let stale = call(2).with_time(SystemTime::now() - Duration::from_secs(25 * 3600));
    store.file_request(&stale).unwrap();
    let fresh = call(2);
    assert_eq!(
        ms(store.file_request(&fresh).unwrap()),
        ms(fresh.time()),
        "an expired one is replaced"
    );
}

#[test]
fn filed_at_reads_the_live_filing() {
    let (_d, store) = store();
    let r = call(1);
    assert_eq!(store.filed_at(r.id()), None);
    let at = store.file_request(&r).unwrap();
    assert_eq!(store.filed_at(r.id()).map(ms), Some(ms(at)));
    assert_eq!(store.filed_at("nope"), None);
}

#[test]
fn withdraw_closes_the_filing_it_names_with_a_withdrawn_verdict() {
    let (_d, store) = store();
    let r = call(1).waiting();
    let at = store.file_request(&r).unwrap();
    assert_eq!(store.withdraw(r.id(), at).unwrap(), Withdraw::Withdrawn);
    assert!(!inbox(&store, r.id()).exists());
    assert_eq!(store.verdict(&r), Verdict::Withdrawn);
    assert!(store.pending().is_empty());
    assert_eq!(
        store.withdraw(r.id(), at).unwrap(),
        Withdraw::Lost,
        "nothing left to take"
    );
    assert_eq!(store.claim(r.id()).unwrap(), Claim::None);
}

#[test]
fn withdraw_puts_back_a_newer_filing() {
    let (_d, store) = store();
    let older = SystemTime::now() - Duration::from_secs(30);
    let newer = call(1).waiting();
    let at = store.file_request(&newer).unwrap();
    assert_eq!(store.withdraw(newer.id(), older).unwrap(), Withdraw::Gone);
    assert_eq!(read_json(&inbox(&store, newer.id()))["at_ms"], ms(at));
    assert_eq!(store.verdict(&newer), Verdict::Unknown);
    let names: Vec<_> = std::fs::read_dir(store.dir().join("inbox"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(names.len(), 1, "no taken copy is left behind: {names:?}");
}

#[test]
fn withdraw_never_touches_grants_denials_or_used_markers() {
    let (_d, store) = store();
    let (a, b, c) = (call(1), call(2), call(3));
    for r in [&a, &b, &c] {
        store.request(r).unwrap();
    }
    store.decide(a.id(), Decision::Approve).unwrap();
    store.decide(b.id(), Decision::Deny).unwrap();
    store.decide(c.id(), Decision::Approve).unwrap();
    assert_eq!(store.claim(c.id()).unwrap(), Claim::Granted);
    for n in [1, 2, 3] {
        let again = call(n).waiting();
        let at = store.file_request(&again).unwrap();
        assert_eq!(store.withdraw(again.id(), at).unwrap(), Withdraw::Withdrawn);
    }
    for (sub, r) in [("grants", &a), ("denied", &b), ("used", &c)] {
        let kept = store.dir().join(sub).join(format!("{}.json", r.id()));
        assert!(kept.exists(), "{sub} was touched");
    }
}

#[test]
fn withdraw_and_decide_race_and_exactly_one_wins() {
    let (_d, store) = store();
    for round in 0..200u32 {
        let r = call(round).waiting();
        let at = store.file_request(&r).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let (s1, b1, id1) = (store.clone(), Arc::clone(&barrier), r.id().to_owned());
        let decider = std::thread::spawn(move || {
            b1.wait();
            s1.decide(&id1, Decision::Approve)
        });
        let (s2, b2, id2) = (store.clone(), Arc::clone(&barrier), r.id().to_owned());
        let withdrawer = std::thread::spawn(move || {
            b2.wait();
            s2.withdraw(&id2, at)
        });
        let decided = decider.join().unwrap();
        let withdrawn = withdrawer.join().unwrap().unwrap();
        if decided.is_ok() {
            assert_eq!(withdrawn, Withdraw::Lost, "round {round}");
            assert_eq!(store.verdict(&r), Verdict::Approved, "round {round}");
            assert!(store.answered(r.id()).unwrap(), "round {round}");
        } else {
            assert!(
                matches!(decided, Err(ApprovalError::NotPending { .. })),
                "round {round}: {decided:?}"
            );
            assert_eq!(withdrawn, Withdraw::Withdrawn, "round {round}");
            assert_eq!(store.verdict(&r), Verdict::Withdrawn, "round {round}");
            assert!(!store.answered(r.id()).unwrap(), "round {round}");
        }
        assert!(!inbox(&store, r.id()).exists(), "round {round}");
    }
}

#[test]
fn decide_request_refuses_a_filing_newer_than_the_one_shown() {
    let (_d, store) = store();
    let shown = call(1).with_time(SystemTime::now() - Duration::from_secs(20));
    let at = store.file_request(&shown).unwrap();
    assert_eq!(store.withdraw(shown.id(), at).unwrap(), Withdraw::Withdrawn);
    let refiled_at = store.file_request(&call(1).waiting()).unwrap();
    let e = store
        .decide_request(&shown, Decision::Approve, None)
        .unwrap_err();
    assert!(matches!(e, ApprovalError::NotPending { .. }), "{e}");
    assert_eq!(
        read_json(&inbox(&store, shown.id()))["at_ms"],
        ms(refiled_at),
        "the new filing is intact"
    );
    assert!(!store.answered(shown.id()).unwrap());
    let pending = store.pending();
    assert_eq!(pending.len(), 1);
    store
        .decide_request(&pending[0], Decision::Deny, Some("not now"))
        .unwrap();
    assert_eq!(
        store.claim_with_reason(shown.id()).unwrap(),
        (Claim::Denied, Some("not now".to_owned()))
    );
}

use dbento_core::{APPROVAL_WAIT_GRACE, WaitGuard};

fn markers(store: &ApprovalStore) -> Vec<PathBuf> {
    std::fs::read_dir(store.dir().join("waiting"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect()
}

fn hold(store: &ApprovalStore, id: &str, until: SystemTime) -> WaitGuard {
    store.wait_start(id, until).unwrap()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn open_creates_a_private_waiting_folder() {
    let (_d, store) = store();
    assert_eq!(mode(&store.dir().join("waiting")), 0o700);
}

#[test]
fn a_marker_is_a_private_file_removed_when_its_guard_drops() {
    let (_d, store) = store();
    let r = call(1).waiting();
    store.file_request(&r).unwrap();
    let until = SystemTime::now() + Duration::from_secs(30);
    let guard = hold(&store, r.id(), until);
    let files = markers(&store);
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_str().unwrap().to_owned();
    let nonce = name
        .strip_prefix(&format!("{}.", r.id()))
        .and_then(|n| n.strip_suffix(".json"))
        .unwrap_or_else(|| panic!("{name}"));
    assert!(
        nonce.len() == 16
            && nonce
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{name}"
    );
    assert_eq!(
        read_json(&files[0]),
        json!({"v": 2, "id": r.id(), "until_ms": ms(until)})
    );
    #[cfg(unix)]
    assert_eq!(mode(&files[0]), 0o600);
    assert_eq!(store.live_waiters(r.id()), 1);
    drop(guard);
    assert!(markers(&store).is_empty());
    assert_eq!(store.live_waiters(r.id()), 0);
}

#[test]
fn two_guards_write_two_files_and_release_removes_only_its_own() {
    let (_d, store) = store();
    let r = call(1).waiting();
    store.file_request(&r).unwrap();
    let now = SystemTime::now();
    let a = hold(&store, r.id(), now + Duration::from_secs(10));
    let b = hold(&store, r.id(), now + Duration::from_secs(20));
    assert_eq!(markers(&store).len(), 2);
    assert_eq!(store.live_waiters(r.id()), 2);
    a.release();
    assert_eq!(markers(&store).len(), 1);
    assert_eq!(
        store.waiting_until(r.id()).map(ms),
        Some(ms(now + Duration::from_secs(20)))
    );
    drop(b);
    assert!(markers(&store).is_empty());
}

#[test]
fn waiting_until_is_the_latest_live_marker_of_a_pending_request() {
    let (_d, store) = store();
    let now = SystemTime::now();
    let r = call(1).waiting();
    let _early = hold(&store, r.id(), now + Duration::from_secs(10));
    let _late = hold(&store, r.id(), now + Duration::from_secs(40));
    assert_eq!(store.waiting_until(r.id()), None, "no request filed yet");
    store.file_request(&r).unwrap();
    let late = Some(ms(now + Duration::from_secs(40)));
    assert_eq!(store.waiting_until_at(r.id(), now).map(ms), late);
    assert_eq!(
        store
            .waiting_until_at(r.id(), now + Duration::from_secs(20))
            .map(ms),
        late
    );
    assert_eq!(
        store.live_waiters_at(r.id(), now + Duration::from_secs(20)),
        1
    );
    assert_eq!(
        store.waiting_until_at(r.id(), now + Duration::from_secs(41)),
        None,
        "all passed"
    );
}

#[test]
fn a_far_marker_is_clamped_to_the_longest_wait_plus_skew() {
    let (_d, store) = store();
    let now = SystemTime::now();
    let r = call(1).waiting();
    store.file_request(&r).unwrap();
    let _far = hold(&store, r.id(), now + Duration::from_secs(86_400));
    let shown = store.waiting_until_at(r.id(), now).unwrap();
    assert_eq!(ms(shown), ms(now + Duration::from_secs(605)));
}

#[test]
fn a_marker_naming_another_id_or_malformed_is_ignored_and_pruned() {
    let (_d, store) = store();
    let now = SystemTime::now();
    let r = call(1).waiting();
    store.file_request(&r).unwrap();
    let waiting = store.dir().join("waiting");
    let other = call(2);
    let until = ms(now + Duration::from_secs(30));
    std::fs::write(
        waiting.join(format!("{}.0123456789abcdef.json", r.id())),
        json!({"v": 2, "id": other.id(), "until_ms": until}).to_string(),
    )
    .unwrap();
    std::fs::write(
        waiting.join(format!("{}.fedcba9876543210.json", r.id())),
        "not json",
    )
    .unwrap();
    assert_eq!(store.waiting_until_at(r.id(), now), None);
    assert_eq!(store.live_waiters_at(r.id(), now), 0);
    store.pending_at(now);
    assert!(markers(&store).is_empty(), "{:?}", markers(&store));
}

#[test]
fn pending_prunes_passed_and_stale_markers_and_keeps_live_ones() {
    let (_d, store) = store();
    let now = SystemTime::now();
    let r = call(1).waiting();
    store.file_request(&r).unwrap();
    let passed = hold(&store, r.id(), now + Duration::from_secs(1));
    let live = hold(&store, r.id(), now + Duration::from_secs(60));
    let stale = hold(&store, r.id(), now + Duration::from_secs(36_000));
    let stale_path = markers(&store)
        .into_iter()
        .find(|p| read_json(p)["until_ms"] == ms(now + Duration::from_secs(36_000)))
        .unwrap();
    let file = std::fs::File::options()
        .write(true)
        .open(&stale_path)
        .unwrap();
    file.set_modified(now - Duration::from_secs(2 * 3600))
        .unwrap();
    store.pending_at(now + Duration::from_secs(2));
    assert_eq!(markers(&store).len(), 1, "{:?}", markers(&store));
    assert_eq!(
        store.live_waiters_at(r.id(), now + Duration::from_secs(2)),
        1
    );
    drop((passed, stale));
    assert_eq!(markers(&store).len(), 1, "dropping a pruned guard is quiet");
    drop(live);
    assert!(markers(&store).is_empty());
}

#[test]
fn a_waiting_request_with_no_live_marker_expires_after_the_grace() {
    let (_d, store) = store();
    let now = SystemTime::now();
    let waiting = call(1).waiting().with_time(now);
    let plain = call(2).with_time(now);
    store.file_request(&waiting).unwrap();
    store.file_request(&plain).unwrap();
    assert_eq!(
        store.pending_at(now + Duration::from_secs(4)).len(),
        2,
        "within the grace"
    );
    let guard = hold(&store, waiting.id(), now + Duration::from_secs(10));
    assert_eq!(
        store.pending_at(now + Duration::from_secs(9)).len(),
        2,
        "a live marker keeps it"
    );
    let later = now + Duration::from_secs(10) + APPROVAL_WAIT_GRACE + Duration::from_secs(1);
    let left = store.pending_at(later);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id(), plain.id());
    assert!(!inbox(&store, waiting.id()).exists());
    assert_eq!(store.verdict(&waiting), Verdict::Withdrawn);
    assert_eq!(
        store.pending_at(now + Duration::from_secs(23 * 3600)).len(),
        1,
        "24 h TTL"
    );
    drop(guard);
}
