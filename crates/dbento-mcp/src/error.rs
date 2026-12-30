//! Tool failures as an AI client sees them: an `isError` result with a fixed code.

use std::num::NonZeroU32;

use dbento_core::{
    ConnectError, Engine, ExecuteError, HostKeyProblem, IntrospectError, OpenError, SecretError,
    WriteFate,
};
use rmcp::ErrorData;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};

use crate::fence::fence;

/// A failed tool call: a stable `code` the client can branch on and a human `message`.
#[derive(Debug)]
pub(crate) struct ToolError {
    code: &'static str,
    message: String,
    sqlstate: Option<Box<str>>,
    // Boxed, as are the other rare fields, so the error stays under the workspace's
    // large-error threshold.
    error_number: Option<Box<str>>,
    class: Option<u8>,
    state: Option<u8>,
    request_id: Option<Box<str>>,
    reason: Option<Box<str>>,
    hint: Option<Box<str>>,
    ceiling: Option<NonZeroU32>,
    run_class: Option<RunClass>,
    unsure: Option<Box<str>>,
    /// The message itself says that the write may or may not have been saved.
    tells_doubt: bool,
}

/// How a read-only refusal ends.
const USE_EXECUTE: &str = "; writes and DDL go through the `execute` tool";

/// The end of a refusal of what no tool runs but the user can.
const IN_THE_APP: &str = " The user can run it in the Dbento app.";

/// What a failed call proves about its write; no class means it is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunClass {
    /// The database refused the statement, so nothing it wrote stays.
    Failed,
    /// The call was cancelled before the statement was sent, so nothing ran.
    NotSent,
    /// The statement ran and applied its changes; only its answer failed.
    Ran,
}

impl ToolError {
    /// A failure with `code` and `message` and no SQLSTATE.
    pub(crate) fn new(code: &'static str, message: String) -> Self {
        ToolError {
            code,
            message,
            sqlstate: None,
            error_number: None,
            class: None,
            state: None,
            request_id: None,
            reason: None,
            hint: None,
            ceiling: None,
            run_class: None,
            unsure: None,
            tells_doubt: false,
        }
    }

    /// The client cancelled the call before its statement was sent.
    pub(crate) fn not_sent() -> Self {
        let mut error = ToolError::new(
            "cancelled",
            "the call was cancelled before the statement was sent, so nothing ran".to_owned(),
        );
        error.run_class = Some(RunClass::NotSent);
        error
    }

    /// The workspace stopped loading between calls.
    pub(crate) fn from_open(e: &OpenError) -> Self {
        ToolError::new("workspace", e.to_string())
    }

    /// No exposed connection is named `name`; an unexposed one reads exactly like an absent one.
    pub(crate) fn no_connection(name: &str) -> Self {
        ToolError::new(
            "no_connection",
            format!("no connection named {name:?}; call list_connections"),
        )
    }

    /// `name` is a connection but declares no databases of its own, as a child never does.
    pub(crate) fn not_a_parent(name: &str) -> Self {
        ToolError::new(
            "not_a_parent",
            format!("connection {name:?} declares no databases; call list_connections"),
        )
    }

    /// The connection's secret could not be resolved. An environment secret refused for a new
    /// target gets its own code; only the user can confirm the target, so the AI is told to
    /// leave the command to them and never how to run it unattended.
    pub(crate) fn from_secret(e: &SecretError) -> Self {
        match e {
            SecretError::EnvTargetChanged { owner, .. } => ToolError::new(
                "secret_target",
                format!(
                    "{e}. If the user made this change, they can confirm it by running \
                     `dbento secret pin {owner}` themselves."
                ),
            ),
            // The core text names the local tls_ca path, which never reaches the AI.
            SecretError::TlsCaUnreadable { connection, .. } => ToolError::new(
                "secret",
                format!("connection '{connection}': its tls_ca file cannot be read"),
            ),
            SecretError::CaUnbound { connection } => ToolError::new(
                "secret",
                format!(
                    "connection '{connection}': its tls_ca file was not read before its password \
                     was looked up"
                ),
            ),
            _ => ToolError::new("secret", e.to_string()),
        }
    }

    /// The session did not open; a missing SQLite file counts as no connection. No message
    /// carries a local path, so an SSH failure whose core text can name a known_hosts, identity
    /// or ssh config file is reworded to its host, port, line and fingerprint, or a fixed text.
    pub(crate) fn from_connect(e: &ConnectError) -> Self {
        match e {
            ConnectError::NotFound { .. } => ToolError::new(
                "no_connection",
                "the connection's database file does not exist".to_owned(),
            ),
            ConnectError::SshHostKeyUnknown { .. } => ToolError::new("ssh_host_key", e.to_string()),
            ConnectError::TlsFile {
                host,
                setting,
                reason,
                ..
            } => ToolError::new(
                "connect",
                format!("TLS with {host} failed: the connection's {setting} file: {reason}"),
            ),
            // The check's text names the hidden column, the path to it and its remedy, never a
            // secret; it needs no keychain hint, since the login itself is what is wrong.
            ConnectError::AiAccess { error } => ToolError::new("ai_access", error.to_string()),
            ConnectError::SshHostKeyChanged {
                host,
                port,
                fingerprint,
                line,
                problem,
                ..
            } => {
                let verb = match problem {
                    HostKeyProblem::Changed => "differs from",
                    HostKeyProblem::Revoked => "is revoked at",
                    HostKeyProblem::Unreadable => "cannot be read at",
                    HostKeyProblem::RevokedCa => "is signed by a CA marked @revoked at",
                    HostKeyProblem::CertExpired
                    | HostKeyProblem::CertNotYetValid
                    | HostKeyProblem::CertWrongPrincipal
                    | HostKeyProblem::CertNotHost
                    | HostKeyProblem::CertUnknownOption
                    | HostKeyProblem::CertUntrustedCa
                    | HostKeyProblem::CertSha1Signature => {
                        "has a host certificate that fails the checks for the CA at"
                    }
                    _ => "is refused at",
                };
                ToolError::new(
                    "ssh_host_key",
                    format!(
                        "the SSH host key of {host}:{port} {verb} line {line} of a known_hosts \
                         file ({fingerprint}); the user must resolve it"
                    ),
                )
            }
            ConnectError::SshConnect { address, .. } => {
                ToolError::new("ssh", format!("cannot reach the SSH server {address}"))
            }
            ConnectError::SshAuth { message, hop, .. } => {
                let advice = "SSH login to this connection's server failed; run `dbento query` \
                              on it or open it in the app to see which methods were tried";
                // A jump host's failure keeps the core message's head, which names only the
                // hop's login; the tried steps after it can hold local key paths. A withheld
                // message has no such head, so the place alone is told.
                let text = match (hop, message.split_once("; tried")) {
                    (Some(_), Some((head, _))) => format!("{head}: {advice}"),
                    (Some((n, m)), None) => {
                        format!("the SSH sign-in failed (jump host {n} of {m}): {advice}")
                    }
                    (None, _) => advice.to_owned(),
                };
                ToolError::new("ssh", text)
            }
            ConnectError::SshUnsupported { .. } => ToolError::new(
                "ssh",
                "this connection's SSH settings use something Dbento cannot do yet; run \
                 `dbento query` on it to see what"
                    .to_owned(),
            ),
            ConnectError::SshTunnel { .. }
            | ConnectError::SshPromptCancelled { .. }
            | ConnectError::SshPromptTimedOut { .. } => ToolError::new("ssh", e.to_string()),
            ConnectError::SshPromptUnavailable { .. } => ToolError::new(
                "ssh",
                "this connection's SSH server asks for typed answers, such as a one-time code, \
                 which an AI client can never give; open it in the Dbento app"
                    .to_owned(),
            ),
            // The proxy's address only: its own refusal text is never relayed to the client.
            ConnectError::ProxyConnect { address, .. } => ToolError::new(
                "proxy",
                format!("cannot reach the database through the proxy {address}"),
            ),
            ConnectError::ProxyAuth { address } => ToolError::new(
                "proxy",
                format!("the proxy {address} refused the credentials"),
            ),
            _ => ToolError::new("connect", e.to_string()),
        }
    }

    /// Sets `hint` on a `connect` failure; any other code keeps its own wording.
    pub(crate) fn with_hint(mut self, hint: Option<String>) -> Self {
        if self.code == "connect" {
            self.hint = hint.map(String::into_boxed_str);
        }
        self
    }

    /// A statement or catalog query failed; only a database error carries a SQLSTATE. An
    /// engine with its own SQLSTATE (MySQL) also reports its native code as `error_number`,
    /// and SQL Server, which has none, reports its number there with `class` and `state`.
    pub(crate) fn from_execute(e: &ExecuteError) -> Self {
        let mut error = ToolError::describe_execute(e);
        // A refusal before the statement is sent proves nothing was written, on any engine. What
        // the database answered is judged in `from_write`, which knows the statement.
        if matches!(
            e,
            ExecuteError::Syntax { .. }
                | ExecuteError::TransactionControl { .. }
                | ExecuteError::Unsupported { .. }
                | ExecuteError::UnboundParameters { .. }
                | ExecuteError::ReadOnlyViolation {
                    saved_nothing: true,
                    unconfirmed: false,
                    ..
                }
        ) {
            error.run_class = Some(RunClass::Failed);
        }
        error
    }

    /// The code and wording of `from_execute`, with no run class.
    fn describe_execute(e: &ExecuteError) -> Self {
        let code = match e {
            ExecuteError::Database {
                code,
                message,
                sqlstate,
                class,
                state,
                hint,
                ..
            } => {
                return ToolError {
                    code: "database",
                    message: message.clone(),
                    sqlstate: sqlstate
                        .clone()
                        .or_else(|| class.is_none().then(|| code.clone()))
                        .map(String::into_boxed_str),
                    error_number: (sqlstate.is_some() || class.is_some())
                        .then(|| code.as_str().into()),
                    class: *class,
                    state: *state,
                    request_id: None,
                    reason: None,
                    hint: hint.as_deref().map(Box::from),
                    ceiling: None,
                    run_class: None,
                    unsure: None,
                    tells_doubt: false,
                };
            }
            // The hint would invite a second run of a write that may have been saved.
            ExecuteError::ReadOnlyViolation { .. } if e.write_unconfirmed() => "read_only",
            ExecuteError::ReadOnlyViolation { .. } => {
                return ToolError::new("read_only", format!("{e}{USE_EXECUTE}"));
            }
            ExecuteError::ReadOnlyEscaped => "read_only_escaped",
            ExecuteError::Timeout => "timeout",
            ExecuteError::Cancelled => "cancelled",
            // Never sent, for an earlier stop that is still on its way.
            ExecuteError::StopPending { .. } => "stop_pending",
            ExecuteError::TransactionControl { .. } => "transaction_control",
            ExecuteError::Unsupported { .. } => "unsupported",
            ExecuteError::Unreadable { .. } => "unreadable",
            ExecuteError::Syntax { .. } => "syntax",
            // MCP binds no values, so the AI must write them into the statement itself.
            ExecuteError::UnboundParameters { names } => {
                return ToolError::new(
                    "unbound_parameters",
                    format!(
                        "the statement has placeholders ({}) that need values, and this \
                         server binds no parameters; write the values into the SQL",
                        names.join(", ")
                    ),
                );
            }
            ExecuteError::SessionClosed
            | ExecuteError::WriteUnconfirmed
            | ExecuteError::SessionEnded { .. }
            | ExecuteError::AnswerLost {
                session_open: false,
                ..
            }
            | ExecuteError::StoppedAtDrainCap => "session_closed",
            // Over HTTP the session goes on, so this reads as any other transport failure does.
            ExecuteError::AnswerLost { .. } => {
                let mut error = ToolError::new("database", e.to_string());
                error.sqlstate = Some("transport".into());
                return error;
            }
            _ => "internal",
        };
        ToolError::new(code, e.to_string())
    }

    /// As `from_execute`, with `engine`'s own words for a stop, which say what the stop kept.
    pub(crate) fn from_execute_on(e: &ExecuteError, engine: Engine) -> Self {
        let mut error = ToolError::from_execute(e);
        if matches!(
            e,
            ExecuteError::StoppedAtDrainCap | ExecuteError::Timeout | ExecuteError::Cancelled
        ) {
            error.message = e.message_for(engine);
        }
        error
    }

    /// As `from_execute_on`, for `sql`, a possible write: its run class is the core's verdict on
    /// the write, and it knows the words for the doubt an unknown one leaves.
    pub(crate) fn from_write(e: &ExecuteError, engine: Engine, sql: &str) -> Self {
        let mut error = ToolError::from_execute_on(e, engine);
        error.tells_doubt = e.write_unconfirmed();
        error.unsure = e.unsure_write(engine, sql).map(String::into_boxed_str);
        error.run_class = match e.write_fate(engine, sql) {
            WriteFate::NotSaved => Some(RunClass::Failed),
            WriteFate::Saved => Some(RunClass::Ran),
            WriteFate::Unknown | _ => None,
        };
        if let Some(undone) = e.undone_write(engine, sql) {
            error.message = undone;
        }
        if error.run_class.is_none()
            && let Some(refusal) = error.message.strip_suffix(USE_EXECUTE)
        {
            error.message = refusal.to_owned();
        }
        error
    }

    /// An introspection failed; a catalog answer of the wrong shape is still the database's,
    /// while an engine without that catalog is `unsupported`.
    pub(crate) fn from_introspect(e: &IntrospectError) -> Self {
        match e {
            IntrospectError::Execute(e) => ToolError::from_execute(e),
            IntrospectError::Unsupported { .. } => ToolError::new("unsupported", e.to_string()),
            _ => ToolError::new("database", e.to_string()),
        }
    }

    /// The SQLSTATE or SQLite extended result code of a `database` error.
    #[cfg(test)]
    pub(crate) fn sqlstate(&self) -> Option<&str> {
        self.sqlstate.as_deref()
    }

    /// Attaches the user's ceiling to an `above_ceiling` refusal; a value that does not fit is
    /// left off.
    pub(crate) fn with_ceiling(mut self, ceiling: u64) -> Self {
        self.ceiling = u32::try_from(ceiling).ok().and_then(NonZeroU32::new);
        self
    }

    /// The same failure naming the approval request it concerns.
    pub(crate) fn with_request_id(mut self, id: &str) -> Self {
        self.request_id = Some(id.into());
        self
    }

    /// The same denial carrying the reason the user typed, when there is one.
    pub(crate) fn with_reason(mut self, reason: Option<String>) -> Self {
        self.reason = reason.map(String::into_boxed_str);
        self
    }

    /// What this failure proves about the statement's write, when it proves anything.
    pub(crate) fn run_class(&self) -> Option<RunClass> {
        self.run_class
    }

    /// Whether the message says that the write may or may not have been saved.
    pub(crate) fn tells_doubt(&self) -> bool {
        self.tells_doubt
    }

    /// The same failure with the doubt it leaves about the write, if any, told in its message.
    pub(crate) fn telling_doubt(mut self) -> Self {
        if let Some(text) = self.unsure.take() {
            self.message = text.into();
            self.tells_doubt = true;
        }
        self
    }

    /// Whether the statement was stopped, by a cancel or by its timeout.
    pub(crate) fn stopped(&self) -> bool {
        matches!(self.code, "cancelled" | "timeout")
    }

    /// This failure of a granted call before its statement was sent, as the `not_run` answer for
    /// request `id`: every field it carried stays, and the message first says the grant is spent.
    pub(crate) fn into_not_run(mut self, id: &str) -> Self {
        // The identical call would only be refused again, before anyone is asked.
        let retry = match self.code {
            "no_connection" | "read_only_connection" | "database" | "syntax" | "unsupported" => "",
            _ => "; retry the identical call to ask the user again",
        };
        self.code = "not_run";
        self.message = format!(
            "the statement was not sent, so nothing ran, and approval request {id} is \
             spent{retry}; {}",
            self.message
        );
        self.with_request_id(id)
    }

    /// This failure, met before the approval of request `id` was used, as the waiting call's
    /// answer: every field it carried stays, and the message first says so.
    pub(crate) fn into_unspent(mut self, id: &str) -> Self {
        self.message = format!(
            "in this call nothing ran, and it left approval request {id} unspent; once this is \
             fixed, retry the identical call; {}",
            self.message
        );
        self.with_request_id(id)
    }

    /// This failure of a statement that `execute` refuses too, as a read or as one that ends with
    /// the call: a read-only refusal then says that no tool runs it instead of pointing there.
    pub(crate) fn not_for_execute(self) -> Self {
        self.refused_by_both(
            "`execute` takes only writes, so it refuses this too",
            IN_THE_APP,
        )
    }

    /// `not_for_execute` for a statement that makes only a temporary object. A libSQL server
    /// refuses most of those itself, so there the app is not named as a way out.
    pub(crate) fn temporary_for_execute(self, engine: Engine) -> Self {
        let way_out = if engine == Engine::Libsql {
            ""
        } else {
            IN_THE_APP
        };
        self.refused_by_both(
            "`execute` refuses this too, since a temporary object is gone when the call ends",
            way_out,
        )
    }

    /// Puts `why` in place of the pointer to `execute`, where a read-only refusal has one, and
    /// ends with `way_out`.
    fn refused_by_both(mut self, why: &str, way_out: &str) -> Self {
        if let Some(refusal) = self.message.strip_suffix(USE_EXECUTE) {
            self.message = format!("{refusal}; {why}: this server cannot run it.{way_out}");
        }
        self
    }

    /// The same failure with `first` told before its message.
    pub(crate) fn after(mut self, first: &str) -> Self {
        self.message = format!("{first} {}", self.message);
        self
    }

    /// The same failure with `note` appended to its message.
    pub(crate) fn with_note(mut self, note: &str) -> Self {
        self.message.push_str(note);
        self
    }

    /// The error code, such as `"workspace"` or `"internal"`.
    pub(crate) fn code(&self) -> &str {
        self.code
    }

    /// The human-readable message.
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// The `{"error": {...}}` object, with `sqlstate`, `error_number`, `class`, `state`,
    /// `request_id`, `reason` and `hint` only when set.
    fn to_value(&self) -> Value {
        let mut error = Map::new();
        error.insert("code".into(), json!(self.code));
        error.insert("message".into(), json!(self.message));
        if let Some(sqlstate) = &self.sqlstate {
            error.insert("sqlstate".into(), json!(sqlstate));
        }
        if let Some(number) = &self.error_number {
            error.insert("error_number".into(), json!(number));
        }
        if let Some(class) = self.class {
            error.insert("class".into(), json!(class));
        }
        if let Some(state) = self.state {
            error.insert("state".into(), json!(state));
        }
        if let Some(id) = &self.request_id {
            error.insert("request_id".into(), json!(id));
        }
        if let Some(reason) = &self.reason {
            error.insert("reason".into(), json!(reason));
        }
        if let Some(hint) = &self.hint {
            error.insert("hint".into(), json!(hint));
        }
        if let Some(ceiling) = self.ceiling {
            error.insert("ceiling".into(), json!(ceiling.get()));
        }
        json!({ "error": error })
    }
}

impl IntoCallToolResult for ToolError {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        // A message can quote database text, so the error is one fenced text block like any result.
        let text = fence(&self.to_value().to_string());
        Ok(CallToolResult::error(vec![ContentBlock::text(text)]).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbento_core::{ConnectCause, WriteFate};
    use std::time::Duration;

    #[test]
    fn a_ceiling_rides_on_the_error_only_when_set() {
        let v = ToolError::new("above_ceiling", "x".to_owned())
            .with_ceiling(2000)
            .to_value();
        assert_eq!(v["error"]["ceiling"], 2000, "{v}");
        let v = ToolError::new("locked", "x".to_owned()).to_value();
        assert!(v["error"].get("ceiling").is_none(), "{v}");
    }

    #[test]
    fn a_secret_sent_elsewhere_has_its_own_code_and_the_pin_fix() {
        let e = ToolError::from_secret(&SecretError::EnvTargetChanged {
            variable: "DBENTO_SECRET_PROD".into(),
            connection: "prod".into(),
            owner: "prod".into(),
            target: "postgres u@h:5432/d".into(),
        });
        assert_eq!(e.code(), "secret_target");
        assert!(
            e.message.contains("refusing to send DBENTO_SECRET_PROD"),
            "{}",
            e.message
        );
        assert!(
            e.message.contains("dbento secret pin prod"),
            "{}",
            e.message
        );
        assert!(
            !e.message.contains("--yes"),
            "the AI is never told how to confirm without a terminal: {}",
            e.message
        );
        assert!(e.message.contains("themselves"), "{}", e.message);
        let other = ToolError::from_secret(&SecretError::Missing {
            variable: "V".into(),
        });
        assert_eq!(other.code(), "secret");
    }

    #[test]
    fn a_tls_ca_secret_failure_never_names_the_local_file() {
        let path = "/home/someone/private/ca.pem";
        for e in [
            SecretError::TlsCaUnreadable {
                connection: "prod".into(),
                path: path.into(),
                reason: format!("{path}: no such file"),
            },
            SecretError::CaUnbound {
                connection: "prod".into(),
            },
        ] {
            let t = ToolError::from_secret(&e);
            assert_eq!(t.code(), "secret");
            assert!(!t.message.contains("/home"), "{}", t.message);
            assert!(!t.message.contains("ca.pem"), "{}", t.message);
            assert!(t.message.contains("prod"), "{}", t.message);
            assert!(t.message.contains("tls_ca"), "{}", t.message);
        }
    }

    #[test]
    fn a_secret_hint_rides_on_a_connect_failure_and_never_on_an_ssh_one() {
        let refused = ConnectError::Refused {
            address: "h:9".into(),
            message: "refused".into(),
        };
        let v = ToolError::from_connect(&refused)
            .with_hint(Some("save it".to_owned()))
            .to_value();
        assert_eq!(v["error"]["hint"], "save it", "{v}");
        let v = ToolError::from_connect(&refused).with_hint(None).to_value();
        assert!(v["error"].get("hint").is_none(), "{v}");
        let ssh = ConnectError::SshConnect {
            address: "jump:22".into(),
            message: "refused".into(),
            cause: ConnectCause::Other,
        };
        let v = ToolError::from_connect(&ssh)
            .with_hint(Some("save it".to_owned()))
            .to_value();
        assert!(
            v["error"].get("hint").is_none(),
            "an SSH failure keeps its own wording: {v}"
        );
    }

    #[test]
    fn every_core_error_maps_to_its_fixed_code() {
        let cases = [
            (
                ToolError::from_connect(&ConnectError::NotFound {
                    path: "/x.db".into(),
                }),
                "no_connection",
            ),
            (
                ToolError::from_connect(&ConnectError::Open {
                    message: "refused".into(),
                    cause: ConnectCause::Other,
                }),
                "connect",
            ),
            (
                ToolError::from_connect(&ConnectError::Tls {
                    host: "h".into(),
                    message: "bad".into(),
                }),
                "connect",
            ),
            (
                ToolError::from_connect(&ConnectError::InvalidTimeout {
                    timeout: Duration::ZERO,
                }),
                "connect",
            ),
            (
                ToolError::from_connect(&ConnectError::Unsupported { reason: "x".into() }),
                "connect",
            ),
            (
                ToolError::from_secret(&SecretError::Missing {
                    variable: "V".into(),
                }),
                "secret",
            ),
            (
                ToolError::from_secret(&SecretError::Unavailable {
                    message: "locked".into(),
                }),
                "secret",
            ),
            (
                ToolError::from_execute(&ExecuteError::database("42P01", "no")),
                "database",
            ),
            (ToolError::from_execute(&ExecuteError::Timeout), "timeout"),
            (
                ToolError::from_execute(&ExecuteError::Cancelled),
                "cancelled",
            ),
            (
                ToolError::from_execute(&ExecuteError::StopPending { stranded: false }),
                "stop_pending",
            ),
            (
                ToolError::from_execute(&ExecuteError::read_only("ro")),
                "read_only",
            ),
            (
                ToolError::from_execute(&ExecuteError::TransactionControl {
                    reason: "tc".into(),
                }),
                "transaction_control",
            ),
            (
                ToolError::from_execute(&ExecuteError::Unsupported {
                    reason: "copy".into(),
                }),
                "unsupported",
            ),
            (
                ToolError::from_execute(&ExecuteError::unreadable("not UTF-8", false)),
                "unreadable",
            ),
            (
                ToolError::from_execute(&ExecuteError::SessionClosed),
                "session_closed",
            ),
            (
                ToolError::from_execute(&ExecuteError::StoppedAtDrainCap),
                "session_closed",
            ),
            (
                ToolError::from_execute(&ExecuteError::WriteUnconfirmed),
                "session_closed",
            ),
            (
                ToolError::from_execute(&ExecuteError::SessionEnded {
                    reason: "the connection to the server was lost".into(),
                }),
                "session_closed",
            ),
            (
                ToolError::from_introspect(&IntrospectError::Execute(ExecuteError::Timeout)),
                "timeout",
            ),
            (
                ToolError::from_introspect(&IntrospectError::Unexpected {
                    message: "shape".into(),
                }),
                "database",
            ),
        ];
        for (e, code) in cases {
            assert_eq!(e.code(), code, "{}", e.message());
        }
    }

    #[test]
    fn ssh_errors_map_to_their_own_codes() {
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEpl7XIrO05PhGnrhKwH5QLVhB9hgippRySbUyJFSjRd";
        let cases = [
            (
                ConnectError::SshHostKeyUnknown {
                    host: "h".into(),
                    port: 22,
                    key: dbento_core::HostKey::from_openssh("h", 22, key).unwrap(),
                },
                "ssh_host_key",
            ),
            (
                ConnectError::SshHostKeyChanged {
                    host: "h".into(),
                    port: 22,
                    fingerprint: "SHA256:x".into(),
                    file: "/k".into(),
                    line: 1,
                    problem: dbento_core::HostKeyProblem::Changed,
                },
                "ssh_host_key",
            ),
            (
                ConnectError::SshConnect {
                    address: "h:22".into(),
                    message: "m".into(),
                    cause: ConnectCause::Other,
                },
                "ssh",
            ),
            (
                ConnectError::SshAuth {
                    message: "m".into(),
                    hop: None,
                    missing: Vec::new(),
                },
                "ssh",
            ),
            (
                ConnectError::SshUnsupported {
                    message: "m".into(),
                },
                "ssh",
            ),
            (
                ConnectError::SshTunnel {
                    message: "m".into(),
                    cause: ConnectCause::Other,
                },
                "ssh",
            ),
        ];
        for (e, code) in cases {
            let t = ToolError::from_connect(&e);
            assert_eq!(t.code(), code, "{e}");
        }
    }

    #[test]
    fn ssh_messages_leave_out_local_paths() {
        let changed = ToolError::from_connect(&ConnectError::SshHostKeyChanged {
            host: "bastion".into(),
            port: 2222,
            fingerprint: "SHA256:abc".into(),
            file: "/home/u/.ssh/known_hosts".into(),
            line: 7,
            problem: dbento_core::HostKeyProblem::Revoked,
        });
        for part in ["bastion:2222", "SHA256:abc", "line 7", "revoked"] {
            assert!(
                changed.message().contains(part),
                "{part}: {}",
                changed.message()
            );
        }
        let auth = ToolError::from_connect(&ConnectError::SshAuth {
            message: "key /home/u/.ssh/id_ed25519: rejected".into(),
            hop: None,
            missing: Vec::new(),
        });
        let unsupported = ToolError::from_connect(&ConnectError::SshUnsupported {
            message: "Match in /home/u/.ssh/config is not supported yet".into(),
        });
        let connect = ToolError::from_connect(&ConnectError::SshConnect {
            address: "bastion:22".into(),
            message: "cannot read /home/u/.ssh/config: denied".into(),
            cause: ConnectCause::Other,
        });
        assert!(
            connect.message().contains("bastion:22"),
            "{}",
            connect.message()
        );
        // A jump host's failure keeps its login head but drops the key paths in its tried steps.
        let hop = ToolError::from_connect(&ConnectError::SshAuth {
            message: "could not sign in as u@h:22 (jump host 1 of 2); tried key /home/x/.ssh/id: \
                      rejected"
                .into(),
            hop: Some((1, 2)),
            missing: Vec::new(),
        });
        assert!(
            hop.message()
                .starts_with("could not sign in as u@h:22 (jump host 1 of 2)"),
            "{}",
            hop.message()
        );
        let target = ToolError::from_connect(&ConnectError::SshAuth {
            message: "could not sign in as u@h:22; tried key /home/x/.ssh/id: rejected".into(),
            hop: None,
            missing: Vec::new(),
        });
        assert!(
            target
                .message()
                .starts_with("SSH login to this connection's server failed"),
            "{}",
            target.message()
        );
        for t in [&changed, &auth, &unsupported, &connect, &hop, &target] {
            assert!(!t.message().contains("/home"), "{}", t.message());
        }
    }

    #[test]
    fn a_withheld_jump_host_failure_still_names_its_place() {
        let hop = ToolError::from_connect(&ConnectError::SshAuth {
            message: "the SSH sign-in failed (jump host 1 of 2). Its message is withheld, because \
                      `ssh.jump` may hold a password."
                .into(),
            hop: Some((1, 2)),
            missing: vec!["--ssh-password"],
        });
        assert!(
            hop.message().starts_with(
                "the SSH sign-in failed (jump host 1 of 2): SSH login to this connection's server"
            ),
            "{}",
            hop.message()
        );
    }

    #[test]
    fn every_unsupported_ssh_setting_reads_one_fixed_text() {
        for message in [
            "SSH tunnels for MySQL are not available yet",
            "no home directory to read SSH settings from",
            "Match in /home/u/.ssh/config is not supported yet",
        ] {
            let t = ToolError::from_connect(&ConnectError::SshUnsupported {
                message: message.into(),
            });
            assert_eq!(
                (t.code(), t.message()),
                (
                    "ssh",
                    "this connection's SSH settings use something Dbento cannot do yet; run `dbento query` on it to see what"
                )
            );
        }
    }

    #[test]
    fn a_database_error_keeps_its_code_and_a_read_only_one_points_at_execute() {
        let e = ToolError::from_execute(&ExecuteError::database(
            "42P01",
            "relation \"nope\" does not exist",
        ));
        assert_eq!(e.sqlstate(), Some("42P01"));
        assert!(e.message().contains("nope"), "{}", e.message());
        let e = ToolError::from_execute(&ExecuteError::read_only(
            "cannot execute INSERT in a read-only transaction",
        ));
        assert_eq!(e.sqlstate(), None);
        assert!(e.message().contains("INSERT"), "{}", e.message());
        assert!(e.message().contains("execute"), "{}", e.message());
    }

    #[test]
    fn an_error_without_its_own_sqlstate_has_no_error_number() {
        let v = ToolError::from_execute(&ExecuteError::database("42P01", "no")).to_value();
        assert_eq!(v["error"]["sqlstate"], "42P01", "{v}");
        assert!(v["error"].get("error_number").is_none(), "{v}");
        let v = ToolError::from_execute(&ExecuteError::Timeout).to_value();
        assert!(v["error"].get("error_number").is_none(), "{v}");
    }

    const EVERY_ENGINE: [Engine; 11] = [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
        Engine::Libsql,
    ];

    /// A database error whose driver proved that nothing was saved, or told a doubt.
    fn marked(proved: bool, doubted: bool) -> ExecuteError {
        let mut e = ExecuteError::database("1", "refused");
        if let ExecuteError::Database {
            saved_nothing,
            unconfirmed,
            ..
        } = &mut e
        {
            *saved_nothing = proved;
            *unconfirmed = doubted;
        }
        e
    }

    /// As `marked`, for a refusal in the name of a read-only session.
    fn refusal(proved: bool, doubted: bool) -> ExecuteError {
        let mut e = ExecuteError::read_only("no");
        if let ExecuteError::ReadOnlyViolation {
            saved_nothing,
            unconfirmed,
            ..
        } = &mut e
        {
            *saved_nothing = proved;
            *unconfirmed = doubted;
        }
        e
    }

    /// The hint invites a second run, so it stands only where the first surely saved nothing.
    #[test]
    fn a_read_only_refusal_points_at_execute_only_when_nothing_was_saved() {
        for engine in EVERY_ENGINE {
            for sql in ["INSERT INTO t VALUES (1)", "CALL p()"] {
                for (proved, doubted) in [(false, false), (true, false), (false, true)] {
                    let e = refusal(proved, doubted);
                    let unsaved = e.write_fate(engine, sql) == WriteFate::NotSaved;
                    let t = ToolError::from_write(&e, engine, sql);
                    assert_eq!(t.code(), "read_only");
                    assert_eq!(t.run_class(), unsaved.then_some(RunClass::Failed));
                    let told = t.message().ends_with(USE_EXECUTE);
                    assert_eq!(told, unsaved, "{engine:?} {sql}: {}", t.message());
                    let t = t.telling_doubt();
                    let told = t.message().ends_with(USE_EXECUTE);
                    assert_eq!(told, unsaved, "{engine:?} {sql}: {}", t.message());
                    assert_eq!(t.tells_doubt(), !unsaved, "{engine:?} {sql}");
                }
            }
        }
        // Told without its statement, as a catalog read is, only its own doubt counts.
        let told = ToolError::from_execute(&refusal(false, true));
        assert!(!told.message().contains(USE_EXECUTE), "{}", told.message());
        assert_eq!(told.run_class(), None);
    }

    /// What the AI's approval records and what the app and the CLI tell must not differ.
    #[test]
    fn the_run_class_and_the_told_doubt_follow_the_cores_verdict() {
        let insert = "INSERT INTO t VALUES (1)";
        for engine in EVERY_ENGINE {
            // Their own words for the cap tell the open outcome, or their driver never raises it.
            let cap_tells = matches!(
                engine,
                Engine::Mssql
                    | Engine::Surrealdb
                    | Engine::Mongodb
                    | Engine::Redis
                    | Engine::Dynamodb
                    | Engine::S3
            );
            for (e, silent) in [
                (marked(false, false), false),
                (marked(true, false), false),
                (marked(true, true), true),
                (refusal(false, false), false),
                (refusal(true, false), false),
                (refusal(true, true), true),
                (ExecuteError::Cancelled, false),
                (ExecuteError::Timeout, false),
                (ExecuteError::StoppedAtDrainCap, cap_tells),
                (ExecuteError::unreadable("not UTF-8", true), false),
                (ExecuteError::unreadable("not UTF-8", false), false),
                (ExecuteError::WriteUnconfirmed, true),
                (ExecuteError::ReadOnlyEscaped, true),
                (ExecuteError::answer_lost("lost", true), true),
                (ExecuteError::SessionClosed, true),
                (ExecuteError::ResultExpired, true),
            ] {
                let case = format!("{engine:?} {e}");
                let (class, unknown) = match e.write_fate(engine, insert) {
                    WriteFate::NotSaved => (Some(RunClass::Failed), false),
                    WriteFate::Saved => (Some(RunClass::Ran), false),
                    WriteFate::Unknown => (None, true),
                    other => panic!("{case}: {other:?}"),
                };
                let t = ToolError::from_write(&e, engine, insert);
                assert_eq!(t.run_class(), class, "{case}");
                let told = e.unsure_write(engine, insert);
                assert_eq!(told.is_some(), unknown && !silent, "{case}: {told:?}");
                let t = t.telling_doubt();
                assert_eq!(t.run_class(), class, "{case}: telling it changes no class");
                if let Some(told) = told {
                    assert_eq!(t.message(), told, "{case}");
                    assert!(t.tells_doubt(), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_database_error_proves_a_failed_write_only_on_engines_that_roll_back() {
        let db = ExecuteError::database("23505", "duplicate key");
        for engine in EVERY_ENGINE {
            let rolls_back = matches!(engine, Engine::Postgres | Engine::Sqlite | Engine::Duckdb);
            let class = ToolError::from_write(&db, engine, "INSERT INTO t VALUES (1)").run_class();
            assert_eq!(class, rolls_back.then_some(RunClass::Failed), "{engine:?}");
            // Without the statement nobody can judge, so this one only words the error.
            let worded = ToolError::from_execute_on(&db, engine);
            assert_eq!(worded.run_class(), None, "{engine:?}");
        }
        let insert = "INSERT INTO t VALUS (1)";
        let unrun = ExecuteError::database("SQL_PARSE_ERROR", "unsupported statement");
        let unproved = ExecuteError::database("1064", "near VALUS");
        let proved = marked(true, false);
        for (e, engine, sql, class) in [
            // The code alone is no proof; the driver marks its own refusals.
            (&unrun, Engine::Libsql, insert, None),
            (&unrun, Engine::Mysql, insert, None),
            (&proved, Engine::Libsql, insert, Some(RunClass::Failed)),
            (&proved, Engine::Mysql, insert, Some(RunClass::Failed)),
            (&unproved, Engine::Mysql, insert, None),
            (&unproved, Engine::Mysql, "CALL p()", None),
            (&db, Engine::Mysql, insert, None),
        ] {
            let e = ToolError::from_write(e, engine, sql);
            assert_eq!(e.run_class(), class, "{engine:?} {sql}");
        }
        assert_eq!(ToolError::from_execute(&db).run_class(), None);
        let closed = ToolError::from_execute_on(&ExecuteError::SessionClosed, Engine::Postgres);
        assert_eq!(closed.run_class(), None);
        let unbound = ExecuteError::UnboundParameters {
            names: vec!["$1".into()],
        };
        assert_eq!(
            ToolError::from_execute_on(&unbound, Engine::Mongodb).run_class(),
            Some(RunClass::Failed)
        );
    }

    /// Without a run class the granted call's outcome is unknown, so its answer ends with the
    /// note to check before retrying.
    #[test]
    fn an_unconfirmed_write_is_a_closed_session_that_proves_no_failure() {
        let e = &ExecuteError::WriteUnconfirmed;
        for t in [
            ToolError::from_execute(e),
            ToolError::from_execute_on(e, Engine::Postgres),
        ] {
            assert_eq!(t.code(), "session_closed");
            assert_eq!(t.message(), e.to_string());
            assert_eq!(t.run_class(), None);
        }
    }

    /// An open session keeps DynamoDB's transport code, yet proves no failure on any engine.
    #[test]
    fn a_lost_answer_is_coded_by_its_session_and_proves_no_failure() {
        for (open, code, sqlstate) in [
            (false, "session_closed", None),
            (true, "database", Some("transport")),
        ] {
            let e = &ExecuteError::answer_lost("dispatch failure", open);
            for t in [
                ToolError::from_execute(e),
                ToolError::from_execute_on(e, Engine::Dynamodb),
                ToolError::from_execute_on(e, Engine::Postgres),
            ] {
                assert_eq!(t.code(), code);
                assert_eq!(t.sqlstate(), sqlstate);
                assert_eq!(t.message(), e.to_string());
                assert_eq!(t.run_class(), None);
            }
        }
    }

    #[test]
    fn a_session_that_never_opened_answers_not_run_and_keeps_its_hint() {
        let v = ToolError::new("connect", "refused".to_owned())
            .with_hint(Some("set DBENTO_PG_PASSWORD".to_owned()))
            .into_not_run("abc")
            .to_value();
        assert_eq!(v["error"]["code"], "not_run", "{v}");
        assert_eq!(v["error"]["hint"], "set DBENTO_PG_PASSWORD", "{v}");
        assert_eq!(v["error"]["request_id"], "abc", "{v}");
        let message = v["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("request abc is spent"), "{v}");
        assert!(message.ends_with("; refused"), "{v}");
    }

    #[test]
    fn a_call_that_was_not_sent_advises_a_retry_only_where_one_can_help() {
        let retry = "; retry the identical call to ask the user again";
        for (code, advised) in [
            ("connect", true),
            ("secret", true),
            ("timeout", true),
            ("no_connection", false),
            ("read_only_connection", false),
            ("database", false),
            ("syntax", false),
            ("unsupported", false),
        ] {
            let e = ToolError::new(code, "why".to_owned()).into_not_run("abc");
            let advice = if advised { retry } else { "" };
            assert_eq!(e.code(), "not_run", "{code}");
            assert_eq!(
                e.message(),
                format!(
                    "the statement was not sent, so nothing ran, and approval request abc is \
                     spent{advice}; why"
                ),
                "{code}"
            );
        }
    }

    #[test]
    fn a_stop_is_worded_for_its_engine_and_a_server_free_cap_pins_mysql() {
        let on = |e: &ExecuteError, engine| ToolError::from_execute_on(e, engine);
        let cap = ExecuteError::StoppedAtDrainCap;
        assert!(
            on(&cap, Engine::Mysql)
                .message()
                .contains("may have kept part of its changes")
        );
        assert_eq!(on(&cap, Engine::Postgres).message(), cap.to_string());
        assert_eq!(on(&cap, Engine::Mysql).code(), "session_closed");
        let cancelled = on(&ExecuteError::Cancelled, Engine::Mssql);
        assert_eq!(cancelled.code(), "cancelled");
        assert!(cancelled.message().contains("may have kept"));
    }

    #[test]
    fn a_database_hint_reaches_the_client_and_is_absent_otherwise() {
        let mut denied = ExecuteError::database("AccessDenied", "Access Denied");
        if let ExecuteError::Database { hint, .. } = &mut denied {
            *hint = Some("set buckets = [\"...\"] on the connection".to_owned());
        }
        let v = ToolError::from_execute(&denied).to_value();
        assert_eq!(
            v["error"]["hint"], "set buckets = [\"...\"] on the connection",
            "{v}"
        );
        let v = ToolError::from_introspect(&IntrospectError::Execute(denied)).to_value();
        assert!(
            v["error"]["hint"].is_string(),
            "introspection keeps it: {v}"
        );
        let v = ToolError::from_execute(&ExecuteError::database("42P01", "no")).to_value();
        assert!(v["error"].get("hint").is_none(), "{v}");
    }

    #[test]
    fn unbound_parameters_have_their_own_code_and_ask_for_values_in_the_sql() {
        let e = ToolError::from_execute(&ExecuteError::UnboundParameters {
            names: vec![":id".into(), "$2".into()],
        });
        assert_eq!(e.code(), "unbound_parameters", "{}", e.message());
        assert!(e.message().contains(":id, $2"), "{}", e.message());
        assert!(e.message().contains("placeholders"), "{}", e.message());
        assert!(
            e.message().contains("binds no parameters"),
            "{}",
            e.message()
        );
    }

    #[test]
    fn an_unsupported_introspection_is_unsupported_on_every_engine() {
        let e = ToolError::from_introspect(&IntrospectError::Unsupported { what: "tables" });
        assert_eq!(e.code(), "unsupported", "{}", e.message());
    }

    #[test]
    fn a_refused_host_certificate_keeps_its_line_and_no_path() {
        let said = |problem| {
            ToolError::from_connect(&ConnectError::SshHostKeyChanged {
                host: "bastion".into(),
                port: 2222,
                fingerprint: "SHA256:abc".into(),
                file: "/home/u/.ssh/known_hosts".into(),
                line: 7,
                problem,
            })
        };
        let revoked = said(dbento_core::HostKeyProblem::RevokedCa);
        assert_eq!(revoked.code(), "ssh_host_key");
        assert!(
            revoked
                .message()
                .contains("is signed by a CA marked @revoked at line 7"),
            "{}",
            revoked.message()
        );
        let expired = said(dbento_core::HostKeyProblem::CertExpired);
        assert!(
            expired
                .message()
                .contains("has a host certificate that fails the checks for the CA at line 7"),
            "{}",
            expired.message()
        );
        for t in [revoked, expired] {
            assert!(!t.message().contains("/home/u"), "{}", t.message());
        }
    }

    #[test]
    fn a_server_asking_for_typed_answers_is_refused_for_ai_clients() {
        let t = ToolError::from_connect(&ConnectError::SshPromptUnavailable {
            login: "ops@bastion:22".into(),
            hop: None,
            tried: "key /home/u/.ssh/id: rejected".into(),
        });
        assert_eq!(t.code(), "ssh");
        assert_eq!(
            t.message(),
            "this connection's SSH server asks for typed answers, such as a one-time code, which an AI client can never give; open it in the Dbento app"
        );
    }

    #[test]
    fn a_proxycommand_never_reaches_the_ai_client() {
        let command = "aws ssm start-session --target i-0abc --profile prod";
        let failed = ConnectError::SshConnect {
            address: "10.0.0.5:22".into(),
            message: format!("ProxyCommand `{command}` exited with exit status: 255: SSO expired"),
            cause: ConnectCause::Other,
        };
        let key = dbento_core::HostKey::from_openssh(
            "10.0.0.5",
            22,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILY84+Y52dK/APwNyrey10YmkTK3XSb2Yat+Dg2fiIr5",
        )
        .unwrap()
        .with_proxy_command(Some(command.to_owned()));
        let unknown = ConnectError::SshHostKeyUnknown {
            host: "10.0.0.5".into(),
            port: 22,
            key,
        };
        for e in [failed, unknown] {
            let text = ToolError::from_connect(&e).to_value().to_string();
            assert!(
                !text.contains("i-0abc") && !text.contains("aws ssm"),
                "{text}"
            );
        }
    }

    #[test]
    fn proxy_errors_map_to_the_proxy_code_without_the_proxys_words() {
        let connect = ToolError::from_connect(&ConnectError::ProxyConnect {
            address: "proxy.corp:3128".into(),
            message: "the proxy refused the target with HTTP status 403".into(),
            cause: ConnectCause::Other,
        });
        assert_eq!(
            (connect.code(), connect.message()),
            (
                "proxy",
                "cannot reach the database through the proxy proxy.corp:3128"
            )
        );
        let auth = ToolError::from_connect(&ConnectError::ProxyAuth {
            address: "proxy.corp:3128".into(),
        });
        assert_eq!(
            (auth.code(), auth.message()),
            ("proxy", "the proxy proxy.corp:3128 refused the credentials")
        );
    }

    #[test]
    fn a_tls_file_error_names_its_setting_but_not_its_path() {
        let e = ToolError::from_connect(&ConnectError::TlsFile {
            host: "db.example.com".into(),
            setting: dbento_core::TlsSetting::Ca,
            path: "/home/someone/secret/ca.pem".into(),
            reason: "has no certificates".into(),
        });
        assert_eq!(e.code(), "connect");
        let m = e.message();
        assert!(!m.contains("/home/someone") && !m.contains("ca.pem"), "{m}");
        assert!(m.contains("db.example.com") && m.contains("tls_ca"), "{m}");
        assert!(m.contains("has no certificates"), "{m}");
    }

    #[test]
    fn an_escape_has_its_own_code_and_never_points_at_execute() {
        for e in [
            ToolError::from_execute(&ExecuteError::ReadOnlyEscaped),
            ToolError::from_execute_on(&ExecuteError::ReadOnlyEscaped, Engine::Mysql),
        ] {
            assert_eq!(e.code(), "read_only_escaped");
            assert_eq!(e.message(), ExecuteError::ReadOnlyEscaped.to_string());
            assert!(!e.message().contains("execute"), "{}", e.message());
        }
    }
}
