//! Keeps a text the user has to read in view while the sync goes on by itself.

use std::time::{Duration, Instant};

use super::machine::SyncState;

/// How long the text stays when the user does nothing.
const STAYS: Duration = Duration::from_secs(600);

/// How soon after a cycle a change in the folder is taken for the cycle's own writing.
const OWN: Duration = Duration::from_secs(10);

/// A failure that a later cycle does not take back, such as files that were put back.
#[derive(Debug, Default)]
pub(crate) struct Told {
    text: Option<(String, Instant)>,
    /// When the last cycle ended.
    cycled: Option<Instant>,
}

impl Told {
    /// Keeps `text` in view from `now` on, in place of an older one.
    pub(crate) fn tell(&mut self, text: String, now: Instant) {
        self.text = Some((text, now + STAYS));
    }

    /// A cycle ended.
    pub(crate) fn cycled(&mut self, now: Instant) {
        self.cycled = Some(now);
    }

    /// The user asked for something, so the text was seen.
    pub(crate) fn seen(&mut self) {
        self.text = None;
    }

    /// A file changed: by the user, unless a cycle has only just written.
    pub(crate) fn changed(&mut self, now: Instant) {
        if self.cycled.is_none_or(|at| now > at + OWN) {
            self.seen();
        }
    }

    /// What to show for `state`: the text for as long as it stays, but never in place of something
    /// else that keeps the folder from syncing.
    pub(crate) fn over(&self, state: SyncState, now: Instant) -> SyncState {
        let passes = matches!(
            state,
            SyncState::Synced
                | SyncState::Committing
                | SyncState::Pulling
                | SyncState::Pushing
                | SyncState::ReadOnly
                | SyncState::Conflicted(_)
        );
        match &self.text {
            Some((text, until)) if passes && now < *until => SyncState::Failed(text.clone()),
            _ => state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(t0: Instant) -> Told {
        let mut told = Told::default();
        told.cycled(t0);
        told.tell("why".into(), t0);
        told
    }

    #[test]
    fn a_text_stays_over_what_the_sync_does_by_itself_and_no_longer_than_it_should() {
        let t0 = Instant::now();
        let mut kept = told(t0);
        let why = SyncState::Failed("why".into());
        kept.changed(t0 + OWN);
        for state in [
            SyncState::Pulling,
            SyncState::Synced,
            SyncState::ReadOnly,
            SyncState::Conflicted(Vec::new()),
        ] {
            assert_eq!(kept.over(state, t0 + OWN), why);
        }
        for state in [
            SyncState::Offline,
            SyncState::SignedOut,
            SyncState::Failed("another".into()),
        ] {
            assert_eq!(kept.over(state.clone(), t0), state);
        }
        assert_eq!(kept.over(SyncState::Synced, t0 + STAYS), SyncState::Synced);
    }

    #[test]
    fn a_text_goes_once_the_user_asks_for_something_or_saves_a_file() {
        let t0 = Instant::now();
        let mut asked = told(t0);
        asked.seen();
        assert_eq!(asked.over(SyncState::Synced, t0), SyncState::Synced);
        let mut saved = told(t0);
        // The cycle its undo set off writes as well.
        saved.cycled(t0 + OWN);
        saved.changed(t0 + 2 * OWN);
        assert_ne!(saved.over(SyncState::Synced, t0 + OWN), SyncState::Synced);
        saved.changed(t0 + 3 * OWN);
        assert_eq!(saved.over(SyncState::Synced, t0 + OWN), SyncState::Synced);
    }
}
