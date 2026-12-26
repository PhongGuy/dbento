//! The approvals folder's own random key. A request id is given to the AI and covers what a session
//! reached, so facts that could be guessed from a plain hash are hashed under this key.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::io::{ErrorKind, Write};
use std::path::Path;

use super::{ApprovalError, unavailable};

const FILE: &str = "target.key";
const LEN: usize = 32;

/// Lowercase hex HMAC-SHA256 of `facts` under `<dir>/target.key`, made on first use. Fails when the
/// key cannot be read or made. Blocks.
pub(super) fn keyed(dir: &Path, facts: &str) -> Result<String, ApprovalError> {
    let path = dir.join(FILE);
    let key = key(dir, &path).map_err(|e| unavailable(&path, e))?;
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(&key).map_err(|e| unavailable(&path, e))?;
    mac.update(facts.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// The key at `path`. The first writer wins and a loser reads the winner's; a key of the wrong
/// length is replaced, while one that cannot be read is an error and is left alone.
fn key(dir: &Path, path: &Path) -> std::io::Result<[u8; LEN]> {
    for _ in 0..3 {
        let broken = match std::fs::read(path) {
            Ok(bytes) => match <[u8; LEN]>::try_from(bytes) {
                Ok(key) => return Ok(key),
                Err(_) => true,
            },
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        let mut fresh = [0; LEN];
        getrandom::fill(&mut fresh).map_err(std::io::Error::other)?;
        // The temp file is private to the user from the start, and the rename keeps its mode.
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&fresh)?;
        if broken {
            tmp.persist(path).map_err(|e| e.error)?;
        } else if let Err(e) = tmp.persist_noclobber(path)
            && e.error.kind() != ErrorKind::AlreadyExists
        {
            return Err(e.error);
        }
        // Read back on the next turn, so every writer ends with the key that stayed.
    }
    Err(std::io::Error::other("the key keeps changing"))
}
