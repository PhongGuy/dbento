//! The folder of crash reports. Each run of the app holds the lock `<run>.lock` until it ends,
//! and one that crashes leaves its report beside it as `<run>.json`. Whoever holds a run's lock
//! owns its files.

use std::cmp::Reverse;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use dbento_core::crash::{self, Report};

use crate::drafts::Drafts;
use crate::file_lock::{self, POLL, try_take};

/// How many reports a start keeps.
pub const KEPT: usize = 3;
/// How old a lock without a report must be before a start removes it.
pub const STALE: Duration = Duration::from_secs(60);
/// How long [`claim`] waits for runs that are still ending, all of them together.
pub const CLAIM_WAIT: Duration = Duration::from_secs(2);

/// A name for this run, unique within and across runs.
pub fn new_run() -> String {
    Drafts::new_id()
}

/// The lock that `run` holds for as long as it lives.
pub fn lock_path(dir: &Path, run: &str) -> PathBuf {
    dir.join(format!("{run}.lock"))
}

/// The report `run` leaves when it crashes.
pub fn report_path(dir: &Path, run: &str) -> PathBuf {
    dir.join(format!("{run}.json"))
}

/// Removes everything `run` left. The lock goes last, so nobody else touches the files before.
pub(crate) fn remove(dir: &Path, run: &str, lock: File) {
    let _ = std::fs::remove_file(report_path(dir, run));
    let _ = std::fs::remove_file(dir.join(format!("{run}.tmp")));
    file_lock::release(lock, &lock_path(dir, run));
}

/// Removes all but the newest [`KEPT`] reports, and the locks without a report that are older
/// than [`STALE`]. The files of a run that still lives stay, and so does what does not read as a
/// report: it takes no place of one, and [`claim`] decides about it.
pub fn prune(dir: &Path, now: SystemTime) {
    let reports = newest_first(dir, "json")
        .into_iter()
        .filter(|(_, run)| crash::read(&report_path(dir, run)).is_some());
    for (_, run) in reports.skip(KEPT) {
        if let Ok(Some(lock)) = try_take(&lock_path(dir, &run)) {
            remove(dir, &run, lock);
        }
    }
    for (changed, run) in newest_first(dir, "lock") {
        let stale = now.duration_since(changed).is_ok_and(|age| age > STALE);
        if !stale || !no_report(dir, &run) {
            continue;
        }
        // The run may have crashed since that look, so its report is looked for again.
        if let Ok(Some(lock)) = try_take(&lock_path(dir, &run))
            && no_report(dir, &run)
        {
            remove(dir, &run, lock);
        }
    }
}

/// Whether nothing at all is where `run` leaves its report. An error other than that is a no.
fn no_report(dir: &Path, run: &str) -> bool {
    std::fs::symlink_metadata(report_path(dir, run)).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

/// Takes every report whose run has ended, newest first. No other process gets them until they
/// are dropped. A file whose content is no report is removed, and one that cannot be read now
/// stays for a later start. Blocks for up to [`CLAIM_WAIT`] while another process holds one.
pub fn claim(dir: &Path) -> Vec<Claimed> {
    let start = Instant::now();
    let mut waiting = newest_first(dir, "json");
    let mut claimed = Vec::new();
    loop {
        waiting.retain(|(changed, run)| match try_take(&lock_path(dir, run)) {
            Ok(Some(lock)) => {
                // Read only now: another window may have removed it before the lock was free.
                match crash::try_read(&report_path(dir, run)) {
                    Ok(Some(report)) => claimed.push((
                        *changed,
                        Claimed {
                            dir: dir.to_owned(),
                            run: run.clone(),
                            report,
                            lock,
                        },
                    )),
                    Ok(None) => remove(dir, run, lock),
                    Err(e) if e.kind() == ErrorKind::NotFound => remove(dir, run, lock),
                    // A child process being started may hold a copy of the handle for a moment.
                    Err(_) => drop(lock.unlock()),
                }
                false
            }
            Ok(None) => true,
            // Without locks nobody can say that the run ended.
            Err(_) => false,
        });
        if waiting.is_empty() || start.elapsed() >= CLAIM_WAIT {
            break;
        }
        thread::sleep(POLL);
    }
    claimed.sort_by_key(|(changed, _)| Reverse(*changed));
    claimed.into_iter().map(|(_, claimed)| claimed).collect()
}

/// A report of a run that ended, kept from every other process until this is dropped.
#[derive(Debug)]
pub struct Claimed {
    dir: PathBuf,
    run: String,
    report: Report,
    lock: File,
}

impl Claimed {
    /// What the run reported.
    pub fn report(&self) -> &Report {
        &self.report
    }

    /// Removes the report for good.
    pub fn remove(self) {
        remove(&self.dir, &self.run, self.lock);
    }
}

/// The runs that have a file with this extension, and when it last changed. Files that no run
/// can have made are left out.
fn newest_first(dir: &Path, extension: &str) -> Vec<(SystemTime, String)> {
    let mut runs: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let run = name.strip_suffix(extension)?.strip_suffix('.')?;
            let changed = entry.metadata().and_then(|m| m.modified()).ok()?;
            crash::valid_run(run).then(|| (changed, run.to_owned()))
        })
        .collect();
    runs.sort_by(|a, b| b.cmp(a));
    runs
}
