//! `--output`: a run's output goes to a temp file beside the destination, which replaces the
//! destination only once the run succeeded, so a failed run never leaves a partial file.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dbento_core::{LandError, Landing, Over};

use crate::Exit;

/// The temp file in flight, removed by the exit paths that skip `Drop`.
static PENDING: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Removes the temp file in flight; for `process::exit` paths, which run no destructors.
pub(crate) fn remove_pending() {
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(path) = pending {
        let _ = std::fs::remove_file(path);
    }
}

/// Why a destination is refused before connecting.
#[derive(Debug)]
pub(crate) enum Unwritable {
    /// A usage error (exit 3): a folder, a missing parent, or no temp file beside it.
    Usage(String),
    /// The path holds something this run may not replace (exit 2).
    Refused(String),
}

/// The temp file a run writes, and where it lands on commit.
pub(crate) struct OutputFile {
    dest: PathBuf,
    landing: Landing,
    force: bool,
    _pending: Pending,
}

/// Unregisters the temp file from [`PENDING`] once it has landed or is dropped.
struct Pending;

impl Pending {
    fn register(path: &Path) -> Self {
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_owned());
        Self
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl OutputFile {
    /// Checks `dest` and creates the temp file beside it. A symlink counts as existing; with
    /// `force` the file behind it is replaced. A database never is.
    pub(crate) fn create(dest: &Path, force: bool) -> Result<Self, Unwritable> {
        let shown = dest.display().to_string();
        let over = if force { Over::Anything } else { Over::Nothing };
        // A refusal names the folder, which a bare file name would leave as ".".
        let target = std::path::absolute(dest)
            .map_err(|e| Unwritable::Usage(format!("cannot write {shown}: {e}")))?;
        let landing = Landing::begin(&target, over, false).map_err(|e| {
            if matches!(e, LandError::NotAFile { .. }) && dest.is_dir() {
                return Unwritable::Usage(format!("{shown} is a folder"));
            }
            if let LandError::Io { source, .. } = &e {
                return Unwritable::Usage(format!("cannot write {shown}: {source}"));
            }
            if matches!(e, LandError::FolderName { .. }) {
                return Unwritable::Usage(e.to_string());
            }
            if matches!(e, LandError::Folder { .. } | LandError::NoFolder { .. }) {
                return Unwritable::Usage(format!("cannot write {shown}: {e}"));
            }
            Unwritable::Refused(refusal(&e, &shown))
        })?;
        Ok(Self {
            dest: dest.to_owned(),
            _pending: Pending::register(landing.temp_path()),
            landing,
            force,
        })
    }

    /// The writer the sinks write through.
    pub(crate) fn file(&self) -> &File {
        self.landing.file()
    }

    /// The folder the file lands in, where XLSX keeps its scratch files too.
    pub(crate) fn folder(&self) -> &Path {
        self.landing.folder()
    }

    /// Lands the run's output when it ended `Exit::Ok`, else drops it; says which on stderr.
    /// A failure to land it raises the exit to at least 1, or 2 when the path appeared meanwhile.
    pub(crate) fn finish(self, exit: Exit) -> Exit {
        let shown = self.dest.display().to_string();
        let force = self.force;
        let exit = if exit == Exit::Ok {
            let Self {
                landing, _pending, ..
            } = self;
            match landing.land() {
                Ok(()) => {
                    eprintln!("wrote {shown}");
                    return Exit::Ok;
                }
                Err(LandError::Io { source, .. }) => {
                    eprintln!(
                        "error: cannot write {shown}: {source}{}",
                        persist_hint(&source, force)
                    );
                    Exit::Failed
                }
                Err(e) => {
                    eprintln!("error: {}", refusal(&e, &shown));
                    Exit::Refused
                }
            }
        } else {
            drop(self);
            exit
        };
        eprintln!("error: {shown} was not written");
        exit
    }
}

/// Why the file at `shown` is not replaced, with what to do about it here.
fn refusal(e: &LandError, shown: &str) -> String {
    if matches!(e, LandError::Exists { .. }) {
        format!("{shown} already exists; pass --force to replace it")
    } else if matches!(e, LandError::NotAFile { .. }) {
        format!("{shown} is not a regular file; leave out --output to print the result")
    } else {
        e.to_string()
    }
}

/// What to try after a failed persist; empty when nothing helps.
fn persist_hint(e: &io::Error, force: bool) -> &'static str {
    // Refusing to overwrite needs rename-noreplace or a hard link; EPERM is how a file system
    // without hard links, such as FAT, refuses the link.
    let no_link =
        e.kind() == io::ErrorKind::Unsupported || (cfg!(unix) && e.raw_os_error() == Some(1));
    if !force && no_link {
        "; this file system cannot create it without the risk of replacing a file, so pass \
         --force to write it anyway"
    } else {
        busy_hint(e)
    }
}

/// On Windows, a file another program holds open cannot be replaced.
fn busy_hint(e: &io::Error) -> &'static str {
    let busy = e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32);
    if cfg!(windows) && busy {
        "; close it in other programs"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::persist_hint;
    use std::io;

    #[test]
    fn a_no_clobber_the_file_system_cannot_do_points_at_force() {
        let unsupported = io::Error::from(io::ErrorKind::Unsupported);
        assert!(persist_hint(&unsupported, false).contains("--force"));
        assert_eq!(persist_hint(&unsupported, true), "");
        assert_eq!(persist_hint(&io::Error::other("disk"), false), "");
        if cfg!(unix) {
            // EPERM is how a file system without hard links refuses one.
            assert!(persist_hint(&io::Error::from_raw_os_error(1), false).contains("--force"));
        }
    }
}
