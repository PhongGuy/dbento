//! The connect probe: one write that can never change anything tells a read-write token from a
//! read-only one, because sqld refuses a read-only token's write before SQLite sees it.

use serde_json::json;

use super::client::{Client, HttpError, Origin, Pipeline, StreamResult};
use crate::session::ConnectError;

/// What the token may do on the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    ReadOnly,
    ReadWrite,
    Unknown,
}

/// A write SQLite always refuses, so a read-write token changes nothing either.
pub(crate) const PROBE_SQL: &str = "DELETE FROM sqlite_schema WHERE 0";
pub(crate) const NOT_HRANA: &str = "the server does not speak Hrana 3 over HTTP";

/// One pipeline, baton null: `[execute PROBE_SQL (want_rows false), close]`.
pub(crate) async fn probe(client: &Client) -> Result<Scope, ConnectError> {
    let requests = [
        json!({"type": "execute", "stmt": {"sql": PROBE_SQL, "want_rows": false}}),
        json!({"type": "close"}),
    ];
    scope_of(client.pipeline(None, &requests).await, client.origin())
}

/// The scope a probe answer shows, or why the connection cannot open.
pub(crate) fn scope_of(
    answer: Result<Pipeline, HttpError>,
    origin: &Origin,
) -> Result<Scope, ConnectError> {
    let open = |message: String| Err(ConnectError::Open { message });
    let address = origin.address();
    match answer {
        Ok(pipeline) => match pipeline.results.first() {
            Some(StreamResult::Ok(_) | StreamResult::Error { .. }) => Ok(Scope::ReadWrite),
            None => open("the server answered the connect probe with no result".to_owned()),
        },
        Err(HttpError::Status {
            status: 401,
            excerpt,
            error,
            ..
        }) => open(format!(
            "the server refused the auth token: {}",
            error.unwrap_or(excerpt)
        )),
        Err(HttpError::Status {
            status: 403, error, ..
        }) => {
            if error.is_some_and(|e| e.starts_with("Authorization forbidden")) {
                Ok(Scope::ReadOnly)
            } else {
                Ok(Scope::Unknown)
            }
        }
        Err(HttpError::Status {
            status: status @ (404 | 405),
            ..
        }) => open(format!("{NOT_HRANA} (HTTP {status} on /v3/pipeline)")),
        Err(HttpError::Status {
            status: 300..=399,
            location,
            ..
        }) => open(format!(
            "the server redirects to {}; put that address in `url`",
            location.as_deref().unwrap_or("an address it does not name")
        )),
        Err(HttpError::Status {
            status, excerpt, ..
        }) => open(format!("the server answered HTTP {status}: {excerpt}")),
        Err(HttpError::Io {
            refused: true,
            message,
        }) => Err(ConnectError::Refused {
            message: format!("cannot reach {address}: {message}"),
            address,
        }),
        Err(HttpError::Io {
            refused: false,
            message,
        }) => open(format!("cannot reach {address}: {message}")),
        Err(HttpError::Protocol(message)) => open(message),
        Err(HttpError::Tls(message)) => Err(ConnectError::Tls {
            host: origin.host.clone(),
            message,
        }),
    }
}

#[cfg(test)]
mod tests;
