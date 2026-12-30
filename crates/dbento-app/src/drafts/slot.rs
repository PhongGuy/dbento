//! One tab's handle on its draft. It writes over and deletes only what it last read or wrote
//! itself, so a text another Dbento put there is never lost.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::claim::{Claim, DraftClaim};
use super::{Draft, Drafts, OnDisk};

/// What became of a draft that was to be deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// It is gone.
    Gone,
    /// It holds a text of another Dbento, so it stays.
    Kept,
}

/// A tab's draft, ordering its writes and removals: each operation takes a number when made,
/// and one that runs after a later operation was made does nothing.
///
/// A write that finds another text in the file goes to a new draft, which the slot then has.
#[derive(Clone)]
pub struct DraftSlot {
    drafts: Drafts,
    // The id as the window knows it, until `follow`.
    id: String,
    latest: Arc<AtomicU64>,
    // Held through each file operation. Every operation shares the claim in it, so the draft is
    // given up only after its last write.
    io: Arc<Mutex<Own>>,
    // The new id the window has not heard of. Apart from `io`, so asking never waits for a disk.
    moved: Arc<Mutex<Option<String>>>,
}

struct Own {
    id: String,
    // What the file held when last read or written, None for nothing.
    base: Option<Draft>,
    claim: Option<Arc<DraftClaim>>,
}

impl DraftSlot {
    /// The slot of draft `id` in `drafts`, owned through `claim`; without one it asks for it.
    pub fn new(drafts: Drafts, id: String, claim: Option<Arc<DraftClaim>>) -> DraftSlot {
        DraftSlot::read(drafts, id, claim, None)
    }

    /// As `new`, for a tab that shows `base`, the draft read from the file.
    pub fn read(
        drafts: Drafts,
        id: String,
        claim: Option<Arc<DraftClaim>>,
        base: Option<Draft>,
    ) -> DraftSlot {
        let own = Own {
            id: id.clone(),
            base: base.map(untimed),
            claim,
        };
        DraftSlot {
            drafts,
            id,
            latest: Arc::default(),
            io: Arc::new(Mutex::new(own)),
            moved: Arc::default(),
        }
    }

    /// The draft id as of the last `follow`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether a write went to a new draft that `follow` has not taken over yet.
    pub fn has_moved(&self) -> bool {
        lock(&self.moved).is_some()
    }

    /// Takes over the id of a new draft a write went to; the one given up, None without a move.
    pub fn follow(&mut self) -> Option<String> {
        let new = lock(&self.moved).take()?;
        Some(std::mem::replace(&mut self.id, new))
    }

    /// Whether the draft is known to be claimed; false while an operation is under way.
    pub fn claimed(&self) -> bool {
        self.io.try_lock().is_ok_and(|own| own.claim.is_some())
    }

    /// An operation that writes `draft` unless a later one was made before it runs, or its file
    /// already holds it: a write waits for the disk, and a quit has only so long. With `ask` an
    /// unclaimed draft is claimed first, which can take a moment.
    pub fn write_later(
        &self,
        draft: Draft,
        ask: bool,
    ) -> impl FnOnce() -> io::Result<()> + Send + 'static {
        self.op((), move |slot, own| slot.write(own, draft, ask))
    }

    /// An operation that removes the draft unless a later one was made before it runs, or its
    /// file holds neither what this slot last knew nor `text`, the tab's own. `ask` as for
    /// `write_later`.
    pub fn remove_later(
        &self,
        text: Draft,
        ask: bool,
    ) -> impl FnOnce() -> io::Result<Dropped> + Send + 'static {
        self.op(Dropped::Gone, move |slot, own| slot.remove(own, text, ask))
    }

    fn op<T: Send + 'static>(
        &self,
        superseded: T,
        f: impl FnOnce(&DraftSlot, &mut Own) -> io::Result<T> + Send + 'static,
    ) -> impl FnOnce() -> io::Result<T> + Send + 'static {
        let me = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let this = self.clone();
        move || {
            // The check and the file operation share one lock, so a newer operation cannot
            // finish between them and then be undone.
            let mut own = lock(&this.io);
            if this.latest.load(Ordering::SeqCst) != me {
                return Ok(superseded);
            }
            f(&this, &mut own)
        }
    }

    fn write(&self, own: &mut Own, draft: Draft, ask: bool) -> io::Result<()> {
        let theirs = ask && self.taken(own);
        let mut draft = Draft {
            id: own.id.clone(),
            ..draft
        };
        let text = untimed(draft.clone());
        let free = !theirs
            && match self.drafts.on_disk(&own.id) {
                OnDisk::Missing => true,
                OnDisk::Draft(d) => {
                    let d = untimed(d);
                    if d == text {
                        own.base = Some(d);
                        return Ok(());
                    }
                    own.base.as_ref() == Some(&d)
                }
                OnDisk::Unreadable => false,
            };
        if free {
            self.drafts.write(&draft)?;
            own.base = Some(text);
            return Ok(());
        }
        let (id, claim) = match ask {
            true => self.drafts.new_claimed(),
            false => (Drafts::new_id(), None),
        };
        draft.id.clone_from(&id);
        self.drafts.write(&draft)?;
        *own = Own {
            id: id.clone(),
            base: Some(untimed(draft)),
            claim,
        };
        *lock(&self.moved) = Some(id);
        Ok(())
    }

    fn remove(&self, own: &mut Own, text: Draft, ask: bool) -> io::Result<Dropped> {
        if ask && self.taken(own) {
            return Ok(Dropped::Kept);
        }
        let text = Draft {
            id: own.id.clone(),
            ..untimed(text)
        };
        match self.drafts.on_disk(&own.id) {
            OnDisk::Missing => {}
            OnDisk::Unreadable => return Ok(Dropped::Kept),
            OnDisk::Draft(d) => {
                let d = untimed(d);
                if d != text && own.base.as_ref() != Some(&d) {
                    return Ok(Dropped::Kept);
                }
                self.drafts.remove(&own.id)?;
            }
        }
        own.base = None;
        Ok(Dropped::Gone)
    }

    // Claims an unclaimed draft; whether another process turns out to own it.
    fn taken(&self, own: &mut Own) -> bool {
        if own.claim.is_some() {
            return false;
        }
        match self.drafts.claim(&own.id) {
            Claim::Busy => true,
            claim @ (Claim::Held(_) | Claim::Unprotected | Claim::NoAnswer) => {
                own.claim = claim.held();
                false
            }
        }
    }
}

// `draft` without the time it was made, which says nothing about its text.
fn untimed(draft: Draft) -> Draft {
    Draft {
        saved_at_ms: 0,
        ..draft
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
