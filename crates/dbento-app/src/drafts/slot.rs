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
    /// Its file cannot be read, so it stays.
    Unreadable,
}

/// Why a text went to a new draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The old one holds a text of another Dbento, or is another's by now.
    Changed,
    /// The file of the old one cannot be read.
    Unreadable,
}

/// The draft a slot gave up when its text went to a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    /// The id of the draft given up.
    pub id: String,
    /// Why it was given up.
    pub why: Why,
    /// Whether no other process had it, so it is this one's to forget.
    pub ours: bool,
}

// Who has a draft.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Us,
    Them,
    Unknown,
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
    moved: Arc<Mutex<Option<(String, Moved)>>>,
}

struct Own {
    id: String,
    // What the file held when last read or written, None for nothing.
    base: Option<Draft>,
    // What a failed write tried to put there: a network disk may fail one that did land.
    tried: Option<Draft>,
    claim: Option<Arc<DraftClaim>>,
}

impl Own {
    fn knows(&self, found: &Draft) -> bool {
        [&self.base, &self.tried].contains(&&Some(found.clone()))
    }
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
            tried: None,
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
    pub fn follow(&mut self) -> Option<Moved> {
        let (new, old) = lock(&self.moved).take()?;
        self.id = new;
        Some(old)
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
        let owner = self.owner(own, ask);
        let mut draft = Draft {
            id: own.id.clone(),
            ..draft
        };
        let text = untimed(draft.clone());
        let why = match self.drafts.on_disk(&own.id) {
            _ if owner == Owner::Them => Some(Why::Changed),
            OnDisk::Missing => None,
            OnDisk::Draft(d) => {
                let d = untimed(d);
                if d == text {
                    own.base = Some(d);
                    return Ok(());
                }
                (!own.knows(&d)).then_some(Why::Changed)
            }
            OnDisk::Unreadable => Some(Why::Unreadable),
        };
        let Some(why) = why else {
            own.tried = Some(text);
            self.drafts.write(&draft)?;
            own.base = own.tried.take();
            return Ok(());
        };
        let (id, claim) = match ask {
            true => self.drafts.new_claimed(),
            false => (Drafts::new_id(), None),
        };
        draft.id.clone_from(&id);
        self.drafts.write(&draft)?;
        let new = Own {
            id: id.clone(),
            base: Some(untimed(draft)),
            tried: None,
            claim,
        };
        let old = Moved {
            id: std::mem::replace(own, new).id,
            why,
            ours: owner == Owner::Us,
        };
        // The window may not have followed an earlier move yet; it knows only the first id.
        let mut moved = lock(&self.moved);
        let old = moved.take().map_or(old, |(_, first)| first);
        *moved = Some((id, old));
        Ok(())
    }

    fn remove(&self, own: &mut Own, text: Draft, ask: bool) -> io::Result<Dropped> {
        if self.owner(own, ask) == Owner::Them {
            return Ok(Dropped::Kept);
        }
        let text = Draft {
            id: own.id.clone(),
            ..untimed(text)
        };
        match self.drafts.on_disk(&own.id) {
            OnDisk::Missing => {}
            OnDisk::Unreadable => return Ok(Dropped::Unreadable),
            OnDisk::Draft(d) => {
                let d = untimed(d);
                if d != text && !own.knows(&d) {
                    return Ok(Dropped::Kept);
                }
                self.drafts.remove(&own.id)?;
            }
        }
        own.base = None;
        Ok(Dropped::Gone)
    }

    // Who has the draft; an unclaimed one is claimed now if it may `ask`. Where locks do not work
    // it counts as this process's.
    fn owner(&self, own: &mut Own, ask: bool) -> Owner {
        if own.claim.is_some() {
            return Owner::Us;
        }
        if !ask {
            return Owner::Unknown;
        }
        match self.drafts.claim(&own.id) {
            Claim::Busy => Owner::Them,
            Claim::NoAnswer => Owner::Unknown,
            claim @ (Claim::Held(_) | Claim::Unprotected | Claim::Full) => {
                own.claim = claim.held();
                Owner::Us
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
