use std::sync::atomic::Ordering;

use super::Unanswered;

/// Sends `commands` in order, each answered, then `last`; whether losing `last`'s answer warns.
fn owes(commands: &[(&str, bool)], last: (&str, bool)) -> bool {
    let u = Unanswered::default();
    for (name, may_write) in commands {
        u.sending(name.as_bytes(), *may_write);
        u.answered();
    }
    u.sending(last.0.as_bytes(), last.1);
    u.take()
}

const MULTI: (&str, bool) = ("MULTI", false);
const EXEC: (&str, bool) = ("exec", false);
const DISCARD: (&str, bool) = ("Discard", false);
const SET: (&str, bool) = ("SET", true);
const GET: (&str, bool) = ("GET", false);

#[test]
fn only_what_can_save_changes_owes_a_warning() {
    assert!(owes(&[], SET));
    assert!(!owes(&[], GET));
    assert!(!owes(&[], EXEC));
    assert!(!owes(&[MULTI], SET));
    assert!(owes(&[MULTI, SET, GET], EXEC));
    assert!(!owes(&[MULTI, GET], EXEC));
    assert!(!owes(&[MULTI, SET], DISCARD));
    assert!(!owes(&[MULTI, SET, DISCARD, MULTI], EXEC));
    assert!(owes(&[MULTI, SET, EXEC], SET));
}

#[test]
fn a_warning_is_owed_until_a_later_reply_or_until_told() {
    let u = Unanswered::default();
    u.sending(b"SET", true);
    u.sending(b"GET", false);
    assert!(u.take());
    assert!(!u.take());
    u.sending(b"SET", true);
    u.answered();
    assert!(!u.take());
}

#[test]
fn a_connection_known_to_be_gone_sends_nothing_new() {
    let u = Unanswered::default();
    u.disconnected().store(true, Ordering::SeqCst);
    u.sending(b"SET", true);
    assert!(!u.lost() && !u.take());

    // What went out before the loss is still owed.
    let u = Unanswered::default();
    u.sending(b"SET", true);
    assert!(!u.lost());
    u.disconnected().store(true, Ordering::SeqCst);
    u.sending(b"SET", true);
    assert!(u.lost() && u.take());
}

#[test]
fn a_refused_multi_leaves_no_queue_behind() {
    let u = Unanswered::default();
    u.sending(b"MULTI", false);
    u.multi_refused();
    u.sending(b"SET", true);
    assert!(u.take());
}
