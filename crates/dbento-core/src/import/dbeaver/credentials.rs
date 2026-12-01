//! Decrypting DBeaver's credentials file, which is AES-128-CBC under a key every DBeaver
//! install shares, and keeping only each connection's login and its SSH tunnel's login
//! and passwords from it.

use super::DBeaverError;
use crate::Secret;
use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::Path;
use zeroize::Zeroizing;

/// The largest credentials file read; a bigger one is refused before decrypting.
pub(crate) const MAX_CREDENTIALS_BYTES: u64 = 1 << 20;

// DBeaver's public, hard-coded key.
const KEY: [u8; 16] = [
    0xba, 0xbb, 0x4a, 0x9f, 0x77, 0x4a, 0xb8, 0x53, 0xc9, 0x6c, 0x2d, 0x65, 0x3d, 0xfe, 0x54, 0x4a,
];

/// One connection's saved login, and its SSH tunnel's login and hop passwords.
#[derive(Debug, Default)]
pub(crate) struct Creds {
    pub(crate) user: Option<String>,
    pub(crate) password: Option<Secret>,
    pub(crate) ssh_user: Option<String>,
    pub(crate) ssh_password: Option<Secret>,
    /// `jumpServer<i>.password` by hop index `i`.
    pub(crate) jump_passwords: BTreeMap<usize, Secret>,
}

// Only `#connection` and the tunnel node matter; profile and other nodes are skipped unread.
#[derive(Deserialize)]
struct Entry<N, const SECRETS: bool> {
    #[serde(rename = "#connection")]
    connection: Option<N>,
    #[serde(rename = "network/ssh_tunnel")]
    tunnel: Option<Tunnel<SECRETS>>,
}

#[derive(Deserialize)]
struct WithPassword {
    user: Option<String>,
    password: Option<SecretField>,
}

// Without secrets the password field is skipped as an unknown field, so no string is built.
#[derive(Deserialize)]
struct WithoutPassword {
    user: Option<String>,
}

// Moves the decoded password straight into a `Secret`, which zeroizes it on drop.
struct SecretField(Secret);

impl<'de> Deserialize<'de> for SecretField {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(|s| SecretField(Secret::new(s)))
    }
}

// A tunnel node mixes strings with flags such as `save-password`, so a value of any other
// type is skipped rather than refusing the file.
#[derive(Deserialize)]
#[serde(untagged)]
enum Lenient<T> {
    Text(T),
    Other(IgnoredAny),
}

impl Lenient<SecretField> {
    fn secret(self) -> Option<Secret> {
        match self {
            Lenient::Text(s) => Some(s.0),
            Lenient::Other(_) => None,
        }
    }
}

/// The tunnel node's login and hop passwords; passwords are read only when `SECRETS`, and
/// every other key (the inline `keyValue` among them) is skipped unread.
#[derive(Default)]
struct Tunnel<const SECRETS: bool> {
    user: Option<String>,
    password: Option<Secret>,
    jump_passwords: BTreeMap<usize, Secret>,
}

impl<'de, const SECRETS: bool> Deserialize<'de> for Tunnel<SECRETS> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(TunnelVisitor::<SECRETS>)
    }
}

struct TunnelVisitor<const SECRETS: bool>;

impl<'de, const SECRETS: bool> Visitor<'de> for TunnelVisitor<SECRETS> {
    type Value = Tunnel<SECRETS>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a tunnel node")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut tunnel = Tunnel::default();
        while let Some(key) = map.next_key::<String>()? {
            if key == "user" {
                tunnel.user = match map.next_value::<Lenient<String>>()? {
                    Lenient::Text(user) => Some(user),
                    Lenient::Other(_) => None,
                };
            } else if SECRETS && key == "password" {
                tunnel.password = map.next_value::<Lenient<SecretField>>()?.secret();
            } else if let Some(hop) = SECRETS.then(|| jump_index(&key)).flatten() {
                if let Some(s) = map.next_value::<Lenient<SecretField>>()?.secret() {
                    tunnel.jump_passwords.insert(hop, s);
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(tunnel)
    }

    // A node that is not an object carries nothing, and the file is still read.
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Tunnel::default())
    }
    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(Tunnel::default())
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Tunnel::default())
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(Tunnel::default())
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(Tunnel::default())
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Tunnel::default())
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Tunnel::default())
    }
}

// `jumpServer<digits>.password` gives hop `<digits>`; any other key is None.
fn jump_index(key: &str) -> Option<usize> {
    let digits = key.strip_prefix("jumpServer")?.strip_suffix(".password")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn creds<const SECRETS: bool>(
    user: Option<String>,
    password: Option<Secret>,
    tunnel: Option<Tunnel<SECRETS>>,
) -> Creds {
    let tunnel = tunnel.unwrap_or_default();
    Creds {
        user,
        password,
        ssh_user: tunnel.user,
        ssh_password: tunnel.password,
        jump_passwords: tunnel.jump_passwords,
    }
}

/// Logins by connection id from `#connection` and `network/ssh_tunnel` nodes; a missing
/// file is empty. With `secrets` false no password is kept. Ids with neither node are absent.
pub(crate) fn read_credentials(
    path: &Path,
    secrets: bool,
) -> Result<HashMap<String, Creds>, DBeaverError> {
    let refused = || DBeaverError::Credentials {
        path: path.to_path_buf(),
    };
    let io = |e: std::io::Error| DBeaverError::Io {
        path: path.to_path_buf(),
        message: e.kind().to_string(),
    };
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        r => r.map_err(io)?,
    };
    if file.metadata().map_err(io)?.len() > MAX_CREDENTIALS_BYTES {
        return Err(refused());
    }
    // The cap holds even if the file grows after the size check.
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_CREDENTIALS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > MAX_CREDENTIALS_BYTES {
        return Err(refused());
    }
    let plain = decrypt(&bytes).ok_or_else(refused)?;
    // serde_json's message can quote plaintext, so any parse failure is the bare error.
    let creds = if secrets {
        parse::<WithPassword, true>(&plain)
            .ok_or_else(refused)?
            .map(|(id, n, t)| {
                let (user, password) = n.map_or((None, None), |n| (n.user, n.password));
                (id, creds(user, password.map(|p| p.0), t))
            })
            .collect()
    } else {
        parse::<WithoutPassword, false>(&plain)
            .ok_or_else(refused)?
            .map(|(id, n, t)| (id, creds(n.and_then(|n| n.user), None, t)))
            .collect()
    };
    Ok(creds)
}

type Nodes<N, const SECRETS: bool> = (String, Option<N>, Option<Tunnel<SECRETS>>);

// The plaintext must be a JSON object of objects; ids with neither node drop.
fn parse<N: DeserializeOwned, const SECRETS: bool>(
    plain: &[u8],
) -> Option<impl Iterator<Item = Nodes<N, SECRETS>>> {
    let entries: HashMap<String, Entry<N, SECRETS>> = serde_json::from_slice(plain).ok()?;
    Some(
        entries
            .into_iter()
            .filter(|(_, e)| e.connection.is_some() || e.tunnel.is_some())
            .map(|(id, e)| (id, e.connection, e.tunnel)),
    )
}

/// IV (16 bytes) then AES-128-CBC with PKCS#7 under the public key; None on any failure.
pub(crate) fn decrypt(bytes: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    if bytes.len() < 32 {
        return None;
    }
    let (iv, body) = bytes.split_at(16);
    let iv: [u8; 16] = iv.try_into().ok()?;
    let mut buf = Zeroizing::new(body.to_vec());
    let len = cbc::Decryptor::<aes::Aes128>::new(&KEY.into(), &iv.into())
        .decrypt_padded::<Pkcs7>(&mut buf)
        .ok()?
        .len();
    buf.truncate(len);
    Some(buf)
}

/// Encrypts as DBeaver writes the file: the IV first, then the padded ciphertext.
#[cfg(test)]
pub(crate) fn encrypt(plain: &[u8], iv: [u8; 16]) -> Vec<u8> {
    use aes::cipher::BlockModeEncrypt;
    let mut buf = vec![0; plain.len() + 16];
    buf[..plain.len()].copy_from_slice(plain);
    let len = cbc::Encryptor::<aes::Aes128>::new(&KEY.into(), &iv.into())
        .encrypt_padded::<Pkcs7>(&mut buf, plain.len())
        .expect("one spare block holds the padding")
        .len();
    let mut out = iv.to_vec();
    out.extend_from_slice(&buf[..len]);
    out
}

#[cfg(test)]
mod tests;
