//! The SurrealDB driver: its async half talks by channel to the serving task, which owns the
//! scripts, and through it to the socket task.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::cancel::SurrealCancel;
use super::catalog::{Answer, Ask};
use super::login::login;
use super::rpc::{CALL_BOUND, Rpc};
use super::serve::{
    ColumnsWait, Ctl, Debts, Event, Failure, PARK_BOUND, Request, Rules, owe, owe_unheard, serve,
};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::objects::{
    DEFINITION_CAP, Definition, DefinitionError, ObjectRef, RelationObjects, definition_error,
    finish,
};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, ConnectReason, DRAIN_CAP, Driver, ExecuteError,
    ExtendError, Flavor, Handed, Limits, OnTruncate, Prepared, ReadOnlyEnforcement, ServerInfo,
    StreamItem,
};
use crate::value::ColumnInfo;

/// TCP, TLS, the upgrade and every step of login share this bound.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct SurrealDriver {
    requests: mpsc::UnboundedSender<Request>,
    server: ServerInfo,
    cancel: Arc<SurrealCancel>,
    read_only: Option<ReadOnlyEnforcement>,
    warning: Option<String>,
    /// Set once a `USE` is sent on this session; see `Session::settings_changed`.
    settings_changed: Arc<AtomicBool>,
    /// The namespace and database the login put the session in.
    opened_on: (String, String),
    /// The serving task's owed errors, which a dropped execute or stream may add to.
    owed: Debts,
}

pub(crate) struct SurrealScript {
    ctl: mpsc::UnboundedSender<Ctl>,
    owed: Debts,
    /// The result last handed over belongs to the unit already running.
    continues: bool,
    /// How many more statements the server counted than the lexer in the unit just executed; 0
    /// again for the unit's later results.
    uncounted: Arc<AtomicU64>,
}

impl SurrealScript {
    pub(crate) fn uncounted(&self) -> u64 {
        self.uncounted.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
impl SurrealScript {
    /// A script whose worker the test plays, at the other end of `ctl`.
    pub(crate) fn hand_fed(ctl: mpsc::UnboundedSender<Ctl>) -> Self {
        SurrealScript {
            ctl,
            owed: Debts::default(),
            continues: false,
            uncounted: Arc::default(),
        }
    }
}

pub(crate) struct SurrealStream {
    events: mpsc::Receiver<Event>,
    resume: Option<mpsc::UnboundedSender<Option<u64>>>,
    parked: bool,
    owed: Debts,
}

// A dropped stream closes its channel first, so the task's later sends fail and it keeps an owed
// failure itself; one already waiting in the channel is kept here.
impl Drop for SurrealStream {
    fn drop(&mut self) {
        self.events.close();
        while let Ok(event) = self.events.try_recv() {
            if let Event::Failed(Failure { error, owe: true }) = event {
                owe(&self.owed, error);
            }
        }
    }
}

/// The execute side of a result's columns. Dropped unread, it closes the channel the same way,
/// and keeps an owed failure that arrived before the close.
struct Columns {
    wait: ColumnsWait,
    owed: Debts,
    read: bool,
}

impl Columns {
    async fn answer(mut self) -> Result<Vec<ColumnInfo>, ExecuteError> {
        let answer = (&mut self.wait).await;
        self.read = true;
        answer
            .map_err(|_| ExecuteError::SessionClosed)?
            .map_err(|f| f.error)
    }
}

impl Drop for Columns {
    fn drop(&mut self) {
        if self.read {
            return;
        }
        self.wait.close();
        if let Ok(Err(Failure { error, owe: true })) = self.wait.try_recv() {
            owe(&self.owed, error);
        }
    }
}

/// The caller's side of `Next`. Dropped unread, it keeps the end of the session it was sent.
struct Upcoming {
    wait: oneshot::Receiver<Option<Result<Handed, ExecuteError>>>,
    owed: Debts,
    read: bool,
}

impl Upcoming {
    async fn answer(mut self) -> Option<Result<Handed, ExecuteError>> {
        let answer = (&mut self.wait).await;
        self.read = true;
        answer.unwrap_or(Some(Err(ExecuteError::SessionClosed)))
    }
}

impl Drop for Upcoming {
    fn drop(&mut self) {
        if self.read {
            return;
        }
        self.wait.close();
        if let Ok(Some(Err(e))) = self.wait.try_recv() {
            owe_unheard(&self.owed, e);
        }
    }
}

impl SurrealDriver {
    pub(crate) fn server(&self) -> ServerInfo {
        self.server
    }

    pub(crate) fn settings_changed(&self) -> bool {
        self.settings_changed.load(Ordering::SeqCst)
    }

    /// What the shell should say about the server: set for a prerelease or a higher major.
    pub(crate) fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// The indexes and events of `rel`; empty for an unknown database or table.
    pub(crate) async fn relation_objects(
        &mut self,
        rel: &RelationRef,
    ) -> Result<RelationObjects, IntrospectError> {
        match self.ask(Ask::Objects(rel.clone())).await? {
            Answer::Objects(objects) => Ok(objects),
            Answer::Schemas(_)
            | Answer::Relations(_)
            | Answer::Columns(_)
            | Answer::Definition(_)
            | Answer::Place(..) => Err(wrong_answer("relation objects")),
        }
    }

    /// A table's or view's DEFINE TABLE text as the server reports it, at most
    /// [`DEFINITION_CAP`] bytes; every other kind is Unsupported.
    pub(crate) async fn definition(
        &mut self,
        object: &ObjectRef,
    ) -> Result<Definition, DefinitionError> {
        let ObjectRef::Relation(rel) = object else {
            return Err(DefinitionError::Unsupported {
                what: object.label(),
            });
        };
        let text = match self.ask(Ask::Definition(rel.clone())).await {
            Ok(Answer::Definition(text)) => text,
            Ok(
                Answer::Schemas(_)
                | Answer::Relations(_)
                | Answer::Columns(_)
                | Answer::Objects(_)
                | Answer::Place(..),
            ) => return Err(definition_error(wrong_answer("a definition"), object)),
            Err(e) => return Err(definition_error(e, object)),
        };
        finish(text, DEFINITION_CAP, false, object)
    }

    /// `ns/db` once RPC `use` has moved the session off where it opened; None on failure.
    pub(crate) async fn moved_database(&self) -> Option<String> {
        match self.ask(Ask::Place).await {
            Ok(Answer::Place(ns, db)) if (&ns, &db) != (&self.opened_on.0, &self.opened_on.1) => {
                Some(format!("{ns}/{db}"))
            }
            _ => None,
        }
    }

    // Catalog calls queue in the serving task behind any script, in the session's own place.
    async fn ask(&self, ask: Ask) -> Result<Answer, IntrospectError> {
        let closed = || IntrospectError::Execute(ExecuteError::SessionClosed);
        let (reply, wait) = oneshot::channel();
        if self.requests.send(Request::Catalog { ask, reply }).is_err() {
            return Err(closed());
        }
        wait.await.unwrap_or_else(|_| Err(closed()))
    }
}

fn wrong_answer(what: &str) -> IntrospectError {
    IntrospectError::Unexpected {
        message: format!("the session answered a request for {what} with something else"),
    }
}

impl Driver for SurrealDriver {
    type Script = SurrealScript;
    type Stream = SurrealStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        // A login that fails leaves a socket no session will own, so it is closed here.
        let opened = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let call_bound = params.bounds.call.unwrap_or(CALL_BOUND);
            let rpc = Rpc::open(
                conn,
                params.ca,
                params.key_passphrase,
                call_bound,
                &params.dialer,
            )
            .await?;
            let logged = login(&rpc, conn, params.secret, params.read_only).await;
            if logged.is_err() {
                rpc.close("connect failed".to_owned());
            }
            logged.map(|logged| (rpc, logged))
        })
        .await
        .map_err(|_| ConnectError::Open {
            message: format!(
                "{}: the server did not answer within {} s",
                conn.display_target(),
                CONNECT_TIMEOUT.as_secs()
            ),
            cause: ConnectReason::TimedOut {
                after: CONNECT_TIMEOUT,
            },
        })?;
        let (rpc, logged) = opened?;
        let drain_bound = params.bounds.drain.unwrap_or(DRAIN_CAP);
        let cancel = Arc::new(SurrealCancel::new(rpc.clone(), drain_bound));
        let rules = Rules {
            drain_bound,
            timeout: params.timeout,
            read_only: logged.read_only,
            viewer: logged.viewer,
            park_bound: params.bounds.park.unwrap_or(PARK_BOUND),
        };
        let (requests, rx) = mpsc::unbounded_channel();
        let settings_changed = Arc::new(AtomicBool::new(false));
        let owed = Debts::default();
        let opened_on = (
            logged.place.namespace.clone(),
            logged.place.database.clone(),
        );
        tokio::spawn(serve(
            rpc,
            rules,
            Arc::clone(&cancel),
            logged.place,
            Arc::clone(&settings_changed),
            Arc::clone(&owed),
            rx,
        ));
        Ok(SurrealDriver {
            requests,
            server: ServerInfo {
                flavor: Flavor::SurrealDb,
                version: logged.version,
            },
            cancel,
            read_only: logged.read_only,
            warning: logged.warning,
            settings_changed,
            opened_on,
            owed,
        })
    }

    fn start_script(&mut self, sql: &str) -> SurrealScript {
        let (ctl, rx) = mpsc::unbounded_channel();
        let _ = self.requests.send(Request::Script {
            text: sql.to_owned(),
            ctl: rx,
        });
        SurrealScript {
            ctl,
            owed: Arc::clone(&self.owed),
            continues: false,
            uncounted: Arc::default(),
        }
    }

    fn continues(script: &SurrealScript) -> bool {
        script.continues
    }

    async fn prepare_next(script: &mut SurrealScript) -> Option<Result<Prepared, ExecuteError>> {
        script.continues = false;
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::Next { reply }).is_err() {
            return Some(Err(ExecuteError::SessionClosed));
        }
        let upcoming = Upcoming {
            wait,
            owed: Arc::clone(&script.owed),
            read: false,
        };
        let handed = upcoming.answer().await?;
        Some(handed.map(|handed| {
            script.continues = handed.continues;
            handed.prepared
        }))
    }

    async fn is_last(script: &mut SurrealScript) -> bool {
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::IsLast { reply }).is_err() {
            return true;
        }
        wait.await.unwrap_or(true)
    }

    async fn execute(
        script: &mut SurrealScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, SurrealStream), ExecuteError> {
        let (reply, wait) = oneshot::channel();
        let (events, rx) = mpsc::channel(1);
        let (resume, resume_rx) = match limits.on_truncate {
            OnTruncate::Park => {
                let (tx, rx) = mpsc::unbounded_channel();
                (Some(tx), Some(rx))
            }
            OnTruncate::Drain | OnTruncate::Close => (None, None),
        };
        script.uncounted.store(0, Ordering::SeqCst);
        let sent = script.ctl.send(Ctl::Execute {
            reply,
            events,
            limits,
            uncounted: Arc::clone(&script.uncounted),
            resume: resume_rx,
        });
        if sent.is_err() {
            return Err(ExecuteError::SessionClosed);
        }
        // Both guards exist before the wait, so a caller that drops it loses no owed failure.
        let stream = SurrealStream {
            events: rx,
            resume,
            parked: false,
            owed: Arc::clone(&script.owed),
        };
        let columns = Columns {
            wait,
            owed: Arc::clone(&script.owed),
            read: false,
        };
        Ok((columns.answer().await?, stream))
    }

    async fn next_event(stream: &mut SurrealStream) -> Result<StreamItem, ExecuteError> {
        match stream.events.recv().await {
            Some(Event::Batch(b)) => Ok(StreamItem::Batch(b)),
            Some(Event::Done(o)) => Ok(StreamItem::Done(o)),
            Some(Event::Parked(o)) => {
                stream.parked = true;
                Ok(StreamItem::Done(o))
            }
            Some(Event::Failed(f)) => Err(f.error),
            None => Err(ExecuteError::SessionClosed),
        }
    }

    fn extend(stream: &mut SurrealStream, more: Option<u64>) -> Result<(), ExtendError> {
        if !std::mem::take(&mut stream.parked) {
            return Err(ExtendError::NotParked);
        }
        let resume = stream.resume.as_ref().ok_or(ExtendError::NotParked)?;
        // A result the task already gave up on reports it from the next `next_event`.
        let _ = resume.send(more);
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::surreal(Arc::clone(&self.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        if self.requests.send(Request::Settle { done }).is_err() {
            return Err(ExecuteError::SessionClosed);
        }
        wait.await.unwrap_or(Err(ExecuteError::SessionClosed))
    }

    async fn close(self) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        if self.requests.send(Request::Close { done }).is_err() {
            return Ok(());
        }
        wait.await.unwrap_or(Ok(()))
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        match self.ask(Ask::Schemas).await? {
            Answer::Schemas(schemas) => Ok(schemas),
            Answer::Relations(_)
            | Answer::Columns(_)
            | Answer::Objects(_)
            | Answer::Definition(_)
            | Answer::Place(..) => Err(wrong_answer("schemas")),
        }
    }

    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        match self.ask(Ask::Relations(schema.to_owned())).await? {
            Answer::Relations(relations) => Ok(relations),
            Answer::Schemas(_)
            | Answer::Columns(_)
            | Answer::Objects(_)
            | Answer::Definition(_)
            | Answer::Place(..) => Err(wrong_answer("relations")),
        }
    }

    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        match self.ask(Ask::Columns(rel.clone())).await? {
            Answer::Columns(columns) => Ok(columns),
            Answer::Schemas(_)
            | Answer::Relations(_)
            | Answer::Objects(_)
            | Answer::Definition(_)
            | Answer::Place(..) => Err(wrong_answer("columns")),
        }
    }

    // The level is the login's, fixed at connect, whatever this call asks.
    fn read_only_level(&self, _requested: bool) -> Option<ReadOnlyEnforcement> {
        self.read_only
    }
}

#[cfg(test)]
mod tests {
    use super::super::serve::take_owed;
    use super::*;

    fn columns(owed: &Debts) -> (oneshot::Sender<Result<Vec<ColumnInfo>, Failure>>, Columns) {
        let (reply, wait) = oneshot::channel();
        let guard = Columns {
            wait,
            owed: Arc::clone(owed),
            read: false,
        };
        (reply, guard)
    }

    fn failure(owe: bool) -> Result<Vec<ColumnInfo>, Failure> {
        Err(Failure {
            error: ExecuteError::Cancelled,
            owe,
        })
    }

    #[test]
    fn a_writes_failure_sent_before_the_guard_drops_is_owed_once() {
        let owed = Debts::default();
        let (reply, guard) = columns(&owed);
        assert!(reply.send(failure(true)).is_ok());
        assert!(
            take_owed(&owed).is_none(),
            "nothing is owed while a caller waits"
        );
        drop(guard);
        assert!(matches!(take_owed(&owed), Some(ExecuteError::Cancelled)));
        assert!(take_owed(&owed).is_none(), "taken once");
    }

    #[test]
    fn a_reads_failure_the_guard_drops_is_not_owed() {
        let owed = Debts::default();
        let (reply, guard) = columns(&owed);
        assert!(reply.send(failure(false)).is_ok());
        drop(guard);
        assert!(take_owed(&owed).is_none());
    }

    #[test]
    fn a_dropped_stream_keeps_a_waiting_writes_failure() {
        let owed = Debts::default();
        let (events, rx) = mpsc::channel(1);
        let stream = SurrealStream {
            events: rx,
            resume: None,
            parked: false,
            owed: Arc::clone(&owed),
        };
        let sent = events.try_send(Event::Failed(Failure {
            error: ExecuteError::Timeout,
            owe: true,
        }));
        assert!(sent.is_ok());
        drop(stream);
        assert!(matches!(take_owed(&owed), Some(ExecuteError::Timeout)));
        assert!(events.is_closed());
    }

    #[tokio::test]
    async fn a_failure_the_caller_read_is_not_owed() {
        let owed = Debts::default();
        let (reply, guard) = columns(&owed);
        assert!(reply.send(failure(true)).is_ok());
        assert!(matches!(guard.answer().await, Err(ExecuteError::Cancelled)));
        assert!(take_owed(&owed).is_none());
    }

    type NextReply = oneshot::Sender<Option<Result<Handed, ExecuteError>>>;

    fn upcoming(owed: &Debts) -> (NextReply, Upcoming) {
        let (reply, wait) = oneshot::channel();
        let guard = Upcoming {
            wait,
            owed: Arc::clone(owed),
            read: false,
        };
        (reply, guard)
    }

    #[test]
    fn a_warning_sent_to_a_next_that_was_dropped_is_owed_once() {
        let owed = Debts::default();
        let (reply, guard) = upcoming(&owed);
        let lost = ExecuteError::answer_lost("lost", false);
        assert!(reply.send(Some(Err(lost))).is_ok());
        assert!(take_owed(&owed).is_none(), "owed while a caller waits");
        drop(guard);
        let told = take_owed(&owed);
        assert!(
            matches!(told, Some(ExecuteError::AnswerLost { .. })),
            "{told:?}"
        );
        assert!(take_owed(&owed).is_none(), "taken once");
    }

    #[test]
    fn a_plain_end_sent_to_a_next_that_was_dropped_is_not_owed() {
        for plain in [
            ExecuteError::SessionClosed,
            ExecuteError::SessionEnded {
                reason: "lost".to_owned(),
            },
        ] {
            let owed = Debts::default();
            let (reply, guard) = upcoming(&owed);
            assert!(reply.send(Some(Err(plain))).is_ok());
            drop(guard);
            assert!(take_owed(&owed).is_none());
        }
    }

    #[tokio::test]
    async fn a_warning_the_next_read_is_not_owed() {
        let owed = Debts::default();
        let (reply, guard) = upcoming(&owed);
        let lost = ExecuteError::answer_lost("lost", false);
        assert!(reply.send(Some(Err(lost))).is_ok());
        assert!(matches!(guard.answer().await, Some(Err(_))));
        assert!(take_owed(&owed).is_none());
    }
}
