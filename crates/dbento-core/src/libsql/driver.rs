//! The libsql session: one `Shared` holds the client, the token's scope and the server-side
//! state, which keeps a baton only while the server has a transaction open.

use std::collections::VecDeque;
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::catalog;
use super::client::{Client, Head, HeadError, HttpError, StreamResult, unsent};
use super::cursor::{Cursor, Cut, Entry};
use super::probe::{Scope, probe};
use super::value::{Cell, HValue, ValueError, cell};
use crate::classify::{counts_rows, leading_keyword, sqlite_classification, sqlite_syntax_error};
use crate::export::pragma_admitted;
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, DRAIN_CAP, Driver, ExecuteError, ExtendError,
    Limits, OnTruncate, Outcome, Prepared, ReadOnlyEnforcement, StreamItem, TruncatedBy, Writes,
};
use crate::sqlite::{lead, past_filler};
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ResultBatch};
use crate::{Engine, statement_ranges};

/// The code of a statement sqld refused because it could not parse it, before running anything.
const LIBSQL_UNPARSED: &str = "SQL_PARSE_ERROR";

pub(crate) const EXPIRED: &str =
    "the server ended the session after 10 s idle and rolled back the open transaction";
/// Why a session whose transaction state cannot be known has ended.
pub(crate) const STATE_UNREAD: &str =
    "the transaction state could not be read; any open transaction is rolled back";
/// What the error of a write outside a transaction adds when its outcome is unknown.
const MAY_HAVE_COMMITTED: &str = "the statement may write, and it may or may not have committed, \
     so check before running it again";
pub(crate) const BROKE: &str =
    "the connection to the server failed inside an open transaction, which is rolled back";
pub(crate) const DROPPED: &str = "a statement that may write, or ran inside a transaction, was \
     stopped before its end, so the session ended; an open transaction is rolled back";
/// Reads after "the session is closed: " and before what to check, so it says neither itself.
pub(crate) const UNCONFIRMED: &str = "a statement that may write ended without the server \
     confirming its outcome, so whether it, or the transaction it was ending, committed is unknown";
/// Why a session ended whose transaction the server no longer has: going on would save the next
/// write on its own, outside the transaction the caller believes in.
pub(crate) const TAKEN_BACK: &str = "the server ended the open transaction and rolled it back, \
     so the session ended; a later statement would have been saved outside it";
pub(crate) const UNANSWERED: &str = "a statement inside a transaction was stopped before the \
     server answered, so the session ended; the transaction is rolled back when the server \
     expires it, within 10 s";
pub(crate) const INTERRUPTED: &str = "a call was stopped or dropped while the server held \
     an open transaction, so the session ended; the transaction is rolled back";

/// The code sqld's describe gives a statement SQLite cannot parse.
const SYNTAX_CODE: &str = "SQL_INPUT_ERROR";

/// How long a best-effort `close` of a held stream may take.
const CLOSE_BOUND: Duration = Duration::from_secs(2);
/// How long the body may stay open after its terminal entry; past it the connection is dropped.
const TAIL_BOUND: Duration = Duration::from_secs(2);
/// How long a statement stopped after its request went out waits for the server's answer.
const STOP_GRACE: Duration = Duration::from_secs(1);
/// What the check after a statement gets once its bound is over or a cancel cut it short: the
/// answer says whether the session can go on, so it is worth a moment more.
const CHECK_FLOOR: Duration = Duration::from_secs(1);

/// How long the end of a statement may take to settle, past its terminal entry.
#[derive(Debug, Clone, Copy)]
struct Bound {
    /// Shared by the body's end and the check, which may overrun it by up to `CHECK_FLOOR`.
    left: Duration,
    /// Whether a cancel cuts it to `CHECK_FLOOR`. Only a statement's own live call listens: a
    /// later call that settles it would spend a cancel meant for the next statement.
    cancels: bool,
}

/// The drop exception: a statement that described as a read and started with no baton held.
pub(crate) fn abandons_at_once(writes: Writes, baton_held: bool) -> bool {
    matches!(writes, Writes::No) && !baton_held
}

/// Whether `sql` leads with COMMIT, END or RELEASE, which may commit the open transaction,
/// past any whitespace, comments and empty `;` pieces the splitter left at its head.
/// Text with no keyword to read, such as a statement behind a byte order mark, counts as one.
/// A false positive only costs the more cautious answer at the drain cap.
pub(crate) fn ends_transaction(sql: &str) -> bool {
    let keyword = leading_keyword(Engine::Libsql, past_filler(sql));
    ["", "COMMIT", "END", "RELEASE"]
        .iter()
        .any(|k| keyword.eq_ignore_ascii_case(k))
}

/// What a finished statement leaves open, used to judge the answer of the check after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leaves {
    /// No transaction, so nothing is lost with an unreadable answer.
    Nothing,
    /// The transaction, so an answer that none is open means the server took it back.
    Open,
    /// Either; an unreadable answer ends the session with this.
    Unsure(End),
}

/// What `sql` leaves open once the server reported its end: `held` says it was sent inside a
/// transaction, `failed` that it ended in its own error. The keyword only decides what an answer
/// that cannot be read means; one that can be read stands over it.
pub(crate) fn leaves(sql: &str, held: bool, failed: bool) -> Leaves {
    let before = if held { Leaves::Open } else { Leaves::Nothing };
    if failed {
        return before;
    }
    let keyword = leading_keyword(Engine::Libsql, past_filler(sql)).to_ascii_uppercase();
    match keyword.as_str() {
        "COMMIT" | "END" => Leaves::Nothing,
        "BEGIN" | "SAVEPOINT" => Leaves::Open,
        // The outermost RELEASE commits; an inner one leaves the transaction open.
        "RELEASE" if held => Leaves::Unsure(End::Unconfirmed(None)),
        // It may be a ROLLBACK TO, which leaves the transaction open.
        "ROLLBACK" if held => Leaves::Unsure(End::Ended(STATE_UNREAD)),
        // SQLite runs text this scan finds no keyword in, such as one behind a byte order mark.
        // It may be a COMMIT, so it is never promised a rollback.
        "" => Leaves::Unsure(End::Unconfirmed(None)),
        _ => before,
    }
}

/// What is known of a statement before it is sent, for judging its end however it comes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fate {
    /// It is sent on a held baton, so inside a transaction.
    held: bool,
    /// `held` and it does not end the transaction: see `capped`.
    rolls_back_at_cap: bool,
    /// What it leaves open if it succeeds.
    done: Leaves,
}

impl Fate {
    fn of(sql: &str, held: bool) -> Fate {
        Fate {
            held,
            rolls_back_at_cap: held && !ends_transaction(sql),
            done: leaves(sql, held, false),
        }
    }

    /// What it leaves open, now that the server reported its end.
    fn leaves(self, failed: bool) -> Leaves {
        if failed {
            leaves("", self.held, true)
        } else {
            self.done
        }
    }
}

/// Why the session ended when a statement was cut before its terminal entry: `DROPPED` promises
/// the rollback only `rolls_back_at_cap` makes sure of, anything else may have committed.
fn cut_end(rolls_back_at_cap: bool) -> End {
    if rolls_back_at_cap {
        End::Ended(DROPPED)
    } else {
        End::Unconfirmed(None)
    }
}

/// What a drain stopped at its cap says. Only a statement inside a transaction it does not end
/// is surely rolled back; any other may have committed, so the session closes, its fate unknown.
fn capped(rolls_back_at_cap: bool) -> ExecuteError {
    if rolls_back_at_cap {
        ExecuteError::StoppedAtDrainCap
    } else {
        ExecuteError::SessionClosed
    }
}

/// `lead`, also past the words of an EXPLAIN or EXPLAIN QUERY PLAN and what stands between them.
fn past_explain(sql: &str) -> &str {
    let mut rest = lead(sql);
    loop {
        // `rest` opens with its keyword, so the keyword's length is where the next word starts.
        let word = leading_keyword(Engine::Libsql, rest);
        if !["EXPLAIN", "QUERY", "PLAN"]
            .iter()
            .any(|w| word.eq_ignore_ascii_case(w))
        {
            return rest;
        }
        rest = lead(&rest[word.len()..]);
    }
}

/// The class of a statement the server is never asked about, or `None` for one to describe.
/// SQLite applies some pragmas while it compiles them, even behind EXPLAIN, so no session
/// describes a PRAGMA; a read-only session refuses ATTACH and DETACH whatever a describe says.
fn undescribed(read_only: bool, sql: &str) -> Option<Writes> {
    if names_pragma(sql) {
        return Some(if pragma_admitted(lead(sql)) {
            Writes::No
        } else {
            Writes::Unknown
        });
    }
    (read_only && attaches(leading_keyword(Engine::Libsql, lead(sql)))).then_some(Writes::No)
}

/// Whether `sql` is a PRAGMA, or an EXPLAIN of one.
fn names_pragma(sql: &str) -> bool {
    leading_keyword(Engine::Libsql, past_explain(sql)).eq_ignore_ascii_case("PRAGMA")
}

fn attaches(keyword: &str) -> bool {
    keyword.eq_ignore_ascii_case("ATTACH") || keyword.eq_ignore_ascii_case("DETACH")
}

/// In a read-only session, before anything is sent: a leading ATTACH, DETACH or PRAGMA is a
/// `ReadOnlyViolation`, past any filler and byte order marks before it.
/// PRAGMA's message points at the `pragma_<name>()` table function, named from the identifier
/// after PRAGMA (and an optional `schema.`) when one follows.
pub(crate) fn keyword_refusal(sql: &str) -> Option<ExecuteError> {
    let sql = lead(sql);
    let keyword = leading_keyword(Engine::Libsql, sql);
    let message = if attaches(keyword) {
        format!(
            "{} changes the attached databases, which a read-only session refuses",
            keyword.to_ascii_uppercase()
        )
    } else if keyword.eq_ignore_ascii_case("PRAGMA") {
        // The keyword is a slice of `sql`, so the identifier is a plain scan of what follows it.
        let after = keyword.as_ptr().addr() - sql.as_ptr().addr() + keyword.len();
        let name = pragma_name(sql.get(after..).unwrap_or_default());
        let call = name.map_or_else(
            || "pragma_<name>(…)".to_owned(),
            |n| format!("pragma_{n}()"),
        );
        format!(
            "PRAGMA may write, so a read-only session refuses it; read it with SELECT * FROM {call}"
        )
    } else {
        return None;
    };
    Some(ExecuteError::read_only(message).saving_nothing())
}

/// What `execute` refuses before anything is sent: in a read-only session a leading PRAGMA, ATTACH
/// or DETACH whatever its class, and any statement not known to only read. The keyword is read
/// from the text again, so a class `prepare_next` gave without the server's word lets nothing by.
fn gate(read_only: bool, sql: &str, writes: Writes) -> Option<ExecuteError> {
    if !read_only {
        return None;
    }
    let why = match writes {
        Writes::Yes => "the server describes this statement as a write",
        Writes::Unknown => "the server did not say whether this statement writes",
        Writes::No => return keyword_refusal(sql),
    };
    keyword_refusal(sql).or_else(|| Some(ExecuteError::read_only(why).saving_nothing()))
}

/// The lowercased pragma name opening `rest`, past an optional `schema.` qualifier.
fn pragma_name(rest: &str) -> Option<String> {
    let ident = |s: &str| -> usize {
        s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len())
    };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let first = ident(rest);
    let name = match rest[first..].strip_prefix('.') {
        Some(qualified) => &qualified[..ident(qualified)],
        None => &rest[..first],
    };
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

/// How a session ended: later calls answer `SessionClosed`, `SessionEnded { reason }`, or
/// `AnswerLost` for a fate that is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Closed,
    Ended(&'static str),
    /// The server answered a request on a held baton with this HTTP status and no baton.
    Refused(u16),
    /// Whether a statement that may write, or may commit the open transaction, did so is unknown;
    /// it holds the HTTP status that came instead of the server's own answer, if one did.
    Unconfirmed(Option<u16>),
}

impl End {
    pub(crate) fn error(self) -> ExecuteError {
        match self {
            End::Closed => ExecuteError::SessionClosed,
            End::Ended(reason) => ExecuteError::SessionEnded {
                reason: reason.to_owned(),
            },
            End::Refused(status) => ExecuteError::SessionEnded {
                reason: format!(
                    "the server refused the request inside an open transaction (HTTP {status}); \
                     the transaction was rolled back"
                ),
            },
            End::Unconfirmed(status) => {
                let status = status.map_or_else(String::new, |s| format!(" (HTTP {s})"));
                ExecuteError::answer_lost(format!("{UNCONFIRMED}{status}"), false)
            }
        }
    }
}

/// The session's server-side state. A baton is held only while the server has a transaction open.
pub(crate) enum State {
    /// No statement running; `baton` is `Some` only inside a server transaction.
    Idle {
        baton: Option<String>,
    },
    /// A call or a `LibsqlStream` owns the baton it was sent on.
    Streaming,
    /// A stream dropped (or dropped while parked) before its terminal entry, not `abandon`:
    /// its cursor waits here for the next call to drain it.
    Owed {
        cursor: Box<Cursor>,
        fate: Fate,
    },
    /// A call that may write was dropped after its request went out and before its response
    /// head: the head waits here for the next call or `settle`.
    Sent(Sent),
    Ended(End),
}

/// A cursor request whose call was dropped before its response head.
pub(crate) struct Sent {
    head: Head,
    /// The baton it was sent on, put back only if the request never left.
    baton: Option<String>,
    writes: Writes,
    fate: Fate,
}

/// What a call found when it took the session: the idle baton, or a cursor or sent head it must
/// settle first.
pub(crate) enum Took {
    Baton(Option<String>),
    Owed { cursor: Box<Cursor>, fate: Fate },
    Sent(Sent),
}

/// How draining a cursor to its end went.
enum Drained {
    /// It reached its terminal entry and was checked, with this answer; the statement's own error
    /// is in the caller's slot.
    Ended(Result<(), ExecuteError>),
    /// The body broke before its terminal entry; the session ended.
    Cut,
    /// It ran past the drain bound and was stopped; the session is closed.
    Capped,
}

/// What settling a dropped call found.
struct Settled {
    /// The statement ended in its own error, kept in `Shared::unreported`.
    failed: bool,
    /// Whether the session goes on, and if not why it ended.
    session: Result<(), ExecuteError>,
}

impl Settled {
    /// The settled statement left no error of its own.
    fn session(session: Result<(), ExecuteError>) -> Settled {
        Settled {
            failed: false,
            session,
        }
    }
}

pub(crate) struct Shared {
    pub(crate) client: Client,
    pub(crate) scope: Scope,
    /// Requested (config or caller) or forced by a ReadOnly token scope.
    pub(crate) read_only: bool,
    /// The statement timeout: a budget of server waits per statement, its describe included, and
    /// per explain. A statement that may write, or runs inside a transaction, may overrun it by up
    /// to the stop grace. The check after a statement's end may overrun either by up to
    /// `CHECK_FLOOR`.
    pub(crate) timeout: Option<Duration>,
    /// How long a cut-short or owed statement may take to drain, its check included; the check
    /// may overrun it by up to `CHECK_FLOOR`.
    pub(crate) drain: Duration,
    pub(crate) cancel: Arc<LibsqlCancel>,
    /// A cut under `OnTruncate::Close` left a write's fate unknown; `settle` or `close` tells it
    /// before any older failure, also after a next statement already has.
    pub(crate) cut_write: AtomicBool,
    /// A `std::sync::Mutex`, never held across an `.await`: take, work, put back.
    pub(crate) state: Mutex<State>,
    /// Mirrors `State::Ended` for `closed()`; written only by `end`.
    pub(crate) ended: watch::Sender<Option<End>>,
    /// What dropped calls and results left untold: the session's end in front, then statements' own
    /// failures, oldest first. Each `settle` tells one, and `close` the end with the oldest failure.
    pub(crate) unreported: Mutex<VecDeque<ExecuteError>>,
    /// Set by `close`; see `LibsqlDriver::later_lost`.
    pub(crate) later_lost: Arc<AtomicBool>,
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
                // An owed cursor or a sent head is dropped with the state, closing its socket.
                State::Idle { .. } | State::Streaming | State::Owed { .. } | State::Sent(_) => {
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

    /// Takes the idle baton or the owed cursor, leaving `Streaming`; an ended session gives its
    /// `End::error`.
    pub(crate) fn take_idle(&self) -> Result<Took, ExecuteError> {
        let mut state = self.state();
        match std::mem::replace(&mut *state, State::Streaming) {
            State::Idle { baton } => Ok(Took::Baton(baton)),
            State::Owed { cursor, fate } => Ok(Took::Owed { cursor, fate }),
            State::Sent(sent) => Ok(Took::Sent(sent)),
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
            State::Idle { .. } | State::Streaming | State::Owed { .. } | State::Sent(_) => {
                *state = State::Idle { baton };
            }
            State::Ended(_) => {}
        }
    }

    /// Leaves `Streaming` for `Owed`; once ended the cursor is dropped, closing its socket.
    fn owe(&self, cursor: Box<Cursor>, fate: Fate) {
        let mut state = self.state();
        match *state {
            State::Streaming => *state = State::Owed { cursor, fate },
            State::Idle { .. } | State::Owed { .. } | State::Sent(_) | State::Ended(_) => {}
        }
    }

    /// Leaves `Streaming` for `Sent`; once ended the head is dropped, closing its socket.
    fn park_sent(&self, sent: Sent) {
        let mut state = self.state();
        match *state {
            State::Streaming => *state = State::Sent(sent),
            State::Idle { .. } | State::Owed { .. } | State::Sent(_) | State::Ended(_) => {}
        }
    }

    /// Takes an owed cursor or a sent head, leaving `Streaming`; any other state stays as it is.
    fn take_owed(&self) -> Option<Took> {
        let mut state = self.state();
        match std::mem::replace(&mut *state, State::Streaming) {
            State::Owed { cursor, fate } => Some(Took::Owed { cursor, fate }),
            State::Sent(sent) => Some(Took::Sent(sent)),
            other @ (State::Idle { .. } | State::Streaming | State::Ended(_)) => {
                *state = other;
                None
            }
        }
    }

    fn unreported(&self) -> MutexGuard<'_, VecDeque<ExecuteError>> {
        self.unreported.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps what a dropped call or result did not tell for `settle` or `close`. A session's end
    /// goes in front, since no failure before it may hide a write whose fate is unknown.
    fn keep_unreported(&self, e: ExecuteError) {
        let mut unreported = self.unreported();
        if e.closes_session() {
            unreported.push_front(e);
        } else {
            unreported.push_back(e);
        }
    }

    /// Keeps `e`, the end a dropped result had yet to tell. A stop or a cut says nothing of the
    /// session, and `settle` would pass it for one that goes on, so the session's own end goes in
    /// its place.
    fn keep_untold(&self, e: ExecuteError) {
        let own = matches!(
            e,
            ExecuteError::Database { .. } | ExecuteError::StoppedAtDrainCap
        );
        let end = (!own).then(|| *self.ended.borrow()).flatten();
        self.keep_unreported(end.map_or(e, End::error));
    }

    /// Ends the session for good, giving the error later calls see too.
    fn end_with(&self, end: End) -> ExecuteError {
        self.end(end);
        end.error()
    }

    /// A request that failed at the HTTP level outside a transaction: it is the statement's
    /// error and the session goes on. Inside one the session ends with `lost` instead.
    fn failed_request(&self, e: HttpError, writes: Writes) -> ExecuteError {
        self.put_idle(None);
        if let HttpError::Status { status, error, .. } = &e
            && refuses_unparsed(*status, error.as_deref())
        {
            let message = error.clone().unwrap_or_default();
            return ExecuteError::database(LIBSQL_UNPARSED, message).saving_nothing();
        }
        // Past the dial the request may have reached the server, so only a known refusal of it
        // proves that nothing ran, whatever the statement was read as.
        let never_ran = match &e {
            HttpError::Status { status, error, .. } => {
                refuses_unrun(*status) || refuses_unopened(*status, error.as_deref())
            }
            HttpError::Io { refused, .. } => *refused,
            HttpError::Protocol(_) => false,
            HttpError::Tls(_) => true,
        };
        let error = match e {
            HttpError::Status {
                status,
                excerpt,
                error,
                ..
            } => ExecuteError::database(format!("HTTP {status}"), error.unwrap_or(excerpt)),
            HttpError::Io { message, .. }
            | HttpError::Tls(message)
            | HttpError::Protocol(message) => ExecuteError::database("", message),
        };
        if never_ran {
            error.saving_nothing()
        } else if matches!(writes, Writes::No) {
            error
        } else {
            error.doubting(MAY_HAVE_COMMITTED)
        }
    }

    /// Asks a finished statement's stream whether a transaction is open, and settles the session
    /// by the answer and `leaves`. No answer within `bound` and the floor after it counts as unread.
    /// For `Unsure` it also runs a statement, which fails if the server took the transaction back.
    async fn check(
        self: &Arc<Self>,
        baton: Option<String>,
        leaves: Leaves,
        bound: Bound,
    ) -> Result<(), ExecuteError> {
        let Some(baton) = baton else {
            return self.judge(None, None, leaves);
        };
        let mut requests = vec![json!({"type": "get_autocommit"})];
        let probed = matches!(leaves, Leaves::Unsure(_));
        if probed {
            // Last, so that it also meets a transaction taken back right after the state was read.
            requests.push(catalog::execute("SELECT 1", &[]));
        }
        // The baton is spent once sent, so past the bound the same request is waited for, never
        // sent again.
        let answer = {
            let mut call = std::pin::pin!(self.client.pipeline(Some(&baton), &requests));
            match self.within(bound, call.as_mut()).await {
                Some(answer) => Some(answer),
                None => tokio::time::timeout(CHECK_FLOOR, call).await.ok(),
            }
        };
        match answer {
            Some(Ok(p)) => {
                let goes_on = !probed || matches!(p.results.get(1), Some(StreamResult::Ok(_)));
                let open = open_in(p.results.first()).filter(|_| goes_on);
                self.judge(open, p.baton, leaves)
            }
            Some(Err(_)) | None => self.judge(None, Some(baton), leaves),
        }
    }

    /// `f` within `bound`; `None` once it is over, or cut short by a cancel, which is then spent.
    async fn within<F: Future>(&self, bound: Bound, f: F) -> Option<F::Output> {
        let timed = tokio::time::timeout(bound.left, f);
        if bound.cancels {
            self.cancel.guard(timed).await.ok()?.ok()
        } else {
            timed.await.ok()
        }
    }

    /// Settles the session by whether a transaction is `open`, `None` when that could not be read,
    /// and `next`, the stream's newest baton. The session ends when the transaction the statement
    /// should have left is gone, or may be. A stream not kept is closed in the background.
    fn judge(
        self: &Arc<Self>,
        open: Option<bool>,
        next: Option<String>,
        leaves: Leaves,
    ) -> Result<(), ExecuteError> {
        let next = match next {
            Some(next) if open == Some(true) => {
                self.put_idle(Some(next));
                return Ok(());
            }
            next => next,
        };
        let end = match (open, leaves) {
            // Open with no baton: the stream is closed, and its transaction gone with it.
            (Some(true), _) | (None, Leaves::Open) => Some(End::Ended(STATE_UNREAD)),
            (Some(false), Leaves::Open) => Some(End::Ended(TAKEN_BACK)),
            (None, Leaves::Unsure(end)) => Some(end),
            (Some(false), Leaves::Nothing | Leaves::Unsure(_)) | (None, Leaves::Nothing) => None,
        };
        let settled = match end {
            Some(end) => Err(self.end_with(end)),
            None => {
                self.put_idle(None);
                Ok(())
            }
        };
        if let Some(next) = next {
            self.close_later(next);
        }
        settled
    }

    /// After a terminal entry: reads the body's end, then runs the check, both within `bound`.
    /// The outcome is known by now, so neither the bound nor a cancel undoes it. `failed` is the
    /// owner's slot, filled as `Concluding` says.
    async fn conclude(
        self: &Arc<Self>,
        mut cursor: Cursor,
        failed: &mut Option<ExecuteError>,
        leaves: Leaves,
        bound: Bound,
    ) -> Result<(), ExecuteError> {
        let concluding = Concluding {
            shared: self,
            baton: cursor.baton().map(str::to_owned),
            failed,
            leaves,
            armed: true,
        };
        let started = Instant::now();
        let tail = tokio::time::timeout(TAIL_BOUND, cursor.next());
        // `None` leaves the check its floor alone, whether the time or a cancel used up the bound.
        let left = match self.within(bound, tail).await {
            Some(_) => bound.left.saturating_sub(started.elapsed()),
            None => Duration::ZERO,
        };
        let baton = cursor.baton().map(str::to_owned);
        drop(cursor);
        let checked = self.check(baton, leaves, Bound { left, ..bound }).await;
        concluding.disarm();
        checked
    }

    /// Reads `slot`'s cursor to its terminal entry within `bound`, discarding rows, then checks it
    /// in what is left. A body that breaks first or outlasts the bound ends the session. The cursor
    /// stays in its owner's `slot` up to the terminal entry, so a dropped call can be repeated.
    async fn drain(
        self: &Arc<Self>,
        slot: &mut Option<Cursor>,
        failed: &mut Option<ExecuteError>,
        fate: Fate,
        bound: Duration,
    ) -> Drained {
        let started = Instant::now();
        let read = tokio::time::timeout(bound, read_to_end(slot)).await;
        // Nothing awaits between here and the end of the session or the guard of `conclude`.
        let Some(cursor) = slot.take() else {
            return Drained::Cut;
        };
        match read {
            Ok(Some(own)) => {
                *failed = own;
                let leaves = fate.leaves(failed.is_some());
                let bound = Bound {
                    left: bound.saturating_sub(started.elapsed()),
                    cancels: false,
                };
                Drained::Ended(self.conclude(cursor, failed, leaves, bound).await)
            }
            Ok(None) => {
                self.stop_cursor(cursor, cut_end(fate.rolls_back_at_cap));
                Drained::Cut
            }
            Err(_) => {
                self.stop_cursor(cursor, End::Closed);
                Drained::Capped
            }
        }
    }

    /// Drains an owed cursor. Its statement's own failure is kept unreported for `settle` or
    /// `close`, and only what the drain did to the session is in `session`.
    async fn settle_owed(self: &Arc<Self>, cursor: Cursor, fate: Fate, bound: Duration) -> Settled {
        let mut owed = Draining {
            shared: self,
            cursor: Some(cursor),
            failed: None,
            fate,
        };
        let drained = self
            .drain(&mut owed.cursor, &mut owed.failed, fate, bound)
            .await;
        let session = match drained {
            Drained::Ended(checked) => checked,
            Drained::Cut => Err(cut_end(fate.rolls_back_at_cap).error()),
            Drained::Capped => Err(capped(fate.rolls_back_at_cap)),
        };
        // `owed` keeps the failure as it goes, here as in a dropped call.
        Settled {
            failed: owed.failed.is_some(),
            session,
        }
    }

    /// Settles whatever a dropped call left: an owed cursor, or a sent head.
    async fn settle_took(self: &Arc<Self>, took: Took) -> Settled {
        match took {
            Took::Baton(baton) => {
                self.put_idle(baton);
                Settled::session(Ok(()))
            }
            Took::Owed { cursor, fate } => self.settle_owed(*cursor, fate, self.drain).await,
            Took::Sent(sent) => self.settle_sent(sent).await,
        }
    }

    /// Waits for a sent request's head, then drains its cursor, both within one drain bound.
    /// The answer goes the way a live call's would. Past the bound before the head the socket is
    /// dropped and the session ends: `UNANSWERED` for a statement its held transaction takes
    /// back, else closed, since the server runs the statement on and its fate is unknown.
    async fn settle_sent(self: &Arc<Self>, sent: Sent) -> Settled {
        let started = Instant::now();
        let mut waiting = Waiting {
            shared: self,
            sent: Some(sent),
        };
        let Some(Sent { head, .. }) = waiting.sent.as_mut() else {
            return Settled::session(Ok(()));
        };
        let answer = tokio::time::timeout(self.drain, head).await;
        let Some(Sent {
            baton,
            writes,
            fate,
            ..
        }) = waiting.sent.take()
        else {
            return Settled::session(Ok(()));
        };
        match answer {
            Err(_) => {
                let end = if fate.rolls_back_at_cap {
                    End::Ended(UNANSWERED)
                } else {
                    End::Closed
                };
                Settled::session(Err(self.end_with(end)))
            }
            Ok(Ok(cursor)) => {
                let left = self.drain.saturating_sub(started.elapsed());
                self.settle_owed(cursor, fate, left).await
            }
            Ok(Err(HeadError::Unsent(_))) => {
                self.put_idle(baton);
                Settled::session(Ok(()))
            }
            Ok(Err(HeadError::Http(e))) if fate.held => {
                let end = lost(&e, !fate.rolls_back_at_cap);
                Settled::session(Err(self.end_with(end)))
            }
            Ok(Err(HeadError::Http(e))) => {
                let failed = self.failed_request(e, writes);
                self.keep_unreported(failed);
                Settled {
                    failed: true,
                    session: Ok(()),
                }
            }
        }
    }

    /// Stops `cursor`'s statement by dropping it, closes its stream in the background and ends
    /// the session with `end`.
    fn stop_cursor(self: &Arc<Self>, cursor: Cursor, end: End) {
        let baton = cursor.baton().map(str::to_owned);
        drop(cursor);
        if let Some(baton) = baton {
            self.close_later(baton);
        }
        self.end(end);
    }

    /// Gives up a read no transaction holds, and the session goes on: nothing waits for the
    /// close, since the next statement opens a stream of its own. Unclosed, the server would keep
    /// a database connection for the stream until it expires.
    fn abandon(self: &Arc<Self>, cursor: Cursor) {
        let baton = cursor.baton().map(str::to_owned);
        // Dropping the cursor closes its socket, which stops the statement on the server.
        drop(cursor);
        self.put_idle(None);
        if let Some(baton) = baton {
            self.close_later(baton);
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

/// Why a failed request on a held baton ended the session. `may_commit` says a connection took
/// the request and its statement may commit the transaction: then only a refusal sqld gives
/// before it runs a statement still promises the rollback.
fn lost(e: &HttpError, may_commit: bool) -> End {
    match e {
        HttpError::Status {
            status: 400,
            code,
            excerpt,
            ..
        } if code.as_deref() == Some("STREAM_EXPIRED")
            || excerpt.to_ascii_lowercase().contains("baton") =>
        {
            // A used baton may mean a proxy sent the request twice and the first one committed.
            if may_commit && excerpt.to_ascii_lowercase().contains("already been used") {
                End::Unconfirmed(Some(400))
            } else {
                End::Ended(EXPIRED)
            }
        }
        HttpError::Status { status, .. } if may_commit && !refuses_unrun(*status) => {
            End::Unconfirmed(Some(*status))
        }
        HttpError::Status { status, .. } => End::Refused(*status),
        HttpError::Io { .. } | HttpError::Tls(_) | HttpError::Protocol(_) => {
            if may_commit {
                End::Unconfirmed(None)
            } else {
                End::Ended(BROKE)
            }
        }
    }
}

/// Whether `status` is one sqld refuses a cursor request with before it runs anything. Any other
/// may come from a proxy that had already passed the request on.
fn refuses_unrun(status: u16) -> bool {
    matches!(status, 400 | 401)
}

/// Whether an answer is sqld's own refusal of a text it cannot parse, or that holds two
/// statements: a 500, like a proxy's, but given before it runs anything.
fn refuses_unparsed(status: u16, error: Option<&str>) -> bool {
    status == 500 && error.is_some_and(|e| e.starts_with("Internal Error: `SQL string "))
}

/// Whether an answer is sqld's own refusal for want of a database connection: a 429, like a
/// proxy's, but given before it opens the stream that would run the request.
fn refuses_unopened(status: u16, error: Option<&str>) -> bool {
    status == 429
        && matches!(
            error,
            Some("Timed out while opening database connection" | "Too many concurrent requests")
        )
}

/// Whether a `get_autocommit` result says a transaction is open; `None` when it does not say.
fn open_in(result: Option<&StreamResult>) -> Option<bool> {
    let Some(StreamResult::Ok(response)) = result else {
        return None;
    };
    let autocommit = response.get("is_autocommit").and_then(Value::as_bool);
    autocommit.map(|autocommit| !autocommit)
}

/// Why a cursor request gave no cursor, and whether a connection had taken it.
enum CursorError {
    /// Nothing reached the server.
    Unsent(HttpError),
    /// The server may have run the statement.
    Sent(HttpError),
}

/// A sent head being waited on by `settle_sent`; dropped mid-wait, it parks the head again.
struct Waiting<'a> {
    shared: &'a Arc<Shared>,
    sent: Option<Sent>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(sent) = self.sent.take() {
            self.shared.park_sent(sent);
        }
    }
}

/// The baton a call took out of `Idle`. Until the call puts it back, ends the session or hands
/// it to a stream, dropping the guard means the call itself was dropped mid-request.
struct Taken<'a> {
    shared: &'a Arc<Shared>,
    baton: Option<Option<String>>,
    /// The cursor request in flight, from the moment a connection took it to its head.
    head: Option<Head>,
    writes: Writes,
    /// Set before the cursor is sent.
    fate: Fate,
}

impl<'a> Taken<'a> {
    /// Takes the idle baton, first draining a cursor an earlier stream left owed.
    async fn take(shared: &'a Arc<Shared>) -> Result<Taken<'a>, ExecuteError> {
        loop {
            match shared.take_idle()? {
                Took::Baton(baton) => {
                    return Ok(Taken {
                        shared,
                        fate: Fate::of("", baton.is_some()),
                        baton: Some(baton),
                        head: None,
                        writes: Writes::Unknown,
                    });
                }
                took @ (Took::Owed { .. } | Took::Sent(_)) => {
                    shared.settle_took(took).await.session?;
                }
            }
        }
    }

    /// Sends `sql` as a cursor on the taken baton and waits for its head. The head is kept in
    /// `self` from the moment a connection takes the request, so a dropped call leaves it behind.
    async fn cursor(&mut self, sql: &str) -> Result<Cursor, CursorError> {
        let client = &self.shared.client;
        let mut next = client
            .send_cursor(self.baton(), sql)
            .await
            .map_err(CursorError::Unsent)?;
        let mut redialled = false;
        loop {
            let answer = self.head.insert(next).await;
            self.head = None;
            match answer {
                Ok(cursor) => return Ok(cursor),
                Err(HeadError::Http(e)) => return Err(CursorError::Sent(e)),
                // Nothing reached the server, so only this live call may send it again.
                Err(HeadError::Unsent(request)) if !redialled => {
                    redialled = true;
                    next = client
                        .resend_cursor(request)
                        .await
                        .map_err(CursorError::Unsent)?;
                }
                Err(HeadError::Unsent(_)) => return Err(CursorError::Unsent(unsent())),
            }
        }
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
        self.head = None;
    }

    fn put(self, baton: Option<String>) {
        self.shared.put_idle(baton);
        self.release();
    }

    /// Nothing was sent: the baton goes back as it was.
    fn restore(mut self) {
        if let Some(baton) = self.baton.take() {
            self.shared.put_idle(baton);
        }
    }

    /// A stop (`Cancelled` or `Timeout`) won before the head. A read with no baton is forgotten
    /// and a request that never left keeps the session; anything else waits up to the stop
    /// grace for its head, cut short by a second cancel, and gives back the cursor with the
    /// grace it is still in. With no head by then, the socket is closed and the session ends:
    /// `UNANSWERED` for a statement its held transaction takes back, else `Unconfirmed`.
    async fn stopped(
        mut self,
        stop: ExecuteError,
        abandon: bool,
    ) -> Result<(Cursor, Grace), ExecuteError> {
        let shared = self.shared;
        if abandon {
            self.release();
            shared.put_idle(None);
            return Err(stop);
        }
        let (held, writes) = (self.held(), self.writes);
        let may_commit = held && !self.fate.rolls_back_at_cap;
        let grace = Grace::start(&stop, shared.drain);
        let Some(head) = self.head.as_mut() else {
            self.restore();
            return Err(stop);
        };
        // Any cancel so far is spent, so only a new one cuts the grace short.
        // The head stays in `self`, so a call dropped mid-grace parks it.
        let bounded = tokio::time::timeout(grace.left(), head);
        let waited = shared.cancel.guard(bounded).await;
        let Ok(Ok(answer)) = waited else {
            self.release();
            shared.end(if held && !may_commit {
                End::Ended(UNANSWERED)
            } else {
                End::Unconfirmed(None)
            });
            return Err(stop);
        };
        self.head = None;
        match answer {
            Ok(cursor) => {
                self.release();
                Ok((cursor, grace))
            }
            Err(HeadError::Unsent(_)) => {
                self.restore();
                Err(stop)
            }
            Err(HeadError::Http(e)) => {
                self.release();
                Err(if held {
                    shared.end_with(lost(&e, may_commit))
                } else {
                    shared.failed_request(e, writes)
                })
            }
        }
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        // A request a connection took may be running: only a read with no baton held is
        // forgotten, anything else parks its head so its answer is still read and reported.
        if let Some(head) = self.head.take()
            && let Some(baton) = self.baton.take()
        {
            if abandons_at_once(self.writes, baton.is_some()) {
                drop(head);
                self.shared.put_idle(None);
            } else {
                self.shared.park_sent(Sent {
                    head,
                    baton,
                    writes: self.writes,
                    fate: self.fate,
                });
            }
            return;
        }
        // A request on a held baton spent it, and its answer's baton is lost with the call.
        match self.baton.take() {
            Some(Some(_)) => self.shared.end(End::Ended(INTERRUPTED)),
            Some(None) => self.shared.put_idle(None),
            None => {}
        }
    }
}

/// A statement's own error, with the proof that it saved nothing when the server never ran it.
fn own_error(code: String, message: String, unrun: bool) -> ExecuteError {
    let error = ExecuteError::database(code, message);
    if unrun { error.saving_nothing() } else { error }
}

/// Reads the cursor in `slot` on to its terminal entry, discarding rows. `Some` holds the
/// statement's own failure, if it ended in one; `None` is a cut.
async fn read_to_end(slot: &mut Option<Cursor>) -> Option<Option<ExecuteError>> {
    let cursor = slot.as_mut()?;
    loop {
        match cursor.next().await {
            Ok(Some(Entry::Row(_) | Entry::Begin(_))) => {}
            Ok(Some(Entry::End { .. })) => return Some(None),
            Ok(Some(Entry::Failed {
                code,
                message,
                unrun,
            })) => return Some(Some(own_error(code, message, unrun))),
            Ok(None) | Err(_) => return None,
        }
    }
}

/// The owner of a cursor a dropped call left owed, while a later call drains it. Dropped before
/// the terminal entry is read, it owes the cursor again; after it, what is still in `failed` is
/// kept for `settle` or `close`.
struct Draining<'a> {
    shared: &'a Arc<Shared>,
    cursor: Option<Cursor>,
    failed: Option<ExecuteError>,
    fate: Fate,
}

impl Drop for Draining<'_> {
    fn drop(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            self.shared.owe(Box::new(cursor), self.fate);
        } else if let Some(e) = self.failed.take() {
            self.shared.keep_unreported(e);
        }
    }
}

/// A statement whose end was read and whose check is not done. Dropped while armed, its call was
/// dropped: the session settles as after an unreadable check, and an end that gives is left in
/// `failed` for its owner, unless the statement's own error is there already.
struct Concluding<'a> {
    shared: &'a Arc<Shared>,
    baton: Option<String>,
    failed: &'a mut Option<ExecuteError>,
    leaves: Leaves,
    armed: bool,
}

impl Concluding<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Concluding<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(end) = self.shared.judge(None, self.baton.take(), self.leaves) {
            self.failed.get_or_insert(end);
        }
    }
}

/// How a statement was stopped, so its grace's end says the same.
#[derive(Debug, Clone, Copy)]
enum Stop {
    Cancelled,
    Timeout,
}

impl Stop {
    /// The kind of a stop `guarded` returned.
    fn of(e: &ExecuteError) -> Stop {
        if matches!(e, ExecuteError::Timeout) {
            Stop::Timeout
        } else {
            Stop::Cancelled
        }
    }

    fn error(self) -> ExecuteError {
        match self {
            Stop::Cancelled => ExecuteError::Cancelled,
            Stop::Timeout => ExecuteError::Timeout,
        }
    }
}

/// A stopped statement's wait for the server's own answer: past `until` the stop stands.
#[derive(Debug, Clone, Copy)]
struct Grace {
    stop: Stop,
    until: Instant,
}

impl Grace {
    /// The grace of `stop`, from now, never longer than the `drain` bound.
    fn start(stop: &ExecuteError, drain: Duration) -> Grace {
        Grace {
            stop: Stop::of(stop),
            until: Instant::now() + STOP_GRACE.min(drain),
        }
    }

    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }
}

/// `f` under the cancel and what is left of the statement timeout. An unspent cancel wins; with no
/// time left it is a timeout, and either way `f` is never polled.
async fn guarded<F: Future>(
    cancel: &LibsqlCancel,
    budget: Option<Duration>,
    f: F,
) -> Result<F::Output, ExecuteError> {
    let bounded = async move {
        match budget {
            // A timer polls `f` first, so what is always ready would outrun one that starts spent.
            Some(Duration::ZERO) => Err(ExecuteError::Timeout),
            Some(left) => tokio::time::timeout(left, f)
                .await
                .map_err(|_| ExecuteError::Timeout),
            None => Ok(f.await),
        }
    };
    cancel.guard(bounded).await?
}

/// Takes the time waited since `since` from the budget.
fn draw(budget: &mut Option<Duration>, since: Instant) {
    if let Some(left) = budget {
        *left = left.saturating_sub(since.elapsed());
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
    current: Option<Current>,
}

/// The prepared statement `execute` runs next.
struct Current {
    /// As written, trimmed.
    sql: String,
    writes: Writes,
    /// What its describe left of the statement timeout.
    budget: Option<Duration>,
}

impl LibsqlScript {
    /// Whether the session has ended.
    pub(crate) fn ended(&self) -> bool {
        self.shared.ended.borrow().is_some()
    }

    /// Whether the open transaction undoes the prepared statement if it is stopped or lost.
    pub(crate) fn undoes_current(&self) -> bool {
        let held = matches!(*self.shared.state(), State::Idle { baton: Some(_) });
        held && self
            .current
            .as_ref()
            .is_some_and(|c| !ends_transaction(&c.sql))
    }

    /// Makes `sql` the statement `execute` runs next, in `budget`, and gives its description.
    fn prepared(&mut self, sql: String, writes: Writes, budget: Option<Duration>) -> Prepared {
        let mut classification = sqlite_classification(lead(&sql), writes == Writes::No);
        classification.writes = writes;
        self.current = Some(Current {
            sql: sql.clone(),
            writes,
            budget,
        });
        Prepared {
            sql,
            column_count: None,
            classification,
        }
    }
}

/// The placeholders of a described statement that would run without a value, labelled as SQLite
/// sessions label them; `None` without any, or for an EXPLAIN, which reads no value.
fn unbound(described: &Value) -> Option<Vec<String>> {
    let result = described.get("result")?;
    if result.get("is_explain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let params = result.get("params")?.as_array()?;
    let label = |(i, param): (usize, &Value)| match param.get("name").and_then(Value::as_str) {
        Some(name) => name.to_owned(),
        None => format!("?{}", i + 1),
    };
    (!params.is_empty()).then(|| params.iter().enumerate().map(label).collect())
}

pub(crate) struct LibsqlStream {
    shared: Arc<Shared>,
    /// `None` once a terminal transition has run.
    cursor: Option<Cursor>,
    sql: String,
    fate: Fate,
    /// `abandons_at_once(writes, held)`.
    abandon: bool,
    /// Stopping it may leave a commit behind, so a stop waits a grace for the server's answer.
    may_land: bool,
    columns: Vec<ColumnInfo>,
    builder: BatchBuilder,
    /// Rows pushed into batches so far; every one is flushed before an outcome or error counts it.
    rows: u64,
    limits: Limits,
    /// The row that met a `Park` cut, kept for `extend`.
    held_row: Option<Vec<HValue>>,
    parked: bool,
    /// What is left of the statement timeout: only waits on the server draw from it, and not one
    /// whose call was dropped.
    budget: Option<Duration>,
    /// Set once the statement was stopped. It lives here, so a call dropped and repeated keeps
    /// the deadline.
    grace: Option<Grace>,
    /// The bound a row met in the grace: later rows are discarded up to the end.
    skipping: Option<TruncatedBy>,
    /// Set while a truncating drain runs: a call dropped in it leaves the next one to resume it,
    /// or to tell its end.
    draining: Option<TruncatedBy>,
    /// Returned by the call after the flushed batch, or after a call dropped in the check.
    failed: Option<ExecuteError>,
    /// `Done`'s outcome, returned as `failed` is, which goes before it.
    outcome: Option<Outcome>,
}

impl LibsqlStream {
    /// Reads up to the statement's columns. A failure before them still runs the check; a cut
    /// before them is an incomplete result that never began.
    async fn begin(&mut self) -> Result<Vec<ColumnInfo>, ExecuteError> {
        let next = match self.next_entry().await {
            Ok(next) => next,
            Err(stop) => {
                self.stop();
                return Err(stop);
            }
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
            Ok(Some(Entry::Failed {
                code,
                message,
                unrun,
            })) => Err(self.ended_in_error(code, message, unrun).await),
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

    /// The cursor's next entry, under the cancel and the statement timeout's budget. With no time
    /// left it is a timeout, even with an entry received. The first stop of a statement that
    /// `may_land` starts its grace; a stop in the grace, or its end, returns the first stop.
    async fn next_entry(&mut self) -> Result<Result<Option<Entry>, Cut>, ExecuteError> {
        loop {
            let Some(cursor) = self.cursor.as_mut() else {
                return Err(ExecuteError::SessionClosed);
            };
            let left = match self.grace {
                Some(grace) => Some(grace.left()),
                None => self.budget,
            };
            let since = Instant::now();
            let next = guarded(&self.shared.cancel, left, cursor.next()).await;
            draw(&mut self.budget, since);
            match (next, self.grace) {
                (Ok(next), _) => return Ok(next),
                (Err(_), Some(grace)) => return Err(grace.stop.error()),
                (Err(stop), None) if !self.may_land => return Err(stop),
                (Err(stop), None) => self.grace = Some(Grace::start(&stop, self.shared.drain)),
            }
        }
    }

    /// After a terminal entry: reads the body's end, so the connection can be reused, then runs
    /// the check on the cursor header's baton, in what is left of the grace or of the statement
    /// timeout. The caller has put the answer in `failed` or `outcome`, where a dropped call leaves
    /// it, and takes it back out.
    async fn terminal(&mut self) -> Result<(), ExecuteError> {
        let Some(cursor) = self.cursor.take() else {
            return Ok(());
        };
        let bound = Bound {
            left: match (self.grace, self.budget) {
                (Some(grace), _) => grace.left(),
                (None, Some(budget)) => budget.min(self.shared.drain),
                (None, None) => self.shared.drain,
            },
            cancels: true,
        };
        let leaves = self.fate.leaves(self.failed.is_some());
        self.shared
            .conclude(cursor, &mut self.failed, leaves, bound)
            .await
    }

    /// `terminal` for a statement that ended in its own error, which stands whatever the check
    /// finds.
    async fn ended_in_error(&mut self, code: String, message: String, unrun: bool) -> ExecuteError {
        let error = || own_error(code.clone(), message.clone(), unrun);
        self.failed = Some(error());
        let _ = self.terminal().await;
        self.failed = None;
        error()
    }

    /// The statement stopped before its terminal entry. A read with no baton held is abandoned
    /// and the session goes on; anything else ends it. The cut stream is closed in the background.
    fn stop(&mut self) {
        let Some(cursor) = self.cursor.take() else {
            return;
        };
        if self.abandon {
            self.shared.abandon(cursor);
        } else {
            let end = cut_end(self.fate.rolls_back_at_cap);
            self.shared.stop_cursor(cursor, end);
        }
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
        self.rows += 1;
        Ok(closed.or_else(|| self.builder.is_full().then(|| self.builder.finish())))
    }

    /// Closes the rows still held into a batch.
    fn flush(&mut self) -> Option<ResultBatch> {
        if self.builder.is_empty() {
            return None;
        }
        Some(self.builder.finish())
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

    /// One row from the server: pushed, or met by a cut first. `Some` is what the call returns.
    async fn row(&mut self, values: Vec<HValue>) -> Option<Result<StreamItem, ExecuteError>> {
        if self.skipping.is_some() {
            return None;
        }
        // A row beyond a reached bound exists, so the result is truncated.
        if let Some(by) = self.limits.cut(self.rows, self.builder.total_bytes()) {
            // A stopped statement is never parked nor given the longer drain: the rest is read
            // and discarded here, under what is left of its grace.
            if self.grace.is_some()
                && matches!(
                    self.limits.on_truncate,
                    OnTruncate::Drain | OnTruncate::Park
                )
            {
                self.skipping = Some(by);
                return None;
            }
            return Some(self.truncate(by, values).await);
        }
        match self.push(&values) {
            Ok(Some(batch)) => Some(Ok(StreamItem::Batch(batch))),
            Ok(None) => None,
            Err(e) => Some(self.cut(|_| e.into())),
        }
    }

    /// A row or byte bound was reached at `values`. A row cut under `Park` holds the row and the
    /// cursor for `extend`; `Close` closes the session; anything else drains, unless the drop
    /// exception lets the statement be abandoned at once.
    async fn truncate(
        &mut self,
        by: TruncatedBy,
        values: Vec<HValue>,
    ) -> Result<StreamItem, ExecuteError> {
        let end = match (self.limits.on_truncate, by) {
            (OnTruncate::Park, TruncatedBy::Rows) => {
                self.held_row = Some(values);
                self.parked = true;
                Ok(self.truncated(by))
            }
            (OnTruncate::Close, TruncatedBy::Rows | TruncatedBy::Bytes) => {
                if let Some(cursor) = self.cursor.take() {
                    // The open transaction surely goes with one it takes back, so the session's
                    // end names the rollback. A write also tells settle; a read lost nothing.
                    let end = if self.fate.rolls_back_at_cap {
                        let end = cut_end(true);
                        if self.may_land {
                            self.shared.keep_unreported(end.error());
                        }
                        end
                    } else {
                        if self.may_land {
                            self.shared.cut_write.store(true, Ordering::SeqCst);
                        }
                        End::Closed
                    };
                    self.shared.stop_cursor(cursor, end);
                }
                Ok(self.truncated(by))
            }
            (OnTruncate::Drain, TruncatedBy::Rows | TruncatedBy::Bytes)
            | (OnTruncate::Park, TruncatedBy::Bytes) => return self.drain(by).await,
        };
        let batch = self.flush();
        self.deliver(batch, end)
    }

    /// Ends a cut-short statement, then hands over the rows still held: abandoned at once under the
    /// drop exception, else read to its end and checked within the drain bound. Called again after
    /// a dropped call, it goes on where that one stopped, under a new bound.
    async fn drain(&mut self, by: TruncatedBy) -> Result<StreamItem, ExecuteError> {
        let end = if self.abandon {
            self.stop();
            Ok(self.truncated(by))
        } else {
            self.draining = Some(by);
            let shared = &self.shared;
            let drained = shared
                .drain(&mut self.cursor, &mut self.failed, self.fate, shared.drain)
                .await;
            self.draining = None;
            match (drained, self.failed.take()) {
                (Drained::Ended(_), Some(e)) => Err(e),
                (Drained::Ended(checked), None) => checked.map(|()| self.truncated(by)),
                (Drained::Cut, _) => Err(ExecuteError::IncompleteResult {
                    rows_delivered: self.rows,
                    began: true,
                }),
                (Drained::Capped, _) => Err(capped(self.fate.rolls_back_at_cap)),
            }
        };
        let batch = self.flush();
        self.deliver(batch, end)
    }

    /// What earlier calls left to say, once the statement's end was read: the rows still held, then
    /// the error, else the outcome. `None` when there is nothing.
    fn left_untold(&mut self) -> Option<Result<StreamItem, ExecuteError>> {
        if self.failed.is_none() && self.outcome.is_none() && self.draining.is_none() {
            return None;
        }
        if let Some(batch) = self.flush() {
            return Some(Ok(StreamItem::Batch(batch)));
        }
        let (failed, outcome) = (self.failed.take(), self.outcome.take());
        let drained = self.draining.take().map(|by| self.truncated(by));
        match failed {
            Some(e) => Some(Err(e)),
            None => outcome.or(drained).map(|o| Ok(StreamItem::Done(o))),
        }
    }

    /// The outcome of a result cut short by `by`.
    fn truncated(&self, by: TruncatedBy) -> Outcome {
        Outcome {
            rows: self.rows,
            truncated: true,
            rows_affected: None,
            truncated_by: Some(by),
            extra_results: 0,
            rolled_back: false,
            consumed_capacity: None,
        }
    }

    /// The statement reached `step_end`: the check, then its outcome, cut short if its grace
    /// discarded rows.
    async fn ended(&mut self, affected: u64) -> Result<StreamItem, ExecuteError> {
        let counts = self.columns.is_empty()
            && (counts_rows(Engine::Libsql, past_filler(&self.sql)) || affected > 0);
        let outcome = match self.skipping {
            Some(by) => self.truncated(by),
            None => Outcome {
                rows: self.rows,
                truncated: false,
                rows_affected: counts.then_some(affected),
                truncated_by: None,
                extra_results: 0,
                rolled_back: false,
                consumed_capacity: None,
            },
        };
        self.outcome = Some(outcome.clone());
        let checked = self.terminal().await;
        self.outcome = None;
        let batch = self.flush();
        self.deliver(batch, checked.map(|()| outcome))
    }
}

impl Drop for LibsqlStream {
    fn drop(&mut self) {
        // A read under the drop exception is abandoned; any other statement dropped before its
        // terminal entry is owed to the next call, which drains it, and past it an error not yet
        // told is owed to `settle`.
        match (self.cursor.take(), self.failed.take()) {
            (Some(cursor), _) if self.abandon => self.shared.abandon(cursor),
            (Some(cursor), _) => self.shared.owe(Box::new(cursor), self.fate),
            (None, Some(e)) if !self.abandon => self.shared.keep_untold(e),
            // A BEGIN describes as a read too, and its check may have ended the session: only that
            // is told, never the read's own failure.
            (None, Some(_)) => {
                let end = *self.shared.ended.borrow();
                if let Some(end) = end {
                    self.shared.keep_unreported(end.error());
                }
            }
            (None, None) => {}
        }
    }
}

/// The cancels so far. One value, so that whether a statement is stopping and whether a cancel
/// is still unspent are always read and changed together.
#[derive(Debug, Clone, Copy, Default)]
struct Cancels {
    issued: u64,
    spent: u64,
    /// The last cancel spent stopped a statement, and no other statement was prepared since.
    reached: bool,
}

/// Cancels by count: `cancel` issues one, and `guard` or `spend` spends all issued so far.
#[derive(Debug)]
pub(crate) struct LibsqlCancel {
    cancels: watch::Sender<Cancels>,
}

impl LibsqlCancel {
    pub(crate) fn new() -> Self {
        LibsqlCancel {
            cancels: watch::Sender::new(Cancels::default()),
        }
    }

    pub(crate) fn cancel(&self) {
        // `send_modify` counts the cancel even with no statement listening.
        self.cancels.send_modify(|c| c.issued += 1);
    }

    /// `cancel`, unless one is still unspent or has already stopped the running statement: a
    /// second one would cut its grace short. The grace of the statement's own timeout is still cut.
    pub(crate) fn cancel_unless_stopping(&self) {
        self.cancels.send_if_modified(|c| {
            let issues = !c.reached && c.issued == c.spent;
            if issues {
                c.issued += 1;
            }
            issues
        });
    }

    /// Discards the cancels so far, which no later statement is to hear.
    pub(crate) fn spend(&self) {
        self.mark_spent(false);
    }

    /// Spends the cancels so far, wakes nobody, and notes whether they `reached` a statement.
    fn mark_spent(&self, reached: bool) {
        self.cancels.send_if_modified(|c| {
            c.spent = c.issued;
            c.reached = reached;
            false
        });
    }

    /// `Err(Cancelled)` at once for an unspent cancel, or when one arrives while `f` runs, which
    /// drops `f`.
    pub(crate) async fn guard<F: Future>(&self, f: F) -> Result<F::Output, ExecuteError> {
        let mut cancels = self.cancels.subscribe();
        // Discards `wait_for`'s reply here: it holds the channel's lock, which `mark_spent` needs.
        let cancelled = async {
            let _ = cancels.wait_for(|c| c.issued != c.spent).await;
        };
        // Biased so an unspent cancel wins before `f` is first polled, and nothing is sent.
        tokio::select! {
            biased;
            () = cancelled => {
                self.mark_spent(true);
                Err(ExecuteError::Cancelled)
            }
            out = f => Ok(out),
        }
    }
}

impl LibsqlDriver {
    /// Reads true once `close` found a later statement's answer lost and returned an older
    /// failure. Shared, so it can still be read after `close` took the driver.
    pub(crate) fn later_lost(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.later_lost)
    }

    /// `settled` with the oldest failure nobody has told, if it closed the session: after what it
    /// says of the end, else, for a plain closed session, in its place with `later_lost` set.
    fn with_earlier(&self, settled: Result<(), ExecuteError>) -> Result<(), ExecuteError> {
        let end = match settled {
            Err(end) if end.closes_session() => end,
            other => return other,
        };
        let earlier = {
            let mut unreported = self.shared.unreported();
            let oldest = unreported.iter().position(|e| !e.closes_session());
            oldest.and_then(|at| unreported.remove(at))
        };
        let Some(earlier) = earlier else {
            return Err(end);
        };
        if matches!(end, ExecuteError::SessionClosed) {
            self.shared.later_lost.store(true, Ordering::SeqCst);
            return Err(earlier);
        }
        // An end that already warns of a write keeps its warning, so `later_lost` stays unset. A
        // stop at the drain cap has no reason of its own, and its text says what was rolled back.
        let warns = end.write_unconfirmed();
        let why = if let ExecuteError::SessionEnded { reason }
        | ExecuteError::AnswerLost { reason, .. } = end
        {
            reason
        } else {
            end.to_string()
        };
        let reason = format!("{why}; an earlier statement failed: {earlier}");
        Err(if warns {
            ExecuteError::answer_lost(reason, false)
        } else {
            ExecuteError::SessionEnded { reason }
        })
    }

    /// Resolves once the session has ended; cancel-safe.
    pub(crate) async fn closed(&self) {
        let mut ended = self.shared.ended.subscribe();
        let _ = ended.wait_for(Option::is_some).await;
    }

    /// Introspection rides its own streams, so it only refuses on an ended session; an owed or
    /// parked cursor stays as it is.
    fn live(&self) -> Result<(), IntrospectError> {
        let ended = *self.shared.ended.borrow();
        ended.map_or(Ok(()), |end| Err(end.error().into()))
    }

    /// Settles any owed cursor and refuses on an ended session, then spends earlier cancels.
    pub(crate) async fn prepare_explain(&mut self) -> Result<(), ExecuteError> {
        Taken::take(&self.shared).await?.restore();
        self.shared.cancel.spend();
        Ok(())
    }

    /// EXPLAIN QUERY PLAN rows as (id, parent, notused, detail). On a held baton the same request
    /// asks whether the transaction is still open; unless it is, the plan or its own error still
    /// returns and the session has ended for the next call. A failed request ends it as a
    /// describe's does. A cancel issued since `prepare_explain` stops it before it is sent. A later
    /// cancel, or the statement timeout, stops the wait, and then a held baton's session has ended.
    pub(crate) async fn explain(
        &mut self,
        sql: &str,
    ) -> Result<Vec<(i64, i64, i64, String)>, ExecuteError> {
        let shared = &self.shared;
        let taken = Taken::take(shared).await?;
        if let Err(e) = shared.cancel.guard(std::future::ready(())).await {
            taken.restore();
            return Err(e);
        }
        let held = taken.held();
        let execute = catalog::execute(sql, &[]);
        let requests = if held {
            vec![execute, json!({"type": "get_autocommit"})]
        } else {
            vec![execute, json!({"type": "close"})]
        };
        // A stop mid-request drops `taken`: a held baton is spent, so the session ends.
        let call = shared.client.pipeline(taken.baton(), &requests);
        let answer = guarded(&shared.cancel, shared.timeout, call).await?;
        let results = match answer {
            Ok(pipeline) if held => {
                taken.release();
                // What the answer did to the session is for the next call to tell.
                let open = open_in(pipeline.results.get(1));
                let _ = shared.judge(open, pipeline.baton, Leaves::Open);
                pipeline.results
            }
            Ok(pipeline) => {
                taken.put(None);
                pipeline.results
            }
            Err(e) => {
                taken.release();
                return Err(if held {
                    shared.end_with(lost(&e, false))
                } else {
                    shared.failed_request(e, Writes::No)
                });
            }
        };
        let plan = |row: Vec<Cell>| -> Result<(i64, i64, i64, String), IntrospectError> {
            let at = |i: usize| catalog::integer(row.get(i));
            Ok((at(0)?, at(1)?, at(2)?, catalog::text(row.get(3))?))
        };
        catalog::rows(results.first())
            .and_then(|rows| rows.into_iter().map(plan).collect())
            .map_err(|e| match e {
                IntrospectError::Execute(e) => e,
                IntrospectError::Unexpected { message } => ExecuteError::Unsupported {
                    reason: format!("unexpected plan answer: {message}"),
                },
                IntrospectError::Missing { relation } => ExecuteError::Unsupported {
                    reason: format!("no table or view {relation}"),
                },
                IntrospectError::Unsupported { what } => ExecuteError::Unsupported {
                    reason: format!("{what} is not available on this engine yet"),
                },
            })
    }
}

impl Driver for LibsqlDriver {
    type Script = LibsqlScript;
    type Stream = LibsqlStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let client = Client::new(params.conn, params.secret, params.ca)?;
        let scope = probe(&client).await?;
        Ok(LibsqlDriver {
            shared: Arc::new(Shared {
                client,
                scope,
                read_only: params.read_only || scope == Scope::ReadOnly,
                timeout: params.timeout,
                drain: params.bounds.drain.unwrap_or(DRAIN_CAP),
                cancel: Arc::new(LibsqlCancel::new()),
                cut_write: AtomicBool::new(false),
                state: Mutex::new(State::Idle { baton: None }),
                ended: watch::Sender::new(None),
                unreported: Mutex::default(),
                later_lost: Arc::default(),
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
    /// to learn whether it writes. A describe the server answers with an error leaves the class
    /// unknown, except on a held baton, where the statement cannot prepare on that stream either:
    /// its error returns unsent and the transaction goes on. A describe request that fails ends
    /// a held baton's session. A cancel or the statement timeout, which the describe draws from,
    /// stops the statement itself, never leaving its class unknown, and ends a held baton's
    /// session too. A PRAGMA is never described, nor ATTACH or DETACH in a read-only session: see
    /// `undescribed`; a PRAGMA that does not parse is an error here, unsent. A placeholder is
    /// `UnboundParameters`, except under EXPLAIN. A read-only session gets a write's class here
    /// and its refusal from `execute`; only a describe that failed is an error already, with the
    /// describe's own.
    async fn prepare_next(script: &mut LibsqlScript) -> Option<Result<Prepared, ExecuteError>> {
        script.current = None;
        let range = script.ranges.get(script.next)?.clone();
        script.next += 1;
        let sql = script.text.get(range).unwrap_or_default().trim().to_owned();
        let taken = match Taken::take(&script.shared).await {
            Ok(taken) => taken,
            Err(e) => return Some(Err(e)),
        };
        // Cancels issued before this statement are spent; a later one stops it before it is sent.
        script.shared.cancel.spend();
        let read_only = script.shared.read_only;
        if let Some(writes) = undescribed(read_only, &sql) {
            taken.restore();
            // sqld answers a cursor it cannot parse by dropping the stream and its transaction,
            // so a mistyped PRAGMA gets here the error its describe would have given.
            if names_pragma(&sql)
                && let Some(why) = sqlite_syntax_error(lead(&sql))
            {
                return Some(Err(ExecuteError::database(SYNTAX_CODE.to_owned(), why)));
            }
            let budget = script.shared.timeout;
            return Some(Ok(script.prepared(sql, writes, budget)));
        }
        let held = taken.held();
        let describe = json!({"type": "describe", "sql": sql});
        let requests = if held {
            vec![describe]
        } else {
            vec![describe, json!({"type": "close"})]
        };
        let mut budget = script.shared.timeout;
        let since = Instant::now();
        let call = script.shared.client.pipeline(taken.baton(), &requests);
        // A stop drops `taken`, as in `explain`.
        let answer = match guarded(&script.shared.cancel, budget, call).await {
            Ok(answer) => answer,
            Err(stop) => return Some(Err(stop)),
        };
        draw(&mut budget, since);
        let readonly = match answer {
            // A held stream that comes back closed has lost its transaction; never autocommit.
            Ok(pipeline) if held && pipeline.baton.is_none() => {
                taken.release();
                return Some(Err(script.shared.end_with(End::Ended(STATE_UNREAD))));
            }
            Ok(pipeline) => {
                let described = match pipeline.results.first() {
                    Some(StreamResult::Ok(r)) => match unbound(r) {
                        Some(names) => {
                            taken.put(if held { pipeline.baton } else { None });
                            return Some(Err(ExecuteError::UnboundParameters { names }));
                        }
                        None => Ok(r.pointer("/result/is_readonly").and_then(Value::as_bool)),
                    },
                    Some(StreamResult::Error { code, message }) => {
                        Err(ExecuteError::database(code.clone(), message.clone()))
                    }
                    None => Ok(None),
                };
                taken.put(if held { pipeline.baton } else { None });
                match described {
                    Ok(readonly) => readonly,
                    Err(e) if read_only || held => return Some(Err(e)),
                    Err(_) => None,
                }
            }
            Err(e) if held => {
                taken.release();
                return Some(Err(script.shared.end_with(lost(&e, false))));
            }
            Err(e) if read_only => {
                taken.release();
                return Some(Err(script.shared.failed_request(e, Writes::No)));
            }
            Err(_) => {
                taken.put(None);
                None
            }
        };
        let writes = match readonly {
            Some(true) => Writes::No,
            Some(false) => Writes::Yes,
            None => Writes::Unknown,
        };
        Some(Ok(script.prepared(sql, writes, budget)))
    }

    async fn is_last(script: &mut LibsqlScript) -> bool {
        script.next >= script.ranges.len()
    }

    /// Refuses, unsent and with an open transaction left as it was, what `gate` keeps out of a
    /// read-only session. Otherwise sends the statement as a cursor on the held baton, or with
    /// none, and reads up to its columns, in what the describe left of the statement timeout: with
    /// nothing left it is a timeout and nothing is sent. From here the stream owns the request.
    async fn execute(
        script: &mut LibsqlScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, LibsqlStream), ExecuteError> {
        let Some(Current {
            sql,
            writes,
            mut budget,
        }) = script.current.take()
        else {
            return Err(ExecuteError::SessionClosed);
        };
        let shared = Arc::clone(&script.shared);
        if let Some(refusal) = gate(shared.read_only, &sql, writes) {
            return Err(refusal);
        }
        let mut taken = Taken::take(&shared).await?;
        taken.writes = writes;
        let held = taken.held();
        let abandon = abandons_at_once(writes, held);
        let ends = ends_transaction(&sql);
        // The server describes COMMIT as a read, so the class alone would miss it.
        let may_land = !abandon && (!matches!(writes, Writes::No) || ends);
        let fate = Fate::of(&sql, held);
        taken.fate = fate;
        let since = Instant::now();
        // An unspent cancel or a spent budget sends nothing, and `stopped` puts the baton back.
        let sent = guarded(&shared.cancel, budget, taken.cursor(&sql)).await;
        draw(&mut budget, since);
        let (cursor, grace) = match sent {
            Ok(Ok(cursor)) => {
                taken.release();
                (cursor, None)
            }
            Ok(Err(e)) => {
                taken.release();
                let (e, went_out) = match e {
                    CursorError::Unsent(e) => (e, false),
                    CursorError::Sent(e) => (e, true),
                };
                return Err(if held {
                    shared.end_with(lost(&e, went_out && ends))
                } else {
                    shared.failed_request(e, writes)
                });
            }
            // A statement stopped in its grace still gives the server's answer if it ends in
            // the grace left; past it, the stop is returned as it was.
            Err(stop) => {
                let (cursor, grace) = taken.stopped(stop, abandon).await?;
                (cursor, Some(grace))
            }
        };
        let mut stream = LibsqlStream {
            shared,
            cursor: Some(cursor),
            sql,
            fate,
            abandon,
            may_land,
            columns: Vec::new(),
            builder: BatchBuilder::new(0),
            rows: 0,
            limits,
            held_row: None,
            parked: false,
            budget,
            grace,
            skipping: None,
            draining: None,
            failed: None,
            outcome: None,
        };
        let columns = stream.begin().await?;
        Ok((columns, stream))
    }

    async fn next_event(stream: &mut LibsqlStream) -> Result<StreamItem, ExecuteError> {
        // A drain whose call was dropped goes on first; only then is there an end to tell.
        if let Some(by) = stream.draining
            && stream.cursor.is_some()
        {
            return stream.drain(by).await;
        }
        if let Some(left) = stream.left_untold() {
            return left;
        }
        if stream.parked {
            return Ok(StreamItem::Done(stream.truncated(TruncatedBy::Rows)));
        }
        // An extended stream resumes at the row its cut held, which faces the new bounds.
        if let Some(values) = stream.held_row.take()
            && let Some(item) = stream.row(values).await
        {
            return item;
        }
        loop {
            let next = match stream.next_entry().await {
                Ok(next) => next,
                Err(stop) => return stream.cut(|_| stop),
            };
            match next {
                Ok(Some(Entry::Row(values))) => {
                    if let Some(item) = stream.row(values).await {
                        return item;
                    }
                }
                Ok(Some(Entry::End { affected })) => return stream.ended(affected).await,
                Ok(Some(Entry::Failed {
                    code,
                    message,
                    unrun,
                })) => {
                    let error = stream.ended_in_error(code, message, unrun).await;
                    let batch = stream.flush();
                    return stream.deliver(batch, Err(error));
                }
                // A second `step_begin`, or an end with no terminal entry, is a cut.
                Ok(Some(Entry::Begin(_)) | None) | Err(_) => {
                    let began = stream.cursor.as_ref().is_some_and(Cursor::began);
                    return stream.cut(|rows_delivered| ExecuteError::IncompleteResult {
                        rows_delivered,
                        began,
                    });
                }
            }
        }
    }

    fn extend(stream: &mut LibsqlStream, more: Option<u64>) -> Result<(), ExtendError> {
        if !std::mem::take(&mut stream.parked) {
            return Err(ExtendError::NotParked);
        }
        let limits = &mut stream.limits;
        limits.max_rows = more.and_then(|m| limits.max_rows.map(|r| r.saturating_add(m)));
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::libsql(Arc::clone(&self.shared.cancel))
    }

    /// Drains a cursor a dropped stream left owed, then spends any cancel issued meanwhile. Returns
    /// what ended the session, unless the owed statement itself failed: the next statement tells
    /// that end. Else returns the first of what is still untold, which may be an older failure.
    async fn settle(&mut self) -> Result<(), ExecuteError> {
        let settled = match self.shared.take_owed() {
            Some(took) => self.shared.settle_took(took).await,
            None => Settled::session(Ok(())),
        };
        self.shared.cancel.spend();
        // Told before any older failure, which must not hide a write whose fate is unknown.
        if self.shared.cut_write.swap(false, Ordering::SeqCst) {
            return Err(ExecuteError::SessionClosed);
        }
        if !settled.failed {
            settled.session?;
        }
        self.shared.unreported().pop_front().map_or(Ok(()), Err)
    }

    /// Settles first, then closes; a failed settle is returned once the session is closed. One that
    /// says how the session ended is told with the oldest failure still untold.
    async fn close(mut self) -> Result<(), ExecuteError> {
        let settled = self.settle().await;
        let settled = self.with_earlier(settled);
        // A held baton names an open transaction: closing its stream rolls it back at once.
        let baton = match &mut *self.shared.state() {
            State::Idle { baton } => baton.take(),
            State::Streaming | State::Owed { .. } | State::Sent(_) | State::Ended(_) => None,
        };
        if let Some(baton) = baton {
            let close = [json!({"type": "close"})];
            let call = self.shared.client.pipeline(Some(baton.as_str()), &close);
            let _ = tokio::time::timeout(CLOSE_BOUND, call).await;
        }
        self.shared.end(End::Closed);
        settled
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        self.live()?;
        catalog::schemas(&self.shared.client).await
    }

    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        self.live()?;
        catalog::relations(&self.shared.client, schema).await
    }

    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        self.live()?;
        catalog::columns(&self.shared.client, rel).await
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
