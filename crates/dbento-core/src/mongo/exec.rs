//! One statement's command as sent, and what its reply or failure means.

use std::time::Duration;

use bson::oid::ObjectId;
use bson::{Bson, Document, RawDocumentBuf, doc};
use mongodb::Database;
use mongodb::error::{Error, ErrorKind};
use mongodb::options::SelectionCriteria;

use super::parse::{MongoMethod, MongoOp};
use super::render::decode;
use crate::session::{ExecuteError, Writes};

const MAX_TIME_EXPIRED: i32 = 50;
const UNAUTHORIZED: i32 = 13;
const FAILED_TO_PARSE: i32 = 9;
/// The codes that turn one document down before it changes: BadValue, FailedToParse, TypeMismatch,
/// DollarPrefixedFieldName, ImmutableField, DocumentValidationFailure and DuplicateKey.
const DOCUMENT_REFUSED: [i32; 7] = [2, FAILED_TO_PARSE, 14, 52, 66, 121, 11000];
/// The filter operators that compute something from each document.
const EVALUATES: [&str; 2] = ["$where", "$expr"];

/// The command as sent: the statement timeout applied and, for `insertOne` and `insertMany`,
/// a fresh ObjectId at the front of each document without `_id`. `use` sends nothing, so it
/// has no command of its own.
pub(crate) fn outgoing(op: &MongoOp, timeout: Option<Duration>) -> Document {
    let mut command = match op {
        MongoOp::Use(_) => Document::new(),
        MongoOp::Method { method, command } => {
            let inserts = matches!(method, MongoMethod::InsertOne | MongoMethod::InsertMany);
            if inserts {
                with_ids(command)
            } else {
                command.clone()
            }
        }
        MongoOp::RunCommand(command) => command.clone(),
    };
    if let Some(timeout) = timeout {
        // The server reads 0 as no limit at all, so a sub-millisecond timeout rounds up; `connect`
        // has already refused one past `i32::MAX`.
        let limit = timeout.as_millis().max(1) as i64;
        let own = command.get("maxTimeMS").and_then(number);
        if !own.is_some_and(|n| n > 0.0 && n < limit as f64) {
            command.insert("maxTimeMS", limit);
        }
    }
    command
}

/// `outgoing`'s command, refused when it cannot be encoded. The driver would fail the same way
/// before sending, but its error is the one a reply that failed to decode gives after a write.
pub(crate) fn sendable(op: &MongoOp, timeout: Option<Duration>) -> Result<Document, ExecuteError> {
    let command = outgoing(op, timeout);
    match RawDocumentBuf::try_from(&command) {
        Ok(_) => Ok(command),
        Err(e) => Err(with_detail(
            ExecuteError::database("driver", e.to_string()),
            "the command could not be encoded, so nothing was sent",
        )
        .saving_nothing()),
    }
}

/// The URI's read preference, for a statement that cannot write. `run_command` must ignore a
/// client's default, so it reaches the driver only this way; anything else stays on the primary.
pub(crate) fn read_preference(database: &Database, writes: Writes) -> Option<SelectionCriteria> {
    let criteria = database
        .selection_criteria()
        .filter(|_| writes == Writes::No);
    criteria.cloned()
}

fn with_ids(command: &Document) -> Document {
    let mut command = command.clone();
    let documents = command.get_array_mut("documents").into_iter().flatten();
    for item in documents {
        if let Bson::Document(document) = item
            && !document.contains_key("_id")
        {
            // `insert` appends, and the id goes first as the shell puts it.
            let mut with = doc! { "_id": ObjectId::new() };
            with.extend(std::mem::take(document));
            *document = with;
        }
    }
    command
}

/// `n` for insert and delete, `nModified` plus `upserted`'s length for update, else 0.
pub(crate) fn rows_affected(reply: &Document) -> u64 {
    let count = |key| reply.get(key).and_then(number).map(|n| n as u64);
    match count("nModified") {
        Some(modified) => {
            let upserted = reply.get_array("upserted").map_or(0, Vec::len);
            modified.saturating_add(upserted as u64)
        }
        None => count("n").unwrap_or(0),
    }
}

/// The first `writeErrors` entry, then `writeConcernError`, as an error. These arrive in an
/// `ok: 1` reply, which the driver hands back as a success. Only a `writeErrors` code 50 with
/// nothing written is `Timeout`; anything else that may have landed stays `Database` and says so.
pub(crate) fn reply_failure(reply: &Document) -> Option<ExecuteError> {
    let write_error = reply
        .get_array("writeErrors")
        .ok()
        .and_then(|e| e.first())
        .and_then(Bson::as_document);
    let entry = write_error.or_else(|| reply.get_document("writeConcernError").ok())?;
    let code = entry.get("code").and_then(number).unwrap_or(0.0) as i32;
    if write_error.is_some() && code == MAX_TIME_EXPIRED && rows_affected(reply) == 0 {
        return Some(ExecuteError::Timeout);
    }
    let written = documents_written(reply);
    if write_error.is_none() {
        return Some(concern_failure(entry, written));
    }
    let failure = entry_failure(entry);
    Some(match written {
        Some(written) => after_writing(failure, &written),
        None => failure,
    })
}

/// One `writeErrors` entry, or a write concern error, as it stands.
fn entry_failure(entry: &Document) -> ExecuteError {
    let code = entry.get("code").and_then(number).unwrap_or(0.0) as i32;
    ExecuteError::database(
        code_text(entry.get_str("codeName").unwrap_or_default(), code),
        entry.get_str("errmsg").unwrap_or_default(),
    )
}

/// A write concern fails after the write, and a reply like `create`'s has no count.
fn concern_failure(entry: &Document, written: Option<String>) -> ExecuteError {
    let failure = entry_failure(entry);
    match written {
        Some(written) => after_writing(failure, &written),
        None => failure.doubting(
            "the server did not confirm the write concern, so the write may or may not have been \
             saved; check the data before running it again",
        ),
    }
}

fn after_writing(failure: ExecuteError, written: &str) -> ExecuteError {
    failure.doubting(&format!(
        "the server reported {written}, which may be inexact; check the data before running it \
         again"
    ))
}

/// What `reply` counts as written, in words; `None` for nothing.
fn documents_written(reply: &Document) -> Option<String> {
    match rows_affected(reply) {
        0 => None,
        1 => Some("1 document written".to_owned()),
        n => Some(format!("{n} documents written")),
    }
}

/// `documents_written` for a `bulkWrite` reply, which counts each kind of write on its own.
fn bulk_written(reply: &Document) -> Option<String> {
    let parts = [
        ("nInserted", "inserted"),
        ("nModified", "modified"),
        ("nUpserted", "upserted"),
        ("nDeleted", "deleted"),
    ];
    let counted = parts.iter().filter_map(|(key, word)| {
        let n = reply.get(key).and_then(number).filter(|n| *n > 0.0)?;
        Some(format!("{n} {word}"))
    });
    let counted = counted.collect::<Vec<_>>().join(", ");
    (!counted.is_empty()).then_some(counted)
}

/// How many failures a `db.runCommand` error lists in its detail, and how long each may be.
const DETAILED: usize = 5;
const DETAIL_CHARS: usize = 200;

/// The failures inside the `ok: 1` reply to a `db.runCommand` that may write, told by the place of
/// each operation in `command`; `None` when it reports none. It proves nothing about what was
/// saved, and says so when the reply counts something written.
pub(crate) fn command_failure(
    command: &Document,
    reply: &Document,
    writes: Writes,
) -> Option<ExecuteError> {
    if writes == Writes::No {
        return None;
    }
    let bulk = command
        .keys()
        .next()
        .is_some_and(|name| name == "bulkWrite");
    let written = if bulk {
        bulk_written(reply)
    } else {
        documents_written(reply)
    };
    let (failed, known) = failures(reply, bulk);
    if failed == 0 {
        let concern = reply.get_document("writeConcernError").ok()?;
        return Some(concern_failure(concern, written));
    }
    let message = failed_message(command, failed, known.first().copied());
    let mut failure = match known.first() {
        Some((_, entry)) => entry_failure(entry),
        None => ExecuteError::database("bulkWrite", ""),
    };
    if let ExecuteError::Database { message: told, .. } = &mut failure {
        *told = message;
    }
    if !known.is_empty() {
        let lines = known.iter().take(DETAILED).map(|(index, entry)| {
            let text = entry.get_str("errmsg").unwrap_or_default();
            let short = match text.char_indices().nth(DETAIL_CHARS) {
                Some((end, _)) => format!("{}\u{2026}", &text[..end]),
                None => text.to_owned(),
            };
            match index {
                Some(index) => format!("operation {}: {short}", index + 1),
                None => short,
            }
        });
        failure = with_detail(failure, &lines.collect::<Vec<_>>().join("\n"));
    }
    Some(match written {
        Some(written) => after_writing(failure, &written),
        None => failure,
    })
}

/// A failed operation: its place in the command, from 0, and what the server says of it.
type FailedOp<'a> = (Option<usize>, &'a Document);

/// How many operations failed, and those the reply names. `bulkWrite` counts them in `nErrors`
/// and lists its results in a cursor, whose first batch can hold successes or lack the failure.
fn failures(reply: &Document, bulk: bool) -> (usize, Vec<FailedOp<'_>>) {
    let place = |entry: &Document, key: &str| {
        let index = entry.get(key).and_then(number)?;
        Some(index as usize)
    };
    let listed = reply
        .get_array("writeErrors")
        .map_or(&[][..], Vec::as_slice);
    if !listed.is_empty() {
        let entries = listed.iter().filter_map(Bson::as_document);
        let known = entries.map(|e| (place(e, "index"), e)).collect();
        return (listed.len(), known);
    }
    let failed = reply.get("nErrors").and_then(number).unwrap_or(0.0);
    if !bulk || failed <= 0.0 {
        return (0, Vec::new());
    }
    let batch = reply
        .get_document("cursor")
        .and_then(|cursor| cursor.get_array("firstBatch"));
    let entries = batch.into_iter().flatten().filter_map(Bson::as_document);
    let known = entries
        .filter(|e| e.get("ok").and_then(number) == Some(0.0))
        .map(|e| (place(e, "idx"), e))
        .collect();
    (failed as usize, known)
}

/// The sentence for `failed` failures of `command`, `first` being the first one the reply names.
/// An ordered command stops at its first failure, so there it tells what never ran.
fn failed_message(command: &Document, failed: usize, first: Option<FailedOp<'_>>) -> String {
    let total = ["documents", "updates", "deletes", "ops"]
        .iter()
        .find_map(|key| command.get_array(key).ok())
        .map(Vec::len);
    let of = total.map_or(String::new(), |total| format!(" of {total}"));
    let Some((index, entry)) = first else {
        return format!(
            "{failed}{of} operations failed; the server did not send the error in its first batch"
        );
    };
    let errmsg = entry.get_str("errmsg").unwrap_or_default();
    let (Some(index), Some(total)) = (index, total) else {
        return errmsg.to_owned();
    };
    let ordered = command.get("ordered") != Some(&Bson::Boolean(false));
    let place = index + 1;
    match total.saturating_sub(place) {
        _ if failed > 1 => {
            format!("{failed}{of} operations failed, the first is operation {place}: {errmsg}")
        }
        after if !ordered || after == 0 => format!("operation {place}{of} failed: {errmsg}"),
        after => {
            format!("operation {place}{of} failed, so the {after} after it did not run: {errmsg}")
        }
    }
}

/// `reply_failure` for a write method, with the proof when the reply shows that nothing was saved.
/// `updateMany` and `deleteMany` can change documents and still reply with no count, so without
/// a proof their failure says so.
pub(crate) fn write_failure(op: &MongoOp, reply: &Document) -> Option<ExecuteError> {
    let failure = reply_failure(reply)?;
    if refused_whole(op, reply) {
        return Some(failure.saving_nothing());
    }
    let MongoOp::Method { method, .. } = op else {
        return Some(failure);
    };
    let did = if *method == MongoMethod::UpdateMany {
        "the update may or may not have changed"
    } else if *method == MongoMethod::DeleteMany {
        "the delete may or may not have removed"
    } else {
        return Some(failure);
    };
    Some(if failure.write_unconfirmed() {
        failure
    } else {
        failure.doubting(&format!(
            "{did} some documents before it failed; check the data before running it again"
        ))
    })
}

/// Whether `reply`, an `ok: 1` one, proves that `op` saved nothing: it counts nothing written,
/// has no write concern error, and each of its errors has a code that is certain for `op`.
fn refused_whole(op: &MongoOp, reply: &Document) -> bool {
    let MongoOp::Method { method, command } = op else {
        return false;
    };
    if upserts(command) {
        return false;
    }
    let codes: &[i32] = if refuses_by_document(*method) {
        &DOCUMENT_REFUSED
    } else if *method == MongoMethod::UpdateMany && !evaluates_documents(command) {
        // The server parses the whole update before it changes a document.
        &[FAILED_TO_PARSE]
    } else {
        return false;
    };
    let none_written = reply.get("n").and_then(number) == Some(0.0) && rows_affected(reply) == 0;
    if !none_written || reply.contains_key("writeConcernError") {
        return false;
    }
    let Ok(errors) = reply.get_array("writeErrors") else {
        return false;
    };
    let listed = |entry: &Bson| {
        let code = entry.as_document().and_then(|e| e.get("code"));
        code.and_then(number)
            .is_some_and(|code| codes.contains(&(code as i32)))
    };
    !errors.is_empty() && errors.iter().all(listed)
}

/// The methods that change one document, or count each one they insert, so that an error with
/// nothing counted left nothing behind.
fn refuses_by_document(method: MongoMethod) -> bool {
    use MongoMethod::*;
    matches!(
        method,
        InsertOne | InsertMany | UpdateOne | ReplaceOne | DeleteOne
    )
}

/// Whether an `update` command computes something from each document, with a pipeline or in its
/// filter. Such an expression can fail to parse a value it reads after others were changed.
fn evaluates_documents(command: &Document) -> bool {
    let Ok(updates) = command.get_array("updates") else {
        return true;
    };
    updates.iter().any(|update| {
        let pipeline = update
            .as_document()
            .is_some_and(|u| u.get_array("u").is_ok());
        pipeline || holds_key(update, &EVALUATES)
    })
}

/// Whether an `update` or `findAndModify` command may upsert. The server then creates a missing
/// collection before it reads the rest of the update, so a refusal can leave that behind.
fn upserts(command: &Document) -> bool {
    let on = |d: &Document| {
        d.get("upsert")
            .is_some_and(|value| *value != Bson::Boolean(false))
    };
    let updates = command.get_array("updates").into_iter().flatten();
    on(command) || updates.filter_map(Bson::as_document).any(on)
}

/// Whether `value` has one of `keys` at any depth.
fn holds_key(value: &Bson, keys: &[&str]) -> bool {
    if let Bson::Document(document) = value {
        document
            .iter()
            .any(|(key, value)| keys.contains(&key.as_str()) || holds_key(value, keys))
    } else if let Bson::Array(items) = value {
        items.iter().any(|item| holds_key(item, keys))
    } else {
        false
    }
}

/// Which refusals of a whole command prove that it saved nothing.
#[derive(Clone, Copy)]
pub(crate) enum Proving {
    Nothing,
    /// That of the user, which the server gives before it runs a command.
    Unauthorized,
    /// That of the user, and those of the one document it changes.
    Document,
}

impl Proving {
    fn has(self, code: i32) -> bool {
        match self {
            Proving::Nothing => false,
            Proving::Unauthorized => code == UNAUTHORIZED,
            Proving::Document => code == UNAUTHORIZED || DOCUMENT_REFUSED.contains(&code),
        }
    }
}

/// The refusals that prove that `op` saved nothing. A `findOneAnd` method computes its projection
/// after it saved, and an upsert can create the collection first, so with either only the refusal
/// of the user is certain.
pub(crate) fn proving_refusals(op: &MongoOp) -> Proving {
    use MongoMethod::*;
    let MongoOp::Method { method, command } = op else {
        return Proving::Nothing;
    };
    let returns = matches!(
        method,
        FindOneAndUpdate | FindOneAndReplace | FindOneAndDelete
    );
    if returns && !command.contains_key("fields") && !upserts(command) {
        Proving::Document
    } else if returns || refuses_by_document(*method) {
        Proving::Unauthorized
    } else {
        Proving::Nothing
    }
}

/// Whether the server's `ok: 0` reply is a `proving` refusal, with no write concern error.
fn turned_down(reply: &Document, proving: Proving) -> bool {
    let code = reply.get("code").and_then(number);
    code.is_some_and(|code| proving.has(code as i32)) && !reply.contains_key("writeConcernError")
}

/// `turned_down` for the reply behind `e`; false when `e` is no command error or has none.
pub(crate) fn refused_with(e: &Error, proving: Proving) -> bool {
    matches!(&*e.kind, ErrorKind::Command(_))
        && e.server_response()
            .and_then(|reply| decode(reply).ok())
            .is_some_and(|reply| turned_down(&reply, proving))
}

fn with_detail(mut failure: ExecuteError, text: &str) -> ExecuteError {
    if let ExecuteError::Database { detail, .. } = &mut failure {
        detail.get_or_insert_with(|| text.to_owned());
    }
    failure
}

/// Code 50 is `Timeout`; 13 on `writes != No` in a read-only session is `ReadOnlyViolation`;
/// a network or selection failure is `SessionClosed`, or `SessionEnded` when a statement that may
/// write found no server and so was never sent; other commands are `Database`.
pub(crate) fn command_error(e: Error, writes: Writes, read_only: bool) -> ExecuteError {
    // Reads `e.kind`, not `e`, because `Error`'s `Display` dumps the server's reply as hex.
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "ErrorKind has too many variants to list; the rest share one arm"
    )]
    match &*e.kind {
        ErrorKind::Command(c) if c.code == MAX_TIME_EXPIRED => ExecuteError::Timeout,
        ErrorKind::Command(c) if c.code == UNAUTHORIZED && read_only && writes != Writes::No => {
            ExecuteError::read_only(c.message.clone())
        }
        ErrorKind::Command(c) => {
            ExecuteError::database(code_text(&c.code_name, c.code), c.message.clone())
        }
        // The driver gives this only when nothing went out: after a failed send, its retry reports
        // that first failure instead.
        ErrorKind::ServerSelection { .. } if writes != Writes::No => ExecuteError::SessionEnded {
            reason: "no MongoDB server could be reached, so the statement was not sent".to_owned(),
        },
        ErrorKind::Io(_)
        | ErrorKind::ServerSelection { .. }
        | ErrorKind::ConnectionPoolCleared { .. }
        | ErrorKind::Shutdown => ExecuteError::SessionClosed,
        // The server has acted by the time its reply fails to decode.
        ErrorKind::InvalidResponse { .. } | ErrorKind::Bson(_) if writes != Writes::No => {
            ExecuteError::database("driver", e.kind.to_string()).doubting(
                "the reply could not be read, so the write may or may not have been saved; check \
                 the data before running it again",
            )
        }
        other => ExecuteError::database("driver", other.to_string()),
    }
}

// `writeErrors` entries carry no `codeName`, so the decimal code stands in for it.
fn code_text(name: &str, code: i32) -> String {
    if name.is_empty() {
        code.to_string()
    } else {
        name.to_owned()
    }
}

// The server picks the numeric type of a count, and it may differ by version and size.
pub(super) fn number(value: &Bson) -> Option<f64> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Bson has too many variants to list; the rest share one arm"
    )]
    match value {
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(n) => Some(*n),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
