//! A keyed pool where concurrent opens of a key share one attempt; it holds only weak
//! references, so callers own each value's lifetime.

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, WeakShared};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// What a pooled value must say before a new caller is handed it.
pub(crate) trait Reusable: Send + Sync + 'static {
    /// Whether a new caller may still be handed this value.
    fn reusable(&self) -> bool;
}

/// One open in flight, or its outcome.
pub(crate) type Attempt<T, E> = BoxFuture<'static, Result<Arc<T>, E>>;

enum Slot<T, E> {
    Live(Weak<T>),
    // Weak, never `Shared`: a strong clone here would keep an abandoned attempt (and any prompt
    // it shows) alive forever, never polled and never dropped.
    Opening {
        id: u64,
        attempt: WeakShared<Attempt<T, E>>,
    },
}

// A slot is worth keeping while a caller could still be handed something from it.
fn alive<T: Reusable, E>(slot: &Slot<T, E>) -> bool {
    match slot {
        Slot::Live(weak) => weak.upgrade().is_some_and(|t| t.reusable()),
        Slot::Opening { attempt, .. } => attempt.upgrade().is_some(),
    }
}

/// Values keyed by `K`, opened at most once at a time per key and held only weakly.
pub(crate) struct Pool<K, T, E> {
    slots: Mutex<HashMap<K, Slot<T, E>>>,
    next_id: AtomicU64,
}

impl<K, T, E> Default for Pool<K, T, E> {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
        }
    }
}

impl<K: Eq + Hash + Clone, T: Reusable, E: Clone + Send + Sync + 'static> Pool<K, T, E> {
    /// Hands out the live, reusable value under `key`, joins the open in flight for it, or
    /// starts one with `open`. Every waiter of one attempt gets its outcome, error included.
    pub(crate) async fn get_or_open<F>(&self, key: K, open: F) -> Result<Arc<T>, E>
    where
        F: FnOnce() -> Attempt<T, E>,
    {
        // Lookup and insert happen under one lock so two callers can never both open; `open()`
        // only builds the future, so calling it under the lock does no work. The guard ends
        // before any await.
        let (id, attempt) = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            slots.retain(|_, slot| alive(slot));
            let joined = match slots.get(&key) {
                Some(Slot::Live(weak)) => match weak.upgrade().filter(|t| t.reusable()) {
                    Some(t) => return Ok(t),
                    None => None,
                },
                Some(Slot::Opening { id, attempt }) => attempt.upgrade().map(|a| (*id, a)),
                None => None,
            };
            match joined {
                Some(found) => found,
                None => {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let attempt = open().shared();
                    // A fresh, unpolled `Shared` always downgrades; were it not to, the attempt
                    // simply runs unshared.
                    if let Some(weak) = attempt.downgrade() {
                        slots.insert(key.clone(), Slot::Opening { id, attempt: weak });
                    }
                    (id, attempt)
                }
            }
        };
        let outcome = attempt.await;
        // Only the attempt that still owns the slot may settle it: a newer attempt or value wins.
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Slot::Opening { id: current, .. }) = slots.get(&key)
            && *current == id
        {
            match &outcome {
                Ok(value) => {
                    slots.insert(key, Slot::Live(Arc::downgrade(value)));
                }
                Err(_) => {
                    slots.remove(&key);
                }
            }
        }
        outcome
    }

    /// How many slots the pool holds, dead or alive.
    pub(crate) fn len(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::{Attempt, Pool, Reusable};
    use futures_util::FutureExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    /// A pooled value whose reuse a test switches off.
    struct Fake(AtomicBool);

    impl Reusable for Fake {
        fn reusable(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    type FakePool = Pool<&'static str, Fake, String>;

    /// Sets its flag when dropped, so a test sees an open's future go away.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn fresh() -> Arc<Fake> {
        Arc::new(Fake(AtomicBool::new(true)))
    }

    /// An open that counts its calls and finishes at once with a fresh value, or `err`.
    fn ready(
        calls: &Arc<AtomicUsize>,
        err: Option<&'static str>,
    ) -> impl FnOnce() -> Attempt<Fake, String> {
        let calls = Arc::clone(calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            async move { err.map_or_else(|| Ok(fresh()), |e| Err(e.to_owned())) }.boxed()
        }
    }

    /// An open that counts its calls, finishes with what `go` sends, and sets `dropped` when its
    /// future is dropped.
    fn gated(
        calls: &Arc<AtomicUsize>,
        go: oneshot::Receiver<Result<(), &'static str>>,
        dropped: &Arc<AtomicBool>,
    ) -> impl FnOnce() -> Attempt<Fake, String> {
        let (calls, dropped) = (Arc::clone(calls), Arc::clone(dropped));
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let flag = DropFlag(dropped);
            async move {
                let _flag = flag;
                match go.await {
                    Ok(Ok(())) => Ok(fresh()),
                    Ok(Err(e)) => Err(e.to_owned()),
                    Err(_) => Err("the gate was dropped".to_owned()),
                }
            }
            .boxed()
        }
    }

    fn counters() -> (Arc<AtomicUsize>, Arc<AtomicBool>) {
        (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[test]
    fn connect_errors_can_be_shared_between_waiters() {
        fn shareable<T: Clone + Send + Sync + 'static>() {}
        shareable::<crate::ConnectError>();
    }

    #[test]
    fn the_lookup_future_is_send() {
        fn send<T: Send>(_: T) {}
        let pool = FakePool::default();
        let (calls, _) = counters();
        send(pool.get_or_open("k", ready(&calls, None)));
    }

    #[tokio::test]
    async fn concurrent_opens_of_one_key_share_one_attempt() {
        let pool = FakePool::default();
        let (calls, dropped) = counters();
        let (tx, rx) = oneshot::channel();
        let (a, b, ()) = tokio::join!(
            pool.get_or_open("k", gated(&calls, rx, &dropped)),
            pool.get_or_open("k", ready(&calls, None)),
            async {
                tokio::task::yield_now().await;
                tx.send(Ok(())).unwrap();
            },
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(&a, &b), "both callers got the one value");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one open for both");
    }

    #[tokio::test]
    async fn a_failed_attempt_reaches_every_waiter_and_is_not_kept() {
        let pool = FakePool::default();
        let (calls, dropped) = counters();
        let (tx, rx) = oneshot::channel();
        let (a, b, ()) = tokio::join!(
            pool.get_or_open("k", gated(&calls, rx, &dropped)),
            pool.get_or_open("k", ready(&calls, None)),
            async {
                tokio::task::yield_now().await;
                tx.send(Err("denied")).unwrap();
            },
        );
        assert_eq!(a.err().as_deref(), Some("denied"), "the opener's error");
        assert_eq!(b.err().as_deref(), Some("denied"), "the joiner shares it");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one sign-in for both");
        let again = pool.get_or_open("k", ready(&calls, None)).await;
        assert!(again.is_ok(), "the next call opens afresh");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a second open");
    }

    #[tokio::test]
    async fn a_caller_joining_a_just_failed_attempt_gets_its_error() {
        let pool = FakePool::default();
        let (calls, dropped) = counters();
        let (tx, rx) = oneshot::channel();
        let mut first = Box::pin(pool.get_or_open("k", gated(&calls, rx, &dropped)));
        assert!(
            futures_util::poll!(&mut first).is_pending(),
            "the open waits on its gate"
        );
        tx.send(Err("denied")).unwrap();
        // The gate is open but no waiter has polled since, so the slot still names the attempt.
        let late = pool.get_or_open("k", ready(&calls, None)).await;
        assert_eq!(
            late.err().as_deref(),
            Some("denied"),
            "a late joiner gets the outcome"
        );
        assert_eq!(
            first.await.err().as_deref(),
            Some("denied"),
            "as does the opener"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no second sign-in");
    }

    #[tokio::test]
    async fn a_cancelled_waiter_leaves_the_others_driving_the_attempt() {
        let pool = FakePool::default();
        let (calls, dropped) = counters();
        let (tx, rx) = oneshot::channel();
        let mut opener = Box::pin(pool.get_or_open("k", gated(&calls, rx, &dropped)));
        let mut joiner = Box::pin(pool.get_or_open("k", ready(&calls, None)));
        assert!(
            futures_util::poll!(&mut opener).is_pending(),
            "the open waits"
        );
        assert!(
            futures_util::poll!(&mut joiner).is_pending(),
            "the joiner waits"
        );
        drop(opener);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "the joiner keeps the attempt alive"
        );
        tx.send(Ok(())).unwrap();
        assert!(joiner.await.is_ok(), "the joiner finishes the open");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one open");
    }

    #[tokio::test]
    async fn when_every_waiter_goes_the_attempt_is_dropped_and_the_next_call_reopens() {
        let pool = FakePool::default();
        let (calls, dropped) = counters();
        let (tx, rx) = oneshot::channel();
        let mut opener = Box::pin(pool.get_or_open("k", gated(&calls, rx, &dropped)));
        let mut joiner = Box::pin(pool.get_or_open("k", ready(&calls, None)));
        assert!(
            futures_util::poll!(&mut opener).is_pending(),
            "the open waits"
        );
        assert!(
            futures_util::poll!(&mut joiner).is_pending(),
            "the joiner waits"
        );
        drop((opener, joiner));
        assert!(
            dropped.load(Ordering::SeqCst),
            "nobody waits, so the open is dropped"
        );
        assert!(tx.send(Ok(())).is_err(), "its gate went with it");
        let again = pool.get_or_open("k", ready(&calls, None)).await;
        assert!(again.is_ok(), "the next call opens afresh");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a second open");
    }

    #[tokio::test]
    async fn a_dropped_or_unreusable_value_is_replaced() {
        let pool = FakePool::default();
        let (calls, _) = counters();
        let first = pool.get_or_open("k", ready(&calls, None)).await.unwrap();
        let same = pool.get_or_open("k", ready(&calls, None)).await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &same),
            "a live, reusable value is shared"
        );
        first.0.store(false, Ordering::SeqCst);
        let fresh = pool.get_or_open("k", ready(&calls, None)).await.unwrap();
        assert!(
            !Arc::ptr_eq(&first, &fresh),
            "an unreusable value is not handed out"
        );
        drop((first, same, fresh));
        let last = pool.get_or_open("k", ready(&calls, None)).await;
        assert!(last.is_ok(), "a dropped value is reopened");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "first, after unreusable, after the drop"
        );
    }

    #[tokio::test]
    async fn every_lookup_sweeps_dead_slots_under_any_key() {
        let pool = FakePool::default();
        let (calls, _) = counters();
        drop(pool.get_or_open("a", ready(&calls, None)).await.unwrap());
        assert_eq!(pool.len(), 1, "a dead slot waits for the next lookup");
        let b = pool.get_or_open("b", ready(&calls, None)).await.unwrap();
        assert_eq!(pool.len(), 1, "looking up b swept a");
        drop(b);
    }

    #[tokio::test]
    async fn a_late_waiter_never_overwrites_a_newer_slot() {
        let pool = FakePool::default();
        let (calls, dropped) = counters();
        let (tx1, rx1) = oneshot::channel();
        let mut opener = Box::pin(pool.get_or_open("k", gated(&calls, rx1, &dropped)));
        let mut late = Box::pin(pool.get_or_open("k", ready(&calls, None)));
        assert!(
            futures_util::poll!(&mut opener).is_pending(),
            "the open waits"
        );
        assert!(
            futures_util::poll!(&mut late).is_pending(),
            "the joiner waits"
        );
        tx1.send(Ok(())).unwrap();
        let old = opener.await.unwrap();
        // The value turns unusable, so a second attempt opens and finishes while `late` has not
        // yet seen the first one end.
        old.0.store(false, Ordering::SeqCst);
        let (tx2, rx2) = oneshot::channel();
        let mut second = Box::pin(pool.get_or_open("k", gated(&calls, rx2, &dropped)));
        assert!(
            futures_util::poll!(&mut second).is_pending(),
            "a second attempt opens"
        );
        tx2.send(Ok(())).unwrap();
        let new = second.await.unwrap();
        let joined = late.await.unwrap();
        assert!(
            Arc::ptr_eq(&old, &joined),
            "the late waiter gets its own attempt's value"
        );
        let next = pool.get_or_open("k", ready(&calls, None)).await.unwrap();
        assert!(
            Arc::ptr_eq(&new, &next),
            "the newer value still holds the slot"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "two opens, no third");
    }
}
