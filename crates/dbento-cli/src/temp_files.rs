//! The temporary files that runs which were cut off left in the user's folders.

use std::io::{self, IsTerminal as _};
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
    let mut stderr = io::stderr();
    let terminal = stderr.is_terminal();
    tell(&records, &swept, &mut stderr, terminal);
    Some(records)
}

/// [`WAIT`]. Debug builds take `DBENTO_TEST_SWEEP_WAIT_MS`, so a busy machine fails no test.
fn wait() -> Duration {
    let set = std::env::var("DBENTO_TEST_SWEEP_WAIT_MS").ok();
    let set = set.filter(|_| cfg!(debug_assertions));
    let millis = set.and_then(|ms| ms.parse().ok());
    millis.map_or(WAIT, Duration::from_millis)
}

/// Writes a warning to `out`, which may be a `terminal`, for each leftover that stays. Only one
/// that was written and [`is_heard`] counts as told, so any other comes up again.
fn tell(records: &TempRecords, swept: &Swept, out: &mut dyn io::Write, terminal: bool) {
    for left in &swept.kept {
        let Some(text) = warning(&left.path, &left.why) else {
            continue;
        };
        let written = writeln!(out, "{text}").and_then(|()| out.flush());
        if written.is_ok() && is_heard(&left.why, terminal) {
            records.told(left);
        }
    }
}

/// Whether a written warning counts as told. A script may throw stderr away, and nothing else says
/// where a complete export is; another user's leftover would only repeat at every run.
fn is_heard(why: &KeptWhy, terminal: bool) -> bool {
    terminal || !matches!(why, KeptWhy::Finished)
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

    #[test]
    fn a_script_hears_of_another_users_leftover_once() {
        for terminal in [false, true] {
            assert!(is_heard(&KeptWhy::OtherOwner, terminal));
        }
        assert!(is_heard(&KeptWhy::Finished, true));
        assert!(!is_heard(&KeptWhy::Finished, false));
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
    fn a_finished_leftover_comes_again_until_a_terminal_showed_its_warning() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join(".dbento-export-0123456789abcdef");
        std::fs::write(&left, "x").unwrap();
        let left = left.canonicalize().unwrap();
        let text = format!("dbento-temp 1 f\n{}\n", left.to_str().unwrap());
        std::fs::write(dir.path().join("0123456789abcdef.rec"), text).unwrap();
        let records = TempRecords::new(dir.path());

        tell(&records, &records.sweep(), &mut Closed, true);
        assert_eq!(records.sweep().kept.len(), 1);
        tell(&records, &records.sweep(), &mut Vec::new(), false);
        assert_eq!(records.sweep().kept.len(), 1);
        tell(&records, &records.sweep(), &mut Vec::new(), true);
        assert_eq!(records.sweep().kept.len(), 0);
        assert!(left.exists());
    }
}
