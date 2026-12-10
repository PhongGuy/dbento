//! The key that names one connection's secret in a secret store.

use crate::secret_pin::SecretPin;
use crate::workspace::{ConnectionConfig, TlsMode, Workspace};
use std::path::{Path, PathBuf};

/// Which of a connection's secrets a key names.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    /// The database password, pinned to the fields that choose its server and account.
    Password,
    /// A database password stored before passwords were pinned, under the bare connection name.
    LegacyPassword,
    /// The passphrase of the `tls_key` file.
    KeyPassphrase,
    /// The SSH password, pinned to the `user@host:port` it logs in to.
    SshPassword,
    /// The passphrase of the SSH `identity_file`.
    SshKeyPassphrase,
    /// A jump host's SSH password, pinned to that hop's `user@host:port`.
    SshJumpPassword,
    /// A jump host's key passphrase, pinned to that hop's `user@host:port`.
    SshJumpKeyPassphrase,
    /// The proxy password, pinned to the proxy's `<type>://<user>@<host>:<port>`.
    ProxyPassword,
    /// The AI login's password, pinned like the database password but with `ai.user`.
    AiPassword,
    /// A database password saved under the pin text from before TLS settings were pinned.
    PasswordV1,
    /// An AI login's password saved under the pin text from before TLS settings were pinned.
    AiPasswordV1,
}

/// Whether a key's secret is tied to the contents of a `tls_ca` file, and if so to which.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CaBinding {
    /// The connection has no `tls_ca`.
    NoCa,
    /// The connection names this `tls_ca` file, which has not been read yet.
    Unbound(PathBuf),
    /// The SHA-256 of the `tls_ca` bytes the key was bound to.
    Bound([u8; 32]),
}

/// A key that names exactly one stored entry: its CA, if any, has been read and folded in.
/// A store reaches an entry only through one.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BoundId {
    workspace_dir: PathBuf,
    connection: String,
    slot: Slot,
    pin: Option<String>,
}

impl BoundId {
    /// The workspace directory.
    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    /// The connection name.
    pub fn connection(&self) -> &str {
        &self.connection
    }

    /// Which of the connection's secrets this names.
    pub fn slot(&self) -> Slot {
        self.slot
    }

    /// The pin text, ending in `|ca:<hex digest>` when bound to a CA, or an SSH or proxy login.
    pub fn pin(&self) -> Option<&str> {
        self.pin.as_deref()
    }

    /// The `user@host:port` an SSH password or jump host secret is pinned to.
    pub fn ssh_login(&self) -> Option<&str> {
        ssh_login(self.slot, self.pin.as_deref())
    }
}

/// A key whose `tls_ca` was not read was asked for its stored entry.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "connection '{connection}': its tls_ca file was not read before its password was looked up"
)]
pub struct CaUnbound {
    /// The connection the key belongs to.
    pub connection: String,
}

/// Identifies one connection's secret: the canonical workspace directory, the connection name,
/// and which of its secrets: the password, the client key's passphrase, or an SSH one. It is
/// not hashable: stores key entries by its `bound_id()`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretKey {
    workspace_dir: PathBuf,
    connection: String,
    slot: Slot,
    /// The pin text of a database password, or the `user@host:port` of an SSH password or a
    /// jump host's secret, so a repointed target or hop names another entry.
    pin: Option<String>,
    /// The `tls_ca` a database password is tied to; only pin-based password keys have one.
    ca: CaBinding,
}

// Keychain writes take their key only from these targets, so a name that is not written in
// dbento.toml (a derived child, a typo) can never create or remove a keychain entry.
impl Workspace {
    /// The keychain entry of declared connection `name`'s password; None for any other name.
    pub fn secret_target(&self, name: &str) -> Option<SecretKey> {
        self.declared(name)
            .map(|c| SecretKey::for_connection(self, c))
    }

    /// As `secret_target`, for the `tls_key` passphrase.
    pub fn key_passphrase_target(&self, name: &str) -> Option<SecretKey> {
        self.declared(name)
            .map(|c| SecretKey::key_passphrase_for(self, c))
    }

    /// As `secret_target`, for the SSH password that logs in as `login` (`user@host:port`).
    pub fn ssh_password_target(&self, name: &str, login: &str) -> Option<SecretKey> {
        self.declared(name)
            .map(|c| SecretKey::ssh_password_for(self, c, login))
    }

    /// As `secret_target`, for the SSH `identity_file` passphrase.
    pub fn ssh_key_passphrase_target(&self, name: &str) -> Option<SecretKey> {
        self.declared(name)
            .map(|c| SecretKey::ssh_key_passphrase_for(self, c))
    }

    /// As `secret_target`, for the password of the jump host that logs in as `login`.
    pub fn ssh_jump_password_target(&self, name: &str, login: &str) -> Option<SecretKey> {
        self.declared(name)
            .map(|c| SecretKey::ssh_jump_password_for(self, c, login))
    }

    /// As `secret_target`, for the key passphrase of the jump host that logs in as `login`.
    pub fn ssh_jump_key_passphrase_target(&self, name: &str, login: &str) -> Option<SecretKey> {
        self.declared(name)
            .map(|c| SecretKey::ssh_jump_key_passphrase_for(self, c, login))
    }

    /// As `secret_target`, for the proxy password; None too without a proxy or its `user`.
    pub fn proxy_password_target(&self, name: &str) -> Option<SecretKey> {
        let conn = self.declared(name)?;
        let login = conn.proxy()?.login()?;
        Some(SecretKey::proxy_password(
            self.dir(),
            conn.secret_owner(),
            login,
        ))
    }

    /// As `secret_target`, for the AI login's password; None too without `ai.user`.
    pub fn ai_password_target(&self, name: &str) -> Option<SecretKey> {
        SecretKey::ai_password_for(self, self.declared(name)?)
    }
}

impl SecretKey {
    fn base(workspace_dir: impl Into<PathBuf>, connection: impl Into<String>, slot: Slot) -> Self {
        SecretKey {
            workspace_dir: workspace_dir.into(),
            connection: connection.into(),
            slot,
            pin: None,
            ca: CaBinding::NoCa,
        }
    }

    // A pin-based key starts unbound when its pin names a CA: the file is read later, once.
    fn pinned(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        slot: Slot,
        pin: &SecretPin,
    ) -> Self {
        SecretKey {
            pin: Some(pin.as_str().to_owned()),
            ca: pin
                .tls_ca()
                .map_or(CaBinding::NoCa, |p| CaBinding::Unbound(p.to_path_buf())),
            ..SecretKey::base(workspace_dir, connection, slot)
        }
    }

    /// The password key for `connection` in the workspace at `workspace_dir`, pinned to `pin`.
    pub fn password(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        pin: &SecretPin,
    ) -> Self {
        SecretKey::pinned(workspace_dir, connection, Slot::Password, pin)
    }

    /// The key of a password saved under the pre-TLS pin; None when the engine's pin is unchanged.
    pub fn password_v1_for(ws: &Workspace, conn: &ConnectionConfig) -> Option<Self> {
        let pin = conn.secret_pin_v1()?;
        Some(SecretKey::pinned(
            ws.dir(),
            conn.secret_owner(),
            Slot::PasswordV1,
            &pin,
        ))
    }

    /// As `password_v1_for`, for the AI login's password.
    pub fn ai_password_v1_for(ws: &Workspace, conn: &ConnectionConfig) -> Option<Self> {
        let pin = conn.ai_secret_pin_v1()?;
        Some(SecretKey::pinned(
            ws.dir(),
            conn.secret_owner(),
            Slot::AiPasswordV1,
            &pin,
        ))
    }

    /// The password key the connection would have with TLS mode `mode`; None without a mode.
    pub fn password_with_tls_for(
        ws: &Workspace,
        conn: &ConnectionConfig,
        mode: TlsMode,
    ) -> Option<Self> {
        let pin = conn.secret_pin_with_tls(mode)?;
        Some(SecretKey::password(ws.dir(), conn.secret_owner(), &pin))
    }

    /// The unpinned password key an older Dbento stored `connection`'s password under.
    pub fn legacy_password(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
    ) -> Self {
        SecretKey::base(workspace_dir, connection, Slot::LegacyPassword)
    }

    /// The password key for a connection of an opened workspace.
    pub fn for_connection(ws: &Workspace, conn: &ConnectionConfig) -> Self {
        SecretKey::password(ws.dir(), conn.secret_owner(), &conn.secret_pin())
    }

    /// The key of the `tls_key` passphrase for `connection` in the workspace at `workspace_dir`.
    pub fn key_passphrase(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
    ) -> Self {
        SecretKey::base(workspace_dir, connection, Slot::KeyPassphrase)
    }

    /// The key of the `tls_key` passphrase for a connection of an opened workspace.
    pub fn key_passphrase_for(ws: &Workspace, conn: &ConnectionConfig) -> Self {
        SecretKey::key_passphrase(ws.dir(), conn.secret_owner())
    }

    /// The SSH password key for `connection`; `login` is the resolved `user@host:port`, so a
    /// repointed host names another entry.
    pub fn ssh_password(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        login: impl Into<String>,
    ) -> Self {
        SecretKey {
            pin: Some(login.into()),
            ..SecretKey::base(workspace_dir, connection, Slot::SshPassword)
        }
    }

    /// The SSH password key for a connection of an opened workspace, logging in as `login`.
    pub fn ssh_password_for(ws: &Workspace, conn: &ConnectionConfig, login: &str) -> Self {
        SecretKey::ssh_password(ws.dir(), conn.secret_owner(), login)
    }

    /// The key of the SSH `identity_file` passphrase for `connection`.
    pub fn ssh_key_passphrase(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
    ) -> Self {
        SecretKey::base(workspace_dir, connection, Slot::SshKeyPassphrase)
    }

    /// The key of the SSH `identity_file` passphrase for a connection of an opened workspace.
    pub fn ssh_key_passphrase_for(ws: &Workspace, conn: &ConnectionConfig) -> Self {
        SecretKey::ssh_key_passphrase(ws.dir(), conn.secret_owner())
    }

    /// The password key of the jump host `connection` reaches as `login` (`user@host:port`).
    pub fn ssh_jump_password(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        login: impl Into<String>,
    ) -> Self {
        SecretKey {
            pin: Some(login.into()),
            ..SecretKey::base(workspace_dir, connection, Slot::SshJumpPassword)
        }
    }

    /// The jump host password key for a connection of an opened workspace.
    pub fn ssh_jump_password_for(ws: &Workspace, conn: &ConnectionConfig, login: &str) -> Self {
        SecretKey::ssh_jump_password(ws.dir(), conn.secret_owner(), login)
    }

    /// The key passphrase key of the jump host `connection` reaches as `login`.
    pub fn ssh_jump_key_passphrase(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        login: impl Into<String>,
    ) -> Self {
        SecretKey {
            pin: Some(login.into()),
            ..SecretKey::base(workspace_dir, connection, Slot::SshJumpKeyPassphrase)
        }
    }

    /// The jump host key passphrase key for a connection of an opened workspace.
    pub fn ssh_jump_key_passphrase_for(
        ws: &Workspace,
        conn: &ConnectionConfig,
        login: &str,
    ) -> Self {
        SecretKey::ssh_jump_key_passphrase(ws.dir(), conn.secret_owner(), login)
    }

    /// The proxy password key for `connection`; `login` is the proxy's
    /// `<type>://<user>@<host>:<port>`, so a repointed proxy names another entry.
    pub fn proxy_password(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        login: impl Into<String>,
    ) -> Self {
        SecretKey {
            pin: Some(login.into()),
            ..SecretKey::base(workspace_dir, connection, Slot::ProxyPassword)
        }
    }

    /// The AI login's password key for `connection`, pinned to the pin text of the AI login.
    pub fn ai_password(
        workspace_dir: impl Into<PathBuf>,
        connection: impl Into<String>,
        pin: impl Into<String>,
    ) -> Self {
        SecretKey {
            pin: Some(pin.into()),
            ..SecretKey::base(workspace_dir, connection, Slot::AiPassword)
        }
    }

    /// The AI login's password key for a connection of an opened workspace; None without
    /// `ai.user`. A derived child names its owner's entry.
    pub fn ai_password_for(ws: &Workspace, conn: &ConnectionConfig) -> Option<Self> {
        let pin = conn.ai_secret_pin()?;
        Some(SecretKey::pinned(
            ws.dir(),
            conn.secret_owner(),
            Slot::AiPassword,
            &pin,
        ))
    }

    /// The same secret for the connection renamed to `connection`.
    pub fn renamed(&self, connection: impl Into<String>) -> Self {
        SecretKey {
            connection: connection.into(),
            ..self.clone()
        }
    }

    /// Which keychain entry of the connection this names; only the keychain store reads it.
    #[doc(hidden)]
    pub fn slot(&self) -> Slot {
        self.slot
    }

    /// The `user@host:port` an SSH password or jump host secret is pinned to; only the keychain
    /// store reads it.
    #[doc(hidden)]
    pub fn ssh_login(&self) -> Option<&str> {
        ssh_login(self.slot, self.pin.as_deref())
    }

    /// The CA binding of a database password key.
    #[doc(hidden)]
    pub fn ca(&self) -> &CaBinding {
        &self.ca
    }

    /// This key bound to the CA at `path` whose bytes hash to `digest`. A key without a CA, or
    /// one already bound, comes back unchanged; `path` must be the key's own `tls_ca`.
    #[doc(hidden)]
    pub fn bind_digest(&self, path: &Path, digest: [u8; 32]) -> Result<SecretKey, CaUnbound> {
        match &self.ca {
            CaBinding::Unbound(own) if own == path => Ok(SecretKey {
                ca: CaBinding::Bound(digest),
                ..self.clone()
            }),
            CaBinding::Unbound(_) => Err(self.unbound()),
            CaBinding::NoCa | CaBinding::Bound(_) => Ok(self.clone()),
        }
    }

    /// The identity of the one stored entry this key names, with a bound CA's digest folded
    /// into the pin as `<pin>|ca:<hex>`. An unbound key has none: its CA is unread.
    pub fn bound_id(&self) -> Result<BoundId, CaUnbound> {
        let pin = match &self.ca {
            CaBinding::NoCa => self.pin.clone(),
            CaBinding::Unbound(_) => return Err(self.unbound()),
            CaBinding::Bound(digest) => {
                let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                Some(format!(
                    "{}|ca:{hex}",
                    self.pin.as_deref().unwrap_or_default()
                ))
            }
        };
        Ok(BoundId {
            workspace_dir: self.workspace_dir.clone(),
            connection: self.connection.clone(),
            slot: self.slot,
            pin,
        })
    }

    fn unbound(&self) -> CaUnbound {
        CaUnbound {
            connection: self.connection.clone(),
        }
    }

    /// The pin text of a password or AI password key, or the login of an SSH password, a jump
    /// secret or a proxy password; only the keychain reads it.
    #[doc(hidden)]
    pub fn pin(&self) -> Option<&str> {
        self.pin.as_deref()
    }

    /// The workspace directory.
    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    /// The connection name.
    pub fn connection(&self) -> &str {
        &self.connection
    }
}

// Only SSH and jump host secrets carry a `user@host:port` login as their pin.
fn ssh_login(slot: Slot, pin: Option<&str>) -> Option<&str> {
    match slot {
        Slot::SshPassword | Slot::SshJumpPassword | Slot::SshJumpKeyPassphrase => pin,
        Slot::Password
        | Slot::LegacyPassword
        | Slot::KeyPassphrase
        | Slot::SshKeyPassphrase
        | Slot::ProxyPassword
        | Slot::AiPassword
        | Slot::PasswordV1
        | Slot::AiPasswordV1 => None,
    }
}
