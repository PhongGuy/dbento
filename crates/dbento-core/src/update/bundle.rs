//! Installing a `.app` update: a guarded tarball extraction beside the bundle, then the swap.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::InstallError;
#[cfg(unix)]
use super::swap::{UNSUPPORTED, swap};
use super::work::WorkDir;

/// A new app unpacked beside the one it replaces, in a work folder that goes with this value.
#[derive(Debug)]
pub(super) struct Unpacked {
    work: WorkDir,
    app: OsString,
}

impl Unpacked {
    /// The unpacked app.
    pub(super) fn app(&self) -> PathBuf {
        self.work.path().join(&self.app)
    }

    /// Puts the app in the place of `bundle`, under `bundle`'s own name. Any failure leaves
    /// `bundle` as it was, or names where the old app is if it could not be put back.
    pub(super) fn install(self, bundle: &Path) -> Result<(), InstallError> {
        self.install_with(bundle, swap)
    }

    /// [`Self::install`] with the swap passed in.
    fn install_with(
        mut self,
        bundle: &Path,
        swap: impl FnOnce(&WorkDir, &Path, &Path) -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        if self.work.path().parent() != bundle.parent() {
            return Err(InstallError::Io {
                path: self.app(),
                message: "the update was not unpacked beside the install target".into(),
            });
        }
        check_bundle(bundle)?;
        swap(&self.work, Path::new(&self.app), bundle)?;
        self.work.spend();
        Ok(())
    }
}

/// Extracts the `.app` tarball at `archive` into a new work folder beside `bundle` and writes
/// it through to the disk. The archive must be a regular file in `bundle`'s directory, and is
/// removed whether this succeeds or not. `bundle` is not touched.
pub(super) fn unpack_bundle(
    archive: &Path,
    version: &str,
    bundle: &Path,
) -> Result<Unpacked, InstallError> {
    let result = unpack_beside(archive, version, bundle);
    // Removing a link removes only the link, and a directory is never removed here.
    if archive != bundle {
        let _ = std::fs::remove_file(archive);
    }
    result
}

fn unpack_beside(archive: &Path, version: &str, bundle: &Path) -> Result<Unpacked, InstallError> {
    let parent = bundle.parent().filter(|d| !d.as_os_str().is_empty());
    let beside = parent.is_some() && archive.parent() == parent && archive != bundle;
    let regular = std::fs::symlink_metadata(archive).is_ok_and(|m| m.is_file());
    let Some(parent) = parent.filter(|_| beside && regular) else {
        return Err(refused(
            archive,
            "the staged update is not a file beside the install target",
        ));
    };
    check_bundle(bundle)?;
    let work = WorkDir::create(parent, version).map_err(|e| failed(parent, bundle, e))?;
    let app = extract_bundle(archive, work.path())?;
    sync_tree(work.path()).map_err(|e| failed(work.path(), bundle, e))?;
    Ok(Unpacked { work, app })
}

/// Whether the app at `bundle` can be replaced: it is a folder, and the user can write to it
/// and to the folder it is in. [`InstallError::NotWritable`] names the one that refuses.
pub(super) fn check_bundle(bundle: &Path) -> Result<(), InstallError> {
    if !std::fs::symlink_metadata(bundle).is_ok_and(|m| m.is_dir()) {
        return Err(InstallError::Io {
            path: bundle.to_path_buf(),
            message: "there is no app here to update".into(),
        });
    }
    // Replacing the app moves it to another folder, which changes the app's folder as well.
    #[cfg(unix)]
    for path in bundle.parent().into_iter().chain([bundle]) {
        use rustix::{fs::Access, io::Errno};
        match rustix::fs::access(path, Access::WRITE_OK | Access::EXEC_OK) {
            Ok(()) => {}
            Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => {
                return Err(InstallError::NotWritable(path.to_path_buf()));
            }
            Err(e) => return Err(failed(path, bundle, e.into())),
        }
    }
    Ok(())
}

/// App bundles are installed on macOS only; Linux compiles the same code to test it.
#[cfg(not(unix))]
fn swap(_work: &WorkDir, _new: &Path, bundle: &Path) -> Result<(), InstallError> {
    let unsupported = std::io::Error::from(ErrorKind::Unsupported);
    Err(failed(bundle, bundle, unsupported))
}

/// Writes every file and folder under `dir` through to the disk, so the old app is not
/// deleted before the new one is stored. A disk that cannot do that is not an error, and what
/// its own mode closes to the user is skipped.
#[cfg(unix)]
fn sync_tree(dir: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        // The entry's own type, so a link is never followed.
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            sync(&entry.path())?;
        }
    }
    sync(dir)
}

#[cfg(unix)]
fn sync(path: &Path) -> std::io::Result<()> {
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return Ok(()),
        file => file?,
    };
    match file.sync_all() {
        Err(e)
            if rustix::io::Errno::from_io_error(&e).is_some_and(|e| UNSUPPORTED.contains(&e)) =>
        {
            Ok(())
        }
        done => done,
    }
}

#[cfg(not(unix))]
fn sync_tree(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Unpacks the gzip tarball at `archive` into the empty folder `work` and returns the name of
/// the bundle it holds: the first entry's top-level directory. Errors name the archive.
fn extract_bundle(archive: &Path, work: &Path) -> Result<OsString, InstallError> {
    let bad = |message: String| InstallError::Io {
        path: archive.to_path_buf(),
        message,
    };
    let file = std::fs::File::open(archive).map_err(|e| bad(plain(&e)))?;
    // Permissions are not preserved, so tar keeps only 0o777 and drops setuid bits; the mask
    // also clears group and other write, so no installed file is writable by others.
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    tar.set_mask(0o022);
    let mut top: Option<OsString> = None;
    for entry in tar.entries().map_err(|e| bad(plain(&e)))? {
        let mut entry = entry.map_err(|e| bad(plain(&e)))?;
        check_entry(&entry, &mut top).map_err(|m| bad(m.into()))?;
        if !entry.unpack_in(work).map_err(|e| bad(plain(&e)))? {
            return Err(bad("the update has a path outside its bundle".into()));
        }
    }
    top.filter(|t| std::fs::symlink_metadata(work.join(t)).is_ok_and(|m| m.is_dir()))
        .ok_or_else(|| bad("the update holds no bundle directory".into()))
}

/// Refuses an entry that could write outside the bundle or replace it: tar's `unpack_in`
/// strips a leading `/`, skips `..` silently and never checks a link's target. The first
/// entry must be the `*.app` directory, recorded in `top`; every later entry lies inside it.
fn check_entry<R: std::io::Read>(
    entry: &tar::Entry<'_, R>,
    top: &mut Option<OsString>,
) -> Result<(), &'static str> {
    use std::path::Component;
    // Every component plain, so a path or link target can only go down.
    let normal = |p: &Path| -> Option<Vec<OsString>> {
        let parts: Option<Vec<OsString>> = p
            .components()
            .map(|c| match c {
                Component::Normal(n) => Some(n.to_os_string()),
                Component::Prefix(_)
                | Component::RootDir
                | Component::CurDir
                | Component::ParentDir => None,
            })
            .collect();
        parts.filter(|v| !v.is_empty())
    };
    let inside = |parts: &[OsString], top: &Option<OsString>| {
        parts.len() > 1 && top.as_ref() == parts.first()
    };
    let path = entry
        .path()
        .map_err(|_| "the update has an unreadable path")?;
    let parts = normal(&path).ok_or("the update has a path outside its bundle")?;
    let kind = entry.header().entry_type();
    let Some(first) = parts.first() else {
        return Err("the update has an empty path");
    };
    if top.is_none() {
        let name = first.to_string_lossy();
        if !kind.is_dir() || parts.len() != 1 || !name.ends_with(".app") {
            return Err("the update does not start with an app bundle directory");
        }
        *top = Some(first.clone());
        return Ok(());
    }
    if !inside(&parts, top) {
        return Err("the update has a path outside its bundle");
    }
    if kind.is_dir() || kind.is_file() {
        return Ok(());
    }
    if !(kind.is_symlink() || kind.is_hard_link()) {
        return Err("the update has an entry that is not a file, directory or link");
    }
    let target = entry
        .link_name()
        .ok()
        .flatten()
        .ok_or("the update has a link without a target")?;
    // A symlink resolves from its own directory, a hard link from the archive root. Symlink
    // targets with `..` are refused, so a bundle linking upward would need this rule revisited.
    let ok = match normal(&target) {
        Some(_) if kind.is_symlink() => true,
        Some(t) => inside(&t, top),
        None => false,
    };
    if ok {
        Ok(())
    } else {
        Err("the update has a link that leaves its bundle")
    }
}

/// The install error for an I/O failure at `path`: a refused permission is
/// [`InstallError::NotWritable`] naming `target`'s directory, anything else is
/// [`InstallError::Io`].
pub(crate) fn failed(path: &Path, target: &Path, e: std::io::Error) -> InstallError {
    if e.kind() == ErrorKind::PermissionDenied {
        let dir = target.parent().unwrap_or(target);
        return InstallError::NotWritable(dir.to_path_buf());
    }
    InstallError::Io {
        path: path.to_path_buf(),
        message: plain(&e),
    }
}

/// The error for a staged update at `path` that cannot be used because of `why`, or because
/// it is no longer there.
pub(super) fn refused(path: &Path, why: &str) -> InstallError {
    let gone = std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound);
    InstallError::Io {
        path: path.to_path_buf(),
        message: if gone { GONE } else { why }.to_owned(),
    }
}

pub(super) const GONE: &str = "the downloaded update is no longer there";

/// What failed, in plain words for what a user can do something about and in the system's own
/// for the rest.
fn plain(e: &std::io::Error) -> String {
    let is = |kinds: &[ErrorKind]| kinds.contains(&e.kind());
    // std has no kind for Windows' sharing violation.
    let shared = cfg!(windows) && e.raw_os_error() == Some(32);
    if is(&[ErrorKind::ReadOnlyFilesystem]) {
        "the disk is read-only".into()
    } else if is(&[ErrorKind::StorageFull, ErrorKind::QuotaExceeded]) {
        "the disk is full".into()
    } else if shared || is(&[ErrorKind::ResourceBusy, ErrorKind::ExecutableFileBusy]) {
        "another program is using it".into()
    } else {
        e.to_string()
    }
}

#[cfg(test)]
mod wording_tests {
    use super::failed;
    use crate::update::InstallError;
    use std::io::{Error, ErrorKind};
    use std::path::Path;

    fn message(e: Error) -> String {
        let at = Path::new("/apps/Dbento.AppImage");
        let got = failed(at, at, e);
        let InstallError::Io { path, message } = got else {
            panic!("{got:?}")
        };
        assert_eq!(path, at);
        message
    }

    #[test]
    fn a_failure_the_user_can_fix_is_said_in_plain_words() {
        for (kind, words) in [
            (ErrorKind::ReadOnlyFilesystem, "the disk is read-only"),
            (ErrorKind::StorageFull, "the disk is full"),
            (ErrorKind::QuotaExceeded, "the disk is full"),
            (ErrorKind::ResourceBusy, "another program is using it"),
            (ErrorKind::ExecutableFileBusy, "another program is using it"),
        ] {
            assert_eq!(message(kind.into()), words, "{kind:?}");
        }
        assert_eq!(message(Error::other("odd")), "odd");
    }

    // Windows' sharing violation; elsewhere the number means something else.
    #[test]
    fn a_file_windows_says_is_open_is_said_to_be_in_use() {
        let said = message(Error::from_raw_os_error(32));
        assert_eq!(said == "another program is using it", cfg!(windows));
    }
}

// Two attributes, not `all(test, unix)`: clippy's allow-unwrap-in-tests matches only `cfg(test)`.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::{failed, unpack_bundle};
    use crate::update::InstallError;
    use std::fs::Permissions;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    const V: &str = "99.0.0";

    fn install_bundle(archive: &Path, version: &str, bundle: &Path) -> Result<(), InstallError> {
        unpack_bundle(archive, version, bundle)?.install(bundle)
    }

    #[derive(Clone, Copy)]
    enum E<'a> {
        Dir(&'a str),
        DirMode(&'a str, u32),
        File(&'a str, &'a [u8], u32),
        Link(&'a str, &'a str),
        Hard(&'a str, &'a str),
    }

    // Names are written raw, so absolute and `..` paths reach the archive as an attacker's would.
    fn tarball(entries: &[E]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for e in entries {
            let (name, kind, link, data, mode): (&str, tar::EntryType, &str, &[u8], u32) = match *e
            {
                E::Dir(n) => (n, tar::EntryType::Directory, "", &[][..], 0o755),
                E::DirMode(n, m) => (n, tar::EntryType::Directory, "", &[][..], m),
                E::File(n, d, m) => (n, tar::EntryType::Regular, "", d, m),
                E::Link(n, t) => (n, tar::EntryType::Symlink, t, &[][..], 0o777),
                E::Hard(n, t) => (n, tar::EntryType::Link, t, &[][..], 0o644),
            };
            let mut h = tar::Header::new_gnu();
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
            h.set_entry_type(kind);
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_cksum();
            b.append(&h, data).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&b.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    // A bundle with a framework-style `Versions/Current -> A` link, as real bundles carry.
    fn good(top: &str) -> Vec<u8> {
        let p = |rest: &str| format!("{top}/{rest}");
        let (root, contents, macos) = (p(""), p("Contents/"), p("Contents/MacOS/"));
        let (exe, plist) = (p("Contents/MacOS/dbento-app"), p("Contents/Info.plist"));
        let (versions, a, current) = (
            p("Contents/Versions/"),
            p("Contents/Versions/A/"),
            p("Contents/Versions/Current"),
        );
        tarball(&[
            E::Dir(&root),
            E::Dir(&contents),
            E::Dir(&macos),
            E::File(&exe, b"new exe", 0o755),
            E::File(&plist, b"new plist", 0o644),
            E::Dir(&versions),
            E::Dir(&a),
            E::Link(&current, "A"),
        ])
    }

    fn bundle_in(dir: &Path) -> PathBuf {
        let bundle = dir.join("Dbento.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/dbento-app"), b"old exe").unwrap();
        std::fs::write(bundle.join("Contents/Info.plist"), b"old plist").unwrap();
        bundle
    }

    fn old_exe(bundle: &Path) -> Vec<u8> {
        std::fs::read(bundle.join("Contents/MacOS/dbento-app")).unwrap()
    }

    // The archive as `download` stages it: beside the bundle, under the staged name.
    fn archive_in(dir: &Path, body: &[u8]) -> PathBuf {
        let path = dir.join(format!("dbento-update-{V}.app.tar.gz"));
        std::fs::write(&path, body).unwrap();
        path
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
    }

    // Restores a directory's mode even when an assertion panics first.
    struct ModeGuard(PathBuf);
    impl ModeGuard {
        fn set(p: &Path, mode: u32) -> ModeGuard {
            std::fs::set_permissions(p, Permissions::from_mode(mode)).unwrap();
            ModeGuard(p.to_path_buf())
        }
    }
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn a_bundle_is_extracted_beside_and_swapped_in() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let archive = archive_in(dir.path(), &good("Dbento.app"));
        assert_eq!(install_bundle(&archive, V, &bundle), Ok(()));
        assert_eq!(old_exe(&bundle), b"new exe");
        assert_eq!(mode(&bundle.join("Contents/MacOS/dbento-app")), 0o755);
        let link = std::fs::read_link(bundle.join("Contents/Versions/Current")).unwrap();
        assert_eq!(link, PathBuf::from("A"));
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
    }

    #[test]
    fn the_installed_bundle_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let archive = archive_in(dir.path(), &good("Other.app"));
        install_bundle(&archive, V, &bundle).unwrap();
        assert_eq!(
            std::fs::read(bundle.join("Contents/Info.plist")).unwrap(),
            b"new plist"
        );
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
    }

    #[test]
    fn a_damaged_archive_is_refused_and_leaves_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        for body in [b"not a tarball".to_vec(), tarball(&[])] {
            let archive = archive_in(dir.path(), &body);
            let got = install_bundle(&archive, V, &bundle);
            assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
            assert_eq!(old_exe(&bundle), b"old exe");
            assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
        }
    }

    #[test]
    fn an_archive_not_beside_the_bundle_is_refused() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let bundle = bundle_in(dir.path());
        let archive = archive_in(other.path(), &good("Dbento.app"));
        let got = install_bundle(&archive, V, &bundle);
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(old_exe(&bundle), b"old exe");
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
        assert!(!archive.exists(), "the refused archive is removed");
    }

    #[test]
    fn an_unwritable_parent_refuses_the_install_and_keeps_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let archive = archive_in(dir.path(), &good("Dbento.app"));
        let guard = ModeGuard::set(dir.path(), 0o555);
        if std::fs::write(dir.path().join("probe"), b"").is_ok() {
            return; // running as root, which ignores directory permissions
        }
        let got = install_bundle(&archive, V, &bundle);
        drop(guard);
        assert_eq!(
            got,
            Err(InstallError::NotWritable(dir.path().to_path_buf()))
        );
        assert_eq!(old_exe(&bundle), b"old exe");
    }

    #[test]
    fn hostile_or_malformed_archives_are_refused_and_leave_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let outside = dir.path().join("evil");
        let abs = outside.to_str().unwrap().to_owned();
        let top = E::Dir("Dbento.app/");
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("absolute path", tarball(&[E::File(&abs, b"x", 0o644)])),
            (
                "parent dir",
                tarball(&[top, E::File("Dbento.app/../evil", b"x", 0o644)]),
            ),
            (
                "link up and out",
                tarball(&[top, E::Link("Dbento.app/Contents", "../../evil")]),
            ),
            (
                "link chain",
                tarball(&[
                    top,
                    E::Dir("Dbento.app/x/"),
                    E::Link("Dbento.app/x/l1", ".."),
                    E::Link("Dbento.app/x/l3", "l1/../.."),
                ]),
            ),
            (
                "absolute link",
                tarball(&[top, E::Link("Dbento.app/Contents", "/etc")]),
            ),
            (
                "hard link out",
                tarball(&[top, E::Hard("Dbento.app/x", "Dbento.app/../evil")]),
            ),
            (
                "absolute hard link",
                tarball(&[top, E::Hard("Dbento.app/x", "/etc/passwd")]),
            ),
            ("two bundles", tarball(&[top, E::Dir("Second.app/")])),
            (
                "bundle is a file",
                tarball(&[E::File("Dbento.app", b"x", 0o755)]),
            ),
            ("not a bundle", tarball(&[E::File("Dbento/x", b"x", 0o644)])),
        ];
        for (name, body) in cases {
            let archive = archive_in(dir.path(), &body);
            let got = install_bundle(&archive, V, &bundle);
            assert!(
                matches!(got, Err(InstallError::Io { .. })),
                "{name}: {got:?}"
            );
            assert!(!outside.exists(), "{name}: wrote outside");
            assert_eq!(old_exe(&bundle), b"old exe", "{name}");
            assert_eq!(leftovers(dir.path()), ["Dbento.app"], "{name}");
        }
    }

    #[test]
    fn setuid_and_group_or_other_write_bits_are_dropped_on_extraction() {
        for file_mode in [0o4755, 0o777] {
            let dir = tempfile::tempdir().unwrap();
            let bundle = bundle_in(dir.path());
            let body = tarball(&[
                E::Dir("Dbento.app/"),
                E::File("Dbento.app/tool", b"t", file_mode),
            ]);
            install_bundle(&archive_in(dir.path(), &body), V, &bundle).unwrap();
            assert_eq!(mode(&bundle.join("tool")), 0o755, "from {file_mode:o}");
        }
    }

    // A crash between the two renames of an earlier swap leaves the original only at the aside
    // path; a later install must not delete it while nothing is in place at the bundle path.
    #[test]
    fn the_aside_copy_is_kept_when_no_bundle_is_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Dbento.app");
        let aside = dir.path().join(format!(".dbento-old-{V}.app"));
        std::fs::create_dir(&aside).unwrap();
        std::fs::write(aside.join("marker"), b"original").unwrap();
        let got = install_bundle(&archive_in(dir.path(), &good("Dbento.app")), V, &bundle);
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(std::fs::read(aside.join("marker")).unwrap(), b"original");
        assert!(!bundle.exists());
    }

    // A bundle may carry a directory without owner write; cleanup must still remove it, or the
    // leftover work or aside directory blocks every later install of that version.
    #[test]
    fn read_only_directories_in_the_update_are_still_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let ro = |tail: &[E<'static>]| {
            let mut entries = vec![
                E::Dir("Dbento.app/"),
                E::File("Dbento.app/ro/f", b"f", 0o644),
                E::DirMode("Dbento.app/ro/", 0o555),
            ];
            entries.extend_from_slice(tail);
            tarball(&entries)
        };
        let got = install_bundle(
            &archive_in(dir.path(), &ro(&[E::Dir("Second.app/")])),
            V,
            &bundle,
        );
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
        for _ in 0..2 {
            install_bundle(&archive_in(dir.path(), &ro(&[])), V, &bundle).unwrap();
            assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
        }
        assert_eq!(mode(&bundle.join("ro")) & 0o777, 0o555);
    }

    // The new app must be in place at every look, however often the bundle is replaced.
    #[test]
    fn the_app_is_never_missing_while_it_is_replaced() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let done = AtomicBool::new(false);
        let missing = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let mut missing = 0_u32;
                while !done.load(Ordering::Relaxed) {
                    missing += u32::from(std::fs::symlink_metadata(&bundle).is_err());
                }
                missing
            });
            let results: Vec<_> = (0..500)
                .map(|_| install_bundle(&archive_in(dir.path(), &good("Dbento.app")), V, &bundle))
                .collect();
            done.store(true, Ordering::Relaxed);
            let missing = reader.join().unwrap();
            assert!(results.iter().all(Result::is_ok), "{results:?}");
            missing
        });
        assert_eq!(missing, 0, "looks that found no app");
    }

    // What a kill between the fallback's renames leaves: the only app is in the work folder.
    #[test]
    fn an_app_left_in_the_work_folder_is_kept_when_none_is_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Dbento.app");
        let kept = dir
            .path()
            .join(format!(".dbento-update-{V}/previous/Dbento.app"));
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("marker"), b"original").unwrap();
        let archive = archive_in(dir.path(), &good("Dbento.app"));
        let got = install_bundle(&archive, V, &bundle);
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(std::fs::read(kept.join("marker")).unwrap(), b"original");
        assert!(!archive.exists(), "the refused archive is removed");
    }

    #[test]
    fn an_original_that_could_not_go_back_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let archive = archive_in(dir.path(), &good("Dbento.app"));
        let mut kept = PathBuf::new();
        let unpacked = unpack_bundle(&archive, V, &bundle).unwrap();
        let got = unpacked.install_with(&bundle, |work, _, bundle| {
            kept = work.path().join("previous/Dbento.app");
            std::fs::create_dir(work.path().join("previous")).unwrap();
            std::fs::rename(bundle, &kept).unwrap();
            Err(failed(bundle, bundle, std::io::Error::other("cut")))
        });
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(old_exe(&kept), b"old exe");
    }

    // With a shared work folder the second copy emptied the first one's and unpacked over it,
    // so a half-written app could be swapped in.
    #[test]
    fn a_second_copy_does_not_touch_the_first_ones_new_app() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let first = archive_in(dir.path(), &good("Dbento.app"));
        let first = unpack_bundle(&first, V, &bundle).unwrap();
        let mut cut = good("Dbento.app");
        cut.truncate(cut.len() / 2);
        let second = archive_in(dir.path(), &cut);
        assert!(install_bundle(&second, V, &bundle).is_err());
        assert_eq!(
            old_exe(&first.app()),
            b"new exe",
            "the first copy's new app"
        );
        assert_eq!(first.install(&bundle), Ok(()));
        assert_eq!(old_exe(&bundle), b"new exe");
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
    }

    // The first copy is between the fallback's renames while the second unpacks and gives up.
    #[test]
    fn a_second_copy_does_not_delete_the_only_app() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let archive = archive_in(dir.path(), &good("Dbento.app"));
        let first = unpack_bundle(&archive, V, &bundle).unwrap();
        let mut kept = PathBuf::new();
        let got = first.install_with(&bundle, |work, _, bundle| {
            // The second copy's check passes just before the first one's rename.
            let archive = archive_in(dir.path(), &good("Dbento.app"));
            kept = work.path().join("previous/Dbento.app");
            std::fs::create_dir(work.path().join("previous")).unwrap();
            let second = unpack_bundle(&archive, V, bundle);
            std::fs::rename(bundle, &kept).unwrap();
            assert!(second.unwrap().install(bundle).is_err());
            Err(failed(bundle, bundle, std::io::Error::other("cut")))
        });
        assert!(got.is_err());
        assert_eq!(old_exe(&kept), b"old exe", "the only copy of the app");
    }

    #[test]
    fn an_app_unpacked_beside_another_target_is_refused() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (bundle, elsewhere) = (bundle_in(dir.path()), bundle_in(other.path()));
        let archive = archive_in(dir.path(), &good("Dbento.app"));
        let got = unpack_bundle(&archive, V, &bundle)
            .unwrap()
            .install(&elsewhere);
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(old_exe(&elsewhere), b"old exe");
        assert_eq!(old_exe(&bundle), b"old exe");
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
    }

    // Storing a file takes opening it, which its mode may forbid even its owner.
    #[test]
    fn an_update_with_a_file_or_folder_nobody_may_open_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_in(dir.path());
        let body = tarball(&[
            E::Dir("Dbento.app/"),
            E::File("Dbento.app/shut", b"x", 0o000),
            E::File("Dbento.app/tool", b"t", 0o755),
            E::DirMode("Dbento.app/closed/", 0o000),
        ]);
        let got = install_bundle(&archive_in(dir.path(), &body), V, &bundle);
        assert_eq!(got, Ok(()));
        assert_eq!(mode(&bundle.join("shut")), 0o000);
        assert_eq!(mode(&bundle.join("closed")), 0o000);
        assert_eq!(leftovers(dir.path()), ["Dbento.app"]);
    }
}
