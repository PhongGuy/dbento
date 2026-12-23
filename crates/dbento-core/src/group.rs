//! Signalling a whole process group, for children that lead their own group so a stop also
//! reaches every process they started.

use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};

/// How long a stopped group gets to exit after SIGTERM before SIGKILL follows.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);

/// The signals a group is stopped with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupSignal {
    Term,
    Kill,
}

/// What became of a signal sent to a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// At least one member received it.
    Sent,
    /// The group has no members left.
    Gone,
    /// The kernel refused it, or the pgid could never name a group of ours.
    Refused,
}

/// The pgid as a group to signal, or `None` for 0 (our own group), 1 (every process we may
/// signal) and values past `i32::MAX`, none of which may ever reach `kill(2)`.
fn group_pid(pgid: u32) -> Option<Pid> {
    if pgid <= 1 {
        return None;
    }
    i32::try_from(pgid).ok().and_then(Pid::from_raw)
}

fn delivery(result: rustix::io::Result<()>) -> Delivery {
    match result {
        Ok(()) => Delivery::Sent,
        Err(Errno::SRCH) => Delivery::Gone,
        Err(_) => Delivery::Refused,
    }
}

/// Send `signal` to every member of the group `pgid` leads, by a direct `kill(2)`.
pub(crate) fn signal_group(pgid: u32, signal: GroupSignal) -> Delivery {
    let Some(pid) = group_pid(pgid) else {
        return Delivery::Refused;
    };
    let signal = match signal {
        GroupSignal::Term => Signal::TERM,
        GroupSignal::Kill => Signal::KILL,
    };
    delivery(kill_process_group(pid, signal))
}

/// Whether the group `pgid` leads still has members: `Sent` when it does, signalling none.
pub(crate) fn group_has_members(pgid: u32) -> Delivery {
    let Some(pid) = group_pid(pgid) else {
        return Delivery::Refused;
    };
    delivery(test_kill_process_group(pid))
}

/// Wait until `deadline` for a reaped leader's group to empty, and KILL it only while members
/// still answer then. Stops at the first `Gone` or `Refused`: once seen empty the id may be
/// reused, and a refusal will not change by asking again.
pub(crate) fn drain_group(pgid: u32, deadline: Instant) {
    while group_has_members(pgid) == Delivery::Sent {
        if Instant::now() >= deadline {
            signal_group(pgid, GroupSignal::Kill);
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Command, Stdio};

    /// A test's own process group: KILLed on drop and its leader reaped, so a failed assert
    /// leaves nothing running. Once reaped, the group is signalled only while members answer.
    struct OwnGroup {
        child: Child,
        pgid: u32,
        reaped: bool,
    }

    impl OwnGroup {
        fn reap(&mut self) {
            self.child.wait().unwrap();
            self.reaped = true;
        }
    }

    impl Drop for OwnGroup {
        fn drop(&mut self) {
            if !self.reaped || group_has_members(self.pgid) == Delivery::Sent {
                signal_group(self.pgid, GroupSignal::Kill);
            }
            if !self.reaped {
                let _ = self.child.wait();
            }
        }
    }

    /// `script` under `/bin/sh`, leading a group of its own.
    fn group_leader(script: &str) -> OwnGroup {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        OwnGroup {
            pgid: child.id(),
            child,
            reaped: false,
        }
    }

    /// Whether `done` holds within 10 s, polled every 20 ms.
    fn within_10s(done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn a_live_group_takes_the_signal_and_a_reaped_one_is_gone() {
        let mut group = group_leader("exec sleep 600");
        let pgid = group.pgid;
        assert_eq!(
            group_has_members(pgid),
            Delivery::Sent,
            "a live group answers"
        );
        assert_eq!(
            signal_group(pgid, GroupSignal::Kill),
            Delivery::Sent,
            "KILL reaches it"
        );
        group.reap();
        assert!(
            within_10s(|| group_has_members(pgid) == Delivery::Gone),
            "the reaped group still answers"
        );
        assert_eq!(
            signal_group(pgid, GroupSignal::Term),
            Delivery::Gone,
            "nothing is left"
        );
    }

    #[test]
    fn pgids_that_name_no_group_of_ours_are_refused_untried() {
        for pgid in [0, 1, u32::MAX, 0x8000_0000] {
            assert_eq!(
                signal_group(pgid, GroupSignal::Term),
                Delivery::Refused,
                "{pgid}"
            );
            assert_eq!(
                signal_group(pgid, GroupSignal::Kill),
                Delivery::Refused,
                "{pgid}"
            );
            assert_eq!(group_has_members(pgid), Delivery::Refused, "{pgid}");
        }
    }

    #[test]
    fn drain_kills_a_member_that_ignores_term() {
        // The leader exits at once, leaving a member that ignores TERM behind in its group.
        let marker = tempfile::tempdir().unwrap();
        let ready = marker.path().join("ready");
        let script = format!(
            "(trap '' TERM; touch '{}'; exec sleep 600) & exit 0",
            ready.display()
        );
        let mut group = group_leader(&script);
        let pgid = group.pgid;
        group.reap();
        assert!(within_10s(|| ready.exists()), "the member never started");
        assert_eq!(
            signal_group(pgid, GroupSignal::Term),
            Delivery::Sent,
            "TERM reaches it"
        );
        assert_eq!(group_has_members(pgid), Delivery::Sent, "TERM was ignored");
        drain_group(pgid, Instant::now() + Duration::from_millis(200));
        assert!(
            within_10s(|| group_has_members(pgid) == Delivery::Gone),
            "the drain left the member running"
        );
    }
}
