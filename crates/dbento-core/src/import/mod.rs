//! The reusable import layer: an importer reads into an `ImportSet`, `plan` decides every
//! action against a workspace, and `ImportPlan::apply` writes it. No password is ever written, not
//! even one typed into another field.

mod color;
#[cfg(test)]
mod leak_check;
mod model;
mod mysql;
mod names;
pub(crate) mod pg;
mod plan;
mod screen;
mod sqlite;
mod store;
mod tls;

use std::io::Read as _;
use std::path::Path;

use dbento_workspace::file_look::{Look, too_many_files};

pub use model::{
    ConnectionDraft, ImportField, ImportSet, ImportedConnection, ImportedQuery, ItemKind,
    SecretSetting, SkipReason, Skipped, SourceTls, SshGap, SshView, Warning, WarningKind,
};
pub use plan::{Action, Applied, ApplyError, ImportPlan, Imported, OnConflict, PlanError, plan};
pub use store::{
    ImportSecrets, ImportSshSecrets, JumpSecrets, SecretOutcome, SshSecretSlot, StoredSecrets,
    StoredSshSecrets, ssh_secret_slots, store_secrets, store_ssh_secrets,
};

pub mod beekeeper;
pub mod datagrip;
pub mod dbeaver;

/// The bytes of a query file, which by its name alone may be a database a session has open.
fn read_query_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Look::regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// What an importer says of `e`: its kind, but in full when it tells the user what to do.
fn read_failure(e: &std::io::Error) -> String {
    if too_many_files(e) {
        e.to_string()
    } else {
        e.kind().to_string()
    }
}
