//! [`KeychainStore`]: secrets in the platform keychain through `keyring-core`, one entry per
//! connection secret under service `dbento`, the account being a JSON array that names the
//! workspace, the connection and the slot. With the `team` feature, `KeychainTokenStore` keeps
//! team session tokens under the same service.

use crate::secrets::{Secret, SecretError, SecretKey, SecretStore};
#[cfg(feature = "team")]
use crate::team::{TeamAccount, TeamToken, TokenStore};
use dbento_workspace::{BoundId, Slot};
use keyring_core::{CredentialStore, Entry, Error};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;

const SERVICE: &str = "dbento";

/// The platform keychain: Secret Service on Linux, the login keychain on macOS and the
/// Credential Manager on Windows.
#[non_exhaustive]
pub struct KeychainStore {
    store: Arc<CredentialStore>,
}

impl KeychainStore {
    /// Open the platform keychain. Fails with [`SecretError::Unavailable`] on a platform without
    /// one or when it cannot be reached.
    pub fn new() -> Result<KeychainStore, SecretError> {
        let store = platform_store().map_err(map_error)?;
        Ok(KeychainStore { store })
    }

    // The account comes from the bound identity, so an unbound key never reaches the keychain.
    fn entry(&self, key: &SecretKey) -> Result<Entry, SecretError> {
        let id = key.bound_id()?;
        self.store
            .build(SERVICE, &account(&id), None)
            .map_err(map_error)
    }
}

#[cfg(target_os = "linux")]
fn platform_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(zbus_secret_service_keyring_store::Store::new()?)
}

#[cfg(target_os = "macos")]
fn platform_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

#[cfg(windows)]
fn platform_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Err(Error::NoDefaultStore)
}

impl SecretStore for KeychainStore {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        match self.entry(key)?.get_password() {
            Ok(value) => Ok(Some(Secret::new(value))),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(map_error(e)),
        }
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.entry(key)?
            .set_password(secret.expose())
            .map_err(map_error)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        match self.entry(key)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(map_error(e)),
        }
    }
}

/// The keychain account for `key`: a JSON array of workspace directory and connection, then the
/// slot's tag and its pin, the path with forward slashes so one workspace has one account on
/// every OS. A password, AI password or proxy password ends in a fixed-length digest of its
/// pin; the legacy password has no tag. A pre-TLS pin keeps the tag its entry was saved under.
fn account(key: &BoundId) -> String {
    let path = key.workspace_dir().to_string_lossy().replace('\\', "/");
    match key.slot() {
        Slot::Password | Slot::PasswordV1 => {
            let pin = key.pin().unwrap_or_default();
            let digest = hex::encode(&Sha256::digest(pin.as_bytes())[..16]);
            serde_json::json!([path, key.connection(), "password", digest]).to_string()
        }
        Slot::LegacyPassword => serde_json::json!([path, key.connection()]).to_string(),
        Slot::KeyPassphrase => serde_json::json!([path, key.connection(), "tls_key"]).to_string(),
        Slot::SshPassword => serde_json::json!([
            path,
            key.connection(),
            "ssh_password",
            key.ssh_login().unwrap_or_default()
        ])
        .to_string(),
        Slot::SshKeyPassphrase => {
            serde_json::json!([path, key.connection(), "ssh_key"]).to_string()
        }
        Slot::SshJumpPassword => serde_json::json!([
            path,
            key.connection(),
            "ssh_jump_password",
            key.ssh_login().unwrap_or_default()
        ])
        .to_string(),
        Slot::ProxyPassword => {
            let login = key.pin().unwrap_or_default();
            let digest = hex::encode(&Sha256::digest(login.as_bytes())[..16]);
            serde_json::json!([path, key.connection(), "proxy_password", digest]).to_string()
        }
        Slot::AiPassword | Slot::AiPasswordV1 => {
            let pin = key.pin().unwrap_or_default();
            let digest = hex::encode(&Sha256::digest(pin.as_bytes())[..16]);
            serde_json::json!([path, key.connection(), "ai_password", digest]).to_string()
        }
        Slot::SshJumpKeyPassphrase => serde_json::json!([
            path,
            key.connection(),
            "ssh_jump_key",
            key.ssh_login().unwrap_or_default()
        ])
        .to_string(),
    }
}

/// Some `keyring_core` errors carry the stored bytes, so those get a fixed message instead of
/// their own text.
fn map_error(error: Error) -> SecretError {
    let message = match &error {
        Error::BadEncoding(_) => "the stored value is not UTF-8".to_owned(),
        Error::BadDataFormat(..) => "the stored value is malformed".to_owned(),
        Error::Ambiguous(items) => format!("{} entries match", items.len()),
        other @ (Error::PlatformFailure(_)
        | Error::NoStorageAccess(_)
        | Error::NoEntry
        | Error::BadStoreFormat(_)
        | Error::TooLong(..)
        | Error::Invalid(..)
        | Error::NoDefaultStore
        | Error::NotSupportedByStore(_)
        | _) => other.to_string(),
    };
    match error {
        Error::NoStorageAccess(_) | Error::PlatformFailure(_) | Error::NoDefaultStore => {
            SecretError::Unavailable { message }
        }
        Error::NoEntry
        | Error::BadEncoding(_)
        | Error::BadDataFormat(..)
        | Error::BadStoreFormat(_)
        | Error::TooLong(..)
        | Error::Invalid(..)
        | Error::Ambiguous(_)
        | Error::NotSupportedByStore(_)
        | _ => SecretError::Failed { message },
    }
}

impl fmt::Debug for KeychainStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeychainStore { .. }")
    }
}

/// Team session tokens in the platform keychain, one entry per account under service `dbento`.
#[cfg(feature = "team")]
#[non_exhaustive]
pub struct KeychainTokenStore {
    store: Arc<CredentialStore>,
}

#[cfg(feature = "team")]
impl KeychainTokenStore {
    /// Open the platform keychain. Fails with [`SecretError::Unavailable`] on a platform without
    /// one or when it cannot be reached.
    pub fn new() -> Result<KeychainTokenStore, SecretError> {
        let store = platform_store().map_err(map_error)?;
        Ok(KeychainTokenStore { store })
    }

    fn entry(&self, account: &TeamAccount) -> Result<Entry, SecretError> {
        self.store
            .build(SERVICE, &token_account(account), None)
            .map_err(map_error)
    }
}

#[cfg(feature = "team")]
impl TokenStore for KeychainTokenStore {
    fn get(&self, account: &TeamAccount) -> Result<Option<TeamToken>, SecretError> {
        match self.entry(account)?.get_password() {
            Ok(value) => Ok(TeamToken::parse(&value)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(map_error(e)),
        }
    }

    fn set(&self, account: &TeamAccount, token: &TeamToken) -> Result<(), SecretError> {
        self.entry(account)?
            .set_password(token.expose())
            .map_err(map_error)
    }

    fn delete(&self, account: &TeamAccount) -> Result<(), SecretError> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(map_error(e)),
        }
    }
}

#[cfg(feature = "team")]
impl fmt::Debug for KeychainTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeychainTokenStore { .. }")
    }
}

/// The keychain account for a team token: `team`, the server and the user as a JSON array, so
/// it can never collide with a connection's two-part account.
#[cfg(feature = "team")]
fn token_account(account: &TeamAccount) -> String {
    serde_json::json!(["team", account.server.as_str(), account.username]).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::unwrap_used)]
    fn pg_at(dir: &str, name: &str, host: &str) -> BoundId {
        let text = format!(
            "dbento = 1\n[connections.{name}]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"d\"\nuser = \"ada\"\n"
        );
        let file = std::path::Path::new(dir).join("dbento.toml");
        let ws = crate::Workspace::from_text(dir.into(), &file, &text).unwrap();
        SecretKey::for_connection(&ws, ws.declared(name).unwrap())
            .bound_id()
            .unwrap()
    }

    #[test]
    fn the_legacy_account_is_todays_two_part_array() {
        assert_eq!(
            account(
                &SecretKey::legacy_password(r"C:\work\db", "prod")
                    .bound_id()
                    .unwrap()
            ),
            r#"["C:/work/db","prod"]"#
        );
        assert_eq!(
            account(
                &SecretKey::legacy_password("/home/u/w", "a-b")
                    .bound_id()
                    .unwrap()
            ),
            r#"["/home/u/w","a-b"]"#
        );
        assert_eq!(
            account(
                &SecretKey::key_passphrase("/home/u/w", "a-b")
                    .bound_id()
                    .unwrap()
            ),
            r#"["/home/u/w","a-b","tls_key"]"#
        );
    }

    #[test]
    fn the_password_account_ends_in_the_pin_digest() {
        // The digest of the v2 text {"v":2,"engine":"postgres","user":"ada","host":"db.example",
        // "port":5432,"tls":"verify","tls_ca":null}.
        assert_eq!(
            account(&pg_at("/home/u/w", "a-b", "db.example")),
            r#"["/home/u/w","a-b","password","a38b069ad14ae20f700d79ae3ada95b2"]"#
        );
    }

    // Unix only: the pin names the joined `tls_ca` path, whose separator differs on Windows.
    #[cfg(unix)]
    #[test]
    fn a_bound_password_account_digests_the_pin_with_its_ca() {
        let text = "dbento = 1\n[connections.a-b]\nengine = \"postgres\"\nhost = \"db.example\"\ndatabase = \"d\"\nuser = \"ada\"\ntls_ca = \"ca.pem\"\n";
        let file = std::path::Path::new("/home/u/w").join("dbento.toml");
        let ws = crate::Workspace::from_text("/home/u/w".into(), &file, text).unwrap();
        let key = SecretKey::for_connection(&ws, ws.declared("a-b").unwrap());
        let bound = key
            .bind_digest(std::path::Path::new("/home/u/w/ca.pem"), [0x11; 32])
            .unwrap();
        // The digest of the v2 text with "tls_ca":"/home/u/w/ca.pem", then "|ca:" and 64 "1"s.
        assert_eq!(
            account(&bound.bound_id().unwrap()),
            r#"["/home/u/w","a-b","password","d9ef5328aa92fa23487a9b9dcc291f34"]"#
        );
    }

    #[test]
    fn a_v1_key_keeps_the_account_its_entry_was_saved_under() {
        let text = "dbento = 1\n[connections.a-b]\nengine = \"postgres\"\nhost = \"db.example\"\ndatabase = \"d\"\nuser = \"ada\"\n";
        let file = std::path::Path::new("/home/u/w").join("dbento.toml");
        let ws = crate::Workspace::from_text("/home/u/w".into(), &file, text).unwrap();
        let v1 = SecretKey::password_v1_for(&ws, ws.declared("a-b").unwrap()).unwrap();
        // The digest of {"v":1,"engine":"postgres","user":"ada","host":"db.example","port":5432}.
        assert_eq!(
            account(&v1.bound_id().unwrap()),
            r#"["/home/u/w","a-b","password","0a6763095d721239f90c46a71ec96629"]"#
        );
    }

    #[test]
    fn the_password_account_length_does_not_grow_with_the_target() {
        let long_host = format!("{}.example", "h".repeat(2000));
        let short = account(&pg_at("/home/u/w", "a-b", "db.example"));
        let long = account(&pg_at("/home/u/w", "a-b", &long_host));
        assert_eq!(short.len(), long.len(), "{long}");
        let deep = format!("/{}", "d".repeat(299));
        let deep_account = account(&pg_at(&deep, "a-b", &long_host));
        assert!(deep_account.len() < 513, "{} bytes", deep_account.len());
    }

    #[test]
    fn the_ssh_slots_have_their_own_accounts() {
        assert_eq!(
            account(
                &SecretKey::ssh_password("/home/u/w", "a-b", "ops@jump:2222")
                    .bound_id()
                    .unwrap()
            ),
            r#"["/home/u/w","a-b","ssh_password","ops@jump:2222"]"#
        );
        assert_eq!(
            account(
                &SecretKey::ssh_key_passphrase("/home/u/w", "a-b")
                    .bound_id()
                    .unwrap()
            ),
            r#"["/home/u/w","a-b","ssh_key"]"#
        );
    }

    #[cfg(feature = "team")]
    #[test]
    fn a_team_token_account_is_a_json_array_tagged_team() {
        let a = crate::TeamAccount::new(
            crate::ServerUrl::parse("https://t.example/p").unwrap(),
            "ada",
        );
        assert_eq!(token_account(&a), r#"["team","https://t.example/p","ada"]"#);
    }

    #[test]
    fn the_jump_slots_have_their_own_accounts() {
        assert_eq!(
            account(
                &SecretKey::ssh_jump_password("/home/u/w", "a-b", "ops@jump:2222")
                    .bound_id()
                    .unwrap()
            ),
            r#"["/home/u/w","a-b","ssh_jump_password","ops@jump:2222"]"#
        );
        assert_eq!(
            account(
                &SecretKey::ssh_jump_key_passphrase("/home/u/w", "a-b", "ops@jump:2222")
                    .bound_id()
                    .unwrap()
            ),
            r#"["/home/u/w","a-b","ssh_jump_key","ops@jump:2222"]"#
        );
        // One login in the target's slot and a jump slot never shares an account.
        assert_ne!(
            account(
                &SecretKey::ssh_password("/home/u/w", "a-b", "ops@jump:2222")
                    .bound_id()
                    .unwrap()
            ),
            account(
                &SecretKey::ssh_jump_password("/home/u/w", "a-b", "ops@jump:2222")
                    .bound_id()
                    .unwrap()
            )
        );
    }

    #[test]
    fn the_proxy_password_account_ends_in_the_digest_of_its_login() {
        let login = "socks5://alice@proxy.corp:1080";
        let digest = hex::encode(&Sha256::digest(login.as_bytes())[..16]);
        let key = SecretKey::proxy_password("/home/u/w", "a-b", login);
        assert_eq!(
            account(&key.bound_id().unwrap()),
            format!(r#"["/home/u/w","a-b","proxy_password","{digest}"]"#)
        );
        let other = SecretKey::proxy_password("/home/u/w", "a-b", "socks5://alice@evil:1080");
        assert_ne!(
            account(&key.bound_id().unwrap()),
            account(&other.bound_id().unwrap())
        );
        let long = format!("http://alice@{}.example:3128", "h".repeat(2000));
        assert_eq!(
            account(
                &SecretKey::proxy_password("/home/u/w", "a-b", long)
                    .bound_id()
                    .unwrap()
            )
            .len(),
            account(&key.bound_id().unwrap()).len()
        );
    }

    #[test]
    fn the_ai_password_account_ends_in_the_digest_of_its_pin() {
        let pin = r#"{"v":1,"engine":"postgres","user":"dbento_ai","host":"db","port":5432}"#;
        let digest = hex::encode(&Sha256::digest(pin.as_bytes())[..16]);
        let key = SecretKey::ai_password("/home/u/w", "a-b", pin);
        assert_eq!(
            account(&key.bound_id().unwrap()),
            format!(r#"["/home/u/w","a-b","ai_password","{digest}"]"#)
        );
        assert_ne!(
            account(&key.bound_id().unwrap()),
            account(
                &SecretKey::proxy_password("/home/u/w", "a-b", pin)
                    .bound_id()
                    .unwrap()
            )
        );
    }
}
