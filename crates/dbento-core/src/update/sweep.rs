//! Removing what a cut-off app install left beside the app. Everything here deletes folders
//! next to the user's own, so a folder goes only when every rule says so, and stays when a
//! rule cannot be checked.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, Permissions, TryLockError};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{FileType, Mode, RenameFlags, renameat_with};

use super::folder::{is, kind, names, open, remove};
use super::work::{PREVIOUS, WorkDir};

/// Covers the moment between making a work folder and locking it.
const LOCKED: Duration = Duration::from_secs(60);
/// Versions before the lock left nothing to tell a folder in use by, so only a day does.
const NEVER_LOCKED: Duration = Duration::from_secs(24 * 60 * 60);

/// What the rules compare a folder with, apart so a test can stand in for each.
struct Here<'a> {
    now: SystemTime,
    /// The user this process runs as.
    uid: u32,
    /// The disk the app's own folder is on.
    dev: u64,
    lock: &'a dyn Fn(&File) -> Result<(), TryLockError>,
}

/// A folder an install makes, told by its whole name.
enum Leftover<'a> {
    /// A work folder, and how old it must be.
    Work(Duration),
    /// The app an older version put aside, and that version.
    Aside(&'a str),
}

/// Removes the leftovers beside the running app `bundle`, best effort. True when one was kept
/// because another copy holds it or it is too young to judge, so a later sweep may remove it.
pub(super) fn sweep_beside(bundle: &Path) -> bool {
    let Some(Ok(parent)) = bundle.parent().map(std::fs::metadata) else {
        return false;
    };
    let here = Here {
        now: SystemTime::now(),
        uid: rustix::process::geteuid().as_raw(),
        dev: parent.dev(),
        lock: &File::try_lock,
    };
    sweep_with(bundle, &here)
}

fn sweep_with(bundle: &Path, here: &Here<'_>) -> bool {
    let (Some(parent), Some(app)) = (bundle.parent(), bundle.file_name()) else {
        return false;
    };
    let Ok(at) = File::open(parent) else {
        return false;
    };
    let mut waits = false;
    for name in names(&at).unwrap_or_default() {
        // Someone may have started the very copy an older version put aside.
        if name != app
            && let Some(what) = name.to_str().and_then(leftover)
        {
            waits |= sweep_one(parent, &at, app, &name, &what, here);
        }
    }
    waits
}

/// Reads a name that is a leftover's as a whole, never by its start alone.
fn leftover(name: &str) -> Option<Leftover<'_>> {
    let all = |s: &str, ok: fn(u8) -> bool| !s.is_empty() && s.bytes().all(ok);
    let number = |s: &str| all(s, |b| b.is_ascii_digit());
    let version = |s: &str| s.split('.').count() == 3 && s.split('.').all(number);
    if let Some(rest) = name.strip_prefix(".dbento-update-") {
        let mut parts = rest.split('-');
        parts.next().filter(|v| version(v))?;
        return match parts.collect::<Vec<_>>()[..] {
            [] => Some(Leftover::Work(NEVER_LOCKED)),
            [pid, nanos, seq]
                if number(pid)
                    && all(nanos, |b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    && number(seq) =>
            {
                Some(Leftover::Work(LOCKED))
            }
            _ => None,
        };
    }
    let old = name.strip_prefix(".dbento-old-")?.strip_suffix(".app")?;
    version(old).then_some(Leftover::Aside(old))
}

/// Removes the folder `name` in `at` if every rule allows it. True when it is only in use or
/// too young.
fn sweep_one(
    parent: &Path,
    at: &File,
    app: &OsStr,
    name: &OsStr,
    what: &Leftover<'_>,
    here: &Here<'_>,
) -> bool {
    let Ok(folder) = open(at, name) else {
        return false;
    };
    let Ok(meta) = folder.metadata() else {
        return false;
    };
    let grace = match what {
        Leftover::Work(grace) => *grace,
        Leftover::Aside(_) => NEVER_LOCKED,
    };
    // Recognised first, so nothing else is ever waited for.
    if meta.uid() != here.uid || meta.dev() != here.dev || !recognised(&folder, &meta, what) {
        return false;
    }
    // A young folder is not even locked for a look, since its owner may be about to lock it.
    match age(&meta, here.now) {
        Some(age) if age >= grace => {}
        Some(_) => return true,
        None => return false,
    }
    match (here.lock)(&folder) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return true,
        Err(TryLockError::Error(_)) => return false,
    }
    // Now nobody else changes it, so what was seen before the lock is looked at again, and the
    // apps that must stand are looked for last.
    if is(at, name, &folder) && spare(at, &folder, &meta, what) && stands(at, app) {
        match what {
            Leftover::Work(_) => drop(remove(at, Path::new(name), &folder)),
            Leftover::Aside(version) => remove_aside(parent, at, name, &folder, version),
        }
    }
    // By hand, since a program being started at this moment has a copy of the handle until it
    // runs, and a kept folder would look in use.
    let _ = folder.unlock();
    false
}

/// How long ago the folder last changed in any way; `None` when its time lies ahead.
fn age(meta: &Metadata, now: SystemTime) -> Option<Duration> {
    let changed = UNIX_EPOCH + Duration::from_secs(u64::try_from(meta.ctime()).ok()?);
    now.duration_since(meta.modified().ok()?.max(changed)).ok()
}

fn recognised(folder: &File, meta: &Metadata, what: &Leftover<'_>) -> bool {
    match what {
        Leftover::Work(_) => meta.mode() & 0o777 == 0o700 && put_aside(folder).is_ok(),
        Leftover::Aside(_) => is_app(folder),
    }
}

/// Whether the folder is still what it was taken for and holds no app that is missing from
/// its place in `at`.
fn spare(at: &File, folder: &File, meta: &Metadata, what: &Leftover<'_>) -> bool {
    recognised(folder, meta, what)
        && match what {
            Leftover::Work(_) => match put_aside(folder) {
                Ok(Some(app)) => stands(at, &app),
                Ok(None) => true,
                Err(Unknown) => false,
            },
            Leftover::Aside(_) => true,
        }
}

/// The folder holds something no install puts there, or cannot be read.
struct Unknown;

/// The names in `folder` but for the file Finder leaves in a folder it shows.
fn contents(folder: &File) -> Result<Vec<OsString>, Unknown> {
    let mut names = names(folder).map_err(|_| Unknown)?;
    names.retain(|n| n != ".DS_Store" || !is_file(folder, n));
    Ok(names)
}

/// The name of the app in `previous`, if there is one. The work folder may hold that and one
/// unpacked app, and nothing else.
fn put_aside(work: &File) -> Result<Option<OsString>, Unknown> {
    let (mut apps, mut previous) = (0, None);
    for name in contents(work)? {
        if name == PREVIOUS {
            let folder = open(work, &name).map_err(|_| Unknown)?;
            let mut inside = contents(&folder)?;
            previous = inside.pop();
            let app = previous.as_ref().is_none_or(|n| is_app_folder(&folder, n));
            if !inside.is_empty() || !app {
                return Err(Unknown);
            }
        } else if apps == 0 && is_app_folder(work, &name) {
            apps += 1;
        } else {
            return Err(Unknown);
        }
    }
    Ok(previous)
}

fn is_app_folder(at: &File, name: &OsStr) -> bool {
    name.as_bytes().ends_with(b".app") && kind(at, name).is_ok_and(|k| k == FileType::Directory)
}

/// Whether a whole Dbento app stands at `name`.
fn stands(at: &File, name: &OsStr) -> bool {
    open(at, name).is_ok_and(|folder| is_app(&folder))
}

fn is_file(at: &File, name: impl AsRef<Path>) -> bool {
    kind(at, name).is_ok_and(|k| k == FileType::RegularFile)
}

fn is_app(folder: &File) -> bool {
    open(folder, "Contents").is_ok_and(|contents| {
        is_file(&contents, "Info.plist")
            && open(&contents, "MacOS").is_ok_and(|programs| is_file(&programs, "dbento-app"))
    })
}

/// Half an app is no longer recognised, so the old app first moves into a work folder, where
/// a later sweep still knows what a cut-off removal left.
fn remove_aside(parent: &Path, at: &File, name: &OsStr, folder: &File, version: &str) {
    let Ok(mut work) = WorkDir::create(parent, version) else {
        return;
    };
    // Moving a folder takes write access to the folder itself.
    if let Ok(meta) = folder.metadata() {
        let mode = meta.mode() & 0o7777 | 0o700;
        let _ = folder.set_permissions(Permissions::from_mode(mode));
    }
    if take_in(&work, at, name, folder) {
        work.spend();
    } else {
        put_back(&work, at, name);
    }
}

/// Moves `name` from `at` into the work folder. True when that was `folder`: an older Dbento
/// may have moved the installed app to this name since it was looked at. What was moved is in
/// [`PREVIOUS`], which nothing removes, until it is known to be `folder`.
fn take_in(work: &WorkDir, at: &File, name: &OsStr, folder: &File) -> bool {
    let (to, inside) = (work.folder(), Path::new(PREVIOUS).join(name));
    rustix::fs::mkdirat(to, PREVIOUS, Mode::RWXU).is_ok()
        && rustix::fs::renameat(at, name, to, &inside).is_ok()
        && is(to, &inside, folder)
        && rustix::fs::renameat(to, &inside, to, name).is_ok()
}

/// Moves what [`take_in`] wrongly took back to its place, unless something else is there now.
/// It then stays in [`PREVIOUS`], and the work folder with it.
fn put_back(work: &WorkDir, at: &File, name: &OsStr) {
    let inside = Path::new(PREVIOUS).join(name);
    let _ = renameat_with(work.folder(), &inside, at, name, RenameFlags::NOREPLACE);
}

#[cfg(test)]
mod tests {
    use super::{Here, put_back, remove_aside, sweep_beside, sweep_with, take_in};
    use crate::update::folder::open;
    use crate::update::work::WorkDir;
    use std::cell::Cell;
    use std::ffi::OsStr;
    use std::fs::{File, Permissions, TryLockError};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    const MINUTES: Duration = Duration::from_secs(2 * 60);
    const DAYS: Duration = Duration::from_secs(25 * 60 * 60);
    const WORK: &str = ".dbento-update-1.2.3-42-1a2b-0";
    const OLD_WORK: &str = ".dbento-update-1.2.3";
    const ASIDE: &str = ".dbento-old-1.2.3.app";

    /// A folder with the running app in it, swept as if some time had passed.
    struct Disk {
        dir: tempfile::TempDir,
        bundle: PathBuf,
    }

    fn app(path: &Path) {
        std::fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
        std::fs::write(path.join("Contents/MacOS/dbento-app"), b"exe").unwrap();
        std::fs::write(path.join("Contents/Info.plist"), b"plist").unwrap();
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn lock(folder: &File) -> Result<(), TryLockError> {
        folder.try_lock()
    }

    impl Disk {
        fn new() -> Disk {
            let dir = tempfile::tempdir().unwrap();
            let bundle = dir.path().join("Dbento.app");
            app(&bundle);
            Disk { dir, bundle }
        }

        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// A work folder as `WorkDir` makes it, holding an unpacked app.
        fn work(&self, name: &str) -> PathBuf {
            let path = self.at(name);
            app(&path.join("Dbento.app"));
            chmod(&path, 0o700);
            path
        }

        fn here(&self, later: Duration) -> Here<'static> {
            let top = std::fs::metadata(self.dir.path()).unwrap();
            Here {
                now: SystemTime::now() + later,
                uid: top.uid(),
                dev: top.dev(),
                lock: &lock,
            }
        }

        fn sweep(&self, later: Duration) -> bool {
            sweep_with(&self.bundle, &self.here(later))
        }

        /// Sweeps a day later: `path` is still there and is not waited for.
        #[track_caller]
        fn keeps(&self, path: &Path) {
            assert!(!self.sweep(DAYS), "waits for {path:?}");
            assert!(std::fs::symlink_metadata(path).is_ok(), "removed {path:?}");
        }
    }

    // One leftover for each moment an install can be cut at.
    #[test]
    fn what_a_cut_off_install_leaves_is_swept() {
        let d = Disk::new();
        for (name, what) in [
            (WORK, "just made"),
            (".dbento-update-1.2.3-42-1a2b-1", "unpacking"),
            (".dbento-update-1.2.3-42-1a2b-2", "unpacked, or exchanged"),
            (".dbento-update-1.2.3-42-1a2b-3", "after two renames"),
            (".dbento-update-1.2.3-42-1a2b-4", "failed two renames"),
            (OLD_WORK, "of an older version"),
            (ASIDE, "of an older version"),
        ] {
            let path = d.at(name);
            match what {
                "just made" | "failed two renames" => std::fs::create_dir(&path).unwrap(),
                "unpacking" => std::fs::create_dir_all(path.join("Dbento.app/Contents")).unwrap(),
                "after two renames" => app(&path.join("previous/Dbento.app")),
                _ if name == ASIDE => app(&path),
                _ => app(&path.join("Dbento.app")),
            }
            if what == "failed two renames" {
                std::fs::create_dir(path.join("previous")).unwrap();
            }
            if name != ASIDE {
                chmod(&path, 0o700);
            }
            assert!(!d.sweep(DAYS), "{name}: {what}");
            assert!(!path.exists(), "{name}: {what}");
        }
        let left: Vec<_> = std::fs::read_dir(d.dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(d.at("Dbento.app/Contents/Info.plist").exists());
    }

    // A setgid folder passes the bit on to what is made in it.
    #[test]
    fn the_setgid_bit_of_a_shared_folder_does_not_matter() {
        let d = Disk::new();
        let work = d.work(WORK);
        chmod(&work, 0o2700);
        assert!(!d.sweep(DAYS));
        assert!(!work.exists());
    }

    #[test]
    fn a_name_that_only_looks_like_ours_is_kept() {
        for name in [
            ".dbento-update-1.2.3-backup",
            ".dbento-update-1.2.3-42-1a2b",
            ".dbento-update-1.2.3-42-1a2b-0-1",
            ".dbento-update-1.2.3-42-1a2b-0.bak",
            ".dbento-update-1.2.3-42-xyz-0",
            ".dbento-update-1.2.3-42-1A2B-0",
            ".dbento-update-1.2.3--1a2b-0",
            ".dbento-update-1.2-42-1a2b-0",
            ".dbento-update-1.2.3.4",
            ".dbento-update-",
            "dbento-update-1.2.3-42-1a2b-0",
            ".dbento-old-1.2.3",
            ".dbento-old-1.2.x.app",
            ".dbento-old-1.2.3.app.app",
        ] {
            let d = Disk::new();
            // Right in every other way, as a work folder and as an app put aside.
            d.keeps(&d.work(name));
            let d = Disk::new();
            app(&d.at(name));
            d.keeps(&d.at(name));
        }
    }

    #[test]
    fn a_link_is_kept_and_not_followed() {
        for name in [WORK, OLD_WORK, ASIDE] {
            let d = Disk::new();
            let target = d.work("elsewhere");
            app(&target.join("previous/Dbento.app"));
            if name == ASIDE {
                app(&d.at("other"));
                std::os::unix::fs::symlink(d.at("other"), d.at(name)).unwrap();
            } else {
                std::os::unix::fs::symlink(&target, d.at(name)).unwrap();
            }
            d.keeps(&d.at(name));
            assert!(target.join("previous/Dbento.app/Contents").exists());
            assert!(!d.at("other").exists() || d.at("other/Contents/Info.plist").exists());
        }
    }

    #[test]
    fn a_file_with_the_name_is_kept() {
        let d = Disk::new();
        std::fs::write(d.at(WORK), b"x").unwrap();
        d.keeps(&d.at(WORK));
    }

    #[test]
    fn another_users_folder_is_kept() {
        for name in [WORK, ASIDE] {
            let d = Disk::new();
            let path = if name == ASIDE {
                app(&d.at(name));
                d.at(name)
            } else {
                d.work(name)
            };
            let mut here = d.here(DAYS);
            here.uid += 1;
            assert!(!sweep_with(&d.bundle, &here));
            assert!(path.exists(), "{name}");
        }
    }

    #[test]
    fn a_folder_on_another_disk_is_kept() {
        let d = Disk::new();
        let work = d.work(WORK);
        let mut here = d.here(DAYS);
        here.dev += 1;
        assert!(!sweep_with(&d.bundle, &here));
        assert!(work.exists());
    }

    #[test]
    fn a_work_folder_others_may_enter_is_kept() {
        let d = Disk::new();
        let work = d.work(WORK);
        chmod(&work, 0o755);
        d.keeps(&work);
    }

    #[test]
    fn a_work_folder_with_anything_else_in_it_is_kept() {
        type Add = fn(&Path);
        let adds: [(&str, Add); 11] = [
            ("a folder named .DS_Store", |w| {
                std::fs::create_dir(w.join(".DS_Store")).unwrap();
            }),
            ("a linked .DS_Store", |w| {
                std::os::unix::fs::symlink("/tmp", w.join(".DS_Store")).unwrap();
            }),
            ("a file nearly named .DS_Store", |w| {
                std::fs::write(w.join(".DS_Store2"), b"x").unwrap();
            }),
            ("a folder named .DS_Store beside an app put aside", |w| {
                app(&w.join("previous/Dbento.app"));
                std::fs::create_dir(w.join("previous/.DS_Store")).unwrap();
            }),
            ("a file", |w| std::fs::write(w.join("notes"), b"x").unwrap()),
            ("a folder", |w| {
                std::fs::create_dir(w.join("notes")).unwrap()
            }),
            ("a second app", |w| app(&w.join("Other.app"))),
            ("a file named like an app", |w| {
                std::fs::remove_dir_all(w.join("Dbento.app")).unwrap();
                std::fs::write(w.join("Dbento.app"), b"x").unwrap();
            }),
            ("a linked app", |w| {
                std::fs::remove_dir_all(w.join("Dbento.app")).unwrap();
                std::os::unix::fs::symlink("/tmp", w.join("Dbento.app")).unwrap();
            }),
            ("a file named previous", |w| {
                std::fs::write(w.join("previous"), b"x").unwrap();
            }),
            ("more than an app put aside", |w| {
                app(&w.join("previous/Dbento.app"));
                std::fs::write(w.join("previous/notes"), b"x").unwrap();
            }),
        ];
        for (what, add) in adds {
            let d = Disk::new();
            let work = d.work(WORK);
            add(&work);
            assert!(!d.sweep(DAYS), "{what}");
            assert!(work.exists(), "{what}");
        }
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_kept() {
        if rustix::process::geteuid().is_root() {
            return; // root reads every folder
        }
        let d = Disk::new();
        let work = d.work(WORK);
        app(&work.join("previous/Dbento.app"));
        chmod(&work.join("previous"), 0o000);
        let waits = d.sweep(DAYS);
        let kept = work.join("previous").exists();
        if kept {
            chmod(&work.join("previous"), 0o700);
        }
        assert!(kept && !waits);
        assert!(work.join("Dbento.app/Contents/Info.plist").exists());
        assert!(
            work.join("previous/Dbento.app/Contents/Info.plist")
                .exists()
        );
    }

    // The one case that is waited for besides a young folder: another copy uses it now.
    #[test]
    fn a_folder_another_copy_holds_is_kept_until_it_is_let_go() {
        for name in [WORK, OLD_WORK, ASIDE] {
            let d = Disk::new();
            let path = if name == ASIDE {
                app(&d.at(name));
                d.at(name)
            } else {
                d.work(name)
            };
            let holder = File::open(&path).unwrap();
            holder.lock().unwrap();
            assert!(d.sweep(DAYS), "{name}");
            assert!(path.exists(), "{name}");
            holder.unlock().unwrap();
            assert!(!d.sweep(DAYS), "{name}");
            assert!(!path.exists(), "{name}");
        }
    }

    #[test]
    fn a_disk_without_locks_keeps_everything() {
        let d = Disk::new();
        let work = d.work(WORK);
        let mut here = d.here(DAYS);
        here.lock = &|_| Err(TryLockError::Error(std::io::ErrorKind::Unsupported.into()));
        assert!(!sweep_with(&d.bundle, &here));
        assert!(work.exists());
    }

    // Between looking at the folder and holding it, another one can take its place.
    #[test]
    fn a_folder_that_was_replaced_before_it_was_locked_is_kept() {
        let d = Disk::new();
        let work = d.work(WORK);
        let swap = |folder: &File| {
            std::fs::rename(&work, d.at("away")).unwrap();
            d.work(WORK);
            folder.try_lock()
        };
        let here = Here {
            lock: &swap,
            ..d.here(DAYS)
        };
        assert!(!sweep_with(&d.bundle, &here));
        assert!(work.join("Dbento.app/Contents").exists());
        assert!(d.at("away/Dbento.app/Contents").exists());
    }

    // What was fine before the lock may not be after it.
    #[test]
    fn a_folder_that_changed_before_it_was_locked_is_kept() {
        let d = Disk::new();
        let work = d.work(WORK);
        let add = |folder: &File| {
            std::fs::write(work.join("notes"), b"x").unwrap();
            folder.try_lock()
        };
        let here = Here {
            lock: &add,
            ..d.here(DAYS)
        };
        assert!(!sweep_with(&d.bundle, &here));
        assert!(work.join("notes").exists());
    }

    // Its owner may be about to lock it, so it is not even locked for a look.
    #[test]
    fn a_young_folder_is_kept_unlocked_and_waited_for() {
        let locks = Cell::new(0);
        let count = |folder: &File| {
            locks.set(locks.get() + 1);
            folder.try_lock()
        };
        // Folders of older versions were never locked, so they are young for a day.
        for (name, later) in [
            (WORK, Duration::from_secs(30)),
            (OLD_WORK, MINUTES),
            (ASIDE, MINUTES),
        ] {
            let d = Disk::new();
            let path = if name == ASIDE {
                app(&d.at(name));
                d.at(name)
            } else {
                d.work(name)
            };
            let here = Here {
                lock: &count,
                ..d.here(later)
            };
            assert!(sweep_with(&d.bundle, &here), "{name}");
            assert!(path.exists(), "{name}");
        }
        assert_eq!(locks.get(), 0o000);
        let d = Disk::new();
        let work = d.work(WORK);
        assert!(!d.sweep(MINUTES));
        assert!(!work.exists());
    }

    // A clock that ran ahead says nothing about a folder's age.
    #[test]
    fn a_folder_dated_in_the_future_is_kept() {
        let d = Disk::new();
        let work = d.work(WORK);
        let ahead = SystemTime::now() + 2 * DAYS;
        File::open(&work).unwrap().set_modified(ahead).unwrap();
        d.keeps(&work);
    }

    // A kill between the two renames leaves the only app in `previous`.
    #[test]
    fn an_app_put_aside_is_kept_while_none_stands_in_its_place() {
        let d = Disk::new();
        let work = d.work(WORK);
        app(&work.join("previous/Other.app"));
        d.keeps(&work.join("previous/Other.app/Contents/Info.plist"));
        // Half an app in its place is not enough.
        std::fs::create_dir_all(d.at("Other.app/Contents")).unwrap();
        d.keeps(&work.join("previous/Other.app/Contents/Info.plist"));
        app(&d.at("Other.app"));
        assert!(!d.sweep(DAYS));
        assert!(!work.exists());
    }

    #[test]
    fn nothing_goes_while_the_running_app_is_not_in_place() {
        for name in [WORK, OLD_WORK, ASIDE] {
            let d = Disk::new();
            let path = if name == ASIDE {
                app(&d.at(name));
                d.at(name)
            } else {
                d.work(name)
            };
            std::fs::remove_file(d.bundle.join("Contents/MacOS/dbento-app")).unwrap();
            d.keeps(&path);
            std::fs::remove_dir_all(&d.bundle).unwrap();
            d.keeps(&path);
        }
    }

    #[test]
    fn an_old_folder_that_is_not_an_app_is_kept() {
        for missing in ["Contents/Info.plist", "Contents/MacOS/dbento-app"] {
            let d = Disk::new();
            app(&d.at(ASIDE));
            std::fs::remove_file(d.at(ASIDE).join(missing)).unwrap();
            d.keeps(&d.at(ASIDE));
        }
    }

    // Someone may start the copy an old version put aside.
    #[test]
    fn the_running_app_itself_is_never_a_leftover() {
        let d = Disk::new();
        let bundle = d.at(ASIDE);
        app(&bundle);
        assert!(!sweep_with(&bundle, &d.here(DAYS)));
        assert!(bundle.join("Contents/Info.plist").exists());
    }

    #[test]
    fn a_leftover_that_cannot_be_deleted_stays_and_does_not_stop_the_rest() {
        if rustix::process::geteuid().is_root() {
            return; // root deletes everything
        }
        let d = Disk::new();
        let stuck: Vec<PathBuf> = [0, 9]
            .map(|n| {
                let work = d.work(&format!(".dbento-update-1.2.3-42-1a2b-{n}"));
                chmod(&work.join("Dbento.app/Contents/MacOS"), 0o000);
                work
            })
            .to_vec();
        let loose = d.work(".dbento-update-1.2.3-42-1a2b-5");
        let waits = d.sweep(DAYS);
        for work in &stuck {
            chmod(&work.join("Dbento.app/Contents/MacOS"), 0o755);
        }
        assert!(!waits, "it would be tried at every start");
        assert!(!loose.exists());
        assert!(stuck.iter().all(|w| w.exists()));
    }

    #[test]
    fn a_real_sweep_waits_for_a_folder_just_made() {
        let d = Disk::new();
        let work = d.work(WORK);
        assert!(sweep_beside(&d.bundle));
        assert!(work.exists());
        std::fs::remove_dir_all(&work).unwrap();
        assert!(!sweep_beside(&d.bundle));
    }

    // Half of it gone, the old app is no longer an app, so it must be known by other means.
    #[test]
    fn an_old_app_only_partly_removed_is_still_swept_later() {
        if rustix::process::geteuid().is_root() {
            return; // root deletes everything
        }
        let d = Disk::new();
        app(&d.at(ASIDE));
        chmod(&d.at(ASIDE).join("Contents/MacOS"), 0o500);
        std::fs::create_dir(d.at(ASIDE).join("Contents/shut")).unwrap();
        std::fs::write(d.at(ASIDE).join("Contents/shut/file"), b"x").unwrap();
        chmod(&d.at(ASIDE).join("Contents/shut"), 0o000);
        assert!(!d.sweep(DAYS));
        assert!(!d.at(ASIDE).exists());
        let work = std::fs::read_dir(d.dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| *p != d.bundle)
            .unwrap();
        chmod(&work.join(ASIDE).join("Contents/shut"), 0o700);
        assert!(!d.sweep(DAYS));
        assert!(!work.exists());
        assert!(d.bundle.join("Contents/Info.plist").exists());
    }

    // Finder leaves this file in every folder it shows.
    #[test]
    fn a_finder_file_does_not_keep_a_leftover() {
        let d = Disk::new();
        let work = d.work(WORK);
        app(&work.join("previous/Other.app"));
        std::fs::write(work.join(".DS_Store"), b"x").unwrap();
        std::fs::write(work.join("previous/.DS_Store"), b"x").unwrap();
        d.keeps(&work.join("previous/Other.app/Contents/Info.plist"));
        app(&d.at("Other.app"));
        assert!(!d.sweep(DAYS));
        assert!(!work.exists());
        let work = d.at(WORK);
        std::fs::create_dir_all(work.join("previous")).unwrap();
        std::fs::write(work.join("previous/.DS_Store"), b"x").unwrap();
        chmod(&work, 0o700);
        assert!(!d.sweep(DAYS));
        assert!(!work.exists());
    }

    /// An old app that was checked, after which an older Dbento cleared it and moved the
    /// installed app, the only one now, to its name.
    fn replaced_after_the_check() -> (Disk, File, File) {
        let d = Disk::new();
        app(&d.at(ASIDE));
        let at = File::open(d.dir.path()).unwrap();
        let checked = open(&at, ASIDE).unwrap();
        std::fs::remove_dir_all(d.at(ASIDE)).unwrap();
        std::fs::write(d.bundle.join("only"), b"x").unwrap();
        std::fs::rename(&d.bundle, d.at(ASIDE)).unwrap();
        (d, at, checked)
    }

    fn all(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_app_that_took_the_old_ones_name_after_the_check_goes_back() {
        let (d, at, checked) = replaced_after_the_check();
        remove_aside(d.dir.path(), &at, OsStr::new(ASIDE), &checked, "1.2.3");
        assert!(d.at(ASIDE).join("only").exists());
        assert_eq!(all(d.dir.path()), [ASIDE]);
    }

    // Its place can be taken in the meantime. Then the app stays in the work folder, where no
    // later sweep may remove it either.
    #[test]
    fn an_app_that_cannot_go_back_is_kept_for_good() {
        let (d, at, checked) = replaced_after_the_check();
        let work = WorkDir::create(d.dir.path(), "1.2.3").unwrap();
        assert!(!take_in(&work, &at, OsStr::new(ASIDE), &checked));
        std::fs::create_dir(d.at(ASIDE)).unwrap();
        put_back(&work, &at, OsStr::new(ASIDE));
        assert_eq!(all(&d.at(ASIDE)), [""; 0], "what came to its place stays");
        let kept = work.path().join("previous").join(ASIDE);
        drop(work);
        assert!(kept.join("only").exists());
        app(&d.bundle);
        d.keeps(&kept.join("only"));
    }

    #[test]
    fn the_checked_folder_itself_is_taken_in() {
        let d = Disk::new();
        app(&d.at(ASIDE));
        let at = File::open(d.dir.path()).unwrap();
        let checked = open(&at, ASIDE).unwrap();
        let work = WorkDir::create(d.dir.path(), "1.2.3").unwrap();
        assert!(take_in(&work, &at, OsStr::new(ASIDE), &checked));
        // Not in `previous`, or a cut-off removal would be kept for good.
        assert!(work.path().join(ASIDE).join("Contents/Info.plist").exists());
        assert!(!d.at(ASIDE).exists());
    }
}
