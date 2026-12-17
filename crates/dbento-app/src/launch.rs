//! The app's command line, read before GPUI starts so it works without a display.

use std::ffi::OsString;
use std::path::PathBuf;

/// What the window opens on, as an absolute path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A workspace folder.
    Workspace(PathBuf),
    /// One database file, opened as a session of its own.
    File(PathBuf),
}

/// What the command line asks the app to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    /// Print the usage and exit.
    Help,
    /// Print the version and exit.
    Version,
    /// Open the window, on a workspace folder or a database file when one was given.
    Open(Option<Target>),
}

/// A command line the app refuses.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchError {
    /// A flag the app does not know.
    UnknownFlag(String),
    /// More than one path.
    ExtraArgument(PathBuf),
    /// The path does not exist.
    NotFound(PathBuf),
    /// The path is neither a regular file nor a folder, such as a device.
    NotAFileOrFolder(PathBuf),
    /// The path cannot be made absolute.
    Unresolvable(PathBuf, String),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownFlag(flag) => write!(f, "unknown option {flag}"),
            Self::ExtraArgument(p) => write!(f, "unexpected argument {}", p.display()),
            Self::NotFound(p) => write!(f, "{} does not exist", p.display()),
            Self::NotAFileOrFolder(p) => write!(f, "{} is not a file or folder", p.display()),
            Self::Unresolvable(p, e) => write!(f, "cannot resolve {}: {e}", p.display()),
        }
    }
}

impl std::error::Error for LaunchError {}

/// The text `--help` prints, and an unusable command line repeats.
pub const USAGE: &str = "\
Usage: dbento-app [WORKSPACE | FILE]

Opens the Dbento database client, on the workspace folder WORKSPACE or on the SQLite or
DuckDB file FILE when one is given. A file opens read-only until it is unlocked.

Options:
  -h, --help     Print this help
  -V, --version  Print the version";

/// Reads the arguments after the program name. Help and version win over everything else;
/// an unknown flag, a second path, or a path that is not there is refused.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Launch, LaunchError> {
    let mut path = None;
    for arg in args {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Launch::Help),
            Some("--version" | "-V") => return Ok(Launch::Version),
            _ if arg.as_encoded_bytes().starts_with(b"-") => {
                return Err(LaunchError::UnknownFlag(arg.to_string_lossy().into_owned()));
            }
            _ if path.is_some() => return Err(LaunchError::ExtraArgument(arg.into())),
            _ => path = Some(PathBuf::from(arg)),
        }
    }
    path.map(target).transpose().map(Launch::Open)
}

/// Tells a folder from a file and makes the path absolute now, before anything can change
/// the working directory. It is not canonicalized, so a symlink keeps the name it was given.
/// A path that is gone, or is neither a regular file nor a folder, is refused.
pub fn target(path: PathBuf) -> Result<Target, LaunchError> {
    let abs = std::path::absolute(&path)
        .map_err(|e| LaunchError::Unresolvable(path.clone(), e.to_string()))?;
    match std::fs::metadata(&abs) {
        Ok(m) if m.is_dir() => Ok(Target::Workspace(abs)),
        Ok(m) if m.is_file() => Ok(Target::File(abs)),
        Ok(_) => Err(LaunchError::NotAFileOrFolder(path)),
        Err(_) => Err(LaunchError::NotFound(path)),
    }
}

/// Whether a Wayland or X11 display is named, given an environment lookup.
pub fn has_display(var: impl Fn(&str) -> Option<OsString>) -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|v| var(v).is_some_and(|s| !s.is_empty()))
}
