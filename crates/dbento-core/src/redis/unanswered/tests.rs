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

#[test]
fn a_stopped_statement_leaves_the_debt_of_an_earlier_one() {
    for may_write in [false, true] {
        let u = Unanswered::default();
        u.starting();
        u.sending(b"SET", true);
        u.starting();
        u.sending(b"GET", may_write);
        u.stopped();
        assert!(u.take(), "{may_write}");
        assert!(!u.take(), "told twice");
    }
}

#[test]
fn a_statement_stopped_alone_owes_nothing() {
    let u = Unanswered::default();
    u.starting();
    u.sending(b"SET", true);
    u.stopped();
    assert!(!u.take());
}

#[test]
fn a_statement_stopped_before_it_was_sent_leaves_the_earlier_debt() {
    let u = Unanswered::default();
    u.starting();
    u.sending(b"SET", true);
    u.starting();
    u.stopped();
    assert!(u.take());
}

/// A `MULTI` whose caller went away, then one the server refused because the first had opened.
fn after_a_refused_second_multi() -> Unanswered {
    let u = Unanswered::default();
    u.sending(b"MULTI", false);
    u.sending(b"MULTI", false);
    u.answered();
    u.multi_refused();
    u
}

#[test]
fn a_queued_reply_shows_that_the_transaction_is_open() {
    for may_write in [false, true] {
        let u = after_a_refused_second_multi();
        u.sending(b"SET", may_write);
        u.answered();
        u.queued(may_write);
        u.sending(b"EXEC", false);
        assert_eq!(u.take(), may_write);
    }
    let u = after_a_refused_second_multi();
    u.sending(b"GET", false);
    u.answered();
    u.queued(false);
    u.sending(b"SET", true);
    assert!(!u.take(), "a queued write saves nothing by itself");
}

#[test]
fn a_transaction_with_a_refused_command_can_only_abort() {
    let u = Unanswered::default();
    u.sending(b"MULTI", false);
    u.multi_opened();
    u.sending(b"SET", true);
    u.queued(true);
    u.sending(b"NOSUCHCMD", true);
    u.answered();
    u.refused();
    u.sending(b"SET", true);
    u.answered();
    u.queued(true);
    u.sending(b"EXEC", false);
    assert!(!u.take());
    // The next transaction is a new one.
    u.sending(b"MULTI", false);
    u.sending(b"SET", true);
    u.sending(b"EXEC", false);
    assert!(u.take());
}

#[test]
fn a_command_refused_outside_a_transaction_aborts_nothing() {
    let u = Unanswered::default();
    u.sending(b"NOSUCHCMD", true);
    u.answered();
    u.refused();
    u.sending(b"SET", true);
    assert!(u.take());
}

#[test]
fn a_multi_answered_ok_starts_afresh() {
    let u = Unanswered::default();
    u.sending(b"MULTI", false);
    u.answered();
    u.refused();
    u.sending(b"MULTI", false);
    u.answered();
    u.multi_opened();
    u.sending(b"SET", true);
    u.answered();
    u.queued(true);
    u.sending(b"EXEC", false);
    assert!(u.take());
}
