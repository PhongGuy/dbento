//! Who owns a draft. Holding an OS lock on `<id>.lock` beside the draft means owning it, so two
//! running Dbentos never write or delete one file, and a crash frees the lock by itself.

use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::{DraftSlot, Drafts, valid_id};
use crate::file_lock::{Locked, Locker, release};
use crate::quit_save::report;

/// How long a claim waits for the disk to answer; the lock itself is never waited for.
const CLAIM_LIMIT: Duration = Duration::from_millis(250);
/// How many drafts one process claims at once. Each claim is an open file, and an app started from
/// the macOS Finder may have only 256 of them.
pub const MAX_CLAIMS: usize = 100;
// How many ids a new draft tries before it goes without a claim.
const NEW_IDS: usize = 8;

/// The answer to a claim on a draft.
#[derive(Debug, Clone)]
pub enum Claim {
    /// The draft is this process's while the claim or a clone of it lives.
    Held(Arc<DraftClaim>),
    /// Another process owns the draft.
    Busy,
    /// Locks do not work here or the lock file cannot be opened, so nobody can tell; the draft is
    /// used as if it were free.
    Unprotected,
    /// The disk did not answer in time; asking again may.
    NoAnswer,
    /// No other process has the draft now, but this one holds `MAX_CLAIMS` already.
    Full,
}

impl Claim {
    /// The claim to keep with the tab, None without one.
    pub fn held(self) -> Option<Arc<DraftClaim>> {
        match self {
            Claim::Held(claim) => Some(claim),
            Claim::Busy | Claim::Unprotected | Claim::NoAnswer | Claim::Full => None,
        }
    }
}

/// Ownership of one draft, given up when the last clone is dropped.
#[derive(Debug)]
pub struct DraftClaim {
    owner: Arc<DraftOwner>,
    path: PathBuf,
    serial: u64,
}

impl Drop for DraftClaim {
    fn drop(&mut self) {
        let mut held = self.owner.held();
        // A claim made while this one was going has taken the lock over under a new serial.
        let ours = |l: &Lock| l.serial == self.serial;
        if held.locks.get(&self.path).is_some_and(ours)
            && let Some(lock) = held.locks.remove(&self.path)
        {
            release(lock.file, &self.path);
        }
    }
}

/// The claims one process holds. Claiming a draft again gives the claim it already has, since a
/// closed tab can outlive its close by a frame.
#[derive(Debug, Default)]
pub struct DraftOwner {
    held: Mutex<Held>,
    locker: Locker,
}

#[derive(Debug, Default)]
struct Held {
    serial: u64,
    locks: HashMap<PathBuf, Lock>,
}

#[derive(Debug)]
struct Lock {
    file: File,
    claim: Weak<DraftClaim>,
    serial: u64,
}

impl DraftOwner {
    /// An owner of its own that asks for its locks through `locker`.
    pub fn with_locker(locker: Locker) -> DraftOwner {
        DraftOwner {
            held: Mutex::default(),
            locker,
        }
    }

    /// The owner every window of this process shares.
    pub(super) fn process() -> Arc<DraftOwner> {
        static OWNER: LazyLock<Arc<DraftOwner>> = LazyLock::new(Arc::default);
        Arc::clone(&OWNER)
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn claim(self: &Arc<Self>, path: PathBuf, limit: Duration) -> Claim {
        let mut held = self.held();
        if let Some(live) = held.locks.get(&path).and_then(|l| l.claim.upgrade()) {
            return Claim::Held(live);
        }
        // An entry whose claim is gone still holds the lock: its drop waits for `held`.
        let file = match held.locks.remove(&path) {
            Some(lock) => lock.file,
            None => match self.locker.lock_within(&path, Duration::ZERO, limit) {
                // Asked for all the same, since a draft another process has stays closed.
                Locked::Held(file) if held.locks.len() >= MAX_CLAIMS => {
                    release(file, &path);
                    return Claim::Full;
                }
                Locked::Held(file) => file,
                Locked::Busy => return Claim::Busy,
                Locked::NoAnswer => return Claim::NoAnswer,
                Locked::Unavailable(e) => {
                    static TOLD: Once = Once::new();
                    TOLD.call_once(|| report(&format!("cannot lock drafts: {e}")));
                    return Claim::Unprotected;
                }
            },
        };
        held.serial += 1;
        let serial = held.serial;
        let claim = Arc::new(DraftClaim {
            owner: Arc::clone(self),
            path: path.clone(),
            serial,
        });
        let lock = Lock {
            file,
            claim: Arc::downgrade(&claim),
            serial,
        };
        held.locks.insert(path, lock);
        Claim::Held(claim)
    }
}

/// What a claim on several drafts gave.
#[derive(Debug, Default)]
pub struct Claims {
    /// The drafts to use, each with its claim, None where locks do not work.
    pub free: HashMap<String, Option<Arc<DraftClaim>>>,
    /// The drafts to use without a claim, since this process holds as many as it may.
    pub full: Vec<String>,
    /// The drafts another process owns.
    pub busy: Vec<String>,
    /// The drafts nothing is known about, since the disk did not answer in time.
    pub silent: Vec<String>,
}

impl Drafts {
    /// Claims draft `id` without waiting for an owner to give it up. An invalid id names no
    /// file, so it is `Unprotected`.
    pub fn claim(&self, id: &str) -> Claim {
        self.claim_within(id, CLAIM_LIMIT)
    }

    fn claim_within(&self, id: &str, limit: Duration) -> Claim {
        match self.lock_of(id) {
            Some(path) => self.owner.claim(path, limit),
            None => Claim::Unprotected,
        }
    }

    /// Claims `ids` in order, all within `limit`: a slow disk leaves the rest silent rather than
    /// hold up the caller for longer.
    pub fn claim_all(&self, ids: Vec<String>, limit: Duration) -> Claims {
        let start = Instant::now();
        let mut claims = Claims::default();
        for id in ids {
            match self.claim_within(&id, limit.saturating_sub(start.elapsed())) {
                Claim::Busy => claims.busy.push(id),
                Claim::NoAnswer => claims.silent.push(id),
                Claim::Full => claims.full.push(id),
                claim @ (Claim::Held(_) | Claim::Unprotected) => {
                    claims.free.insert(id, claim.held());
                }
            }
        }
        claims
    }

    /// The slot of a new draft under an id of its own. It is unclaimed rather than missing when
    /// no lock can be had, since a tab always opens.
    pub fn new_slot(&self) -> DraftSlot {
        let (id, claim) = self.new_claimed();
        DraftSlot::new(self.clone(), id, claim)
    }

    /// A new id and its claim, None when no lock can be had.
    pub(super) fn new_claimed(&self) -> (String, Option<Arc<DraftClaim>>) {
        for _ in 0..NEW_IDS {
            let id = Drafts::new_id();
            match self.claim(&id) {
                Claim::Busy => {}
                claim @ (Claim::Held(_) | Claim::Unprotected | Claim::NoAnswer | Claim::Full) => {
                    return (id, claim.held());
                }
            }
        }
        (Drafts::new_id(), None)
    }

    /// Deletes the lock files a crash or a signal left behind: those no process holds and whose
    /// draft is gone.
    pub fn sweep(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let id = name.to_str().and_then(|n| n.strip_suffix(".lock"));
            if let Some(id) = id.filter(|id| valid_id(id))
                && let Some(draft) = self.path_of(id)
                && matches!(draft.try_exists(), Ok(false))
            {
                // Giving a claim up deletes its file.
                drop(self.claim(id));
            }
        }
    }

    fn lock_of(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.lock")))
    }
}
