//! The reusable import layer: an importer reads into an `ImportSet`, `plan` decides every
//! action against a workspace, and `ImportPlan::apply` writes it. No password is ever written.

mod color;
mod model;
mod mysql;
mod names;
pub(crate) mod pg;
mod plan;
mod sqlite;
mod store;
mod tls;

pub use model::{
    ConnectionDraft, ImportSet, ImportedConnection, ImportedQuery, ItemKind, SecretSetting,
    SkipReason, Skipped, SourceTls, SshGap, SshView, Warning, WarningKind,
};
pub use plan::{Action, Applied, ApplyError, ImportPlan, Imported, OnConflict, PlanError, plan};
pub use store::{
    ImportSecrets, ImportSshSecrets, JumpSecrets, SecretOutcome, SshSecretSlot, StoredSecrets,
    StoredSshSecrets, ssh_secret_slots, store_secrets, store_ssh_secrets,
};

pub mod beekeeper;
pub mod datagrip;
pub mod dbeaver;
