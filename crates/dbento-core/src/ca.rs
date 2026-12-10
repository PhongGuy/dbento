//! A connection's `tls_ca` file, read once and identified by the SHA-256 of its bytes, so a
//! saved password is released only for the CA contents it was saved under.

use crate::secrets::{SecretError, SecretKey};
use crate::workspace::ConnectionConfig;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The largest `tls_ca` file read; a CA bundle is a few hundred KiB at most.
const MAX_CA_BYTES: u64 = 1 << 20;

/// The bytes of a `tls_ca` file as read once, with their digest. `Debug` shows the path and a
/// fingerprint, never the bytes.
#[derive(Clone)]
pub struct CaPem {
    path: PathBuf,
    bytes: Arc<[u8]>,
    digest: [u8; 32],
}

impl CaPem {
    /// The file the bytes were read from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes as read.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The SHA-256 of the bytes.
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// The first 16 hex characters of the digest, for messages.
    pub fn fingerprint(&self) -> String {
        hex::encode(&self.digest[..8])
    }
}

impl fmt::Debug for CaPem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaPem")
            .field("path", &self.path)
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

/// Reads `conn`'s `tls_ca` file once; `None` when it names none. A missing file, anything but a
/// regular file, or one over 1 MiB is `TlsCaUnreadable`.
pub fn read_ca(conn: &ConnectionConfig) -> Result<Option<CaPem>, SecretError> {
    let Some(path) = conn.tls_ca() else {
        return Ok(None);
    };
    let unreadable = |reason: String| SecretError::TlsCaUnreadable {
        connection: conn.name().to_owned(),
        path: path.to_path_buf(),
        reason,
    };
    let file = open_regular(path).map_err(|e| unreadable(e.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| unreadable(e.to_string()))?;
    if bytes.len() as u64 > MAX_CA_BYTES {
        return Err(unreadable("the file is larger than 1 MiB".to_owned()));
    }
    let digest = Sha256::digest(&bytes).into();
    Ok(Some(CaPem {
        path: path.to_path_buf(),
        bytes: bytes.into(),
        digest,
    }))
}

// Open first and check the opened handle, so a FIFO cannot block the open and a path swapped
// between a check and the open cannot slip through.
fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// `key` bound to the CA bytes in `ca`. A key without a CA, or one already bound, comes back
/// unchanged; an unbound key needs the CA read from its own `tls_ca` path, else `CaUnbound`.
pub fn bind_ca(key: &SecretKey, ca: Option<&CaPem>) -> Result<SecretKey, SecretError> {
    match ca {
        Some(ca) => Ok(key.bind_digest(ca.path(), ca.digest())?),
        None => {
            key.bound_id()?;
            Ok(key.clone())
        }
    }
}
