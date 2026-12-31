//! Putting an unpacked app bundle in the place of the installed one, in one step where the
//! disk can, so a kill at any moment leaves a whole app at the path.

use std::fs::File;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::path::Path;

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

use super::InstallError;
use super::bundle::{GONE, failed};
use super::work::{PREVIOUS, WorkDir};

/// What a disk or system answers to a step it does not have. For the exchange, nothing else
/// may lead to the two renames, since between those no app stands at the path.
pub(super) const UNSUPPORTED: [Errno; 4] =
    [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::INVAL, Errno::NOSYS];

/// One step on two names, each relative to its own open folder.
type Step<'a> = &'a dyn Fn(BorrowedFd<'_>, &Path, BorrowedFd<'_>, &Path) -> Result<(), Errno>;

/// The two ways to move a folder, apart so a test can stand in for a disk that refuses one.
#[derive(Clone, Copy)]
struct Steps<'a> {
    /// Swaps what two names stand for, at once.
    exchange: Step<'a>,
    /// Gives a folder another name.
    rename: Step<'a>,
}

const DISK: Steps<'static> = Steps {
    exchange: &|from, new, to, name| {
        rustix::fs::renameat_with(from, new, to, name, RenameFlags::EXCHANGE)
    },
    rename: &|from, old, to, new| rustix::fs::renameat(from, old, to, new),
};

/// Puts the app named `new` in the work folder in the place of the one at `bundle`. The old
/// app ends up in the work folder: under `new`'s name after an exchange, under [`PREVIOUS`]
/// after the fallback. On an error `bundle` is as it was, unless the fallback could not move
/// the old app back; it is then under [`PREVIOUS`] and the error names it.
pub(super) fn swap(work: &WorkDir, new: &Path, bundle: &Path) -> Result<(), InstallError> {
    swap_with(work, new, bundle, DISK)
}

fn swap_with(
    work: &WorkDir,
    new: &Path,
    bundle: &Path,
    steps: Steps<'_>,
) -> Result<(), InstallError> {
    let from = work.folder();
    let refused = |e: Errno| {
        // Either app may be the missing one, and only the new one is the download.
        let new_app = rustix::fs::statat(from, new, AtFlags::SYMLINK_NOFOLLOW);
        if e == Errno::NOENT && new_app.is_err_and(|e| e == Errno::NOENT) {
            return InstallError::Io {
                path: work.path().join(new),
                message: GONE.into(),
            };
        }
        failed(bundle, bundle, e.into())
    };
    let (Some(parent), Some(name)) = (bundle.parent(), bundle.file_name()) else {
        return Err(refused(Errno::NOENT));
    };
    let name = Path::new(name);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let to = rustix::fs::open(parent, flags, Mode::empty()).map_err(refused)?;
    match (steps.exchange)(from.as_fd(), new, to.as_fd(), name) {
        Ok(()) => {}
        Err(e) if UNSUPPORTED.contains(&e) => {
            let previous = Path::new(PREVIOUS).join(name);
            rustix::fs::mkdirat(from, PREVIOUS, Mode::RWXU).map_err(refused)?;
            (steps.rename)(to.as_fd(), name, from.as_fd(), &previous).map_err(refused)?;
            (steps.rename)(from.as_fd(), new, to.as_fd(), name).map_err(|e| {
                match (steps.rename)(from.as_fd(), &previous, to.as_fd(), name) {
                    Ok(()) => refused(e),
                    Err(back) => InstallError::Io {
                        path: work.path().join(&previous),
                        message: format!("{e}; the app could not be put back ({back}) and is here"),
                    },
                }
            })?;
        }
        Err(e) => return Err(refused(e)),
    }
    // The caller deletes the old app next, so the new name should reach the disk first. The
    // app is already in place, so a disk that cannot sync a folder does not fail the install.
    let _ = File::from(to).sync_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DISK, Steps, swap, swap_with};
    use crate::update::InstallError;
    use crate::update::work::WorkDir;
    use rustix::io::Errno;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    /// A folder with the app installed and a new one unpacked in the work folder.
    struct Disk {
        bundle: PathBuf,
        new: PathBuf,
        work: WorkDir,
        dir: tempfile::TempDir,
    }

    // The archive's own name differs, so a mix-up of the two names shows.
    const NEW: &str = "New.app";

    fn app(path: &Path, marker: &str) {
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join("marker"), marker).unwrap();
    }

    fn marker(path: &Path) -> Option<String> {
        std::fs::read_to_string(path.join("marker")).ok()
    }

    impl Disk {
        fn new() -> Disk {
            let dir = tempfile::tempdir().unwrap();
            let bundle = dir.path().join("Dbento.app");
            let work = WorkDir::create(dir.path(), "99.0.0").unwrap();
            let new = work.path().join(NEW);
            app(&bundle, "old");
            app(&new, "new");
            Disk {
                bundle,
                new,
                work,
                dir,
            }
        }

        fn previous(&self) -> PathBuf {
            self.work.path().join("previous/Dbento.app")
        }

        /// Everything beside the work folder.
        fn beside(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p != self.work.path())
                .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
                .collect();
            names.sort();
            names
        }
    }

    // On a disk that can exchange, the macOS runner's APFS included, the old app stands where
    // the new one was; only the fallback would put it in `previous`.
    #[test]
    fn the_two_apps_trade_places() {
        let d = Disk::new();
        assert_eq!(swap(&d.work, Path::new(NEW), &d.bundle), Ok(()));
        assert_eq!(marker(&d.bundle).as_deref(), Some("new"));
        assert_eq!(marker(&d.new).as_deref(), Some("old"));
        assert!(!d.work.path().join("previous").exists());
        assert_eq!(d.beside(), ["Dbento.app"]);
    }

    #[test]
    fn a_disk_without_the_exchange_gets_two_renames() {
        for e in [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::INVAL, Errno::NOSYS] {
            let d = Disk::new();
            let steps = Steps {
                exchange: &|_, _, _, _| Err(e),
                ..DISK
            };
            assert_eq!(
                swap_with(&d.work, Path::new(NEW), &d.bundle, steps),
                Ok(()),
                "{e:?}"
            );
            assert_eq!(marker(&d.bundle).as_deref(), Some("new"), "{e:?}");
            assert_eq!(marker(&d.previous()).as_deref(), Some("old"), "{e:?}");
            assert_eq!(d.beside(), ["Dbento.app"], "{e:?}");
        }
    }

    #[test]
    fn any_other_refusal_moves_nothing() {
        for e in [
            Errno::ACCESS,
            Errno::PERM,
            Errno::XDEV,
            Errno::ROFS,
            Errno::NOENT,
            Errno::IO,
            Errno::BUSY,
        ] {
            let d = Disk::new();
            let renames = Cell::new(0);
            let steps = Steps {
                exchange: &|_, _, _, _| Err(e),
                rename: &|a, b, c, d| {
                    renames.set(renames.get() + 1);
                    (DISK.rename)(a, b, c, d)
                },
            };
            let got = swap_with(&d.work, Path::new(NEW), &d.bundle, steps);
            if matches!(e, Errno::ACCESS | Errno::PERM) {
                let dir = d.dir.path().to_path_buf();
                assert_eq!(got, Err(InstallError::NotWritable(dir)), "{e:?}");
            } else {
                assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
            }
            assert_eq!(renames.get(), 0, "{e:?}");
            assert_eq!(marker(&d.bundle).as_deref(), Some("old"), "{e:?}");
            assert_eq!(marker(&d.new).as_deref(), Some("new"), "{e:?}");
            assert_eq!(d.beside(), ["Dbento.app"], "{e:?}");
        }
    }

    #[test]
    fn a_failed_swap_restores_the_original() {
        let d = Disk::new();
        std::fs::remove_dir_all(&d.new).unwrap();
        let steps = Steps {
            exchange: &|_, _, _, _| Err(Errno::NOTSUP),
            ..DISK
        };
        assert!(swap_with(&d.work, Path::new(NEW), &d.bundle, steps).is_err());
        assert_eq!(marker(&d.bundle).as_deref(), Some("old"));
        assert!(!d.previous().exists());
        assert_eq!(d.beside(), ["Dbento.app"]);
    }

    #[test]
    fn an_original_that_cannot_go_back_is_named_in_the_error() {
        let d = Disk::new();
        let renames = Cell::new(0);
        let steps = Steps {
            exchange: &|_, _, _, _| Err(Errno::NOTSUP),
            rename: &|a, b, c, d| {
                renames.set(renames.get() + 1);
                if renames.get() > 1 {
                    return Err(Errno::IO);
                }
                (DISK.rename)(a, b, c, d)
            },
        };
        let got = swap_with(&d.work, Path::new(NEW), &d.bundle, steps);
        assert_eq!(renames.get(), 3, "aside, in, and back");
        assert_eq!(marker(&d.previous()).as_deref(), Some("old"));
        let Err(InstallError::Io { path, .. }) = got else {
            panic!("{got:?}")
        };
        assert_eq!(path, d.previous());
    }

    // Moving a folder out of its parent changes the folder itself, so one the user cannot
    // write to is refused.
    #[test]
    fn an_app_the_user_cannot_write_to_is_left_alone() {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt as _;
        if rustix::process::geteuid().is_root() {
            return; // root ignores permissions
        }
        let d = Disk::new();
        let mode = |m| std::fs::set_permissions(&d.bundle, Permissions::from_mode(m)).unwrap();
        let renames = Cell::new(0);
        let steps = Steps {
            rename: &|a, b, c, d| {
                renames.set(renames.get() + 1);
                (DISK.rename)(a, b, c, d)
            },
            ..DISK
        };
        mode(0o555);
        let got = swap_with(&d.work, Path::new(NEW), &d.bundle, steps);
        mode(0o755);
        assert_eq!(
            got,
            Err(InstallError::NotWritable(d.dir.path().to_path_buf()))
        );
        assert_eq!(renames.get(), 0);
        assert_eq!(marker(&d.bundle).as_deref(), Some("old"));
        assert_eq!(marker(&d.new).as_deref(), Some("new"));
    }

    // The new app comes from the folder that was made and locked, whatever is at its path now.
    #[test]
    fn a_link_in_the_work_folders_place_is_not_followed() {
        let d = Disk::new();
        let (away, planted) = (d.dir.path().join("away"), d.dir.path().join("planted"));
        app(&planted.join(NEW), "planted");
        std::fs::rename(d.work.path(), &away).unwrap();
        std::os::unix::fs::symlink(&planted, d.work.path()).unwrap();
        assert_eq!(swap(&d.work, Path::new(NEW), &d.bundle), Ok(()));
        assert_eq!(marker(&d.bundle).as_deref(), Some("new"));
        assert_eq!(marker(&away.join(NEW)).as_deref(), Some("old"));
        assert_eq!(marker(&planted.join(NEW)).as_deref(), Some("planted"));
    }
}
