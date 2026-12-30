//! The S3 session: a `Driver` on tokio that runs each command of a script through the one
//! S3 client, every call a read.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aws_sdk_s3::config::SharedHttpClient;

use super::ObjectKey;
use super::client::{Bucket, ClientSettings, ListCall, S3Client};
use super::command::{self, S3Command};
use super::errors::{BUCKETS_HINT, S3Failure, classify, execute_error, wrong_region_hint};
use super::lex::{S3Statement, SyntaxError, parse_script};
use super::stream::{PAGE_KEYS, Row, S3Cell, S3Stream, Shared, list_columns};
use crate::aws::chain::CREDENTIAL_BOUND;
use crate::aws::https_client;
use crate::aws::identity::{AwsFiles, identify};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::session::{
    CancelHandle, Classification, ConnectError, ConnectParams, ConnectReason, Driver, ExecuteError,
    ExtendError, Limits, Prepared, ReadOnlyEnforcement, StreamItem, Writes,
};
use crate::value::ColumnInfo;

/// How long the connect ping may take before the connect fails.
pub(crate) const PING_BOUND: Duration = Duration::from_secs(30);

/// What a table-shaped introspection call answers on S3, which has buckets and keys instead.
pub(crate) const NO_TABLES: &str = "tables (S3 browses with ls)";

pub(crate) struct S3Session {
    pub(super) client: Arc<S3Client>,
    buckets: Option<Vec<String>>,
    pub(super) shared: Arc<Shared>,
}

/// The parsed statements of one script; `current` is the one prepared and not yet run.
pub(crate) struct S3Script {
    client: Arc<S3Client>,
    shared: Arc<Shared>,
    buckets: Option<Vec<String>>,
    src: String,
    statements: VecDeque<Result<S3Statement, SyntaxError>>,
    current: Option<(S3Command, String)>,
}

impl S3Session {
    /// Builds the client and pings: ListBuckets, or a one-key listing of the first configured
    /// bucket. A denied or missing bucket still connects, since the keys were accepted.
    pub(crate) async fn open(
        settings: ClientSettings,
        buckets: Option<Vec<String>>,
        timeout: Option<Duration>,
        http: SharedHttpClient,
    ) -> Result<Self, ConnectError> {
        let client = S3Client::new(settings, http);
        let ping = async {
            match buckets.as_deref().and_then(<[String]>::first) {
                Some(bucket) => {
                    let call = ListCall {
                        bucket: bucket.clone(),
                        prefix: String::new(),
                        delimiter: None,
                        token: None,
                        max_keys: 1,
                    };
                    client.list_objects(&call).await.err().map(classify)
                }
                None => client.list_buckets().await.err().map(classify),
            }
        };
        let failure =
            tokio::time::timeout(PING_BOUND, ping)
                .await
                .map_err(|_| ConnectError::Open {
                    message: format!(
                        "the endpoint did not answer within {} s",
                        PING_BOUND.as_secs()
                    ),
                    cause: ConnectReason::TimedOut { after: PING_BOUND },
                })?;
        if let Some(refusal) = failure.and_then(|f| connect_refusal(f, client.auth_hint())) {
            return Err(refusal);
        }
        Ok(S3Session {
            client: Arc::new(client),
            buckets,
            shared: Arc::new(Shared::new(timeout)),
        })
    }
}

/// Why a ping failure refuses the connect; `None` for the failures that still connect. A
/// refused key ends with `auth_hint`.
fn connect_refusal(failure: S3Failure, auth_hint: &str) -> Option<ConnectError> {
    let message = match failure {
        S3Failure::AccessDenied { .. } | S3Failure::NotFound { .. } => return None,
        S3Failure::Auth { code, message } => {
            format!("{code}: {message}; {auth_hint}")
        }
        S3Failure::Credentials { message, hint } => match hint {
            Some(hint) => format!("{message}; {hint}"),
            None => message,
        },
        S3Failure::WrongRegion { region } => wrong_region_hint(region.as_deref()),
        S3Failure::Timeout => "the endpoint did not answer in time".to_owned(),
        S3Failure::Transport { message } => format!("cannot reach the endpoint: {message}"),
        S3Failure::Service { code, message } => format!("{code}: {message}"),
        S3Failure::InvalidRange => "the endpoint refused the ping with InvalidRange".to_owned(),
    };
    Some(ConnectError::open(message))
}

/// The configured buckets, else ListBuckets; a refused ListBuckets says how to name them.
async fn list_buckets(
    client: &S3Client,
    buckets: Option<&[String]>,
    shared: &Shared,
) -> Result<Vec<Bucket>, ExecuteError> {
    if let Some(names) = buckets {
        return Ok(names
            .iter()
            .map(|name| Bucket {
                name: name.clone(),
                created: None,
            })
            .collect());
    }
    let call = async {
        client.list_buckets().await.map_err(|e| {
            let failure = classify(e);
            let denied = matches!(failure, S3Failure::AccessDenied { .. });
            let mut error = execute_error(failure, client.auth_hint());
            if denied && let ExecuteError::Database { hint, .. } = &mut error {
                *hint = Some(BUCKETS_HINT.to_owned());
            }
            error
        })
    };
    shared.bounded(call).await
}

/// The read classification every S3 command gets: nothing it sends can write.
fn read_classification() -> Classification {
    Classification {
        writes: Writes::No,
        unguarded: Vec::new(),
        transaction_control: false,
        categories: Vec::new(),
        implicit_commit: false,
        session_only: false,
    }
}

impl Driver for S3Session {
    type Script = S3Script;
    type Stream = S3Stream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        // Credentials resolve before the ping, on the same HTTP client, so a slow credential
        // source reports as a credential timeout rather than an endpoint that did not answer.
        let http = https_client();
        let identity = identify(
            conn,
            params.secret,
            &|k: &str| std::env::var(k).ok(),
            http.clone(),
            &AwsFiles::Default,
            CREDENTIAL_BOUND,
        )
        .await?;
        let settings = ClientSettings::from_identity(conn, identity)?;
        let buckets = conn.buckets().map(<[String]>::to_vec);
        S3Session::open(settings, buckets, params.timeout, http).await
    }

    fn start_script(&mut self, sql: &str) -> S3Script {
        S3Script {
            client: Arc::clone(&self.client),
            shared: Arc::clone(&self.shared),
            buckets: self.buckets.clone(),
            src: sql.to_owned(),
            statements: parse_script(sql).into(),
            current: None,
        }
    }

    async fn prepare_next(script: &mut S3Script) -> Option<Result<Prepared, ExecuteError>> {
        let next = script.statements.pop_front()?;
        // Cancels issued before this statement are spent; a later one stops it before it is sent.
        script.shared.cancel.spend();
        let parsed = if script.shared.closed.load(Ordering::Relaxed) {
            Err(ExecuteError::SessionClosed)
        } else {
            next.map_err(|e| ExecuteError::Syntax {
                message: e.message,
                offset: e.offset,
            })
            .and_then(|statement| {
                let parsed = command::parse(&statement.words)
                    .map_err(|message| ExecuteError::Syntax { message, offset: 0 })?;
                Ok((parsed, statement.range))
            })
        };
        let (parsed, range) = match parsed {
            Ok(parsed) => parsed,
            Err(failure) => {
                // A failure ends the script, so no later statement runs after it.
                script.statements.clear();
                return Some(Err(failure));
            }
        };
        let text = script.src.get(range).unwrap_or_default().to_owned();
        let prepared = Prepared {
            sql: text.clone(),
            column_count: None,
            classification: read_classification(),
        };
        script.current = Some((parsed, text));
        Some(Ok(prepared))
    }

    async fn is_last(script: &mut S3Script) -> bool {
        script.statements.is_empty()
    }

    async fn execute(
        script: &mut S3Script,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, S3Stream), ExecuteError> {
        let (parsed, _text) = script.current.take().ok_or(ExecuteError::SessionClosed)?;
        match parsed {
            S3Command::Buckets => {
                let buckets =
                    list_buckets(&script.client, script.buckets.as_deref(), &script.shared).await?;
                let rows: Vec<Row> = buckets
                    .into_iter()
                    .map(|b| {
                        vec![
                            S3Cell::Text(b.name),
                            b.created.map_or(S3Cell::Null, S3Cell::Text),
                        ]
                    })
                    .collect();
                let columns = vec![
                    ColumnInfo::new("bucket", "text", None),
                    ColumnInfo::new("created", "timestamp", None),
                ];
                let stream =
                    S3Stream::buffered(columns.len(), rows, limits, Arc::clone(&script.shared));
                Ok((columns, stream))
            }
            S3Command::List { url, recursive } => {
                let call = ListCall {
                    bucket: url.bucket,
                    prefix: url.key,
                    delimiter: (!recursive).then_some('/'),
                    token: None,
                    max_keys: PAGE_KEYS,
                };
                let stream = S3Stream::listing(
                    Arc::clone(&script.client),
                    call,
                    limits,
                    Arc::clone(&script.shared),
                )
                .await?;
                Ok((list_columns(), stream))
            }
            S3Command::Stat(url) => {
                let (columns, row) = stat(script, url).await?;
                let stream = S3Stream::buffered(
                    columns.len(),
                    vec![row],
                    limits,
                    Arc::clone(&script.shared),
                );
                Ok((columns, stream))
            }
            S3Command::Cat(url) => {
                let (columns, row) = cat(script, url, &limits).await?;
                let stream = S3Stream::buffered(
                    columns.len(),
                    vec![row],
                    limits,
                    Arc::clone(&script.shared),
                );
                Ok((columns, stream))
            }
        }
    }

    async fn next_event(stream: &mut S3Stream) -> Result<StreamItem, ExecuteError> {
        stream.next_event().await
    }

    fn extend(stream: &mut S3Stream, more: Option<u64>) -> Result<(), ExtendError> {
        stream.extend(more)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::s3(Arc::clone(&self.shared.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(ExecuteError::SessionClosed);
        }
        self.shared.cancel.spend();
        Ok(())
    }

    async fn close(self) -> Result<(), ExecuteError> {
        Ok(())
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        let buckets = list_buckets(&self.client, self.buckets.as_deref(), &self.shared).await?;
        Ok(buckets
            .into_iter()
            .map(|b| SchemaInfo::new(b.name))
            .collect())
    }

    async fn relations(&mut self, _schema: &str) -> Result<RelationList, IntrospectError> {
        Err(IntrospectError::Unsupported { what: NO_TABLES })
    }

    async fn columns(&mut self, _rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        Err(IntrospectError::Unsupported { what: NO_TABLES })
    }

    fn read_only_level(&self, requested: bool) -> Option<ReadOnlyEnforcement> {
        requested.then_some(ReadOnlyEnforcement::BestEffort)
    }
}

/// The most bytes `cat` reads, whatever the byte limit.
const CAT_CAP: u64 = 1 << 20;
/// Room left under a byte limit for `cat`'s `size` and `truncated` cells, so its one row fits.
const CAT_RESERVE: u64 = 64;

/// The object's head as one `stat` row.
async fn stat(script: &S3Script, url: ObjectKey) -> Result<(Vec<ColumnInfo>, Row), ExecuteError> {
    let call = async {
        script
            .client
            .head_object(&url.bucket, &url.key)
            .await
            .map_err(|e| execute_error(missing_key(classify(e)), script.client.auth_hint()))
    };
    let meta = script.shared.bounded(call).await?;
    let text = |value: Option<String>| value.map_or(S3Cell::Null, S3Cell::Text);
    let row = vec![
        S3Cell::Text(meta.key),
        S3Cell::Text(meta.size.to_string()),
        text(meta.last_modified),
        text(meta.etag),
        text(meta.storage_class),
        text(meta.content_type),
    ];
    let columns = vec![
        ColumnInfo::new("key", "text", None),
        ColumnInfo::new("size", "integer", None),
        ColumnInfo::new("last_modified", "timestamp", None),
        ColumnInfo::new("etag", "text", None),
        ColumnInfo::new("storage_class", "text", None),
        ColumnInfo::new("content_type", "text", None),
    ];
    Ok((columns, row))
}

/// The object's first bytes as one `cat` row, read with a range capped at 1 MiB and under the
/// byte limit. An empty object answers a range with `InvalidRange`, so that reads as empty.
async fn cat(
    script: &S3Script,
    url: ObjectKey,
    limits: &Limits,
) -> Result<(Vec<ColumnInfo>, Row), ExecuteError> {
    let cap = limits
        .max_bytes
        .map_or(CAT_CAP, |b| b.saturating_sub(CAT_RESERVE).clamp(1, CAT_CAP));
    let call = async {
        match script
            .client
            .get_range(
                &url.bucket,
                &url.key,
                u32::try_from(cap).unwrap_or(u32::MAX),
            )
            .await
        {
            Ok(read) => Ok((read.bytes, read.total_size)),
            Err(e) => match missing_key(classify(e)) {
                S3Failure::InvalidRange => Ok((Vec::new(), 0)),
                failure @ (S3Failure::NotFound { .. }
                | S3Failure::AccessDenied { .. }
                | S3Failure::WrongRegion { .. }
                | S3Failure::Auth { .. }
                | S3Failure::Credentials { .. }
                | S3Failure::Service { .. }
                | S3Failure::Timeout
                | S3Failure::Transport { .. }) => {
                    Err(execute_error(failure, script.client.auth_hint()))
                }
            },
        }
    };
    let (bytes, total) = script.shared.bounded(call).await?;
    let truncated = (bytes.len() as u64) < total;
    let (content, kind) = match text_or_bytes(bytes, truncated) {
        Ok(text) => (S3Cell::Text(text), "text"),
        Err(bytes) => (S3Cell::Bytes(bytes), "bytes"),
    };
    let row = vec![
        content,
        S3Cell::Text(total.to_string()),
        S3Cell::Text(truncated.to_string()),
    ];
    let columns = vec![
        ColumnInfo::new("content", kind, None),
        ColumnInfo::new("size", "integer", None),
        ColumnInfo::new("truncated", "text", None),
    ];
    Ok((columns, row))
}

/// A bodiless 404 names no code; on an object call it means the key is missing.
fn missing_key(failure: S3Failure) -> S3Failure {
    match failure {
        S3Failure::NotFound { code, message } if code == "NotFound" => S3Failure::NotFound {
            code: "NoSuchKey".to_owned(),
            message,
        },
        other @ (S3Failure::NotFound { .. }
        | S3Failure::AccessDenied { .. }
        | S3Failure::WrongRegion { .. }
        | S3Failure::Auth { .. }
        | S3Failure::Credentials { .. }
        | S3Failure::InvalidRange
        | S3Failure::Service { .. }
        | S3Failure::Timeout
        | S3Failure::Transport { .. }) => other,
    }
}

/// `bytes` as text when they are UTF-8. When the range cut a character in half, only that
/// incomplete tail is dropped; any other invalid sequence keeps the bytes as they are.
pub(crate) fn text_or_bytes(bytes: Vec<u8>, truncated: bool) -> Result<String, Vec<u8>> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let utf8 = error.utf8_error();
            let mut bytes = error.into_bytes();
            if truncated && utf8.error_len().is_none() {
                bytes.truncate(utf8.valid_up_to());
                String::from_utf8(bytes).map_err(std::string::FromUtf8Error::into_bytes)
            } else {
                Err(bytes)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::S3Session;
    use crate::session::{Driver, ExecuteError, Limits, StreamItem};
    use crate::value::CellRef;

    /// Runs the first statement of `text` and returns its rows as text: bytes as lossy UTF-8,
    /// NULL as `None`.
    pub(crate) async fn run_one(
        s: &mut S3Session,
        text: &str,
    ) -> Result<Vec<Vec<Option<String>>>, ExecuteError> {
        let mut script = s.start_script(text);
        let Some(prepared) = S3Session::prepare_next(&mut script).await else {
            return Ok(Vec::new());
        };
        prepared?;
        let (_columns, mut stream) = S3Session::execute(&mut script, Limits::default()).await?;
        let mut rows = Vec::new();
        while let StreamItem::Batch(batch) = S3Session::next_event(&mut stream).await? {
            for row in 0..batch.len() {
                rows.push(
                    (0..batch.column_count())
                        .map(|col| match batch.cell(row, col) {
                            CellRef::Null => None,
                            CellRef::Text(t) => Some(t.to_owned()),
                            CellRef::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
                        })
                        .collect(),
                );
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "a test's catch-all arm only prints the unexpected error"
)]
mod tests;
