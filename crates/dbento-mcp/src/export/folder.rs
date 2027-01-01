//! The private folder MCP exports are written to: one per workspace under the user's cache, or
//! a folder the user's policy names. Either way it must be a real directory only its owner can
//! reach, and it is refused rather than repaired when it is not.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use dbento_core::paths::{mcp_export_key, mcp_export_stamp};

/// Name prefix of the writer's owner-only temp file before it is committed.
const TEMP_PREFIX: &str = ".dbento-export-";
/// Name prefix of the owner probe `check_owner` writes and removes.
const PROBE_PREFIX: &str = ".dbento-probe-";
/// A temp or probe this old belongs to no running export. A temp may still be a finished one.
const STALE_TEMP: Duration = Duration::from_secs(24 * 3600);
/// Longest connection slug in a file name.
const SLUG_MAX: usize = 40;

/// Whether the folder is the per-workspace default or one the user named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Default,
    User,
}

/// A checked export folder.
#[derive(Debug)]
pub(crate) struct ExportFolder {
    pub path: PathBuf,
    pub place: Place,
}

/// The user's `dir` (absolute, existing) or `<base>/<mcp_export_key(root)>`, created 0700 level
/// by level; checked either way. The error names the path and the reason.
pub(crate) fn prepare(
    base: Option<&Path>,
    user: Option<&Path>,
    root: &Path,
) -> Result<ExportFolder, String> {
    if let Some(dir) = user {
        if !dir.is_absolute() {
            return Err(format!(
                "the export folder {} is not an absolute path",
                dir.display()
            ));
        }
        check_level(dir)?;
        return Ok(ExportFolder {
            path: dir.to_path_buf(),
            place: Place::User,
        });
    }
    let Some(base) = base else {
        return Err("no export folder is configured".to_owned());
    };
    // The cache above the base is shared and keeps its normal mode; only the two levels this
    // server owns are made private, and an existing level is checked, never changed.
    if let Some(parent) = base.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let folder = base.join(mcp_export_key(root));
    for level in [base, folder.as_path()] {
        make_private(level)?;
        check_level(level)?;
    }
    Ok(ExportFolder {
        path: folder,
        place: Place::Default,
    })
}

/// The default folder only when both levels exist and pass the checks; it creates no folder,
/// though each check writes and removes an owner probe file.
pub(crate) fn existing_default(base: &Path, root: &Path) -> Option<PathBuf> {
    let folder = base.join(mcp_export_key(root));
    (check_level(base).is_ok() && check_level(&folder).is_ok()).then_some(folder)
}

/// A `.dbento-probe-<16 hex>` file (create_new, 0600) must be owned by `folder_uid`; removed
/// either way.
#[cfg(unix)]
pub(crate) fn check_owner(folder: &Path, folder_uid: u32) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|e| format!("cannot name a probe in {}: {e}", folder.display()))?;
    let probe = folder.join(format!("{PROBE_PREFIX}{}", hex(&random)));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .map_err(|e| {
            format!(
                "cannot write in the export folder {}: {e}",
                folder.display()
            )
        })?;
    let owner = file.metadata().map(|m| m.uid());
    drop(file);
    let _ = fs::remove_file(&probe);
    match owner {
        Ok(uid) if uid == folder_uid => Ok(()),
        Ok(uid) => Err(format!(
            "the export folder {} is owned by uid {folder_uid}, but this server writes as uid {uid}",
            folder.display()
        )),
        Err(e) => Err(format!("cannot read a probe in {}: {e}", folder.display())),
    }
}

/// Deletes regular files named like exports older than `keep`, `.dbento-export-` files older than
/// both `keep` and 24 hours, as a power cut can leave a finished export under such a name, and
/// `.dbento-probe-` files older than 24 hours. Symlinks and other names are left alone, and every
/// error is ignored.
pub(crate) fn sweep(folder: &Path, keep: Duration, now: SystemTime) {
    for (path, name, meta) in regular_files(folder) {
        let limit = if is_export_name(&name) {
            keep
        } else if name.starts_with(TEMP_PREFIX) {
            keep.max(STALE_TEMP)
        } else if name.starts_with(PROBE_PREFIX) {
            STALE_TEMP
        } else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = fs::remove_file(path);
        }
    }
}

/// Sizes of regular files named like exports or `.dbento-export-` temps; symlinks not followed.
pub(crate) fn used_bytes(folder: &Path) -> u64 {
    regular_files(folder)
        .filter(|(_, name, _)| is_export_name(name) || name.starts_with(TEMP_PREFIX))
        .fold(0u64, |total, (_, _, meta)| total.saturating_add(meta.len()))
}

/// `<stamp>-<slug>-<hex>.<ext>` and its `-truncated` twin.
pub(crate) fn file_names(
    folder: &Path,
    connection: &str,
    ext: &str,
    at: SystemTime,
    random: [u8; 8],
) -> (PathBuf, PathBuf) {
    let mut slug: String = connection
        .chars()
        .map(|c| if is_slug_char(c) { c } else { '_' })
        .take(SLUG_MAX)
        .collect();
    if slug.is_empty() {
        slug.push_str("connection");
    }
    let stem = format!("{}-{slug}-{}", mcp_export_stamp(at), hex(&random));
    (
        folder.join(format!("{stem}.{ext}")),
        folder.join(format!("{stem}-truncated.{ext}")),
    )
}

/// Whether `name` is one `file_names` could have made, read from both ends: the extension, an
/// optional `-truncated`, the random hex, then the stamp, leaving the slug in the middle.
pub(crate) fn is_export_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_suffix(".jsonl")
        .or_else(|| name.strip_suffix(".csv"))
    else {
        return false;
    };
    let rest = rest.strip_suffix("-truncated").unwrap_or(rest);
    let Some((rest, random)) = rest.rsplit_once('-') else {
        return false;
    };
    let hex_ok = random.len() == 16
        && random
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let (Some(stamp), Some(slug)) = (
        rest.get(..16),
        rest.get(16..).and_then(|s| s.strip_prefix('-')),
    ) else {
        return false;
    };
    let stamp_ok = stamp.bytes().enumerate().all(|(i, b)| match i {
        8 => b == b'T',
        15 => b == b'Z',
        _ => b.is_ascii_digit(),
    });
    let slug_ok = (1..=SLUG_MAX).contains(&slug.len()) && slug.chars().all(is_slug_char);
    hex_ok && stamp_ok && slug_ok
}

fn is_slug_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Creates one private level, leaving an existing one as it is for `check_level` to judge.
fn make_private(level: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let builder = {
        let mut b = fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(level) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!(
            "cannot create the export folder {}: {e}",
            level.display()
        )),
    }
}

/// A level must be a real directory (no symlink or reparse point) and, on Unix, closed to the
/// group and others and owned by the user this server writes as.
fn check_level(level: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(level)
        .map_err(|e| format!("the export folder {} cannot be used: {e}", level.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "the export folder {} is not a real directory",
            level.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.mode() & 0o077 != 0 {
            return Err(format!(
                "the export folder {} is open to other users (mode {:o}); the user can run \
                 `chmod 700 {}` to close it",
                level.display(),
                meta.mode() & 0o777,
                level.display()
            ));
        }
        check_owner(level, meta.uid())?;
    }
    Ok(())
}

/// The regular files directly in `folder` with their names and unfollowed metadata.
fn regular_files(folder: &Path) -> impl Iterator<Item = (PathBuf, String, fs::Metadata)> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().into_string().ok()?;
            let meta = fs::symlink_metadata(&path).ok()?;
            meta.file_type().is_file().then_some((path, name, meta))
        })
}

#[cfg(test)]
mod tests;
