//! The temporary files that runs which were cut off left in the user's folders.

use std::sync::mpsc;
use std::time::Duration;

use dbento_core::TempRecords;
use dbento_core::paths::StatePaths;

/// How long a run waits for the cleanup, which a disk that does not answer can hold up.
const WAIT: Duration = Duration::from_secs(1);

/// Where this run notes its own temporary file, once the leftovers of earlier runs are removed;
/// stderr names each one that could not be. None without a state folder, which stops no run.
/// Only for a command that writes a file.
pub(crate) fn swept_records() -> Option<TempRecords> {
    let records = TempRecords::new(StatePaths::from_env()?.temp_records);
    let earlier = records.clone();
    let swept = within(WAIT, move || earlier.sweep()).unwrap_or_default();
    for left in swept.kept {
        eprintln!(
            "warning: cannot remove {}, left by an export that was cut off: {}",
            left.path.display(),
            left.source
        );
    }
    Some(records)
}

/// What `work` gives on a thread of its own, or none once `limit` has passed. It is not stopped.
fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (done, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("dbento-sweep".into())
        .spawn(move || done.send(work()))
        .ok()?;
    result.recv_timeout(limit).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_ends_at_its_limit_while_the_work_goes_on() {
        assert_eq!(within(Duration::from_secs(60), || 7), Some(7));
        // The work ends on its own only long after the limit, or when this test lets it.
        let (go, wait) = mpsc::channel::<()>();
        let stuck = move || wait.recv_timeout(Duration::from_secs(5)).is_ok();
        assert_eq!(within(Duration::from_millis(50), stuck), None);
        drop(go);
    }
}
