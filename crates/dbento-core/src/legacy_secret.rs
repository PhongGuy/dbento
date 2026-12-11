//! Passwords an older Dbento saved under the bare connection name, before they were pinned
//! to the server they belong to.

use crate::rename_secret::keychain_backed;
use crate::{
    Adopted, CaPem, ConnectionConfig, SecretError, SecretKey, SecretStore, TlsMode, Workspace,
    adopt_secret, bind_ca,
};

/// What `migrate_legacy_passwords` did with one connection.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyMigration {
    /// The legacy entry now lives under the connection's pinned key.
    Pinned,
    /// A pinned entry already existed, so the legacy one was deleted.
    LegacyDropped,
    /// Neither entry held a password.
    NothingStored,
    /// The connection names a `tls_ca`, whose bytes a person must confirm before a password is
    /// bound to them, so the store was not touched; `dbento secret pin` adopts the entry.
    HeldForConfirmation,
}

/// One result per declared connection of `baseline` with a keychain password, in file order.
pub fn migrate_legacy_passwords(
    store: &dyn SecretStore,
    baseline: &Workspace,
) -> Vec<(String, Result<LegacyMigration, SecretError>)> {
    baseline
        .connections()
        .iter()
        .filter(|c| keychain_backed(c))
        .map(|c| (c.name().to_owned(), migrate_one(store, baseline, c)))
        .collect()
}

/// Pins `baseline`'s legacy entry for `conn` to the target `baseline` gives it. The pinned key
/// is written before the legacy one is deleted, so a failed delete leaves both, never neither.
/// A `tls_ca` connection is held untouched: binding its password to CA bytes needs a person.
fn migrate_one(
    store: &dyn SecretStore,
    baseline: &Workspace,
    conn: &ConnectionConfig,
) -> Result<LegacyMigration, SecretError> {
    if conn.tls_ca().is_some() {
        return Ok(LegacyMigration::HeldForConfirmation);
    }
    let pinned = SecretKey::for_connection(baseline, conn);
    let legacy = SecretKey::legacy_password(baseline.dir(), conn.name());
    if store.get(&pinned)?.is_some() {
        store.delete(&legacy)?;
        return Ok(LegacyMigration::LegacyDropped);
    }
    let Some(secret) = store.get(&legacy)? else {
        return Ok(LegacyMigration::NothingStored);
    };
    store.set(&pinned, &secret)?;
    store.delete(&legacy)?;
    Ok(LegacyMigration::Pinned)
}

/// Human-confirmed: moves the first of `name`'s legacy, v1 and other-TLS-mode entries that holds
/// a password to `ws`'s current key, bound to `ca`. `ca` must be `conn`'s `tls_ca` as read now;
/// without it a `tls_ca` connection fails `CaUnbound` before the store is asked. A name that is
/// not declared or keeps no keychain password returns `NothingStored` without asking the store.
/// Never reachable from MCP: only a person may bind a found password to a CA.
pub fn adopt_legacy_password(
    store: &dyn SecretStore,
    ws: &Workspace,
    name: &str,
    ca: Option<&CaPem>,
) -> Result<Adopted, SecretError> {
    let Some(conn) = ws.declared(name).filter(|c| keychain_backed(c)) else {
        return Ok(Adopted::NothingStored);
    };
    let to = bind_ca(&SecretKey::for_connection(ws, conn), ca)?;
    for from in adoption_sources(ws, conn, ca)? {
        match adopt_secret(store, &from, &to)? {
            Adopted::NothingStored => continue,
            done @ (Adopted::Moved | Adopted::TargetTaken) => return Ok(done),
        }
    }
    Ok(Adopted::NothingStored)
}

/// The entries `adopt_legacy_password` may move for `conn`, in the order it tries them: the
/// bare-name legacy key, the pre-TLS (v1) key where the engine's pin moved, and the main key of
/// the other TLS mode bound to `ca`. Only a person-confirmed command may move any of them.
pub fn adoption_sources(
    ws: &Workspace,
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
) -> Result<Vec<SecretKey>, SecretError> {
    let other = conn.tls().map(|mode| match mode {
        TlsMode::Verify => TlsMode::Off,
        TlsMode::Off => TlsMode::Verify,
    });
    let other = other
        .and_then(|mode| SecretKey::password_with_tls_for(ws, conn, mode))
        .map(|key| bind_ca(&key, ca))
        .transpose()?;
    Ok(
        std::iter::once(SecretKey::legacy_password(ws.dir(), conn.name()))
            .chain(SecretKey::password_v1_for(ws, conn))
            .chain(other)
            .collect(),
    )
}
