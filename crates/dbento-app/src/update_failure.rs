//! The update that was not installed: what the quit writes down about it, and what the next
//! start makes of that.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use dbento_core::update::{InstallError, is_newer};
use serde::{Deserialize, Serialize};

/// The most characters of a text from the state file that are kept or shown.
pub(crate) const TEXT_CAP: usize = 300;

/// An update that was tried and, as far as anyone knows, not installed. It is saved before the
/// attempt, so an attempt that is cut off leaves it too.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailedUpdate {
    /// The release version that was to be installed.
    pub version: String,
    /// The install it was for, as text that only ever gets compared.
    pub install: String,
    /// Why it was not installed; `None` when the attempt never reported back.
    pub reason: Option<String>,
    /// Tells this attempt from every other one.
    pub at: String,
}

/// What a start does with the record it finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtStart {
    /// It is this install's and still true.
    Tell,
    /// It is over, or no release.
    Forget,
    /// It is another install's to tell.
    Leave,
}

impl FailedUpdate {
    /// The record of an attempt that begins now to put `version` in the place of `install`.
    pub(crate) fn begun(version: &str, install: &Path) -> Self {
        FailedUpdate {
            version: version.to_owned(),
            install: install.to_string_lossy().into_owned(),
            reason: None,
            at: mark(),
        }
    }

    /// This attempt, which failed for `reason`.
    pub(crate) fn because(self, reason: &str) -> Self {
        FailedUpdate {
            reason: Some(reason.chars().take(TEXT_CAP).collect()),
            ..self
        }
    }

    /// What the version `running` does with this record when it starts from `install`. With
    /// `by_installer` updates go through a separate program, which may use another folder.
    pub(crate) fn at_start(&self, running: &str, install: &Path, by_installer: bool) -> AtStart {
        let mine = self.install == install.to_string_lossy();
        match is_newer(&self.version, running) {
            None => AtStart::Forget,
            Some(true) if mine => AtStart::Tell,
            // The installer that never reported back may be what put this version here.
            Some(false) if mine || (by_installer && self.reason.is_none()) => AtStart::Forget,
            Some(_) => AtStart::Leave,
        }
    }
}

/// Why `e` kept an update from being installed, for a sentence that already names Dbento.
pub(crate) fn why(e: &InstallError) -> String {
    match e {
        InstallError::Io { message, .. } => message.clone(),
        InstallError::Replaced(_) => "it was changed while the update waited".to_owned(),
        InstallError::NotOwned(_) | InstallError::NotWritable(_) | _ => e.to_string(),
    }
}

/// A text no other call gives, in this process or another.
pub(crate) fn mark() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::{AtStart, FailedUpdate};
    use std::path::Path;

    // Only an installer can have put the version that runs here in place of the one there.
    #[test]
    fn an_unreported_update_elsewhere_is_over_only_where_an_installer_chose_the_folder() {
        let there = FailedUpdate::begun("1.0.0", Path::new("/there"));
        let here = Path::new("/here");
        assert_eq!(there.at_start("1.0.0", here, true), AtStart::Forget);
        assert_eq!(there.at_start("1.0.0", here, false), AtStart::Leave);
        // One not reached yet, or with a reason, stays in both cases.
        assert_eq!(there.at_start("0.9.0", here, true), AtStart::Leave);
        let failed = there.because("the disk is full");
        assert_eq!(failed.at_start("1.0.0", here, true), AtStart::Leave);
    }
}
