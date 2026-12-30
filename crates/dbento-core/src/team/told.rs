//! Keeps the last failure in view while the sync goes on by itself.

use std::time::{Duration, Instant};

use super::machine::SyncFailure;

/// How soon after a cycle a change in the folder is taken for the cycle's own writing.
const OWN: Duration = Duration::from_secs(10);

/// The failures the user has to know of.
#[derive(Debug, Default)]
pub(crate) struct Told {
    /// The last failure, until a sync ends well.
    failure: Option<SyncFailure>,
    /// Files that were put back, which no later sync takes back: only the user, by going on.
    put_back: Option<SyncFailure>,
    /// Why nobody knows which files stay on this machine, until a look can tell.
    look: Option<SyncFailure>,
    /// Something to know that is no failure, until the user goes on.
    notice: Option<SyncFailure>,
    /// When the last cycle ended.
    cycled: Option<Instant>,
}

impl Told {
    /// Starts with what an earlier run left.
    pub(crate) fn new(failure: Option<SyncFailure>) -> Told {
        Told {
            failure,
            ..Told::default()
        }
    }

    /// A sync failed; `put_back` tells that it put files back.
    pub(crate) fn failed(&mut self, failure: SyncFailure, put_back: bool) {
        if put_back {
            self.put_back = Some(failure.clone());
        }
        self.failure = Some(failure);
    }

    /// The files were brought back at `now`, and `notice` is to be told about it.
    pub(crate) fn brought_back(&mut self, notice: Option<SyncFailure>, now: Instant) {
        self.notice = notice;
        // The changes this made are not the user's either.
        self.cycled(now);
    }

    /// A sync ended well.
    pub(crate) fn went_well(&mut self) {
        self.failure = None;
    }

    /// The files that stay on this machine were looked for: `failed` is why that cannot be told.
    pub(crate) fn looked(&mut self, failed: Option<SyncFailure>) {
        // The same reason keeps its time, so that it is told once.
        let is_same = |old: &SyncFailure| failed.as_ref().is_some_and(|new| new.text == old.text);
        if !self.look.as_ref().is_some_and(is_same) {
            self.look = failed;
        }
    }

    /// Whether the last look for the files that stay here failed.
    pub(crate) fn is_look_due(&self) -> bool {
        self.look.is_some()
    }

    /// A cycle ended.
    pub(crate) fn cycled(&mut self, now: Instant) {
        self.cycled = Some(now);
    }

    /// The user asked for something, so what was put back was seen.
    pub(crate) fn seen(&mut self) {
        self.put_back = None;
        self.notice = None;
    }

    /// A file changed: by the user, unless a cycle has only just written.
    pub(crate) fn changed(&mut self, now: Instant) {
        if self.cycled.is_none_or(|at| now > at + OWN) {
            self.seen();
        }
    }

    /// The last failure, until a sync ends well.
    pub(crate) fn failure(&self) -> Option<&SyncFailure> {
        self.failure.as_ref()
    }

    /// Whether a failure stands that may be over by itself. What the server refused is not, until
    /// somebody changes it.
    pub(crate) fn may_be_over(&self) -> bool {
        self.failure.as_ref().is_some_and(|f| f.refusal.is_none())
    }

    /// The failure to show, the failed look, or, while the sync is `well`, the notice.
    pub(crate) fn shown(&self, well: bool) -> Option<&SyncFailure> {
        let notice = self.notice.as_ref().filter(|_| well);
        let failure = self.failure.as_ref().or(self.put_back.as_ref());
        failure.or(self.look.as_ref()).or(notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn why(text: &str) -> SyncFailure {
        SyncFailure::new(SystemTime::UNIX_EPOCH, text)
    }

    fn text(told: &Told) -> Option<&str> {
        told.shown(true).map(|f| f.text.as_str())
    }

    #[test]
    fn a_failure_goes_only_once_a_sync_ends_well() {
        let t0 = Instant::now();
        let mut told = Told::new(Some(why("old")));
        assert_eq!(text(&told), Some("old"));
        told.failed(why("new"), false);
        told.cycled(t0);
        told.seen();
        told.changed(t0 + 2 * OWN);
        assert_eq!(text(&told), Some("new"));
        told.went_well();
        assert_eq!(text(&told), None);
    }

    #[test]
    fn files_put_back_are_told_until_the_user_goes_on() {
        let t0 = Instant::now();
        let put_back = || {
            let mut told = Told::default();
            told.failed(why("put back"), true);
            told.cycled(t0);
            told
        };
        let mut asked = put_back();
        asked.went_well();
        // The undo and the cycle it set off wrote these.
        asked.changed(t0 + OWN);
        assert_eq!(text(&asked), Some("put back"));
        asked.seen();
        assert_eq!(text(&asked), None);

        let mut saved = put_back();
        saved.went_well();
        saved.changed(t0 + 2 * OWN);
        assert_eq!(text(&saved), None);

        let mut early = put_back();
        early.seen();
        assert_eq!(text(&early), Some("put back"), "no sync ended well yet");
        early.went_well();
        assert_eq!(text(&early), None);
    }

    #[test]
    fn a_failed_look_is_told_until_one_succeeds_and_below_a_failure() {
        let mut told = Told::default();
        let later = SyncFailure::new(SystemTime::UNIX_EPOCH + OWN, "look");
        told.looked(Some(why("look")));
        told.looked(Some(later));
        assert_eq!(told.shown(false), Some(&why("look")), "told once");
        told.failed(why("boom"), false);
        assert_eq!(text(&told), Some("boom"));
        told.went_well();
        told.seen();
        assert_eq!(text(&told), Some("look"));
        assert!(!told.may_be_over(), "no sync is due for it");
        told.looked(None);
        assert_eq!(text(&told), None);
    }

    #[test]
    fn a_later_failure_does_not_bury_files_that_were_put_back() {
        let mut told = Told::default();
        told.failed(why("put back"), true);
        told.failed(why("refused"), false);
        assert_eq!(text(&told), Some("refused"));
        told.went_well();
        assert_eq!(text(&told), Some("put back"));
    }
}
