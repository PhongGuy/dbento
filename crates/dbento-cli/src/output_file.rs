//! `--output`: a run's output goes to a temp file beside the destination, which replaces the
//! destination only once the run succeeded, so a failed run never leaves a partial file.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tempfile::NamedTempFile;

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
    /// The path exists and `--force` was not given (exit 2).
    Exists(String),
}

/// The temp file a run writes, and where it lands on commit.
pub(crate) struct OutputFile {
    dest: PathBuf,
    tmp: NamedTempFile,
    force: bool,
    _pending: Pending,
}

/// Unregisters the temp file from [`PENDING`] once it is persisted or dropped.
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
    /// `force` the link itself is replaced, not what it points to.
    pub(crate) fn create(dest: &Path, force: bool) -> Result<Self, Unwritable> {
        let shown = dest.display();
        match std::fs::symlink_metadata(dest) {
            Ok(meta) if meta.is_dir() => {
                return Err(Unwritable::Usage(format!("{shown} is a folder")));
            }
            Ok(_) if !force => {
                return Err(Unwritable::Exists(format!(
                    "{shown} already exists; pass --force to replace it"
                )));
            }
            _ => {}
        }
        let folder = folder_of(dest);
        if !folder.is_dir() {
            return Err(Unwritable::Usage(format!(
                "cannot write {shown}: {} is not a folder",
                folder.display()
            )));
        }
        let tmp = temp_beside(dest, folder)
            .map_err(|e| Unwritable::Usage(format!("cannot write {shown}: {e}")))?;
        Ok(Self {
            dest: dest.to_owned(),
            _pending: Pending::register(tmp.path()),
            tmp,
            force,
        })
    }

    /// The writer the sinks write through.
    pub(crate) fn file(&self) -> &File {
        self.tmp.as_file()
    }

    /// The destination's folder, where XLSX keeps its scratch files too.
    pub(crate) fn folder(&self) -> &Path {
        folder_of(&self.dest)
    }

    /// Lands the run's output when it ended `Exit::Ok`, else drops it; says which on stderr.
    /// A failure to land it raises the exit to at least 1, or 2 when the path appeared meanwhile.
    pub(crate) fn finish(self, exit: Exit) -> Exit {
        let shown = self.dest.display().to_string();
        let force = self.force;
        let exit = if exit == Exit::Ok {
            match self.commit() {
                Ok(()) => {
                    eprintln!("wrote {shown}");
                    return Exit::Ok;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    eprintln!("error: {shown} already exists; pass --force to replace it");
                    Exit::Refused
                }
                Err(e) => {
                    eprintln!(
                        "error: cannot write {shown}: {e}{}",
                        persist_hint(&e, force)
                    );
                    Exit::Failed
                }
            }
        } else {
            drop(self);
            exit
        };
        eprintln!("error: {shown} was not written");
        exit
    }

    /// Flushes and syncs the temp file, then moves it over the destination.
    fn commit(self) -> io::Result<()> {
        let Self {
            dest,
            mut tmp,
            force,
            _pending,
        } = self;
        tmp.as_file_mut().flush()?;
        tmp.as_file().sync_all()?;
        let persisted = if force {
            tmp.persist(&dest)
        } else {
            tmp.persist_noclobber(&dest)
        };
        persisted.map(drop).map_err(|e| e.error)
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

/// The folder `dest` is in, `.` for a bare name.
fn folder_of(dest: &Path) -> &Path {
    match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// A `.dbento-export-` temp file in `folder`. Its mode follows the umask as a new file's
/// would, or copies the regular file it will replace, since the rename carries it over; a
/// replaced symlink lends no mode, as its target is left alone.
fn temp_beside(dest: &Path, folder: &Path) -> io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".dbento-export-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let tmp = builder.tempfile_in(folder)?;
    #[cfg(unix)]
    if let Ok(meta) = std::fs::symlink_metadata(dest)
        && meta.is_file()
    {
        tmp.as_file().set_permissions(meta.permissions())?;
    }
    #[cfg(not(unix))]
    let _ = dest;
    Ok(tmp)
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
