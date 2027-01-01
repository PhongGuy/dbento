//! The `dbento.toml` workspace format of Dbento: the connection model, its parser and validator,
//! and the `queries/` folder layout.
//!
//! The crate holds no database driver and no async runtime, so a tool can read and check a
//! workspace without pulling in either. Its non-error enums are closed vocabularies of the file
//! format: a new variant is a format change and a breaking release. The error enums stay
//! non-exhaustive, and each error keeps a stable code.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![warn(clippy::wildcard_enum_match_arm)]

mod ai;
mod duration;
#[doc(hidden)]
pub mod file_look;
mod folder;
mod jump;
mod kinds;
mod landing;
mod libsql_url;
mod login_field;
mod mongo_uri;
mod query_walk;
mod secret_key;
mod secret_pin;
mod spec;
mod temp_records;
mod workspace;

pub use ai::{AiConfig, HiddenColumn};
pub use duration::{DurationError, FormattedDuration, format_duration, parse_duration};
pub use folder::{FolderPath, FolderPathError, WorkspaceItem};
#[doc(hidden)]
pub use folder::{is_invisible, visible};
pub use jump::JumpSpec;
pub use kinds::{Capabilities, ConstraintKind, DefinitionKind, QueryLanguage, ReadOnlyEnforcement};
#[doc(hidden)]
pub use landing::{LandError, Landing, Over, busy_hint, refuse_database};
pub use login_field::LoginField;
#[doc(hidden)]
pub use login_field::{
    FieldKind, MASK_VERSION, WITHHELD, login_field_keys, names_password, shown, shown_login,
    withheld_text,
};
#[doc(hidden)]
pub use mongo_uri::BAD_PORT as MONGO_BAD_PORT;
pub use secret_key::{BoundId, CaUnbound, SecretKey};
#[doc(hidden)]
pub use secret_key::{CaBinding, Slot};
pub use secret_pin::SecretPin;
pub use spec::{ConnectionSpec, ProxySpec, SshSpec};
#[doc(hidden)]
pub use temp_records::{KeptTemp, KeptWhy, Swept, TempRecords};
pub use workspace::{
    AuthLevel, Color, ConnectionConfig, Databases, Engine, Folder, InitError, MAX_QUERY_FILE_BYTES,
    OpenError, ProxyConfig, ProxyKind, QueryFileError, ResolveError, SavedQueries, SavedQuery,
    SecretSource, SshAuth, SshConfig, TEMPLATE, TlsMode, TransactionMode, UnreadFolder, Workspace,
    inherited_color, proxy_engine, read_text_file, valid_database_name, write_text_atomic,
};
#[doc(hidden)]
pub use workspace::{
    color_word, is_env_secret_name, is_identifier, is_local_host, timeout_in_range, valid_name,
};
