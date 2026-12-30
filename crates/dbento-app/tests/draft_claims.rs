//! Claims on drafts between processes, here two owners over one folder: a lock is held by the
//! open file, so a second owner in this process is kept out as another process would be.
use dbento_app::drafts::claim::{Claim, DraftOwner, MAX_CLAIMS};
use dbento_app::drafts::{Draft, DraftSlot, Drafts, Dropped, Moved, Why};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

struct Two {
    _dir: tempfile::TempDir,
    folder: PathBuf,
    a: Drafts,
    b: Drafts,
}
fn two() -> Two {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("drafts");
    let owned = || Drafts::with_owner(folder.clone(), Arc::new(DraftOwner::default()));
    let (a, b) = (owned(), owned());
    Two {
        _dir: dir,
        folder,
        a,
        b,
    }
}
impl Two {
    fn lock(&self, id: &str) -> PathBuf {
        self.folder.join(format!("{id}.lock"))
    }
}
fn draft(id: &str, sql: &str) -> Draft {
    Draft::new(id, Path::new("/ws"), "lite", None, sql)
}
fn is_busy(d: &Drafts, id: &str) -> bool {
    matches!(d.claim(id), Claim::Busy)
}
fn is_free(d: &Drafts, id: &str) -> bool {
    matches!(d.claim(id), Claim::Held(_))
}

#[test]
fn a_held_draft_is_busy_to_others_and_free_after_the_release() {
    let t = two();
    let held = t.a.claim("d0");
    assert!(matches!(held, Claim::Held(_)));
    assert!(is_busy(&t.b, "d0"));
    assert!(is_free(&t.b, "d1"), "another draft is another lock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(t.lock("d0"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    drop(held);
    assert!(!t.lock("d0").exists(), "a release leaves no file");
    assert!(is_free(&t.b, "d0"));
}

#[test]
fn an_owner_that_claims_again_gets_the_claim_it_has() {
    let t = two();
    let (first, again) = (t.a.claim("d0").held(), t.a.claim("d0").held());
    let (first, again) = (first.unwrap(), again.unwrap());
    assert!(Arc::ptr_eq(&first, &again));
    drop(first);
    assert!(is_busy(&t.b, "d0"), "the other clone still holds it");
    drop(again);
    assert!(is_free(&t.b, "d0"));
}

#[test]
fn a_pending_write_keeps_the_claim() {
    let t = two();
    let claim = t.a.claim("d0").held();
    let slot = DraftSlot::new(t.a.clone(), "d0".into(), claim);
    let older = slot.write_later(draft("d0", "SELECT 1"), false);
    let write = slot.write_later(draft("d0", "SELECT 2"), false);
    drop(slot);
    assert!(is_busy(&t.b, "d0"), "the tab is gone, its write is not");
    write().unwrap();
    assert!(is_busy(&t.b, "d0"), "one more is queued");
    older().unwrap();
    assert!(is_free(&t.b, "d0"));
    assert_eq!(t.b.load(Path::new("/ws"))[0].sql, "SELECT 2");
}

#[test]
fn a_release_racing_a_claim_never_gives_two_owners() {
    let t = two();
    let (owned, wins) = (AtomicBool::new(false), AtomicUsize::new(0));
    std::thread::scope(|s| {
        for _ in 0..4 {
            // Threads of one owner share its claims, so each gets an owner of its own.
            let own = Drafts::with_owner(t.folder.clone(), Arc::new(DraftOwner::default()));
            let (owned, wins) = (&owned, &wins);
            s.spawn(move || {
                for _ in 0..2000 {
                    let claim = own.claim("d0");
                    assert!(!matches!(claim, Claim::Unprotected), "locks do work here");
                    if let Some(claim) = claim.held() {
                        assert!(!owned.swap(true, Ordering::SeqCst), "two owners");
                        wins.fetch_add(1, Ordering::SeqCst);
                        owned.store(false, Ordering::SeqCst);
                        drop(claim);
                    }
                }
            });
        }
    });
    assert!(wins.load(Ordering::SeqCst) > 0);
    assert!(is_free(&t.a, "d0"), "nothing stays locked");
}

#[test]
fn one_owner_dropping_and_claiming_on_two_threads_never_locks_itself_out() {
    let t = two();
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                for _ in 0..2000 {
                    assert!(is_free(&t.a, "d0"), "its own claim kept it out");
                }
            });
        }
    });
    assert!(!t.lock("d0").exists());
}

#[test]
fn a_lock_file_that_cannot_be_opened_or_made_is_unprotected() {
    let t = two();
    let unprotected = |id: &str| matches!(t.a.claim(id), Claim::Unprotected);
    std::fs::create_dir_all(t.lock("d0")).unwrap();
    assert!(unprotected("d0"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(t.folder.join("aim"), t.lock("d1")).unwrap();
        assert!(unprotected("d1"), "a link is not followed");
        assert!(!t.folder.join("aim").exists());
        // As one that another user owns.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(t.lock("d2"), "").unwrap();
        std::fs::set_permissions(t.lock("d2"), std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(unprotected("d2"));
    }
    let nowhere = t.folder.join("file");
    std::fs::write(&nowhere, "").unwrap();
    let store = Drafts::with_owner(nowhere, Arc::new(DraftOwner::default()));
    assert!(matches!(store.claim("d0"), Claim::Unprotected));
    assert!(!store.new_slot().id().is_empty(), "a tab still opens");
    assert!(matches!(t.a.claim("../x"), Claim::Unprotected), "no file");
}

#[test]
fn a_sweep_takes_only_the_locks_nobody_holds_and_no_draft_needs() {
    let t = two();
    let held = t.a.claim("held");
    for id in ["left", "drafted"] {
        std::fs::write(t.lock(id), "").unwrap();
    }
    std::fs::write(t.folder.join("Not An Id.lock"), "").unwrap();
    t.b.write(&draft("drafted", "SELECT 1")).unwrap();
    t.b.sweep();
    assert!(t.lock("held").exists());
    assert!(is_busy(&t.b, "held"));
    assert!(!t.lock("left").exists());
    assert!(t.lock("drafted").exists());
    assert!(t.folder.join("Not An Id.lock").exists());
    t.a.sweep();
    assert!(is_busy(&t.b, "held"), "its owner's own sweep");
    drop(held);
}

#[test]
fn claiming_many_leaves_the_rest_silent_once_the_time_is_out() {
    let t = two();
    let held = t.a.claim("d1");
    let ids = || ["d0", "d1", "d2"].map(String::from).to_vec();
    let got = t.b.claim_all(ids(), Duration::from_secs(60));
    assert!(got.free["d0"].is_some() && got.free["d2"].is_some());
    assert_eq!(got.busy, ["d1"]);
    drop(got.free);
    let got = t.b.claim_all(ids(), Duration::ZERO);
    assert_eq!(got.silent, ids(), "nothing says any of them is free");
    assert!(got.free.is_empty() && got.busy.is_empty());
    drop(held);
}

#[test]
fn an_unclaimed_slot_claims_its_draft_when_it_may_ask() {
    let t = two();
    let base = draft("d0", "SELECT 1");
    t.a.write(&base).unwrap();
    let slot = DraftSlot::read(t.a.clone(), "d0".into(), None, Some(base));
    slot.write_later(draft("d0", "SELECT 2"), false)().unwrap();
    assert!(
        !slot.claimed() && is_free(&t.b, "d0"),
        "a quit does not ask"
    );
    slot.write_later(draft("d0", "SELECT 3"), true)().unwrap();
    assert!(slot.claimed() && is_busy(&t.b, "d0"));
}

#[test]
fn an_unclaimed_slot_leaves_a_draft_another_process_owns() {
    let t = two();
    let base = draft("d0", "SELECT 1");
    t.a.write(&base).unwrap();
    let _held = t.b.claim("d0");
    let mut slot = DraftSlot::read(t.a.clone(), "d0".into(), None, Some(base.clone()));
    let kept = slot.remove_later(base, true)().unwrap();
    assert_eq!(kept, Dropped::Kept);
    slot.write_later(draft("d0", "SELECT 2"), true)().unwrap();
    let old = Moved {
        id: "d0".into(),
        why: Why::Changed,
        ours: false,
    };
    assert_eq!(slot.follow(), Some(old));
    assert!(
        slot.claimed() && is_busy(&t.b, slot.id()),
        "the new one is its own"
    );
    let mut sqls: Vec<_> = (t.a.load(Path::new("/ws")).into_iter())
        .map(|d| d.sql)
        .collect();
    sqls.sort();
    assert_eq!(sqls, ["SELECT 1", "SELECT 2"]);
}

#[test]
fn an_unreadable_draft_is_this_process_s_to_forget_unless_another_has_it() {
    let t = two();
    t.a.write(&draft("d0", "SELECT 1")).unwrap();
    let d0 = t.a.path_of("d0").unwrap();
    std::fs::write(&d0, "{").unwrap();
    let moved = |why, ours| {
        let id = "d0".to_owned();
        Some(Moved { id, why, ours })
    };
    let write = || {
        let mut slot = DraftSlot::new(t.a.clone(), "d0".into(), None);
        slot.write_later(draft("d0", "SELECT 2"), true)().unwrap();
        slot.follow()
    };
    assert_eq!(write(), moved(Why::Unreadable, true));
    let held = t.b.claim("d0");
    assert_eq!(write(), moved(Why::Changed, false));
    drop(held);
    assert_eq!(std::fs::read(&d0).unwrap(), b"{");
}

#[test]
fn one_process_claims_no_more_than_its_share_and_a_release_makes_room() {
    let t = two();
    let mut held: Vec<Claim> = (0..MAX_CLAIMS)
        .map(|n| t.a.claim(&format!("d{n}")))
        .collect();
    assert!(held.iter().all(|c| matches!(c, Claim::Held(_))));
    let full = |id: &str| matches!(t.a.claim(id), Claim::Full);
    assert!(full("more") && !t.lock("more").exists(), "it holds no file");
    assert!(is_free(&t.a, "d0"), "one it has is no new one");
    assert!(!t.a.new_slot().claimed(), "a tab still opens");
    let other = t.b.claim("more");
    assert!(is_busy(&t.a, "more"), "another's is told apart");
    drop(other);
    held.pop();
    assert!(is_free(&t.a, "more"));
}
