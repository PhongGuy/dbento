//! The layout of a macOS app bundle.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The `X.app` directory when `exe` sits at `X.app/Contents/MacOS/<exe>`.
pub(crate) fn mac_bundle(exe: &Path) -> Option<PathBuf> {
    let named = |dir: &&Path, name: &str| dir.file_name() == Some(OsStr::new(name));
    let macos = exe.parent().filter(|d| named(d, "MacOS"))?;
    let contents = macos.parent().filter(|d| named(d, "Contents"))?;
    let app = contents.parent()?;
    let is_app = app.file_name()?.to_string_lossy().ends_with(".app");
    is_app.then(|| app.to_path_buf())
}
