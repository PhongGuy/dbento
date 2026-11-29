//! The libsql session: one `Shared` holds the client, the token's scope and the server-side
//! state, which keeps a baton only while the server has a transaction open.

use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::client::{Client, HttpError, StreamResult};
use super::cursor::{Cursor, Entry};
use super::probe::{Scope, probe};
use super::value::{Cell, HValue, ValueError, cell};
use crate::classify::{counts_rows, sqlite_classification};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, Driver, ExecuteError, ExtendError, Limits, Outcome,
    Prepared, ReadOnlyEnforcement, StreamItem, Writes,
};
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ResultBatch};
use crate::{Engine, statement_ranges};

pub(crate) const EXPIRED: &str =
    "the server ended the session after 10 s idle and rolled back the open transaction";
/// Why a session whose transaction state cannot be known has ended.
pub(crate) const STATE_UNREAD: &str =
    "the transaction state could not be read; any open transaction is rolled back";
pub(crate) const BROKE: &str =
    "the connection to the server failed inside an open transaction, which is rolled back";
pub(crate) const DROPPED: &str = "a statement that may write, or ran inside a transaction, was \
     stopped before its end, so the session ended; an open transaction is rolled back";
pub(crate) const INTERRUPTED: &str = "a call was dropped while the server held an open \
     transaction, so the session ended; the transaction is rolled back";

/// How long a best-effort `close` of a held stream may take.
const CLOSE_BOUND: Duration = Duration::from_secs(2);

/// The drop exception: a statement that described as a read and started with no baton held.
pub(crate) fn abandons_at_once(writes: Writes, baton_held: bool) -> bool {
    matches!(writes, Writes::No) && !baton_held
}

/// How a session ended: later calls answer `SessionClosed`, or `SessionEnded { reason }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Closed,
    Ended(&'static str),
}

impl End {
    pub(crate) fn error(self) -> ExecuteError {
        match self {
            End::Closed => ExecuteError::SessionClosed,
            End::Ended(reason) => ExecuteError::SessionEnded {
                reason: reason.to_owned(),
            },
        }
    }
}

/// The session's server-side state. A baton is held only while the server has a transaction open.
#[derive(Debug)]
pub(crate) enum State {
    /// No statement running; `baton` is `Some` only inside a server transaction.
    Idle {
        baton: Option<String>,
    },
    /// A call or a `LibsqlStream` owns the baton it was sent on.
    Streaming,
    Ended(End),
}

pub(crate) struct Shared {
    pub(crate) client: Client,
    pub(crate) scope: Scope,
    /// Requested (config or caller) or forced by a ReadOnly token scope.
    #[expect(dead_code, reason = "the read-only layers read it")]
    pub(crate) read_only: bool,
    #[expect(dead_code, reason = "the statement timeout reads it")]
    pub(crate) timeout: Option<Duration>,
    pub(crate) cancel: Arc<LibsqlCancel>,
    /// A `std::sync::Mutex`, never held across an `.await`: take, work, put back.
    pub(crate) state: Mutex<State>,
    /// Mirrors `State::Ended` for `closed()`; written only by `end`.
    pub(crate) ended: watch::Sender<Option<End>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The one way into `Ended`; a second call keeps the first end.
    pub(crate) fn end(&self, end: End) {
        // The state decides which end stands, and the watch publishes that one.
        let first = {
            let mut state = self.state();
            match *state {
                State::Ended(first) => first,
                State::Idle { .. } | State::Streaming => {
                    *state = State::Ended(end);
                    end
                }
            }
        };
        self.ended.send_if_modified(|slot| {
            let unset = slot.is_none();
            if unset {
                *slot = Some(first);
            }
            unset
        });
    }

    /// Takes the idle baton, leaving `Streaming`; an ended session gives its `End::error`.
    pub(crate) fn take_idle(&self) -> Result<Option<String>, ExecuteError> {
        let mut state = self.state();
        match std::mem::replace(&mut *state, State::Streaming) {
            State::Idle { baton } => Ok(baton),
            State::Ended(end) => {
                *state = State::Ended(end);
                Err(end.error())
            }
            // Only a lost stream or call leaves `Streaming` with no owner, so its baton is gone.
            State::Streaming => {
                drop(state);
                let end = End::Ended(STATE_UNREAD);
                self.end(end);
                Err(end.error())
            }
        }
    }

    /// Leaves `Streaming` for `Idle { baton }`; no effect once ended.
    pub(crate) fn put_idle(&self, baton: Option<String>) {
        let mut state = self.state();
        match *state {
            State::Idle { .. } | State::Streaming => *state = State::Idle { baton },
            State::Ended(_) => {}
        }
    }

    /// Ends the session for good, giving the error later calls see too.
    fn end_with(&self, end: End) -> ExecuteError {
        self.end(end);
        end.error()
    }

    /// A request that failed at the HTTP level: inside a transaction the session ends (an expired
    /// or refused baton is the idle expiry, anything else a broken connection); outside one it
    /// is the statement's error and the session goes on.
    fn failed_request(&self, e: HttpError, held: bool, writes: Writes) -> ExecuteError {
        if held {
            return self.end_with(End::Ended(lost(&e)));
        }
        self.put_idle(None);
        // Past the dial the request may have reached the server, so a write may have committed.
        let unsure = !matches!(writes, Writes::No)
            && matches!(
                e,
                HttpError::Io { refused: false, .. } | HttpError::Protocol(_)
            );
        let note = if unsure {
            "; the statement may write, and it may or may not have committed"
        } else {
            ""
        };
        match e {
            HttpError::Status {
                status,
                excerpt,
                error,
                ..
            } => ExecuteError::database(format!("HTTP {status}"), error.unwrap_or(excerpt)),
            HttpError::Io { message, .. }
            | HttpError::Tls(message)
            | HttpError::Protocol(message) => {
                ExecuteError::database("", format!("{message}{note}"))
            }
        }
    }

    /// After a statement's terminal entry, asks its stream whether a transaction is open: none
    /// leaves no baton held (closing the answer's in the background), one keeps the answer's.
    /// A stream the server closed holds nothing, unless it was sent on a held baton (`held`): then
    /// its transaction is lost. An unreadable answer ends the session.
    async fn check(
        self: &Arc<Self>,
        baton: Option<String>,
        held: bool,
    ) -> Result<(), ExecuteError> {
        let Some(baton) = baton else {
            if held {
                return Err(self.end_with(End::Ended(STATE_UNREAD)));
            }
            self.put_idle(None);
            return Ok(());
        };
        let request = [json!({"type": "get_autocommit"})];
        let answer = self.client.pipeline(Some(&baton), &request).await;
        let open = answer.ok().and_then(|p| {
            let autocommit = match p.results.first() {
                Some(StreamResult::Ok(r)) => r.get("is_autocommit").and_then(Value::as_bool),
                Some(StreamResult::Error { .. }) | None => None,
            };
            autocommit.map(|a| (!a, p.baton))
        });
        match open {
            Some((false, next)) => {
                self.put_idle(None);
                if let Some(next) = next {
                    self.close_later(next);
                }
                Ok(())
            }
            Some((true, Some(next))) => {
                self.put_idle(Some(next));
                Ok(())
            }
            Some((true, None)) | None => Err(self.end_with(End::Ended(STATE_UNREAD))),
        }
    }

    /// A best-effort `close` of `baton` in the background, bounded by `CLOSE_BOUND`; with no
    /// runtime it is skipped, and the server expires the stream instead.
    fn close_later(self: &Arc<Self>, baton: String) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let shared = Arc::clone(self);
        runtime.spawn(async move {
            let close = [json!({"type": "close"})];
            let call = shared.client.pipeline(Some(&baton), &close);
            let _ = tokio::time::timeout(CLOSE_BOUND, call).await;
        });
    }
}

/// Whether a failed request on a held baton met the server's idle expiry or a broken connection.
fn lost(e: &HttpError) -> &'static str {
    let expired = matches!(e, HttpError::Status { status: 400, code, excerpt, .. }
        if code.as_deref() == Some("STREAM_EXPIRED")
            || excerpt.to_ascii_lowercase().contains("baton"));
    if expired { EXPIRED } else { BROKE }
}

/// The baton a call took out of `Idle`. Until the call puts it back, ends the session or hands
/// it to a stream, dropping the guard means the call itself was dropped mid-request.
struct Taken<'a> {
    shared: &'a Shared,
    baton: Option<Option<String>>,
}

impl<'a> Taken<'a> {
    fn take(shared: &'a Shared) -> Result<Taken<'a>, ExecuteError> {
        let baton = shared.take_idle()?;
        Ok(Taken {
            shared,
            baton: Some(baton),
        })
    }

    fn baton(&self) -> Option<&str> {
        self.baton.as_ref().and_then(Option::as_deref)
    }

    fn held(&self) -> bool {
        self.baton().is_some()
    }

    /// The call is settled: whoever runs next sets the state.
    fn release(mut self) {
        self.baton = None;
    }

    fn put(self, baton: Option<String>) {
        self.shared.put_idle(baton);
        self.release();
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        // A request on a held baton spent it, and its answer's baton is lost with the call.
        match self.baton.take() {
            Some(Some(_)) => self.shared.end(End::Ended(INTERRUPTED)),
            Some(None) => self.shared.put_idle(None),
            None => {}
        }
    }
}

pub(crate) struct LibsqlDriver {
    pub(crate) shared: Arc<Shared>,
}

pub(crate) struct LibsqlScript {
    shared: Arc<Shared>,
    text: String,
    ranges: Vec<Range<usize>>,
    next: usize,
    /// The prepared statement, trimmed, and its class.
    current: Option<(String, Writes)>,
}

pub(crate) struct LibsqlStream {
    shared: Arc<Shared>,
    /// `None` once a terminal transition has run.
    cursor: Option<Cursor>,
    sql: String,
    /// A baton was held when the cursor was sent.
    held: bool,
    /// `abandons_at_once(writes, held)`.
    abandon: bool,
    columns: Vec<ColumnInfo>,
    builder: BatchBuilder,
    /// Rows handed over in batches so far.
    rows: u64,
    /// Returned by the call after the flushed batch.
    failed: Option<ExecuteError>,
    /// `Done`'s outcome, returned by the call after the flushed batch.
    outcome: Option<Outcome>,
}

impl LibsqlStream {
    /// Reads up to the statement's columns. A failure before them still runs the check; a cut
    /// before them is an incomplete result that never began.
    async fn begin(&mut self) -> Result<Vec<ColumnInfo>, ExecuteError> {
        let next = match self.cursor.as_mut() {
            Some(cursor) => cursor.next().await,
            None => return Err(ExecuteError::SessionClosed),
        };
        match next {
            Ok(Some(Entry::Begin(cols))) => {
                self.columns = cols
                    .into_iter()
                    .map(|c| {
                        let name = c.name.unwrap_or_default();
                        ColumnInfo::new(name, c.decltype.unwrap_or_default(), None)
                    })
                    .collect();
                self.builder = BatchBuilder::new(self.columns.len());
                Ok(self.columns.clone())
            }
            Ok(Some(Entry::Failed { code, message })) => {
                // The statement's own error stands whatever the check finds.
                let _ = self.terminal().await;
                Err(ExecuteError::database(code, message))
            }
            // A row or an end before the columns is not the Hrana this reader expects.
            Ok(Some(Entry::Row(_) | Entry::End { .. }) | None) | Err(_) => {
                self.stop();
                Err(ExecuteError::IncompleteResult {
                    rows_delivered: 0,
                    began: false,
                })
            }
        }
    }

    /// After a terminal entry: reads the body's end, so the connection can be reused, then runs
    /// the check on the cursor header's baton.
    async fn terminal(&mut self) -> Result<(), ExecuteError> {
        let Some(mut cursor) = self.cursor.take() else {
            return Ok(());
        };
        let _ = cursor.next().await;
        let baton = cursor.baton().map(str::to_owned);
        drop(cursor);
        self.shared.check(baton, self.held).await
    }

    /// The statement stopped before its terminal entry. A read with no baton held is abandoned
    /// and the session goes on; anything else ends it, closing the cut stream in the background.
    fn stop(&mut self) {
        let Some(cursor) = self.cursor.take() else {
            return;
        };
        let baton = cursor.baton().map(str::to_owned);
        // Dropping the cursor closes its socket, which stops the statement on the server.
        drop(cursor);
        if self.abandon {
            self.shared.put_idle(None);
            return;
        }
        if let Some(baton) = baton {
            self.shared.close_later(baton);
        }
        self.shared.end(End::Ended(DROPPED));
    }

    /// Adds one row; returns a batch when one closes.
    fn push(&mut self, values: &[HValue]) -> Result<Option<ResultBatch>, ValueError> {
        if values.len() != self.columns.len() {
            return Err(ValueError::Malformed(format!(
                "a row of {} values for {} columns",
                values.len(),
                self.columns.len()
            )));
        }
        let cells = values.iter().map(cell).collect::<Result<Vec<_>, _>>()?;
        let refs: Vec<CellRef<'_>> = cells
            .iter()
            .map(|c| match c {
                Cell::Null => CellRef::Null,
                Cell::Number(s) | Cell::Text(s) => CellRef::Text(s),
                Cell::Bytes(b) => CellRef::Bytes(b),
            })
            .collect();
        let numbers = |i: usize| matches!(cells.get(i), Some(Cell::Number(_)));
        let closed = self.builder.push_typed_row(&refs, numbers);
        let batch = closed.or_else(|| self.builder.is_full().then(|| self.builder.finish()));
        if let Some(b) = &batch {
            self.rows += b.len() as u64;
        }
        Ok(batch)
    }

    /// Closes the rows still held into a batch.
    fn flush(&mut self) -> Option<ResultBatch> {
        if self.builder.is_empty() {
            return None;
        }
        let batch = self.builder.finish();
        self.rows += batch.len() as u64;
        Some(batch)
    }

    /// Hands over `batch` first when there is one, keeping `end` for the next call.
    fn deliver(
        &mut self,
        batch: Option<ResultBatch>,
        end: Result<Outcome, ExecuteError>,
    ) -> Result<StreamItem, ExecuteError> {
        let Some(batch) = batch else {
            return end.map(StreamItem::Done);
        };
        match end {
            Ok(outcome) => self.outcome = Some(outcome),
            Err(e) => self.failed = Some(e),
        }
        Ok(StreamItem::Batch(batch))
    }

    /// The statement stopped before its end: the rows before the stop go first, then `error`,
    /// built from the count of rows the caller received.
    fn cut(&mut self, error: impl FnOnce(u64) -> ExecuteError) -> Result<StreamItem, ExecuteError> {
        self.stop();
        let batch = self.flush();
        let error = error(self.rows);
        self.deliver(batch, Err(error))
    }

    /// The statement reached `step_end`: the check, then its outcome.
    async fn ended(&mut self, affected: u64) -> Result<StreamItem, ExecuteError> {
        let checked = self.terminal().await;
        let batch = self.flush();
        let counts = self.columns.is_empty() && (counts_rows(&self.sql) || affected > 0);
        let end = checked.map(|()| Outcome {
            rows: self.rows,
            truncated: false,
            rows_affected: counts.then_some(affected),
            truncated_by: None,
            extra_results: 0,
            rolled_back: false,
            consumed_capacity: None,
        });
        self.deliver(batch, end)
    }
}

impl Drop for LibsqlStream {
    fn drop(&mut self) {
        // A stream dropped before its terminal entry stops its statement.
        self.stop();
    }
}

/// Cancels by generation: `cancel` bumps it, `settle` spends it.
#[derive(Debug)]
pub(crate) struct LibsqlCancel {
    generation: watch::Sender<u64>,
    #[expect(dead_code, reason = "cancel and settle read it")]
    spent: AtomicU64,
}

impl LibsqlCancel {
    pub(crate) fn new() -> Self {
        LibsqlCancel {
            generation: watch::Sender::new(0),
            spent: AtomicU64::new(0),
        }
    }

    pub(crate) fn cancel(&self) {
        // `send_modify` counts the cancel even with no statement listening.
        self.generation.send_modify(|g| *g += 1);
    }

    #[expect(dead_code, reason = "settle spends a cancel")]
    pub(crate) fn spend(&self) {
        let generation = *self.generation.borrow();
        self.spent.store(generation, Ordering::Relaxed);
    }

    /// `Err(Cancelled)` at once for an unspent cancel, or when one arrives while `f` runs, which
    /// drops `f`.
    #[expect(dead_code, reason = "cancel and timeout guard requests")]
    pub(crate) async fn guard<F: Future>(&self, f: F) -> Result<F::Output, ExecuteError> {
        let mut generation = self.generation.subscribe();
        // Discards `wait_for`'s reply here: it holds the channel's lock, which `spend` needs.
        let cancelled = async {
            let unspent = |g: &u64| *g != self.spent.load(Ordering::Relaxed);
            let _ = generation.wait_for(unspent).await;
        };
        // Biased so an unspent cancel wins before `f` is first polled, and nothing is sent.
        tokio::select! {
            biased;
            () = cancelled => {
                self.spend();
                Err(ExecuteError::Cancelled)
            }
            out = f => Ok(out),
        }
    }
}

impl LibsqlDriver {
    /// Resolves once the session has ended; cancel-safe.
    pub(crate) async fn closed(&self) {
        let mut ended = self.shared.ended.subscribe();
        let _ = ended.wait_for(Option::is_some).await;
    }
}

impl Driver for LibsqlDriver {
    type Script = LibsqlScript;
    type Stream = LibsqlStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let client = Client::new(params.conn, params.secret)?;
        let scope = probe(&client).await?;
        Ok(LibsqlDriver {
            shared: Arc::new(Shared {
                client,
                scope,
                read_only: params.read_only || scope == Scope::ReadOnly,
                timeout: params.timeout,
                cancel: Arc::new(LibsqlCancel::new()),
                state: Mutex::new(State::Idle { baton: None }),
                ended: watch::Sender::new(None),
            }),
        })
    }

    fn start_script(&mut self, sql: &str) -> LibsqlScript {
        LibsqlScript {
            shared: Arc::clone(&self.shared),
            text: sql.to_owned(),
            ranges: statement_ranges(Engine::Sqlite, sql),
            next: 0,
            current: None,
        }
    }

    /// Describes the next statement on the held baton, or on a throwaway stream with none held,
    /// to learn whether it writes. A describe that fails leaves the class unknown, except that on
    /// a held baton it ends the session.
    async fn prepare_next(script: &mut LibsqlScript) -> Option<Result<Prepared, ExecuteError>> {
        script.current = None;
        let range = script.ranges.get(script.next)?.clone();
        script.next += 1;
        let sql = script.text.get(range).unwrap_or_default().trim().to_owned();
        let taken = match Taken::take(&script.shared) {
            Ok(taken) => taken,
            Err(e) => return Some(Err(e)),
        };
        let held = taken.held();
        let describe = json!({"type": "describe", "sql": sql});
        let requests = if held {
            vec![describe]
        } else {
            vec![describe, json!({"type": "close"})]
        };
        let answer = script
            .shared
            .client
            .pipeline(taken.baton(), &requests)
            .await;
        let readonly = match answer {
            // A held stream that comes back closed has lost its transaction; never autocommit.
            Ok(pipeline) if held && pipeline.baton.is_none() => {
                taken.release();
                return Some(Err(script.shared.end_with(End::Ended(STATE_UNREAD))));
            }
            Ok(pipeline) => {
                let readonly = match pipeline.results.first() {
                    Some(StreamResult::Ok(r)) => {
                        r.pointer("/result/is_readonly").and_then(Value::as_bool)
                    }
                    Some(StreamResult::Error { .. }) | None => None,
                };
                taken.put(if held { pipeline.baton } else { None });
                readonly
            }
            Err(e) if held => {
                taken.release();
                return Some(Err(script.shared.end_with(End::Ended(lost(&e)))));
            }
            Err(_) => {
                taken.put(None);
                None
            }
        };
        let mut classification = sqlite_classification(&sql, readonly.unwrap_or(false));
        classification.writes = match readonly {
            Some(true) => Writes::No,
            Some(false) => Writes::Yes,
            None => Writes::Unknown,
        };
        script.current = Some((sql.clone(), classification.writes));
        Some(Ok(Prepared {
            sql,
            classification,
        }))
    }

    async fn is_last(script: &mut LibsqlScript) -> bool {
        script.next >= script.ranges.len()
    }

    /// Sends the statement as a cursor on the held baton, or with none, and reads up to its
    /// columns. From here the stream owns the request.
    async fn execute(
        script: &mut LibsqlScript,
        _limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, LibsqlStream), ExecuteError> {
        let Some((sql, writes)) = script.current.take() else {
            return Err(ExecuteError::SessionClosed);
        };
        let shared = Arc::clone(&script.shared);
        let taken = Taken::take(&shared)?;
        let held = taken.held();
        let sent = shared.client.cursor(taken.baton(), &sql).await;
        taken.release();
        let cursor = sent.map_err(|e| shared.failed_request(e, held, writes))?;
        let mut stream = LibsqlStream {
            shared,
            cursor: Some(cursor),
            sql,
            held,
            abandon: abandons_at_once(writes, held),
            columns: Vec::new(),
            builder: BatchBuilder::new(0),
            rows: 0,
            failed: None,
            outcome: None,
        };
        let columns = stream.begin().await?;
        Ok((columns, stream))
    }

    async fn next_event(stream: &mut LibsqlStream) -> Result<StreamItem, ExecuteError> {
        if let Some(e) = stream.failed.take() {
            return Err(e);
        }
        if let Some(outcome) = stream.outcome.take() {
            return Ok(StreamItem::Done(outcome));
        }
        loop {
            let Some(cursor) = stream.cursor.as_mut() else {
                return Err(ExecuteError::SessionClosed);
            };
            match cursor.next().await {
                Ok(Some(Entry::Row(values))) => match stream.push(&values) {
                    Ok(Some(batch)) => return Ok(StreamItem::Batch(batch)),
                    Ok(None) => {}
                    Err(e) => return stream.cut(|_| e.into()),
                },
                Ok(Some(Entry::End { affected })) => return stream.ended(affected).await,
                Ok(Some(Entry::Failed { code, message })) => {
                    // The statement's own error stands whatever the check finds.
                    let _ = stream.terminal().await;
                    let batch = stream.flush();
                    return stream.deliver(batch, Err(ExecuteError::database(code, message)));
                }
                // A second `step_begin`, or an end with no terminal entry, is a cut.
                Ok(Some(Entry::Begin(_)) | None) | Err(_) => {
                    let began = cursor.began();
                    return stream.cut(|rows_delivered| ExecuteError::IncompleteResult {
                        rows_delivered,
                        began,
                    });
                }
            }
        }
    }

    fn extend(_stream: &mut LibsqlStream, _more: Option<u64>) -> Result<(), ExtendError> {
        Err(ExtendError::NotParked)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::libsql(Arc::clone(&self.shared.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        Ok(())
    }

    async fn close(self) -> Result<(), ExecuteError> {
        // A held baton names an open transaction: closing its stream rolls it back at once.
        let baton = match &mut *self.shared.state() {
            State::Idle { baton } => baton.take(),
            State::Streaming | State::Ended(_) => None,
        };
        if let Some(baton) = baton {
            let close = [json!({"type": "close"})];
            let call = self.shared.client.pipeline(Some(baton.as_str()), &close);
            let _ = tokio::time::timeout(CLOSE_BOUND, call).await;
        }
        self.shared.end(End::Closed);
        Ok(())
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        Err(IntrospectError::Unsupported {
            what: "libSQL schemas",
        })
    }

    async fn relations(&mut self, _schema: &str) -> Result<RelationList, IntrospectError> {
        Err(IntrospectError::Unsupported {
            what: "libSQL tables",
        })
    }

    async fn columns(&mut self, _rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        Err(IntrospectError::Unsupported {
            what: "libSQL columns",
        })
    }

    fn read_only_level(&self, requested: bool) -> Option<ReadOnlyEnforcement> {
        if self.shared.scope == Scope::ReadOnly {
            Some(ReadOnlyEnforcement::Database)
        } else {
            requested.then_some(ReadOnlyEnforcement::BestEffort)
        }
    }
}

#[cfg(test)]
mod tests;
