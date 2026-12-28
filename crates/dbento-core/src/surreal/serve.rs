//! The session's serving task: it runs one script at a time over the socket task, splitting a
//! unit's frames into one result per statement. Drain, cut, park and the fence live here, so
//! they happen whether or not the caller is polling, and the driver only talks to it by channel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::cancel::{Stop, SurrealCancel};
use super::catalog::{
    self, Answer, Ask, INFO_DB, INFO_DB_TEXT, INFO_NS, INFO_TABLE, Statement, TableInfo,
};
use super::classify::surreal_classification;
use super::decode::Wire;
use super::lex::quote_ident;
use super::login::{Missing, Place, pre_check};
use super::rpc::{Frame, Frames, Param, Rpc, RpcError};
use super::shape::Shape;
use super::units::saves::{Saves, saves};
use super::units::{Unit, UnitKind, UseTarget, units};
use super::wire::{Reading, STRING_CAST, WireError, call_error, field, statement_error};
use crate::introspect::{ColumnMeta, IntrospectError, RelationRef, SchemaInfo, capped};
use crate::objects::RelationObjects;
use crate::session::{
    Classification, ExecuteError, Handed, Limits, OnTruncate, Outcome, Prepared,
    ReadOnlyEnforcement, TruncatedBy, Writes,
};
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ResultBatch};
use crate::workspace::AuthLevel;

/// Rows that fix a result's columns, unless a limit is reached first.
const SAMPLE_ROWS: usize = 100;
/// How long a parked fenced result may hold its transaction.
pub(crate) const PARK_BOUND: Duration = Duration::from_secs(300);

pub(crate) enum Request {
    Script {
        text: String,
        ctl: mpsc::UnboundedReceiver<Ctl>,
    },
    Settle {
        done: oneshot::Sender<Result<(), ExecuteError>>,
    },
    Catalog {
        ask: Ask,
        reply: oneshot::Sender<Result<Answer, IntrospectError>>,
    },
    Close {
        done: oneshot::Sender<Result<(), ExecuteError>>,
    },
}

type NextReply = oneshot::Sender<Option<Result<Handed, ExecuteError>>>;
type ColumnsReply = oneshot::Sender<Result<Vec<ColumnInfo>, Failure>>;
/// The execute side of a result's columns or its failure.
pub(crate) type ColumnsWait = oneshot::Receiver<Result<Vec<ColumnInfo>, Failure>>;

/// A result's failure, marked `owe` when its statement may write: such a failure that nobody is
/// left to read is kept for `settle` or `close`, and a read's never is.
pub(crate) struct Failure {
    pub(crate) error: ExecuteError,
    pub(crate) owe: bool,
}

pub(crate) enum Ctl {
    Next {
        reply: NextReply,
    },
    IsLast {
        reply: oneshot::Sender<bool>,
    },
    Execute {
        reply: ColumnsReply,
        events: mpsc::Sender<Event>,
        limits: Limits,
        /// Set, before any answer, to how many more statements the server counted.
        uncounted: Arc<AtomicU64>,
        resume: Option<mpsc::UnboundedReceiver<Option<u64>>>,
    },
}

pub(crate) enum Event {
    Batch(ResultBatch),
    Done(Outcome),
    Parked(Outcome),
    Failed(Failure),
}

/// The session's rules the task enforces on every unit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules {
    pub(crate) drain_bound: Duration,
    /// The statement deadline, armed on every unit sent.
    pub(crate) timeout: Option<Duration>,
    /// Set when every unit runs fenced, in an RPC transaction that is always cancelled.
    pub(crate) read_only: Option<ReadOnlyEnforcement>,
    /// A VIEWER login made the session read-only.
    pub(crate) viewer: bool,
    pub(crate) park_bound: Duration,
}

impl Rules {
    fn reading(&self) -> Reading {
        Reading {
            read_only: self.read_only.is_some(),
            viewer: self.viewer,
        }
    }
}

/// The session as the task holds it.
struct Served {
    rpc: Rpc,
    rules: Rules,
    cancel: Arc<SurrealCancel>,
    /// Where RPC `use` has put the session, for the next `USE` unit's pre-check.
    place: Place,
    /// Errors no caller has heard, for the next settles or close.
    owed: Debts,
    /// Dbento closed the socket itself, so later calls read as a plain closed session.
    quiet: bool,
    /// The caller has heard why the session ended.
    told: AtomicBool,
    /// The unit in flight may have saved a write whose result has not been read yet.
    unsettled: AtomicBool,
    /// The driver's flag, set before a user's `USE` is sent as RPC `use`.
    settings_changed: Arc<AtomicBool>,
}

/// Serves `requests` until the session drops them, then ends the socket, which stops whatever
/// runs. A `CancelHandle` keeps its own `Rpc` clone, so dropping this task's copy is not enough.
pub(crate) async fn serve(
    rpc: Rpc,
    rules: Rules,
    cancel: Arc<SurrealCancel>,
    place: Place,
    settings_changed: Arc<AtomicBool>,
    owed: Debts,
    mut requests: mpsc::UnboundedReceiver<Request>,
) {
    let mut s = Served {
        rpc,
        rules,
        cancel,
        place,
        owed,
        quiet: false,
        told: AtomicBool::new(false),
        unsettled: AtomicBool::new(false),
        settings_changed,
    };
    while let Some(request) = requests.recv().await {
        match request {
            Request::Script { text, mut ctl } => s.script(&text, &mut ctl).await,
            Request::Settle { done } => {
                s.cancel.end();
                let _ = done.send(take_owed(&s.owed).map_or(Ok(()), Err));
            }
            Request::Catalog { ask, reply } => {
                let _ = reply.send(s.catalog(ask).await);
            }
            Request::Close { done } => {
                s.rpc.close("the session was closed".to_owned());
                let _ = done.send(take_last(&s.owed).map_or(Ok(()), Err));
                return;
            }
        }
    }
    s.rpc.close("the session was dropped".to_owned());
}

/// What no caller has heard yet: a statement's error, then the one that closed the session.
/// Each settle or close takes one, and each slot keeps its first.
#[derive(Default)]
pub(crate) struct Owed {
    statement: Option<ExecuteError>,
    closing: Option<ExecuteError>,
}

impl Owed {
    fn keep(&mut self, e: ExecuteError) {
        let slot = if e.closes_session() {
            &mut self.closing
        } else {
            &mut self.statement
        };
        slot.get_or_insert(e);
    }

    fn take(&mut self) -> Option<ExecuteError> {
        self.statement.take().or_else(|| self.closing.take())
    }
}

/// The session's owed errors, shared with the driver's guards on a dropped execute or stream.
pub(crate) type Debts = Arc<Mutex<Owed>>;

pub(crate) fn owe(debts: &Debts, e: ExecuteError) {
    debts.lock().unwrap_or_else(PoisonError::into_inner).keep(e);
}

/// Owes the end of the session that a `Next` was sent and nobody received. A plain end holds
/// nothing to check, and every later call repeats it.
pub(crate) fn owe_unheard(debts: &Debts, e: ExecuteError) {
    if !matches!(
        e,
        ExecuteError::SessionEnded { .. } | ExecuteError::SessionClosed
    ) {
        owe(debts, e);
    }
}

pub(crate) fn take_owed(debts: &Debts) -> Option<ExecuteError> {
    debts.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// The owed error a close tells, the last there will be: a lost write comes before the rest.
fn take_last(debts: &Debts) -> Option<ExecuteError> {
    take_lost(debts).or_else(|| take_owed(debts))
}

/// The owed warning of a write lost with the connection.
fn take_lost(debts: &Debts) -> Option<ExecuteError> {
    let mut owed = debts.lock().unwrap_or_else(PoisonError::into_inner);
    owed.closing.take_if(|e| e.write_unconfirmed())
}

/// The owed error that closed the session, ahead of a statement's own.
fn take_closing(debts: &Debts) -> Option<ExecuteError> {
    let mut owed = debts.lock().unwrap_or_else(PoisonError::into_inner);
    owed.closing.take()
}

/// One unit on the wire.
struct Run {
    frames: Frames,
    id: i64,
    text: String,
    /// The statement the next result reads.
    index: u64,
    /// Results this unit yields: the lower of the lexer's count and the server's.
    expected: u64,
    /// The server's count.
    statements: u64,
    /// What the unit's text says it writes.
    classified: Writes,
    /// The same, or Unknown where the server counts statements the text did not show.
    writes: Writes,
    fence: Option<[u8; 16]>,
    transaction: bool,
    /// The statement whose end settles the unit's last write; None when only the unit's end does.
    settles_at: Option<u64>,
    ended: bool,
    end_error: Option<WireError>,
    /// The first error of a statement only the server counted, which no result reports.
    extra_error: Option<WireError>,
    extra: u32,
    /// Nobody waits for this unit's result any more, so its own error is kept for `settle`.
    orphaned: bool,
    /// The first error, at or past `index`, of a unit read on after its caller left.
    orphan_error: Option<(u64, WireError)>,
    /// A result was told as cut at its limit while a write of this unit was still unsettled, so a
    /// stop after it may have undone what the caller was shown.
    cut_open: bool,
}

impl Run {
    fn rolled_back(&self) -> bool {
        self.fence.is_some() && self.writes != Writes::No
    }

    fn outcome(&self, rows: u64, by: Option<TruncatedBy>) -> Outcome {
        Outcome {
            rows,
            truncated: by.is_some(),
            rows_affected: None,
            truncated_by: by,
            extra_results: 0,
            rolled_back: self.rolled_back(),
            consumed_capacity: None,
        }
    }
}

/// A unit not yet sent, handed over as its first result.
fn first_result(unit: &str, class: &Classification) -> Handed {
    Handed {
        prepared: Prepared {
            sql: unit.to_owned(),
            column_count: None,
            classification: class.clone(),
        },
        continues: false,
    }
}

/// A later result of the running `unit`. It asks for no confirmation, since the unit's first
/// result did, but carries the unit's `writes`. A unit can have thousands of results, so nothing
/// here may read its text.
fn later_result(unit: &str, writes: Writes) -> Handed {
    Handed {
        prepared: Prepared {
            sql: unit.to_owned(),
            column_count: None,
            classification: Classification {
                writes,
                unguarded: Vec::new(),
                transaction_control: false,
                categories: Vec::new(),
                implicit_commit: false,
                session_only: false,
            },
        },
        continues: true,
    }
}

/// Where the caller is in the script.
enum After {
    /// The unit has more statements, or it ended and the next unit may start.
    Next,
    /// The script ends here.
    Stop,
}

/// The caller's end of one result.
struct Out {
    reply: Option<ColumnsReply>,
    events: mpsc::Sender<Event>,
    limits: Limits,
    uncounted: Arc<AtomicU64>,
    resume: Option<mpsc::UnboundedReceiver<Option<u64>>>,
    /// What the statement may do, which decides whether an unread failure is owed.
    writes: Writes,
    owed: Debts,
}

impl Out {
    fn columns(&mut self, columns: Vec<ColumnInfo>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Ok(columns));
        }
    }

    // An error goes to `execute` until the columns have gone, and to the stream after. When
    // that caller is gone, a failure of a statement that may write is owed instead.
    async fn fail(&mut self, error: ExecuteError) {
        let failure = Failure {
            error,
            owe: self.writes != Writes::No,
        };
        let unread = match self.reply.take() {
            Some(reply) => reply.send(Err(failure)).err().and_then(Result::err),
            None => match self.events.send(Event::Failed(failure)).await {
                Err(mpsc::error::SendError(Event::Failed(failure))) => Some(failure),
                Ok(()) | Err(_) => None,
            },
        };
        if let Some(Failure { error, owe: true }) = unread {
            owe(&self.owed, error);
        }
    }

    async fn send(&self, event: Event) -> bool {
        self.events.send(event).await.is_ok()
    }

    // Ends once the caller who would read the next answer is gone.
    async fn closed(&mut self) {
        match self.reply.as_mut() {
            Some(reply) => reply.closed().await,
            None => self.events.closed().await,
        }
    }
}

impl Served {
    fn gone(&self) -> Option<ExecuteError> {
        self.rpc.ended().map(|why| self.closed(why))
    }

    // Why nothing more can run. The stop that made Dbento close the socket comes first: the close
    // may not have landed yet, and a plain loss would hide it.
    fn end_for_next(&self) -> Option<ExecuteError> {
        take_closing(&self.owed).or_else(|| self.gone())
    }

    // Answers a `Next` with the end of the session, which is owed if that caller has gone.
    fn tell_end(&self, reply: NextReply, e: ExecuteError) {
        if let Err(Some(Err(e))) = reply.send(Some(Err(e))) {
            owe_unheard(&self.owed, e);
        }
    }

    fn close_quietly(&mut self, why: &str) {
        self.quiet = true;
        self.rpc.close(why.to_owned());
    }

    // The first caller hears why the session ended and any later one that it did, but a write
    // still unsettled is always warned of.
    fn closed(&self, why: String) -> ExecuteError {
        let unsettled = self.unsettled.swap(false, Ordering::Relaxed);
        let told = self.told.swap(true, Ordering::Relaxed);
        if unsettled && !self.quiet {
            ExecuteError::answer_lost(why, false)
        } else if self.quiet || told {
            ExecuteError::SessionClosed
        } else {
            ExecuteError::SessionEnded { reason: why }
        }
    }

    async fn script(&mut self, text: &str, ctl: &mut mpsc::UnboundedReceiver<Ctl>) {
        let units = units(text);
        let count = units.len();
        let mut queue = units.iter().enumerate();
        // The first statement of a unit, waiting for `Execute`, and its stream id.
        let mut handed: Option<(usize, &Unit, i64, Classification)> = None;
        let mut run: Option<Run> = None;
        // The caller holds a later statement of `run`, unread.
        let mut later = false;
        while let Some(msg) = ctl.recv().await {
            match msg {
                Ctl::IsLast { reply } => {
                    let last = !later
                        && handed
                            .as_ref()
                            .is_none_or(|(at, unit, ..)| at + 1 == count && unit.statements == 1);
                    let _ = reply.send(last);
                }
                Ctl::Next { reply } => {
                    // Answers that came before a loss are handed over first; the result that
                    // has none meets the end itself.
                    let unread = run.as_ref().is_some_and(|r| !r.ended);
                    let end = if unread {
                        take_closing(&self.owed)
                    } else {
                        self.end_for_next()
                    };
                    if let Some(e) = end {
                        self.tell_end(reply, e);
                        handed = None;
                        queue = [].iter().enumerate();
                        continue;
                    }
                    if let Some(current) = run.as_mut() {
                        if later {
                            self.skip_statement(current).await;
                            later = false;
                        }
                        if current.index < current.expected && !current.ended {
                            later = true;
                            let _ = reply
                                .send(Some(Ok(later_result(&current.text, current.classified))));
                            continue;
                        }
                        if let Some(done) = run.take() {
                            self.finish(done).await;
                            // A socket lost under what was read past must not read as its end.
                            if let Some(e) = self.end_for_next() {
                                self.tell_end(reply, e);
                                queue = [].iter().enumerate();
                                continue;
                            }
                        }
                    }
                    handed = queue.next().map(|(at, unit)| {
                        let id = self.rpc.next_id();
                        self.cancel.begin(id);
                        let class = surreal_classification(&text[unit.range.clone()]);
                        (at, unit, id, class)
                    });
                    if handed.is_none() {
                        self.cancel.end();
                    }
                    let _ = reply.send(handed.as_ref().map(|(_, unit, _, class)| {
                        Ok(first_result(&text[unit.range.clone()], class))
                    }));
                }
                Ctl::Execute {
                    reply,
                    events,
                    limits,
                    uncounted,
                    resume,
                } => {
                    let writes = if later {
                        run.as_ref().map_or(Writes::No, |r| r.writes)
                    } else {
                        handed
                            .as_ref()
                            .map_or(Writes::No, |(.., class)| class.writes)
                    };
                    let mut out = Out {
                        reply: Some(reply),
                        events,
                        limits,
                        uncounted,
                        resume,
                        writes,
                        owed: Arc::clone(&self.owed),
                    };
                    let after = if later {
                        later = false;
                        match run.as_mut() {
                            Some(current) => self.result(current, &mut out).await,
                            None => After::Stop,
                        }
                    } else if let Some((_, unit, id, class)) = handed.take() {
                        self.first(unit, id, &class, text, &mut run, &mut out).await
                    } else {
                        out.fail(ExecuteError::SessionClosed).await;
                        After::Stop
                    };
                    if let After::Stop = after {
                        if let Some(done) = run.take() {
                            self.finish(done).await;
                        }
                        queue = [].iter().enumerate();
                    } else if run
                        .as_ref()
                        .is_some_and(|r| r.index >= r.expected || r.ended)
                        && let Some(done) = run.take()
                    {
                        self.finish(done).await;
                    }
                }
            }
        }
        // The script was dropped: nobody reads the rest, but the session must be clean.
        if let Some(mut abandoned) = run.take() {
            self.abandon(&mut abandoned).await;
            self.finish(abandoned).await;
        }
        self.cancel.end();
    }

    // A `USE` the unit splitter could not turn into an RPC must not run as text. A read-only
    // session also refuses a sure write, and transaction control, which the fence owns.
    fn refusal(&self, unit: &Unit, class: &Classification) -> Option<ExecuteError> {
        if unit.refused_use {
            let reason = if unit.use_past_script {
                "USE must be a statement of its own, and the script before it cannot be read for \
                 sure; send the USE alone"
            } else {
                "USE must be a statement of its own with literal names, before any LET and \
                 outside a transaction"
            };
            return Some(ExecuteError::Unsupported {
                reason: reason.to_owned(),
            });
        }
        self.rules.read_only?;
        let because = if self.rules.viewer {
            "this login is a VIEWER, so the session is read-only"
        } else {
            "the session is read-only"
        };
        if class.writes == Writes::Yes {
            let message = format!("{because}; this statement would write");
            return Some(ExecuteError::read_only(message).saving_nothing());
        }
        class
            .transaction_control
            .then(|| ExecuteError::TransactionControl {
                reason: format!("{because}; each unit runs in Dbento's own transaction"),
            })
    }

    // Sends the unit and waits for `begin`, which carries the server's statement count.
    async fn first(
        &mut self,
        unit: &Unit,
        id: i64,
        class: &Classification,
        text: &str,
        run: &mut Option<Run>,
        out: &mut Out,
    ) -> After {
        // A stop aimed at this unit between `Next` and `Execute` means it never starts.
        if let Some(stop) = self.cancel.stopped(id) {
            out.fail(stop.error()).await;
            return After::Stop;
        }
        if let Some(refused) = self.refusal(unit, class) {
            out.fail(refused).await;
            return After::Stop;
        }
        if let UnitKind::Use(target) = &unit.kind {
            return match self.apply_use(target).await {
                Ok(()) => {
                    out.columns(Vec::new());
                    let done = Outcome {
                        rows: 0,
                        truncated: false,
                        rows_affected: None,
                        truncated_by: None,
                        extra_results: 0,
                        rolled_back: false,
                        consumed_capacity: None,
                    };
                    out.send(Event::Done(done)).await;
                    After::Next
                }
                Err(e) => {
                    out.fail(e).await;
                    After::Stop
                }
            };
        }
        // Each unit gets its own fence, so a parked result holds one for at most its bound.
        let fence = match self.rules.read_only {
            None => None,
            Some(_) => match self.open_fence().await {
                Ok(fence) => Some(fence),
                Err(e) => {
                    out.fail(e).await;
                    return After::Stop;
                }
            },
        };
        let sql = &text[unit.range.clone()];
        if let Some(after) = self.rules.timeout {
            self.cancel.arm(id, after);
        }
        // A fenced unit is always rolled back, and on a lost socket nothing is sent.
        let saves = if fence.is_some() {
            Saves::Never
        } else {
            saves(sql)
        };
        let may_save = saves != Saves::Never && self.rpc.ended().is_none();
        self.unsettled.store(may_save, Ordering::Relaxed);
        let mut frames = self.rpc.stream(id, sql, fence);
        // Only a refusal that is the server's first word proves that no statement ran.
        let mut silent = true;
        let opened = loop {
            let frame = tokio::time::timeout(self.rpc.call_bound(), frames.next()).await;
            match frame {
                Ok(Frame::Begin { statements }) => break Ok(statements),
                Ok(Frame::Refused(e)) => {
                    let error = self.heard(call_error(&e, sql, self.rules.reading()));
                    break Err(if silent && e.never_ran() {
                        error.saving_nothing()
                    } else {
                        error
                    });
                }
                Ok(Frame::Unreadable { message }) => break Err(unreadable(&message)),
                Ok(Frame::Closed(why)) => break Err(self.closed(why)),
                Ok(_) => silent = false,
                Err(_) => break Err(self.closed(self.rpc.unanswered("query_stream"))),
            }
        };
        // A stop sent before the server registered the stream was refused; send it again.
        if opened.is_ok() && self.cancel.stopped(id).is_some() {
            self.rpc.query_cancel(id);
        }
        let statements = match opened {
            Ok(statements) => statements,
            Err(e) => {
                self.unsettled.store(false, Ordering::Relaxed);
                self.cancel.end();
                self.close_fence(fence).await;
                out.fail(e).await;
                return After::Stop;
            }
        };
        // Where the server counts other statements than the lexer, no index names a write, and
        // where it counts more, the class never saw them all.
        let counted = statements == unit.statements as u64;
        let uncounted = statements.saturating_sub(unit.statements as u64);
        out.uncounted.store(uncounted, Ordering::SeqCst);
        let unseen = uncounted > 0 && fence.is_none();
        let writes = if unseen && class.writes == Writes::No {
            Writes::Unknown
        } else {
            class.writes
        };
        if !counted && fence.is_none() && writes != Writes::No {
            self.unsettled.store(true, Ordering::Relaxed);
        }
        let settles_at = match saves {
            Saves::Through(at) if counted => Some(at),
            Saves::Through(_) | Saves::Never | Saves::AtEnd => None,
        };
        let current = run.insert(Run {
            frames,
            id,
            text: sql.to_owned(),
            index: 0,
            expected: statements.min(unit.statements as u64),
            statements,
            classified: class.writes,
            writes,
            fence,
            transaction: unit.transaction,
            settles_at,
            ended: false,
            end_error: None,
            extra_error: None,
            extra: 0,
            orphaned: false,
            orphan_error: None,
            cut_open: false,
        });
        self.result(current, out).await
    }

    // A `USE` unit is a pre-check and then RPC `use`, which keeps an absent part as it is; the
    // reply says where the session now is.
    async fn apply_use(&mut self, target: &UseTarget) -> Result<(), ExecuteError> {
        pre_check(&self.rpc, &self.place, target)
            .await
            .map_err(|e| match e {
                Missing::Target(message) => ExecuteError::database("use", message),
                Missing::Server(e) => self.heard(statement_error(&e, self.rules.reading())),
                Missing::Closed(why) => self.closed(why),
            })?;
        let params = [&target.namespace, &target.database]
            .map(|part| part.as_deref().map_or(Param::None, Param::Text));
        // Marked before the call: a `use` whose reply is lost may still have moved the session.
        self.settings_changed.store(true, Ordering::SeqCst);
        let reply = self
            .rpc
            .call("use", &params, None)
            .await
            .map_err(|e| match e {
                RpcError::Server(e) => self.heard(statement_error(&e, self.rules.reading())),
                RpcError::Unreadable(why) => unreadable(&why),
                RpcError::Closed(why) => self.closed(why),
            })?;
        if let Some(Wire::Text(namespace)) = field(&reply, "namespace") {
            self.place.namespace.clone_from(namespace);
        }
        if let Some(Wire::Text(database)) = field(&reply, "database") {
            self.place.database.clone_from(database);
        }
        Ok(())
    }

    async fn open_fence(&mut self) -> Result<[u8; 16], ExecuteError> {
        match self.rpc.call("begin", &[], None).await {
            Ok(Wire::Uuid(fence)) => Ok(fence),
            Ok(other) => Err(ExecuteError::database(
                "begin",
                format!("the server answered begin with {other:?}"),
            )),
            Err(RpcError::Server(e)) => Err(self.heard(statement_error(&e, self.rules.reading()))),
            Err(RpcError::Unreadable(why)) => Err(unreadable(&why)),
            Err(RpcError::Closed(why)) => Err(self.closed(why)),
        }
    }

    // The reply is not needed: a closed socket has already rolled the fence back, and a call
    // past its bound closes the socket.
    async fn close_fence(&mut self, fence: Option<[u8; 16]>) {
        if let Some(fence) = fence {
            let _ = self.rpc.call("cancel", &[Param::Uuid(fence)], None).await;
        }
    }

    // Reads the rest of the unit, counts the statements the lexer did not see, and closes the
    // fence. An error its `end` carried, or one of a statement only the server counted, that no
    // caller heard is owed to the next settle, as is the doubt about a cut write a cancel met.
    async fn finish(&mut self, mut run: Run) {
        if !run.ended {
            self.read_past(&mut run, None).await;
        }
        self.close_fence(run.fence.take()).await;
        let stop = self.cancel.stopped(run.id);
        // The cancel met a write already shown as cut at its limit. A plain cancel would read as
        // the stop of a later statement, so the write's own doubt is told instead.
        let ends = [
            run.orphan_error.as_ref().map(|(_, e)| e),
            run.end_error.as_ref(),
        ];
        let undid = ends
            .into_iter()
            .flatten()
            .any(|e| e.stopped() || e.undone());
        if run.cut_open && stop == Some(Stop::Cancelled) && undid {
            let e = ExecuteError::answer_lost("the statement was cancelled", true);
            owe(&self.owed, e);
        } else if stop != Some(Stop::Quiet) {
            if let Some((index, e)) = run.orphan_error.take() {
                run.index = index;
                let e = self.end_error(&run, &e);
                owe(&self.owed, e);
            } else if let Some(e) = run.end_error.take().filter(|e| !e.undone()) {
                let e = self.end_error(&run, &e);
                owe(&self.owed, e);
            } else if let Some(e) = run.extra_error.take() {
                let e = self.unseen(&run, &e);
                owe(&self.owed, e);
            }
        }
        self.unsettled.store(false, Ordering::Relaxed);
        self.cancel.end();
    }

    // The next frame, unless a stop went unanswered past the drain bound: then the socket
    // closes, since only that ends a statement the server will not stop.
    async fn frame(&self, run: &mut Run) -> Frame {
        let frame = tokio::select! {
            biased;
            frame = run.frames.next() => frame,
            () = self.cancel.past_bound(run.id) => {
                let why = "the server did not stop the statement";
                self.rpc.close(why.to_owned());
                Frame::Closed(why.to_owned())
            }
        };
        let settled = match &frame {
            Frame::Finished { index, .. } => run.settles_at.is_some_and(|at| *index >= at),
            Frame::End { .. } | Frame::Refused(_) => true,
            Frame::Begin { .. }
            | Frame::Rows { .. }
            | Frame::Value { .. }
            | Frame::Unreadable { .. }
            | Frame::Closed(_) => false,
        };
        if settled {
            self.unsettled.store(false, Ordering::Relaxed);
        }
        frame
    }

    // Reads frames until statement `upto` finishes, or the unit ends when `None`, within the
    // drain bound. Past the bound the socket closes, and a write not yet settled may have been
    // saved: the last frame read shows how far this end is, not how far the server got.
    async fn read_past(&mut self, run: &mut Run, upto: Option<u64>) {
        let drained = tokio::time::timeout(self.rules.drain_bound, async {
            let mut extras = Vec::new();
            loop {
                match self.frame(run).await {
                    Frame::Finished { index, error, .. } if upto == Some(index) => {
                        // Outside a transaction a clean end of its own proves the cut write.
                        if error.is_none() && run.settles_at.is_some() {
                            run.cut_open = false;
                        }
                        break;
                    }
                    Frame::Finished {
                        index,
                        error: Some(e),
                        ..
                    } if run.orphaned
                        && (run.index..run.expected).contains(&index)
                        && run.orphan_error.is_none()
                        && !e.undone() =>
                    {
                        run.orphan_error = Some((index, e));
                    }
                    Frame::Finished {
                        index,
                        error: Some(e),
                        ..
                    } if index >= run.expected
                        && run.extra_error.is_none()
                        && !e.undone()
                        && !e.stopped() =>
                    {
                        run.extra_error = Some(e);
                    }
                    Frame::Rows { index, .. } | Frame::Value { index, .. }
                        if index >= run.expected && !extras.contains(&index) =>
                    {
                        extras.push(index);
                    }
                    Frame::End { error } => {
                        run.ended = true;
                        run.end_error = error;
                        break;
                    }
                    Frame::Refused(_) => {
                        run.ended = true;
                        break;
                    }
                    Frame::Closed(why) => {
                        // A caller who has gone, or who was told of a result, not of this loss.
                        if run.orphaned || self.unsettled.load(Ordering::Relaxed) {
                            let e = self.closed(why);
                            if run.orphaned || e.write_unconfirmed() {
                                owe(&self.owed, e);
                            }
                        }
                        run.ended = true;
                        break;
                    }
                    Frame::Begin { .. }
                    | Frame::Rows { .. }
                    | Frame::Value { .. }
                    | Frame::Finished { .. }
                    | Frame::Unreadable { .. } => {}
                }
            }
            extras.len()
        })
        .await;
        match drained {
            Ok(extras) => run.extra += u32::try_from(extras).unwrap_or(u32::MAX),
            Err(_) => {
                self.close_quietly("the statement was stopped at the drain bound");
                // Only a unit with no write left to settle is known to be merely stopped.
                let doubt = self.unsettled.swap(false, Ordering::Relaxed);
                let e = if doubt {
                    let why = "the server did not say within the drain bound how the statements \
                               ended";
                    ExecuteError::answer_lost(why, false)
                } else {
                    ExecuteError::StoppedAtDrainCap
                };
                owe(&self.owed, e);
                run.ended = true;
            }
        }
    }

    // A later statement the caller skipped still runs on the server; only its frames go.
    async fn skip_statement(&mut self, run: &mut Run) {
        let index = run.index;
        self.read_past(run, Some(index)).await;
        run.index += 1;
    }

    // Nobody reads the rest: a read is stopped, since nothing it does is wanted, and a unit that
    // may write runs on under the drain bound, because stopping it would stop the write; its own
    // failure, its stop or the socket's close is still kept for `settle`.
    async fn abandon(&mut self, run: &mut Run) {
        if run.ended {
            return;
        }
        if run.writes == Writes::No {
            self.give_up(run);
        } else {
            run.orphaned = true;
            self.read_past(run, None).await;
        }
    }

    // Stops the stream and throws away its frames, so nothing unread, such as the reply to the
    // fence's `cancel`, can stall behind them.
    fn give_up(&self, run: &mut Run) {
        self.cancel.stop(run.id, Stop::Quiet);
        run.frames.discard();
        run.ended = true;
    }

    // A statement's or the unit's error. "Stopped" after a stop of ours is that stop; with none it
    // is the server's send timeout, which ends a result left unread too long.
    fn end_error(&self, run: &Run, e: &WireError) -> ExecuteError {
        if e.stopped() {
            return match self.cancel.stopped(run.id) {
                Some(stop) => stop.error(),
                None => ExecuteError::ResultExpired,
            };
        }
        Self::later_note(run, self.heard(statement_error(e, self.rules.reading())))
    }

    // An error that ends the server's session for this login closes the socket, which the
    // server leaves open, and is the one the caller hears.
    fn heard(&self, error: ExecuteError) -> ExecuteError {
        if error.closes_session() {
            self.told.store(true, Ordering::Relaxed);
            self.rpc
                .close("the login's session on the server expired".to_owned());
        }
        error
    }

    // The error of a statement the lexer folded into the one before it, which has no result.
    fn unseen(&self, run: &Run, e: &WireError) -> ExecuteError {
        if e.stopped() {
            return self.end_error(run, e);
        }
        let mut error = self.heard(statement_error(e, self.rules.reading()));
        if let ExecuteError::Database { message, .. } = &mut error {
            message
                .push_str("; this failed in a statement Dbento read as part of the one before it");
        }
        error
    }

    // Later statements of a unit run whatever an earlier one did, unless a transaction ends them.
    fn later_note(run: &Run, mut error: ExecuteError) -> ExecuteError {
        let later = run.index + 1 < run.statements && !run.transaction;
        if later && let ExecuteError::Database { message, .. } = &mut error {
            message.push_str(if run.fence.is_some() {
                "; the later statements of this unit ran, then rolled back"
            } else {
                "; the later statements of this unit ran"
            });
        }
        error
    }

    // A statement failed: the rest of the unit drains first, so the note about it holds.
    async fn failed(&mut self, run: &mut Run, out: &mut Out, e: ExecuteError) -> After {
        if !run.ended {
            self.read_past(run, None).await;
        }
        // The caller hears this error for the unit, not the one its `end` repeats.
        run.end_error = None;
        out.fail(e).await;
        After::Stop
    }

    /// Delivers the statement at `run.index` as one result: a sample of its first rows fixes
    /// the columns, then the rest stream through.
    async fn result(&mut self, run: &mut Run, out: &mut Out) -> After {
        let cap = out
            .limits
            .max_rows
            .map_or(SAMPLE_ROWS, |max| SAMPLE_ROWS.min(max as usize + 1));
        let mut rows: VecDeque<Wire> = VecDeque::new();
        let mut single = false;
        let mut sampled = 0u64;
        // `Some` once this statement's end has been read.
        let mut finished: Option<Option<WireError>> = None;
        while finished.is_none()
            && rows.len() < cap
            && out.limits.max_bytes.is_none_or(|max| sampled < max)
        {
            let frame = tokio::select! {
                biased;
                frame = self.frame(run) => frame,
                () = out.closed() => return self.dropped(run).await,
            };
            match frame {
                Frame::Rows {
                    index,
                    values,
                    bytes,
                } if index == run.index => {
                    rows.extend(values);
                    sampled += bytes as u64;
                }
                Frame::Value { index, value } if index == run.index => {
                    single = true;
                    if !matches!(value, Wire::None) {
                        rows.push_back(value);
                    }
                }
                Frame::Finished {
                    index,
                    single: one,
                    error,
                } if index == run.index => {
                    single |= one;
                    finished = Some(error);
                }
                Frame::End { error } => {
                    run.ended = true;
                    finished = Some(error);
                }
                Frame::Refused(e) => {
                    run.ended = true;
                    finished = Some(Some(e));
                }
                Frame::Unreadable { message } => {
                    let e = Self::later_note(run, unreadable(&message));
                    return self.failed(run, out, e).await;
                }
                Frame::Closed(why) => {
                    run.ended = true;
                    let e = self.closed(why);
                    out.fail(e).await;
                    return After::Stop;
                }
                Frame::Begin { .. }
                | Frame::Rows { .. }
                | Frame::Value { .. }
                | Frame::Finished { .. } => {}
            }
        }
        let sample = rows.make_contiguous();
        let (shape, columns) = Shape::of(sample, single, finished.is_some());
        if rows.is_empty()
            && let Some(Some(e)) = &finished
            && !e.undone()
        {
            let e = self.end_error(run, e);
            return self.failed(run, out, e).await;
        }
        out.columns(columns);
        let mut builder = BatchBuilder::new(shape.width());
        let mut delivered = 0u64;
        loop {
            // The limit is read afresh for every row, since `extend` moves it while parked.
            while let Some(row) = rows.front() {
                if let Some(by) = out.limits.cut(delivered, builder.total_bytes()) {
                    match self.cut(run, out, &mut builder, delivered, by).await {
                        Cut::Resume => continue,
                        Cut::Over(after) => return after,
                    }
                }
                let cells = shape.cells(row);
                let refs: Vec<CellRef<'_>> = cells.iter().map(|c| c.as_ref()).collect();
                let closed = builder.push_typed_row(&refs, |i| cells[i].is_number());
                drop(refs);
                drop(cells);
                rows.pop_front();
                delivered += 1;
                if let Some(batch) = closed
                    && !out.send(Event::Batch(batch)).await
                {
                    return self.dropped(run).await;
                }
                if builder.is_full() && !out.send(Event::Batch(builder.finish())).await {
                    return self.dropped(run).await;
                }
            }
            if let Some(end) = finished.take() {
                return self.ended(run, out, builder, delivered, end).await;
            }
            let frame = tokio::select! {
                biased;
                frame = self.frame(run) => frame,
                () = out.closed() => return self.dropped(run).await,
            };
            match frame {
                Frame::Rows { index, values, .. } if index == run.index => rows.extend(values),
                Frame::Value { index, value } if index == run.index => rows.push_back(value),
                Frame::Finished { index, error, .. } if index == run.index => {
                    finished = Some(error);
                }
                Frame::End { error } => {
                    run.ended = true;
                    finished = Some(error);
                }
                Frame::Refused(e) => {
                    run.ended = true;
                    finished = Some(Some(e));
                }
                Frame::Unreadable { message } => {
                    if !builder.is_empty() {
                        let _ = out.send(Event::Batch(builder.finish())).await;
                    }
                    let e = Self::later_note(run, unreadable(&message));
                    return self.failed(run, out, e).await;
                }
                Frame::Closed(why) => {
                    run.ended = true;
                    if !builder.is_empty() {
                        let _ = out.send(Event::Batch(builder.finish())).await;
                    }
                    let e = self.closed(why);
                    out.fail(e).await;
                    return After::Stop;
                }
                Frame::Begin { .. }
                | Frame::Rows { .. }
                | Frame::Value { .. }
                | Frame::Finished { .. } => {}
            }
        }
    }

    // The caller dropped the execute or the stream mid-result.
    async fn dropped(&mut self, run: &mut Run) -> After {
        self.abandon(run).await;
        After::Stop
    }

    async fn ended(
        &mut self,
        run: &mut Run,
        out: &mut Out,
        mut builder: BatchBuilder,
        delivered: u64,
        end: Option<WireError>,
    ) -> After {
        if !builder.is_empty() && !out.send(Event::Batch(builder.finish())).await {
            return self.dropped(run).await;
        }
        let mut rolled_back = run.rolled_back();
        match end {
            Some(e) if e.undone() => rolled_back = true,
            Some(e) => {
                let e = self.end_error(run, &e);
                return self.failed(run, out, e).await;
            }
            None => {}
        }
        // The last result waits for `end`, so its outcome can count what followed it.
        if run.index + 1 >= run.expected {
            if !run.ended {
                self.read_past(run, None).await;
            }
            // Lost before its end, a transaction's results prove no commit.
            if let Some(e) = take_lost(&self.owed) {
                out.fail(e).await;
                return After::Stop;
            }
            if let Some(e) = run.end_error.take() {
                let e = self.end_error(run, &e);
                out.fail(e).await;
                return After::Stop;
            }
            // Closed before `Done`, so a caller that has its result sees nothing of the unit.
            self.close_fence(run.fence.take()).await;
            self.cancel.end();
        }
        run.index += 1;
        let done = Outcome {
            rows: delivered,
            truncated: false,
            rows_affected: None,
            truncated_by: None,
            extra_results: run.extra,
            rolled_back,
            consumed_capacity: None,
        };
        out.send(Event::Done(done)).await;
        After::Next
    }

    // A result reached its limit. Rows of a read can park; anything else reports `Done` at once
    // and then drains, unless `Close` may end the session because the statement only reads.
    async fn cut(
        &mut self,
        run: &mut Run,
        out: &mut Out,
        builder: &mut BatchBuilder,
        delivered: u64,
        by: TruncatedBy,
    ) -> Cut {
        if !builder.is_empty() && !out.send(Event::Batch(builder.finish())).await {
            return Cut::Over(self.dropped(run).await);
        }
        let reads = run.writes == Writes::No;
        match out.limits.on_truncate {
            OnTruncate::Park if reads && by == TruncatedBy::Rows => {
                if !out
                    .send(Event::Parked(run.outcome(delivered, Some(by))))
                    .await
                {
                    return Cut::Over(self.dropped(run).await);
                }
                self.park(run, out).await
            }
            OnTruncate::Close if reads => {
                out.send(Event::Done(run.outcome(delivered, Some(by))))
                    .await;
                self.close_quietly("the session was closed at a cut result");
                run.ended = true;
                Cut::Over(After::Stop)
            }
            OnTruncate::Drain | OnTruncate::Close | OnTruncate::Park => {
                out.send(Event::Done(run.outcome(delivered, Some(by))))
                    .await;
                // One read alone is stopped; its table may be far longer than the drain bound.
                if reads && run.statements == 1 {
                    self.give_up(run);
                } else {
                    let index = run.index;
                    run.cut_open = self.unsettled.load(Ordering::Relaxed);
                    self.read_past(run, Some(index)).await;
                }
                run.index += 1;
                // Also on a lost socket: later answers may have arrived, and `Next` tells the end.
                Cut::Over(After::Next)
            }
        }
    }

    // Holds a parked read until `extend` raises or lifts the row limit, the stream goes, or a
    // stop ends it; a fenced one also expires at its bound, as it holds a transaction open.
    // Biased, so a stop made before a resume wins even if the server has finished.
    async fn park(&mut self, run: &mut Run, out: &mut Out) -> Cut {
        let bound = run.fence.map(|_| self.rules.park_bound);
        let Some(resume) = out.resume.as_mut() else {
            return Cut::Over(self.dropped(run).await);
        };
        let woke = tokio::select! {
            biased;
            () = self.cancel.until_stopped(run.id) => None,
            more = resume.recv() => Some(more),
            () = sleep_or_never(bound) => {
                self.give_up(run);
                out.fail(ExecuteError::ResultExpired).await;
                return Cut::Over(After::Stop);
            }
        };
        match woke {
            Some(Some(more)) => {
                out.limits.max_rows =
                    more.and_then(|more| out.limits.max_rows.map(|max| max.saturating_add(more)));
                Cut::Resume
            }
            Some(None) => Cut::Over(self.dropped(run).await),
            // The stop's error waits in the channel for the caller's `extend` and `next_batch`.
            None => {
                self.read_past(run, None).await;
                run.end_error = None;
                let e = self
                    .cancel
                    .stopped(run.id)
                    .map_or(ExecuteError::Cancelled, Stop::error);
                out.fail(e).await;
                Cut::Over(After::Stop)
            }
        }
    }
}

const SAMPLE: &str = "SELECT * FROM type::table($t) LIMIT 100";

/// Catalog calls. They read with `Reading::default()`, so a refused read is a `Database` error.
impl Served {
    async fn catalog(&mut self, ask: Ask) -> Result<Answer, IntrospectError> {
        if let Some(e) = self.gone() {
            return Err(e.into());
        }
        match ask {
            Ask::Schemas => {
                // A database login may not read `INFO FOR NS`, and sees only its own database.
                if self.place.level == Some(AuthLevel::Database) {
                    let own = SchemaInfo::new(self.place.database.clone());
                    return Ok(Answer::Schemas(vec![own]));
                }
                let reply = self.catalog_query("", INFO_NS, 1, None, None).await?;
                Ok(Answer::Schemas(catalog::schema_names(&reply[0])?))
            }
            Ask::Relations(schema) => {
                let Some(prefix) = self.reach(&schema).await? else {
                    return Ok(Answer::Relations(capped(Vec::new())));
                };
                let reply = self.catalog_query(&prefix, INFO_DB, 1, None, None).await?;
                Ok(Answer::Relations(catalog::relation_list(&reply[0])?))
            }
            Ask::Columns(rel) => Ok(Answer::Columns(self.columns(&rel).await?)),
            Ask::Objects(rel) => {
                let empty = RelationObjects::new(Vec::new(), Vec::new(), Vec::new());
                let Some((_, _, reply)) = self.table_structure(&rel).await? else {
                    return Ok(Answer::Objects(empty));
                };
                Ok(Answer::Objects(catalog::relation_objects(&rel, &reply[1])?))
            }
            Ask::Definition(rel) => {
                let Some(prefix) = self.reach(rel.schema()).await? else {
                    return Ok(Answer::Definition(None));
                };
                let reply = self
                    .catalog_query(&prefix, INFO_DB_TEXT, 1, None, None)
                    .await?;
                Ok(Answer::Definition(catalog::table_text(
                    &reply[0],
                    rel.name(),
                )?))
            }
            Ask::Place => Ok(Answer::Place(
                self.place.namespace.clone(),
                self.place.database.clone(),
            )),
        }
    }

    // Declared columns, plus sampled ones for a table that is not schemafull or is a view. The
    // sample runs in a fence it always cancels, so browsing never writes, writable session or not.
    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        let Some((prefix, info, reply)) = self.table_structure(rel).await? else {
            return Ok(Vec::new());
        };
        let declared = catalog::declared_columns(&reply[1], rel.name())?;
        if info.schemafull && !info.view {
            return Ok(declared);
        }
        let fence = self.open_fence().await?;
        let vars = Param::Object(vec![("t", Param::Text(rel.name()))]);
        let sampled = self
            .catalog_query(&prefix, SAMPLE, 1, Some(vars), Some(fence))
            .await;
        self.close_fence(Some(fence)).await;
        match &sampled?[0] {
            Wire::Array(rows) => Ok(catalog::with_inferred(declared, rows)),
            Wire::None
            | Wire::Null
            | Wire::Undefined
            | Wire::Bool(_)
            | Wire::Int(_)
            | Wire::Float(_)
            | Wire::Decimal(_)
            | Wire::Text(_)
            | Wire::Bytes(_)
            | Wire::Datetime { .. }
            | Wire::Duration { .. }
            | Wire::Uuid(_)
            | Wire::Table(_)
            | Wire::Record { .. }
            | Wire::Range(_)
            | Wire::Geometry { .. }
            | Wire::Set(_)
            | Wire::File { .. }
            | Wire::Object(_)
            | Wire::Unknown { .. } => Err(IntrospectError::Unexpected {
                message: "the sample of a table is not a list of rows".to_owned(),
            }),
        }
    }

    // The prefix that reached `rel`'s database, its `tables` entry, and the replies to
    // `INFO FOR DB STRUCTURE` and `INFO FOR TABLE`; None when the database or table is not there.
    async fn table_structure(
        &self,
        rel: &RelationRef,
    ) -> Result<Option<(String, TableInfo, Vec<Wire>)>, IntrospectError> {
        let Some(prefix) = self.reach(rel.schema()).await? else {
            return Ok(None);
        };
        let vars = Param::Object(vec![("t", Param::Text(rel.name()))]);
        let text = format!("{INFO_DB}; {INFO_TABLE}");
        let reply = self
            .catalog_query(&prefix, &text, 2, Some(vars), None)
            .await?;
        let info = catalog::table_info(&reply[0], rel.name())?;
        Ok(info.map(|info| (prefix, info, reply)))
    }

    // The text that puts a call in database `schema`: none for the session's own, a text `USE
    // DB` for another the pre-check found, since that `USE` would create a missing one. None
    // when it is out of reach: missing, or any other database under a database login.
    async fn reach(&self, schema: &str) -> Result<Option<String>, IntrospectError> {
        if schema == self.place.database {
            return Ok(Some(String::new()));
        }
        if self.place.level == Some(AuthLevel::Database) {
            return Ok(None);
        }
        let target = UseTarget {
            namespace: None,
            database: Some(schema.to_owned()),
        };
        match pre_check(&self.rpc, &self.place, &target).await {
            Ok(()) => Ok(Some(format!("USE DB {};", quote_ident(schema)))),
            Err(Missing::Target(_)) => Ok(None),
            Err(Missing::Server(e)) => {
                Err(self.heard(statement_error(&e, Reading::default())).into())
            }
            Err(Missing::Closed(why)) => Err(self.closed(why).into()),
        }
    }

    // Sends `prefix` then `text` as one `query` call and returns the results of the `count`
    // statements of `text`; the prefix's statement must succeed too.
    async fn catalog_query(
        &self,
        prefix: &str,
        text: &str,
        count: usize,
        vars: Option<Param<'_>>,
        txn: Option<[u8; 16]>,
    ) -> Result<Vec<Wire>, IntrospectError> {
        let sql = format!("{prefix}{text}");
        let mut params = vec![Param::Text(&sql)];
        params.extend(vars);
        let reply = match self.rpc.call("query", &params, txn).await {
            Ok(reply) => reply,
            Err(RpcError::Server(e)) => {
                return Err(self.heard(call_error(&e, &sql, Reading::default())).into());
            }
            Err(RpcError::Unreadable(why)) => return Err(unreadable(&why).into()),
            Err(RpcError::Closed(why)) => return Err(self.closed(why).into()),
        };
        let skip = usize::from(!prefix.is_empty());
        let mut results = Vec::with_capacity(count);
        for at in 0..skip + count {
            match catalog::statement(&reply, at)? {
                Statement::Ok(result) if at >= skip => results.push(result.clone()),
                Statement::Ok(_) => {}
                Statement::Err(e) => {
                    return Err(self.heard(statement_error(&e, Reading::default())).into());
                }
            }
        }
        Ok(results)
    }
}

/// What a cut left the result doing.
enum Cut {
    /// The limit moved, so the same row is tested again.
    Resume,
    Over(After),
}

// The statement was sent, but a value in its reply cannot be read, so nothing proves what it saved.
fn unreadable(message: &str) -> ExecuteError {
    ExecuteError::Database {
        code: "reply".to_owned(),
        sqlstate: None,
        class: None,
        state: None,
        message: format!("Dbento cannot read this reply: {message}"),
        detail: None,
        hint: Some(STRING_CAST.to_owned()),
        position: None,
        unconfirmed: false,
        saved_nothing: false,
    }
}

async fn sleep_or_never(bound: Option<Duration>) {
    match bound {
        Some(bound) => tokio::time::sleep(bound).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod lost;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_later_result_continues_its_unit_and_it_keeps_the_units_writes() {
        let unit = "RETURN 1; DELETE t";
        let first = first_result(unit, &surreal_classification(unit));
        assert!(!first.continues);
        assert!(!first.prepared.classification.unguarded.is_empty());
        let later = later_result(unit, first.prepared.classification.writes);
        assert!(later.continues);
        assert_eq!(later.prepared.sql, unit);
        assert_eq!(later.prepared.classification.writes, Writes::Yes);
        // The class is handed on, never read from the text again.
        let handed_on = later_result("SELECT 1", Writes::Unknown);
        assert_eq!(handed_on.prepared.classification.writes, Writes::Unknown);
        assert!(later.prepared.classification.unguarded.is_empty());
    }

    fn out(writes: Writes, owed: &Debts) -> (Out, ColumnsWait, mpsc::Receiver<Event>) {
        let (reply, wait) = oneshot::channel();
        let (events, rx) = mpsc::channel(1);
        let out = Out {
            reply: Some(reply),
            events,
            limits: Limits::default(),
            uncounted: Arc::default(),
            resume: None,
            writes,
            owed: Arc::clone(owed),
        };
        (out, wait, rx)
    }

    #[test]
    fn a_close_tells_of_a_lost_write_before_a_statements_own_error() {
        let owed = Debts::default();
        owe(&owed, ExecuteError::Timeout);
        owe(&owed, ExecuteError::answer_lost("lost", false));
        let last = take_last(&owed);
        assert!(
            matches!(last, Some(ExecuteError::AnswerLost { .. })),
            "{last:?}"
        );
        let owed = Debts::default();
        owe(&owed, ExecuteError::Timeout);
        owe(&owed, ExecuteError::StoppedAtDrainCap);
        assert!(matches!(take_last(&owed), Some(ExecuteError::Timeout)));
    }

    #[tokio::test]
    async fn a_writes_failure_to_a_dead_reply_is_owed() {
        let owed = Debts::default();
        let (mut out, wait, _rx) = out(Writes::Unknown, &owed);
        drop(wait);
        out.fail(ExecuteError::Cancelled).await;
        assert!(matches!(take_owed(&owed), Some(ExecuteError::Cancelled)));
    }

    #[tokio::test]
    async fn a_writes_failure_to_a_dead_stream_is_owed() {
        let owed = Debts::default();
        let (mut out, _wait, rx) = out(Writes::Yes, &owed);
        out.columns(Vec::new());
        drop(rx);
        out.fail(ExecuteError::Timeout).await;
        assert!(matches!(take_owed(&owed), Some(ExecuteError::Timeout)));
    }

    #[tokio::test]
    async fn a_reads_failure_nobody_hears_is_not_owed() {
        let owed = Debts::default();
        let (mut out, wait, _rx) = out(Writes::No, &owed);
        drop(wait);
        out.fail(ExecuteError::Cancelled).await;
        assert!(take_owed(&owed).is_none());
    }

    #[tokio::test]
    async fn a_failure_the_caller_hears_is_not_owed() {
        let owed = Debts::default();
        let (mut out, wait, _rx) = out(Writes::Yes, &owed);
        out.fail(ExecuteError::Cancelled).await;
        assert!(matches!(
            wait.await,
            Ok(Err(Failure {
                error: ExecuteError::Cancelled,
                owe: true
            }))
        ));
        assert!(take_owed(&owed).is_none());
    }

    #[test]
    fn the_dropped_reads_of_the_integration_tests_classify_as_reads() {
        for text in [
            "{ SLEEP 3s; THROW 'nobody reads this'; }",
            "{ SLEEP 3s; SELECT * FROM t; }",
        ] {
            assert_eq!(surreal_classification(text).writes, Writes::No, "{text}");
        }
    }
}
