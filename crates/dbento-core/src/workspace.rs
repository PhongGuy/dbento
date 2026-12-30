//! The `dbento.toml` model, kept at its old path; it lives in `dbento-workspace`.

#[cfg(feature = "surrealdb")]
pub(crate) use dbento_workspace::is_identifier;
pub use dbento_workspace::{
    AiConfig, AuthLevel, Color, ConnectionConfig, Databases, DurationError, Engine, Folder,
    FormattedDuration, HiddenColumn, InitError, JumpSpec, LoginField, MAX_QUERY_FILE_BYTES,
    OpenError, ProxyConfig, ProxyKind, QueryFileError, ResolveError, SavedQuery, SecretPin,
    SecretSource, SshAuth, SshConfig, TEMPLATE, TlsMode, TransactionMode, Workspace,
    format_duration, inherited_color, is_env_secret_name, parse_duration, proxy_engine,
    read_text_file, valid_database_name, write_text_atomic,
};
pub(crate) use dbento_workspace::{color_word, is_local_host, timeout_in_range, valid_name};
