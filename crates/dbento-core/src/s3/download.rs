//! Downloads one S3 object to disk through a hidden sibling partial file.

use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::browse::{DownloadError, DownloadOptions, DownloadReport, ObjectBrowseError, ObjectKey};
use super::client::{S3Client, Sdk};
use super::driver::S3Session;
use super::errors::{browse_error, classify};
use crate::aws::AwsCancel;
use crate::{LandError, Landing, Over};

#[cfg(test)]
#[path = "../../tests/holder.rs"]
mod holder;
#[cfg(test)]
mod support;
#[cfg(test)]
mod tests;

impl S3Session {
    /// Downloads `key` to `dest` under the session's cancel handle.
    pub(crate) async fn download_object(
        &self,
        key: &ObjectKey,
        dest: &Path,
        opts: &DownloadOptions,
    ) -> Result<DownloadReport, DownloadError> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(DownloadError::Remote(ObjectBrowseError::SessionEnded {
                reason: "the session was closed".to_owned(),
            }));
        }
        download(&self.client, &self.shared.cancel, key, dest, opts).await
    }
}

/// Refuses a destination that may not be replaced before any request, checks the size by HEAD,
/// then streams the GET into a hidden sibling and lands it only once every expected byte is on
/// disk. Each response and chunk waits at most `idle_timeout`, and cancel drops the whole run up
/// to the landing; either way the partial file is deleted when its [`Landing`] drops. A new file
/// is readable by its owner only, and a replaced one keeps its mode.
pub(crate) async fn download(
    client: &S3Client,
    cancel: &AwsCancel,
    key: &ObjectKey,
    dest: &Path,
    opts: &DownloadOptions,
) -> Result<DownloadReport, DownloadError> {
    let place = |e: io::Error| DownloadError::Destination(e.kind());
    let remote = |e| {
        let at = format!("s3://{}/{}", key.bucket, key.key);
        DownloadError::Remote(browse_error(e, &at, client.auth_hint()))
    };
    // A refusal names the folder, which a bare file name would leave as ".".
    let target = std::path::absolute(dest).map_err(place)?;
    let over = if opts.force {
        Over::Anything
    } else {
        Over::Nothing
    };
    let records = opts.temp_records.clone();
    let run = async {
        // Objects can be private, so a new file is its owner's alone; a replaced one keeps its mode.
        let landing = blocking(move || {
            let private = !target.exists();
            Landing::begin_recorded(&target, over, private, records.as_ref())
        })
        .await?;
        let meta = idle(opts.idle_timeout, client.head_object(&key.bucket, &key.key))
            .await?
            .map_err(|e| remote(classify(e)))?;
        if let Some(p) = &opts.progress {
            p.set_total(meta.size);
        }
        if meta.size > opts.max_size {
            return Err(DownloadError::TooLarge {
                size: meta.size,
                limit: opts.max_size,
            });
        }
        let mut body = idle(opts.idle_timeout, client.get_object(&key.bucket, &key.key))
            .await?
            .map_err(|e: Sdk<_>| remote(classify(e)))?;
        // A GET without a Content-Length falls back to the size the HEAD reported.
        let expected = body.length.unwrap_or(meta.size);
        if expected > opts.max_size {
            return Err(DownloadError::TooLarge {
                size: expected,
                limit: opts.max_size,
            });
        }
        let mut out = tokio::fs::File::from_std(landing.file().try_clone().map_err(place)?);
        let mut written = 0u64;
        while let Some(chunk) = idle(opts.idle_timeout, body.stream.next()).await? {
            let chunk = chunk.map_err(|_| DownloadError::Truncated)?;
            written += chunk.len() as u64;
            if written > expected {
                return Err(DownloadError::Truncated);
            }
            out.write_all(&chunk).await.map_err(place)?;
            if let Some(p) = &opts.progress {
                p.add(chunk.len() as u64);
            }
        }
        if written != expected {
            return Err(DownloadError::Truncated);
        }
        // tokio's write_all returns before the bytes reach the file, and sync_all does not
        // report a pending write error, so flush first to surface it.
        out.flush().await.map_err(place)?;
        out.sync_all().await.map_err(place)?;
        Ok((landing, written))
    };
    let (landing, bytes) = cancel
        .guard(run)
        .await
        .map_err(|_| DownloadError::Cancelled)??;
    land(cancel, landing).await?;
    Ok(DownloadReport {
        bytes,
        path: dest.to_owned(),
    })
}

/// Lands the file, cancelled or not: this runs to its end on its own thread, so a cancel would be
/// reported for a file that then appears.
async fn land(cancel: &AwsCancel, landing: Landing) -> Result<(), DownloadError> {
    let landed = blocking(move || landing.land()).await;
    // A cancel that came too late for this download must not stop the session's next call.
    cancel.spend();
    landed
}

/// Runs a step of the landing off the async threads.
async fn blocking<T: Send + 'static>(
    step: impl FnOnce() -> Result<T, LandError> + Send + 'static,
) -> Result<T, DownloadError> {
    match tokio::task::spawn_blocking(step).await {
        Ok(done) => done.map_err(|e| match e {
            LandError::Exists { .. } => DownloadError::Exists,
            LandError::Io { source, .. } => DownloadError::Destination(source.kind()),
            e @ (LandError::Database { .. }
            | LandError::EmptyDatabase { .. }
            | LandError::InUse { .. }
            | LandError::DatabasePart { .. }
            | LandError::NotAFile { .. }
            | LandError::FolderName { .. }
            | LandError::NoFolder { .. }
            | LandError::BrokenLink { .. }
            | LandError::ReadOnly { .. }
            | LandError::Unchecked { .. }
            | LandError::Folder { .. }
            | _) => DownloadError::Refused(e),
        }),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => Err(DownloadError::Cancelled),
    }
}

async fn idle<F: Future>(limit: Duration, f: F) -> Result<F::Output, DownloadError> {
    tokio::time::timeout(limit, f)
        .await
        .map_err(|_| DownloadError::Timeout)
}
