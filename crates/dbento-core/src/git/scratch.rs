//! The folders git work happens in, or puts a copy in. What lies in one tells of the workspace's
//! files, private ones too, so nobody but the user may look into it.

use std::io;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

/// A new folder that on Unix nobody else can list or enter, from the moment it is there. Elsewhere
/// it goes by the permissions of the folder it is in. It is deleted when dropped.
pub(super) struct PrivateFolder(TempDir);

impl PrivateFolder {
    /// One in the user's temporary folder whose name starts with `prefix`.
    pub(super) fn named(prefix: &str) -> io::Result<PrivateFolder> {
        PrivateFolder::within(&std::env::temp_dir(), prefix)
    }

    /// One in `parent` whose name starts with `prefix`.
    pub(super) fn within(parent: &Path, prefix: &str) -> io::Result<PrivateFolder> {
        let mut folder = tempfile::Builder::new();
        folder.prefix(prefix);
        #[cfg(unix)]
        folder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        folder.tempdir_in(parent).map(PrivateFolder)
    }

    pub(super) fn path(&self) -> &Path {
        self.0.path()
    }

    /// Leaves it there for good and returns its path.
    pub(super) fn keep(self) -> PathBuf {
        self.0.keep()
    }

    /// Where the index goes that [`GitOptions::aside`](super::GitOptions) has git use.
    pub(super) fn index(&self) -> AsideIndex {
        AsideIndex(self.path().join("index"))
    }
}

/// The path of an index in a [`PrivateFolder`]. Only such a folder gives one out.
#[derive(Debug, Clone)]
pub(super) struct AsideIndex(PathBuf);

impl AsideIndex {
    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

/// A new folder for rules, files or an index of the workspace.
pub(super) fn private_folder() -> io::Result<PrivateFolder> {
    PrivateFolder::named(".tmp")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_the_user_s_alone_and_goes_with_its_index() {
        for folder in [
            private_folder().unwrap(),
            PrivateFolder::named("dbento-no-hooks").unwrap(),
        ] {
            let path = folder.path().to_owned();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = path.metadata().unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700);
            }
            std::fs::write(folder.index().path(), "").unwrap();
            assert_eq!(folder.index().path().parent(), Some(path.as_path()));
            drop(folder);
            assert!(!path.exists());
        }
    }
}
