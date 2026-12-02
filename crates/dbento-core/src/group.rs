//! Signalling a whole process group, for children that lead their own group so a stop also
//! reaches every process they started.

use std::process::{Command, Stdio};
use std::time::Duration;

/// How long a stopped group gets to exit after SIGTERM before SIGKILL follows.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);

/// Send `signal` (such as `-TERM`, or `-0` to test for members) to the group `pgid` leads,
/// through the `kill` helper, since the crate forbids the unsafe a direct `killpg` would need.
/// True when the helper succeeded, so some member was still there.
pub(crate) fn signal_group(pgid: u32, signal: &str) -> bool {
    Command::new("kill")
        .args([signal, "--", &format!("-{pgid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
