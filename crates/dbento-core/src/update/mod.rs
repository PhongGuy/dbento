//! The self-updater: the public release feed, a build's update configuration and the URL
//! rules every update request follows. Compiled only with the `update` feature.

mod apply;
#[cfg(any(windows, test))]
mod aside;
mod bundle;
mod error;
mod fetch;
#[cfg(unix)]
mod folder;
mod install;
mod manifest;
mod notes;
mod sign;
mod staged;
mod stamp;
#[cfg(unix)]
mod swap;
#[cfg(unix)]
mod sweep;
mod work;

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use url::{Host, Url};

pub use apply::{check_replaceable, install, staging_dir, sweep, unpack};
pub use error::{CheckError, DownloadError, InstallError, NotesError};
pub use fetch::{check, download};
pub use install::{InstallKind, RELEASE_BUILD, Reason, install_kind};
pub use manifest::{evaluate, is_newer};
pub use notes::{
    Between, Group, Issue, Item, NotesKind, ReleaseEntry, ReleaseNotes, plain_text, release_notes,
};
pub use sign::verify_manifest;
pub use stamp::InstallStamp;

/// The signed release manifest; its signature is at the same URL plus `.sig`.
pub const MANIFEST_URL: &str =
    "https://github.com/PhongGuy/dbento/releases/latest/download/latest.json";

/// The page a user downloads releases from by hand.
pub const DOWNLOAD_PAGE: &str = "https://github.com/PhongGuy/dbento/releases/latest";

/// The page listing every release, for versions the release notes no longer reach.
pub const RELEASES_URL: &str = "https://github.com/PhongGuy/dbento/releases";

/// Which program is asking about updates.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Product {
    /// The desktop app.
    App,
    /// The `dbento` command-line tool.
    Cli,
}

/// An operating system a release can target.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    /// Linux.
    Linux,
    /// macOS.
    Macos,
    /// Windows.
    Windows,
}

impl Os {
    /// The system this build runs on, or `None` for one no release targets.
    pub fn current() -> Option<Os> {
        match std::env::consts::OS {
            "linux" => Some(Os::Linux),
            "macos" => Some(Os::Macos),
            "windows" => Some(Os::Windows),
            _ => None,
        }
    }
}

/// How a release artifact is packaged.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A Linux AppImage (`appimage`).
    AppImage,
    /// A macOS app bundle, shipped as `.app.tar.gz` (`app`).
    App,
    /// A Windows NSIS installer (`nsis`).
    Nsis,
    /// A bare executable (`binary`).
    Binary,
}

/// Network time limits for the update check and the artifact download.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Establishing a connection.
    pub connect: Duration,
    /// Fetching the manifest and its signature, each.
    pub manifest: Duration,
    /// The whole artifact download.
    pub artifact: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect: Duration::from_secs(10),
            manifest: Duration::from_secs(30),
            artifact: Duration::from_secs(15 * 60),
        }
    }
}

/// Everything a check needs: where the manifest lives, which keys may sign it, and what this
/// build is.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    manifest_url: String,
    download_page: String,
    keys: Vec<String>,
    current_version: String,
    target_id: String,
    timeouts: Timeouts,
}

impl UpdateConfig {
    /// The URL of `latest.json`.
    pub fn manifest_url(&self) -> &str {
        &self.manifest_url
    }

    /// The page a user downloads releases from by hand.
    pub fn download_page(&self) -> &str {
        &self.download_page
    }

    /// Trusted minisign public keys, one base64 `.pub` line each.
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// This build's version.
    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    /// The manifest target this build installs from, as [`target_id`] gives it.
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    /// The network time limits.
    pub fn timeouts(&self) -> Timeouts {
        self.timeouts
    }

    /// This config with other network time limits.
    #[must_use]
    pub fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }
}

/// A newer stable release with an artifact for this build's target.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    version: String,
    pub_date: Option<String>,
    format: Format,
    url: String,
    sha256: String,
    size: u64,
    pub(crate) timeouts: Timeouts,
    // Validated apart from the offer: a bad entry spoils only the notes, never the update.
    pub(crate) notes_asset: Option<Result<NotesAsset, String>>,
}

/// The release notes file a manifest lists, already checked against the URL and digest rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotesAsset {
    pub(crate) url: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

impl Available {
    /// The release version.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The publication time, as the manifest states it.
    pub fn pub_date(&self) -> Option<&str> {
        self.pub_date.as_deref()
    }

    /// How the artifact is packaged.
    pub fn format(&self) -> Format {
        self.format
    }

    /// Where the artifact downloads from.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The artifact's SHA-256, 64 lowercase hex characters.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// The artifact's size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// A downloaded artifact whose size and SHA-256 matched the manifest, waiting to be installed.
/// The file stays exclusively locked until the value is dropped or handed to `install`. Once
/// [`unpack`]ed it is a folder instead, which goes when the value is dropped.
#[non_exhaustive]
#[derive(Debug)]
pub struct Staged {
    path: PathBuf,
    version: String,
    // The open handle whose exclusive lock marks the file as in use; dropping it releases it.
    hold: Option<std::fs::File>,
    // The app and its work folder once unpacked; `path` is then the app in it.
    unpacked: Option<bundle::Unpacked>,
}

impl Staged {
    /// The staged file, or the unpacked app.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The release version it holds.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Removes the release instead of installing it, best effort.
    pub fn discard(self) {
        // An unpacked release goes with its work folder when `self` is dropped.
        if self.unpacked.is_none() {
            // Release the lock first, so no platform refuses to delete a file it still holds.
            drop(self.hold);
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// How the updated program starts once this process is done.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relaunch {
    /// Start this AppImage or `.app` bundle after this process exits.
    Restart(PathBuf),
    /// Start this installer now, then exit; it restarts the app itself.
    Installer {
        /// The installer executable.
        program: PathBuf,
        /// Its command-line arguments.
        args: Vec<OsString>,
    },
    /// Nothing to start (a replaced CLI binary).
    Nothing,
}

/// The NSIS installer's argument to start the app once it is done.
const INSTALLER_RESTARTS: &str = "/R";

impl Relaunch {
    /// The same hand-over without the updated app starting afterwards.
    #[must_use]
    pub fn without_restart(self) -> Relaunch {
        match self {
            Relaunch::Restart(_) | Relaunch::Nothing => Relaunch::Nothing,
            Relaunch::Installer { program, mut args } => {
                args.retain(|arg| arg != INSTALLER_RESTARTS);
                Relaunch::Installer { program, args }
            }
        }
    }
}

/// The release notes page for `version`.
pub fn release_notes_url(version: &str) -> String {
    format!("https://github.com/PhongGuy/dbento/releases/tag/v{version}")
}

/// The manifest target id for `product` on this host, `<app|cli>-<os>-<arch>`, or `None` on a
/// system or architecture no release ships for.
pub fn target_id(product: Product) -> Option<String> {
    let product = match product {
        Product::App => "app",
        Product::Cli => "cli",
    };
    let os = match Os::current()? {
        Os::Linux => "linux",
        Os::Macos => "macos",
        Os::Windows => "windows",
    };
    let arch = match std::env::consts::ARCH {
        arch @ ("x86_64" | "aarch64") => arch,
        _ => return None,
    };
    Some(format!("{product}-{os}-{arch}"))
}

/// The configuration for `product` from explicit inputs. `keys_text` holds one key per line;
/// blank lines and `#` comments are ignored. A missing or empty URL, no key, or a host no
/// release targets is [`CheckError::Disabled`]; a URL outside the URL rule is
/// [`CheckError::ManifestInvalid`].
pub fn build_config_with(
    product: Product,
    manifest_url: Option<&str>,
    download_page: Option<&str>,
    keys_text: &str,
    current_version: &str,
) -> Result<UpdateConfig, CheckError> {
    let keys: Vec<String> = keys_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    let (Some(manifest_url), Some(download_page), Some(target_id)) = (
        manifest_url.filter(|u| !u.is_empty()),
        download_page.filter(|p| !p.is_empty()),
        target_id(product),
    ) else {
        return Err(CheckError::Disabled);
    };
    if keys.is_empty() {
        return Err(CheckError::Disabled);
    }
    if !Url::parse(manifest_url).is_ok_and(|u| allowed(&u)) {
        return Err(CheckError::ManifestInvalid(format!(
            "the manifest URL must be https: {manifest_url}"
        )));
    }
    // A loopback download page serves local runs only, so release builds insist on https.
    let page_ok = Url::parse(download_page)
        .is_ok_and(|u| u.scheme() == "https" || (cfg!(debug_assertions) && allowed(&u)));
    if !page_ok {
        return Err(CheckError::ManifestInvalid(format!(
            "the download page must be https: {download_page}"
        )));
    }
    Ok(UpdateConfig {
        manifest_url: manifest_url.to_owned(),
        download_page: download_page.to_owned(),
        keys,
        current_version: current_version.to_owned(),
        target_id,
        timeouts: Timeouts::default(),
    })
}

/// The configuration this build was released with: the public feed, unless
/// `DBENTO_UPDATE_MANIFEST_URL` overrides it, and the keys from `assets/update/keys.txt`
/// (in a debug build, `DBENTO_TEST_UPDATE_KEYS` when set). A debug build without the override
/// is [`CheckError::Disabled`].
pub fn build_config(product: Product) -> Result<UpdateConfig, CheckError> {
    let manifest_url = feed(
        std::env::var("DBENTO_UPDATE_MANIFEST_URL").ok(),
        cfg!(debug_assertions),
    );
    build_config_with(
        product,
        manifest_url.as_deref(),
        Some(DOWNLOAD_PAGE),
        &keys_text(
            std::env::var("DBENTO_TEST_UPDATE_KEYS").ok(),
            cfg!(debug_assertions),
        ),
        env!("CARGO_PKG_VERSION"),
    )
}

// The keys `build_config` trusts. A debug build takes a non-empty `DBENTO_TEST_UPDATE_KEYS`
// so tests can sign with throwaway keys; a release build always trusts the compiled keys.
fn keys_text(override_keys: Option<String>, debug: bool) -> Cow<'static, str> {
    const COMPILED: &str = include_str!("../../../../assets/update/keys.txt");
    match override_keys.filter(|k| debug && !k.is_empty()) {
        Some(keys) => Cow::Owned(keys),
        None => Cow::Borrowed(COMPILED),
    }
}

// A non-empty override always wins. Without one, only release builds use the compiled feed,
// so a source build never offers to replace itself with a published release.
fn feed(override_url: Option<String>, debug: bool) -> Option<String> {
    match override_url.filter(|u| !u.is_empty()) {
        Some(url) => Some(url),
        None if debug => None,
        None => Some(MANIFEST_URL.to_owned()),
    }
}

/// The URL rule for update traffic: `https`, or plain `http` to a loopback host.
pub(crate) fn allowed(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(Host::Domain(name)) => name == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{MANIFEST_URL, feed, keys_text};

    #[test]
    fn debug_builds_need_the_override_and_release_builds_default_to_the_feed() {
        assert_eq!(feed(None, true), None);
        assert_eq!(feed(Some(String::new()), true), None);
        let local = "http://127.0.0.1:9/latest.json";
        assert_eq!(feed(Some(local.into()), true).as_deref(), Some(local));
        assert_eq!(feed(None, false).as_deref(), Some(MANIFEST_URL));
        assert_eq!(
            feed(Some(String::new()), false).as_deref(),
            Some(MANIFEST_URL)
        );
        assert_eq!(feed(Some(local.into()), false).as_deref(), Some(local));
    }

    #[test]
    fn only_debug_builds_take_test_keys_from_the_environment() {
        let compiled = include_str!("../../../../assets/update/keys.txt");
        assert_eq!(keys_text(Some("TESTKEY".into()), true), "TESTKEY");
        assert_eq!(keys_text(Some(String::new()), true), compiled);
        assert_eq!(keys_text(None, true), compiled);
        assert_eq!(keys_text(Some("TESTKEY".into()), false), compiled);
    }
}
