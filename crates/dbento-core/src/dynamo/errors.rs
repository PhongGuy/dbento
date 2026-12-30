//! DynamoDB failures as the session reports them: statement errors and the connect ping's.

use aws_sdk_dynamodb::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};

use super::client::CallError;
use super::ops::DynamoOp;
use super::statement::Kind;
use crate::aws::seeded::refresh_failure;
use crate::aws::tunnel::{TunnelDown, TunnelRefused, in_chain};
use crate::session::{ConnectCause, ConnectError, ExecuteError};

/// The hint on every throttling error.
pub(crate) const THROTTLED_HINT: &str = "the table's capacity is exhausted; retry later";
/// The hint on a ValidationException for a request that carried a `NextToken`.
pub(crate) const STALE_TOKEN_HINT: &str = "run the query again";

/// Why the session ended with its SSH link.
const TUNNEL_CLOSED: &str = "the SSH tunnel closed";

const THROTTLING: [&str; 3] = [
    "ProvisionedThroughputExceededException",
    "RequestLimitExceeded",
    "ThrottlingException",
];
const AUTH: [&str; 4] = [
    "UnrecognizedClientException",
    "InvalidClientTokenId",
    "InvalidSignatureException",
    "ExpiredTokenException",
];

/// The codes DynamoDB turns a request down with before it changes an item. Any other code may be
/// that of something in between, which can answer after it passed the request on.
const REFUSALS: [&str; 21] = [
    "AccessDeniedException",
    "ConditionalCheckFailedException",
    "DuplicateItemException",
    "ExpiredTokenException",
    "IncompleteSignatureException",
    "InvalidClientTokenId",
    "InvalidSignatureException",
    "ItemCollectionSizeLimitExceededException",
    "LimitExceededException",
    "MissingAuthenticationTokenException",
    "ProvisionedThroughputExceededException",
    "ReplicatedWriteConflictException",
    "RequestLimitExceeded",
    "ResourceInUseException",
    "ResourceNotFoundException",
    "SerializationException",
    "ThrottlingException",
    "TransactionConflictException",
    "UnknownOperationException",
    "UnrecognizedClientException",
    "ValidationException",
];

/// Whether a request that got no answer had a connection to go out on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    No,
    Yes,
    /// It failed without a word from hyper, most likely before it was sent.
    Unproven,
}

/// What went wrong, independent of whether a statement or the ping asked.
enum Failure {
    Refused(DynamoOp),
    /// The SSH link carrying the requests is gone; the text names the route. `sent` when the
    /// request may have gone out first.
    TunnelDown {
        message: String,
        sent: bool,
    },
    /// The SSH server would not open a channel to the endpoint, or the proxy refused it.
    TunnelRefused(ConnectError),
    /// The credentials provider failed to refresh, so nothing was sent.
    Credentials {
        message: String,
        hint: Option<String>,
    },
    Timeout(String),
    /// The transport failed.
    Unreachable {
        cause: String,
        sent: Sent,
    },
    /// The answer broke off after a head that was no refusal.
    Cut {
        status: u16,
        cause: String,
    },
    Service {
        code: String,
        message: String,
        /// A 4xx: the request was turned down.
        refused: bool,
    },
    Http(u16),
    /// The request could not be built, so nothing was sent.
    Unbuilt(String),
    Other(String),
}

/// Sorts a call failure: the SSH tunnel's own failures first, then a failed credentials
/// refresh, since nothing was sent; then a coded reply, a codeless reply by its status, and
/// the transport. A dispatch that timed out counts as a timeout, any other as unreachable, sent
/// only when hyper failed after it had connected.
fn classify<E>(error: CallError<E>) -> Failure
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let error = match error {
        CallError::Refused(op) => return Failure::Refused(op),
        CallError::Sdk(error) => *error,
    };
    if let Some(down) = in_chain::<TunnelDown>(&error) {
        return Failure::TunnelDown {
            message: down.to_string(),
            sent: down.sent,
        };
    }
    if let Some(refused) = in_chain::<TunnelRefused>(&error) {
        return Failure::TunnelRefused(refused.0.clone());
    }
    if let Some(failed) = refresh_failure(&error) {
        return Failure::Credentials {
            message: failed.to_string(),
            hint: failed.hint(),
        };
    }
    if let Some(code) = error.code() {
        return Failure::Service {
            code: code.to_owned(),
            message: error.message().unwrap_or_default().to_owned(),
            refused: error
                .raw_response()
                .is_some_and(|r| r.status().is_client_error()),
        };
    }
    let cause = DisplayErrorContext(&error).to_string();
    if let Some(response) = error.raw_response() {
        let status = response.status();
        // The SDK keeps the body only once all of it came; a refusal is one without its text.
        if response.body().bytes().is_none() && !status.is_client_error() {
            let status = status.as_u16();
            return Failure::Cut { status, cause };
        }
        return Failure::Http(status.as_u16());
    }
    match &error {
        SdkError::TimeoutError(_) => Failure::Timeout(cause),
        SdkError::DispatchFailure(failure) if failure.is_timeout() => Failure::Timeout(cause),
        SdkError::DispatchFailure(_) => {
            // The SDK also reports what fails before hyper has the request this way, such as
            // credentials that never came, an endpoint it cannot use or a failed signature.
            let hyper = in_chain::<hyper_util::client::legacy::Error>(&error);
            let sent = match hyper {
                Some(e) if e.is_connect() => Sent::No,
                Some(_) => Sent::Yes,
                None => Sent::Unproven,
            };
            Failure::Unreachable { cause, sent }
        }
        SdkError::ConstructionFailure(_) => Failure::Unbuilt(cause),
        SdkError::ResponseError(_) | SdkError::ServiceError(_) => Failure::Other(cause),
        // SdkError is non-exhaustive; a variant added later is still a transport failure.
        _ => Failure::Other(cause),
    }
}

/// The failure of a statement. A write that was never sent, or that a 4xx refused with one of
/// `REFUSALS`, carries the proof that it saved nothing. One whose answer was lost, cut or a 5xx
/// says that it may have been saved; any other 4xx carries neither. Over HTTP the session goes on,
/// unless its tunnel is gone.
pub(crate) fn statement_error<E>(error: CallError<E>, kind: Kind) -> ExecuteError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let failure = classify(error);
    let nothing_saved = saved_nothing(&failure);
    let error = unproven(failure, kind);
    if nothing_saved {
        error.saving_nothing()
    } else {
        error
    }
}

/// `statement_error` of a page after the first. The statement ran by then, so nothing proves that
/// it saved nothing, and a ValidationException most likely means that the token went stale.
pub(crate) fn later_page_error<E>(error: CallError<E>, kind: Kind) -> ExecuteError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    stale_token(unproven(classify(error), kind))
}

/// Whether `failure` shows that its request never left, or that DynamoDB turned it down.
fn saved_nothing(failure: &Failure) -> bool {
    match failure {
        Failure::Refused(_)
        | Failure::TunnelRefused(_)
        | Failure::Credentials { .. }
        | Failure::Unbuilt(_) => true,
        Failure::Unreachable { sent, .. } => *sent == Sent::No,
        Failure::Service { code, refused, .. } => *refused && REFUSALS.contains(&code.as_str()),
        Failure::TunnelDown { .. }
        | Failure::Timeout(_)
        | Failure::Cut { .. }
        | Failure::Http(_)
        | Failure::Other(_) => false,
    }
}

/// The failure of a statement of `kind` with its doubt, if it has one, and no proof.
fn unproven(failure: Failure, kind: Kind) -> ExecuteError {
    if kind != Kind::Select {
        if let Failure::TunnelDown { sent: true, .. } = &failure {
            return ExecuteError::answer_lost(TUNNEL_CLOSED, false);
        }
        if let Failure::Unreachable {
            cause,
            sent: Sent::Yes,
        }
        | Failure::Cut { cause, .. } = &failure
        {
            return ExecuteError::answer_lost(cause.as_str(), true);
        }
        // DynamoDB may have applied a write it answers with a 5xx, and a body that is not its
        // own proves nothing whatever the status.
        let unproved = matches!(&failure, Failure::Service { refused: false, .. })
            || matches!(&failure, Failure::Http(status) if !(400..=499).contains(status));
        if unproved {
            return ExecuteError::answer_lost(plain(failure).to_string(), true);
        }
    }
    plain(failure)
}

/// SDK and gate failures of a catalog call.
pub(crate) fn execute_error<E>(error: CallError<E>) -> ExecuteError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    plain(classify(error))
}

/// `failure` of a call that saves nothing.
fn plain(failure: Failure) -> ExecuteError {
    match failure {
        Failure::Refused(op) => ExecuteError::read_only(format!(
            "{} is not allowed on a read-only connection",
            op.name()
        ))
        .saving_nothing(),
        Failure::TunnelDown { .. } => ExecuteError::SessionEnded {
            reason: format!("{TUNNEL_CLOSED}; reconnect"),
        },
        Failure::TunnelRefused(e) if is_proxy(&e) => ExecuteError::database("proxy", e.to_string()),
        Failure::TunnelRefused(e) => ExecuteError::database("ssh", e.to_string()),
        Failure::Timeout(_) => ExecuteError::Timeout,
        Failure::Credentials { message, hint } => {
            let error = ExecuteError::database("credentials", message);
            match hint {
                Some(hint) => with_hint(error, &hint),
                None => error,
            }
        }
        Failure::Service { code, message, .. } => {
            let throttled = THROTTLING.contains(&code.as_str());
            let error = ExecuteError::database(code, message);
            if throttled {
                with_hint(error, THROTTLED_HINT)
            } else {
                error
            }
        }
        Failure::Http(status) | Failure::Cut { status, .. } => ExecuteError::database(
            format!("HTTP {status}"),
            format!("the endpoint answered HTTP {status} with a body that is not DynamoDB JSON"),
        ),
        Failure::Unreachable { cause, .. } | Failure::Unbuilt(cause) | Failure::Other(cause) => {
            ExecuteError::database("transport", cause)
        }
    }
}

/// A proxy's own refusal, which keeps its type rather than reading as an SSH failure.
fn is_proxy(e: &ConnectError) -> bool {
    matches!(
        e,
        ConnectError::ProxyConnect { .. } | ConnectError::ProxyAuth { .. }
    )
}

/// A ValidationException on a request that carried a NextToken gains STALE_TOKEN_HINT.
fn stale_token(error: ExecuteError) -> ExecuteError {
    if let ExecuteError::Database { code, .. } = &error
        && code == "ValidationException"
    {
        return with_hint(error, STALE_TOKEN_HINT);
    }
    error
}

fn with_hint(mut error: ExecuteError, text: &str) -> ExecuteError {
    if let ExecuteError::Database { hint, .. } = &mut error {
        *hint = Some(text.to_owned());
    }
    error
}

/// The ping's failure; None for AccessDeniedException, since the keys are valid. A refused
/// key ends with `auth_hint`, which names where the credentials came from.
pub(crate) fn connect_error<E>(
    error: CallError<E>,
    target: &str,
    auth_hint: &str,
) -> Option<ConnectError>
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let message = match classify(error) {
        Failure::TunnelDown { message, .. } => {
            return Some(ConnectError::SshTunnel {
                message,
                cause: ConnectCause::Other,
            });
        }
        Failure::TunnelRefused(e) if is_proxy(&e) => return Some(e),
        Failure::TunnelRefused(e) => {
            return Some(ConnectError::SshTunnel {
                message: e.to_string(),
                cause: e.cause(),
            });
        }
        Failure::Service { code, .. } if code == "AccessDeniedException" => return None,
        Failure::Service { code, message, .. } if AUTH.contains(&code.as_str()) => {
            return Some(ConnectError::Open {
                message: format!("{target}: {code}: {message}; {auth_hint}"),
                cause: ConnectCause::LoginRefused,
            });
        }
        Failure::Credentials { message, hint } => match hint {
            Some(hint) => format!("{target}: {message}; {hint}"),
            None => format!("{target}: {message}"),
        },
        Failure::Service { code, message, .. } => format!("{target}: {code}: {message}"),
        Failure::Timeout(cause) | Failure::Unreachable { cause, .. } => {
            format!("{target}: cannot reach the endpoint: {cause}")
        }
        Failure::Http(status) | Failure::Cut { status, .. } => format!(
            "{target}: the endpoint answered HTTP {status} with a body that is not DynamoDB JSON"
        ),
        Failure::Refused(op) => format!("{target}: {} was refused", op.name()),
        Failure::Unbuilt(cause) | Failure::Other(cause) => format!("{target}: {cause}"),
    };
    Some(ConnectError::open(message))
}

#[cfg(test)]
#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "a test's catch-all arm only prints the unexpected error"
)]
mod tests;
