//! The `dbento.toml` model, kept at its old path; it lives in `dbento-workspace`.

pub use dbento_workspace::{
    AiConfig, AuthLevel, Color, ConnectionConfig, Databases, DurationError, Engine, Folder,
    FormattedDuration, HiddenColumn, InitError, JumpSpec, LoginField, MAX_QUERY_FILE_BYTES,
    OpenError, ProxyConfig, ProxyKind, QueryFileError, ResolveError, SavedQueries, SavedQuery,
    SecretPin, SecretSource, SshAuth, SshConfig, TEMPLATE, TlsMode, TransactionMode, UnreadFolder,
    Workspace, format_duration, inherited_color, is_env_secret_name, parse_duration, proxy_engine,
    read_text_file, valid_database_name, write_text_atomic,
};
pub(crate) use dbento_workspace::{
    color_word, is_identifier, is_local_host, timeout_in_range, valid_name,
};
