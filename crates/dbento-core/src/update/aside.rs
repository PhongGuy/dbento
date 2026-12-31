//! Replacing a file on Windows, which cannot rename over one in use: the old file is moved
//! aside first. Every system compiles it for the tests.

use std::io;
use std::path::{Path, PathBuf};

use super::InstallError;
use super::bundle::failed;
use super::work::unique;

/// Puts the file `new` in the place of `target` through `rename`. The old file is moved aside
/// under a name with `version` in it and removed at the end, or put back when `new` cannot take its place; when that fails too,
/// the error names where it is.
pub(super) fn replace(
    new: &Path,
    version: &str,
    target: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), InstallError> {
    let mut old = target.as_os_str().to_owned();
    // A name of its own, so no file of the user's is in the way, and none a sweep removes.
    old.push(format!(".old-{}", unique(version)));
    let old = PathBuf::from(old);
    rename(target, &old).map_err(|e| failed(target, target, e))?;
    rename(new, target).map_err(|e| match rename(&old, target) {
        Ok(()) => failed(target, target, e),
        Err(restore) => InstallError::Io {
            message: format!(
                "{e}; the previous version could not be put back ({restore}) and is at {}",
                old.display()
            ),
            path: old.clone(),
        },
    })?;
    let _ = std::fs::remove_file(&old);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::replace;
    use crate::update::InstallError;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    const V: &str = "99.0.0";

    /// A folder with an install, a new release, and a file of the user's own beside them.
    struct Files {
        dir: tempfile::TempDir,
        target: PathBuf,
        new: PathBuf,
        own: PathBuf,
    }

    fn files() -> Files {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        Files {
            target: at("dbento.exe", "old"),
            new: at("new", "new"),
            own: at("dbento.exe.old", "the user's own"),
            dir,
        }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn count(f: &Files) -> usize {
        std::fs::read_dir(f.dir.path()).unwrap().count()
    }

    #[test]
    fn a_file_named_old_beside_the_install_is_not_ours_to_remove() {
        let f = files();
        let got = replace(&f.new, V, &f.target, |a, b| std::fs::rename(a, b));
        assert_eq!(got, Ok(()));
        assert_eq!(read(&f.target), "new");
        assert!(f.own.exists(), "the user's file was removed");
        assert_eq!(read(&f.own), "the user's own");
        assert_eq!(count(&f), 2, "the old version was left behind");
    }

    #[test]
    fn a_release_that_cannot_move_in_puts_the_old_one_back() {
        let f = files();
        std::fs::remove_file(&f.new).unwrap();
        let got = replace(&f.new, V, &f.target, |a, b| std::fs::rename(a, b));
        assert!(matches!(got, Err(InstallError::Io { .. })), "{got:?}");
        assert_eq!(read(&f.target), "old");
        assert!(f.own.exists(), "the user's file was removed");
        assert_eq!(count(&f), 2);
    }

    // The name must also be none a sweep removes, since it may be the only copy.
    #[test]
    fn an_old_version_that_cannot_go_back_is_kept_and_named() {
        let f = files();
        let renames = Cell::new(0);
        let got = replace(&f.new, V, &f.target, |a, b| {
            renames.set(renames.get() + 1);
            if renames.get() > 1 {
                return Err(std::io::Error::other("cut"));
            }
            std::fs::rename(a, b)
        });
        let Err(InstallError::Io { path, message }) = got else {
            panic!("{got:?}")
        };
        assert_eq!(renames.get(), 3, "aside, in, and back");
        assert_eq!(read(&path), "old");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert_ne!(path, f.own);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("dbento.exe.old-99.0.0-"), "{name}");
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let days = std::time::Duration::from_secs(3 * 24 * 60 * 60);
        file.set_modified(std::time::SystemTime::now() - days)
            .unwrap();
        drop(file);
        crate::update::staged::sweep_staged(f.dir.path());
        assert!(path.exists(), "a sweep removed the only copy");
    }
}
