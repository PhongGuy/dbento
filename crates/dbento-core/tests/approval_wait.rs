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
    let text = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"a.db\"\n";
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
