//! UI-free core of Dbento: the workspace format, secrets and SQL execution.
//!
//! The CLI, the MCP server and the desktop app are thin shells over this crate's public API.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![warn(clippy::wildcard_enum_match_arm)]

pub mod export;
mod value;
pub use value::{CellRef, ColumnInfo, ColumnSource, DocumentRef, ResultBatch, is_numeric_type};

mod file_open;
pub use file_open::{
    ASSOCIATED_EXTENSIONS, AssociatedExtension, FileKind, FileOpenError, file_session_dir,
    file_workspace, probe_writable, sniff,
};

#[doc(hidden)]
pub use dbento_workspace::file_look;
#[doc(hidden)]
pub use dbento_workspace::{
    FieldKind as LoginFieldKind, KeptTemp, KeptWhy, LandError, Landing, MASK_VERSION, Over, Swept,
    TempRecords, WITHHELD, busy_hint, refuse_database, shown as shown_field,
};
#[doc(hidden)]
pub use session::{refuse_login_host, withheld::login_shown};

mod login_warning;
pub use login_warning::{LoginWarning, login_advice, login_reason, login_warnings};

mod folder;
pub use folder::{FolderPath, FolderPathError, WorkspaceItem};

mod workspace;
pub use workspace::{
    AiConfig, AuthLevel, Color, ConnectionConfig, Databases, DurationError, Engine, Folder,
    FormattedDuration, HiddenColumn, InitError, JumpSpec, LoginField, MAX_QUERY_FILE_BYTES,
    OpenError, ProxyConfig, ProxyKind, QueryFileError, ResolveError, SavedQueries, SavedQuery,
    SecretPin, SecretSource, SshAuth, SshConfig, TlsMode, TransactionMode, UnreadFolder, Workspace,
    format_duration, inherited_color, is_env_secret_name, parse_duration, proxy_engine,
    read_text_file, valid_database_name, write_text_atomic,
};

#[cfg(unix)]
mod group;
#[cfg(windows)]
mod job;
mod outside;
mod ssh;
pub use ssh::{
    ForgetHostKeyError, HostKey, HostKeyProblem, HostKeyStatus, IdentityAgent, MAX_JUMPS,
    ResolvedSsh, SshChainCheck, SshEnv, SshHome, SshHop, SshLinks, SshPrompt, SshPromptCancelled,
    SshPromptField, SshPromptRequest, SshPrompter, SshResolveError, TrustHostKeyError,
    forget_host_key, known_hosts_line_fix, probe_host_key, resolve_ssh, ssh_channel_check,
    ssh_secrets_for, ssh_tunnels, ssh_warnings, stop_proxies, stopping_proxies, trust_host_key,
    user_known_hosts_lists,
};

mod form;
pub use form::{ConnectionForm, FieldKind, FormField, FormSection, connection_form};

mod connection_url;
pub use connection_url::{
    ConnectionUrlError, PasteInto, UrlConnection, UrlNote, read_pasted_connection,
};

mod edit;
mod write;
pub use edit::{
    ConnectionSpec, Edit, EditError, EditPlan, ProxySpec, SshSpec, WriteError, plan_edit,
};

mod approval;
mod reached;
pub use approval::{
    APPROVAL_WAIT_GRACE, ApprovalError, ApprovalRequest, ApprovalStore, ApprovalTarget, Claim,
    Decision, Fate, GrantState, MAX_APPROVAL_WAIT, MAX_DENY_REASON_CHARS, RunOutcome, RunTicket,
    TargetMatch, Verdict, WaitGuard, Withdraw, approval_id,
};
pub use reached::SessionReached;

mod history;
pub use history::{
    HISTORY_COMPACT_BYTES, HISTORY_COMPACT_LINES, HISTORY_KEEP_BYTES, HISTORY_KEEP_LINES,
    HISTORY_MAX_MESSAGE_BYTES, HISTORY_MAX_SQL_BYTES, History, HistoryEntry, HistoryError,
    HistoryFilter, HistoryOutcome, HistorySource,
};

mod env_targets;
pub use env_targets::{
    EnvTarget, EnvTargets, EnvUse, FileEnvTargets, MemoryEnvTargets, TargetDigest, env_target_fix,
    pin_env_target, pinned_env_uses, refused_env_uses,
};
pub mod crash;
pub mod paths;
pub use paths::StatePaths;

pub mod ddl;

pub mod ai_policy;
pub use ai_policy::{
    AiTuningPolicy, AppendAuditError, AuditOutcome, EditPolicyError, Limit, LogOutcome, PolicyEdit,
    ReadLogError, ReadPolicyError, TuningAudit, TuningLogEntry, WorkspacePolicy,
    append_tuning_audit, edit_ai_policy, read_tuning_log,
};

mod legacy_secret;
pub use legacy_secret::{adopt_legacy_password, adoption_sources};

mod rename_secret;
pub use rename_secret::{
    Adopted, AiFollow, ClosedRenames, ProxyFollow, RenameMatch, SEEN_TEXT_MAX, SecretRename,
    SshAdopted, SshPasswordMove, adopt_secret, adopt_ssh_secrets, ai_follow, ai_password_move,
    apply_ai_follow, apply_proxy_follow, clean_seen, closed_renames, proxy_follow,
    proxy_password_move, secret_renames, seen_text, seen_workspace,
};

mod ca;
pub use ca::{CaPem, bind_ca, bind_key_from_disk, read_ca};
mod secrets;
pub use secrets::{
    AiSecrets, HintAudience, MemoryStore, Released, Secret, SecretError, SecretKey, SecretStore,
    SshSecrets, TimedStore, ai_password_env_var, ai_secret_for, ai_session_secrets,
    bound_ai_password_target, bound_secret_target, database_env_var, jump_key_passphrase_env_var,
    jump_password_env_var, key_passphrase_env_var, move_secret, proxy_password_env_var,
    proxy_secret_for, release_secret, resolve_key_passphrase, resolve_secret, resolve_ssh_secrets,
    secret_env_var, secret_hint, secret_hint_for, ssh_key_passphrase_env_var, ssh_password_env_var,
    tls_key_is_encrypted,
};

#[cfg(feature = "keychain")]
mod keychain;
#[cfg(feature = "keychain")]
pub use keychain::KeychainStore;

#[cfg(any(unix, feature = "update"))]
mod bundle_path;
#[cfg(unix)]
pub mod shell_link;

#[cfg(feature = "update")]
pub mod update;

#[cfg(feature = "watch")]
mod watch;
#[cfg(feature = "watch")]
pub use watch::{WATCH_DEBOUNCE, WatchError, WatchEvent, WorkspaceWatcher};

#[cfg(feature = "team")]
mod git;
#[cfg(feature = "team")]
pub use git::{
    BroughtBack, CancelFlag, CloneError, ConflictFile, ConflictKind, Finding, Found, GitError,
    GitOptions, GitVersion, HeldBack, KeptHere, LeftOut, LeftOutWhy, NoteTrouble, PrivateHold,
    Pulled, PushOutcome, Refusal, RepoLock, SAVE_MESSAGE, SyncError, TeamDeletes, clone,
    commit_pending, git_available, git_available_with, parse_refusal, pull_rebase, push,
    redact_token, remote_tip, repo_lock, rule_text, squash_unpushed, unpushed,
};
#[cfg(feature = "team")]
mod team;
#[cfg(feature = "team")]
pub use keychain::KeychainTokenStore;
#[cfg(feature = "team")]
pub use team::{
    AccountRecord, ApiError, Binding, BindingRecord, ConflictList, ConflictStore, Credential,
    FailureRecord, FolderSync, FolderSyncError, JoinError, LoginError, LogoutError, LogoutReport,
    MemoryTokenStore, OpenConflict, PotluckClient, PotluckInfo, ReadBlock, RefreshError,
    RemoteWorkspace, Resolution, Role, ServerUrl, ServerUrlError, Settle, SignIn, SubmoduleMove,
    SubmoduleThere, SyncConfig, SyncFailure, SyncOutcome, SyncState, SyncStatus, TeamAccount,
    TeamData, TeamError, TeamFile, TeamFileError, TeamResolveError, TeamSync, TeamToken,
    TimedTokenStore, TokenStore, WorkspacesError, public_url_of, refresh_role, sync_once,
    team_bring_back, team_carry_private, team_conflicts, team_held_back, team_join, team_keep_here,
    team_kept, team_kept_here, team_left_out, team_login, team_logout, team_question, team_resolve,
    team_sync, team_unsent, team_workspaces,
};

mod add_to_query;
pub use add_to_query::{AddToQueryError, add_to_query, adds_to_query};
mod ai_access;
pub use ai_access::{AiAccessError, verify_ai_access};
mod ai_hide;
pub use ai_hide::{AiColumnState, AiHideRefusal, ai_column_state, ai_guidance};
mod introspect;
pub use introspect::{
    ColumnMeta, IntrospectError, RELATION_CAP, Relation, RelationKind, RelationList, RelationRef,
    SchemaInfo, default_schema, quote_ident, quote_literal,
};

mod classify;
mod column_filter;
pub use column_filter::{
    CellTest, CmpOp, ColumnFilter, ColumnTest, FilterAccepts, FilterTextError, FilterTimes,
    MAX_FILTER_TEXT, parse_column_filter,
};
mod parse_stack;
pub use classify::{changes_session, ends_with_session, leading_keyword, makes_only_temporary};
mod comments;
pub use comments::line_comment_ends;
mod write_check;
pub use write_check::{WriteQuestion, statement_label, unasked_note, write_question};
mod explain;
pub use explain::{
    Actual, ExplainError, ExplainMode, ExplainOutput, ExplainRequest, Plan, PlanNode,
    PlanParseError, explain_request, explain_text, explainable_list, explainable_statements,
};
mod fkeys;
pub use fkeys::{FkDirection, ForeignKey};
mod format;
pub use format::{
    FormatOptions, KeywordCase, format_range, format_sql, line_comment_starts, splits_token,
};
mod objects;
pub use objects::{
    ConstraintInfo, ConstraintKind, DEFINITION_CAP, Definition, DefinitionError, DefinitionKind,
    IndexInfo, ObjectRef, RelationObjects, RoutineInfo, RoutineKind, SchemaObjects, TriggerInfo,
    TriggerState, TypeInfo, TypeKind,
};
pub mod message;
mod mongo;
mod mssql;
mod mysql;
mod numtext;
mod postgres;
mod ranges;
mod redis;
mod tls;
pub use crate::redis::browse::{
    KeyBrowseError, KeyCursor, KeyEntry, KeyKind, KeyPage, KeyRead, KeyScan, KeyTtl, KeyValuePage,
    ValueCursor,
};
pub use crate::redis::catalog::{ArgDoc, CommandDoc};
mod tsql;
mod txn;
pub use ranges::{result_ranges, statement_count, statement_ranges};
pub use txn::{TxnError, TxnState};
mod capacity;
pub use capacity::CapacityUnits;
mod params;
pub use params::{
    ParamError, ParamName, ParamValue, ParamValues, Placeholder, check_params, placeholders,
};
mod pool;
mod proxy_route;
mod run_trail;
pub use run_trail::RunTrail;
mod session;
mod split;
mod surreal;
mod unconfirmed;
pub use session::{
    AiLogin, CancelHandle, Capabilities, Classification, ConnectError, ConnectReason, ExecuteError,
    ExtendError, Flavor, KEPT_WITHOUT_TRANSACTIONS, LOST_BLOCK_UNKNOWN, Limits, OnTruncate,
    Outcome, Pending, PendingExplain, QueryLanguage, READ_ONLY_STOPPED, ReadOnlyEnforcement,
    ResultStream, Script, ServerInfo, Session, SessionOptions, TlsSetting, TruncatedBy, Unguarded,
    WriteFate, Writes, connect, read_only_residual,
};

pub mod snippet;
mod source;
mod sources;
pub use source::single_source;
pub use sources::named_source_columns;
#[cfg(any(feature = "dynamodb", feature = "s3"))]
mod aws;
mod duck_lex;
#[cfg(feature = "duckdb")]
mod duckdb;
mod dynamo;
#[cfg(feature = "libsql")]
mod libsql;
mod s3;
pub use s3::names::{display_key, is_hidden_char, suggested_file_name};
mod reveal;
pub use reveal::{display_sql, has_hidden_sql_chars, is_hidden_sql_char};
pub use s3::{
    DEFAULT_MAX_DOWNLOAD, DownloadError, DownloadOptions, DownloadProgress, DownloadReport,
    MAX_READ_BYTES, ObjectBrowseError, ObjectChunk, ObjectCursor, ObjectKey, ObjectList,
    ObjectMeta, ObjectPage, ObjectRead,
};
mod first_step;
mod sqlite;

mod rowedit;
pub use rowedit::{
    Applied, ApplyError, BatchError, Browse, BrowseError, Change, ChangeOutcome, EditBatch,
    EditColumn, EditTarget, EditValue, Keyset, NotEditable, PrintCheck, PrintSettings,
    ReferencingPart, RereadError, RowKey, Sort, SortValue, apply, apply_with, browse_count_sql,
    browse_sql, check_filter, key_filter, keyset_fits, keyset_refusal, referencing_filter,
    render_sql, render_sql_loaded, reread,
};

pub mod import;

pub mod data_import;

/// The crate version, as reported by `dbento --version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
