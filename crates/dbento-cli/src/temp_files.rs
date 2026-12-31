//! The temporary files that runs which were cut off left in the user's folders.

use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use dbento_core::paths::StatePaths;
use dbento_core::{KeptWhy, Swept, TempRecords};

/// How long a run waits for the cleanup, which a disk that does not answer can hold up.
const WAIT: Duration = Duration::from_secs(1);

/// Where this run notes its own temporary file, once the leftovers of earlier runs are removed;
/// stderr names each one that stays. None without a state folder, which stops no run. Only for a
/// command that writes a file.
pub(crate) fn swept_records() -> Option<TempRecords> {
    let records = TempRecords::new(StatePaths::from_env()?.temp_records);
    let earlier = records.clone();
    let swept = within(wait(), move || earlier.sweep()).unwrap_or_default();
    tell(&records, &swept, &mut io::stderr());
    Some(records)
}

/// [`WAIT`]. Debug builds take `DBENTO_TEST_SWEEP_WAIT_MS`, so a busy machine fails no test.
fn wait() -> Duration {
    let set = std::env::var("DBENTO_TEST_SWEEP_WAIT_MS").ok();
    let set = set.filter(|_| cfg!(debug_assertions));
    let millis = set.and_then(|ms| ms.parse().ok());
    millis.map_or(WAIT, Duration::from_millis)
}

/// Writes a warning for each leftover that stays. Only one that was written counts as told, so a
/// finished file nobody heard of comes up again.
fn tell(records: &TempRecords, swept: &Swept, out: &mut dyn io::Write) {
    for left in &swept.kept {
        let Some(text) = warning(&left.path, &left.why) else {
            continue;
        };
        if writeln!(out, "{text}").and_then(|()| out.flush()).is_ok() {
            records.told(left);
        }
    }
}

/// The warning about the leftover at `path`; none for a reason this version does not know.
fn warning(path: &Path, why: &KeptWhy) -> Option<String> {
    let path = dunce::simplified(path).display();
    Some(match why {
        KeptWhy::Finished => format!(
            "warning: a complete export is still under its temporary name: {path}. Rename it to \
             keep it, or delete it."
        ),
        KeptWhy::OtherOwner => format!(
            "warning: {path} was left by a run that was cut off. It belongs to another user, so \
             Dbento leaves it there."
        ),
        KeptWhy::Failed(e) => {
            format!("warning: cannot remove {path}, left by a run that was cut off: {e}")
        }
        _ => return None,
    })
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
    #[test]
    fn a_leftover_that_stays_says_why() {
        let path = Path::new("/w/.dbento-export-0123456789abcdef");
        let failed = KeptWhy::Failed(io::Error::other("disk"));
        assert_eq!(
            warning(path, &failed).unwrap(),
            "warning: cannot remove /w/.dbento-export-0123456789abcdef, left by a run that was \
             cut off: disk"
        );
        assert_eq!(
            warning(path, &KeptWhy::OtherOwner).unwrap(),
            "warning: /w/.dbento-export-0123456789abcdef was left by a run that was cut off. It \
             belongs to another user, so Dbento leaves it there."
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_path_is_shown_without_its_verbatim_prefix() {
        let text = warning(Path::new(r"\\?\C:\w\x"), &KeptWhy::Finished).unwrap();
        assert!(text.contains(r": C:\w\x."), "{text}");
    }

    /// A stderr that has gone away.
    struct Closed;

    impl io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_warning_that_was_not_written_comes_again() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join(".dbento-export-0123456789abcdef");
        std::fs::write(&left, "x").unwrap();
        let left = left.canonicalize().unwrap();
        let text = format!("dbento-temp 1 f\n{}\n", left.to_str().unwrap());
        std::fs::write(dir.path().join("0123456789abcdef.rec"), text).unwrap();
        let records = TempRecords::new(dir.path());

        tell(&records, &records.sweep(), &mut Closed);
        assert_eq!(records.sweep().kept.len(), 1);
        tell(&records, &records.sweep(), &mut Vec::new());
        assert_eq!(records.sweep().kept.len(), 0);
        assert!(left.exists());
    }
}
