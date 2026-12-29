//! Running an import: a blocking reader thread turns the file into mapped batches, and the
//! async side inserts each one under a savepoint inside one transaction on a private session.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::mpsc;

use super::csv::{CsvRecords, field_value};
use super::insert::{BATCH_BYTES, Insert, column_named, insert_rows, row_error, rows_per_batch};
use super::json::{JsonRecords, KeyIndex, discover_columns, numeric_bool};
use super::mapping::binary;
use super::{Cell, ColumnMapping, FileFormat, MapError, NullMarker, ReadError, decode};
use crate::introspect::IntrospectError;
use crate::rowedit::{Applied, EditValue, NotEditable, Param, begin_statement, pin_session};
use crate::session::{CancelHandle, ConnectError, ExecuteError, Session, SessionOptions, connect};
use crate::workspace::{ConnectionConfig, Engine, Workspace};
use crate::{EditTarget, RelationRef, Secret};

/// What to import, from where, into which columns.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ImportRequest {
    /// The file read.
    pub path: PathBuf,
    /// How the file is read.
    pub format: FileFormat,
    /// The table filled.
    pub table: RelationRef,
    /// Which file column fills which table column.
    pub mapping: ColumnMapping,
    /// A JSON file's previewed columns, in key order; empty finds them as a preview would.
    /// CSV ignores them.
    pub columns: Vec<String>,
}

impl ImportRequest {
    /// A request to import `path` read as `format` into `table` through `mapping`.
    pub fn new(
        path: PathBuf,
        format: FileFormat,
        table: RelationRef,
        mapping: ColumnMapping,
    ) -> Self {
        Self {
            path,
            format,
            table,
            mapping,
            columns: Vec::new(),
        }
    }

    /// The same request over a JSON file's previewed `columns`.
    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = columns;
        self
    }
}

/// A running import's progress, shared with whoever may stop it. Clones share one state.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct ImportProgress {
    inner: Arc<Progress>,
}

#[derive(Debug, Default)]
struct Progress {
    sent: AtomicU64,
    cancelled: AtomicBool,
    /// The import's session while it can still be stopped; `cancel` and `finish` both hold
    /// this lock, so a cancel either reaches the import or lands after it has let go.
    handle: Mutex<Option<CancelHandle>>,
}

impl ImportProgress {
    /// A fresh progress: nothing sent, not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Rows in batches the database took.
    pub fn sent(&self) -> u64 {
        self.inner.sent.load(Ordering::Relaxed)
    }

    /// Stops the import: it rolls back and reports [`ImportError::Cancelled`]. A cancel after
    /// the import returned changes nothing.
    pub fn cancel(&self) {
        let handle = self.handle();
        self.inner.cancelled.store(true, Ordering::SeqCst);
        if let Some(h) = handle.as_ref() {
            h.cancel();
        }
    }

    /// Whether [`cancel`](Self::cancel) was called.
    pub fn cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn attach(&self, handle: CancelHandle) {
        *self.handle() = Some(handle);
    }

    pub(crate) fn add(&self, rows: u64) {
        self.inner.sent.fetch_add(rows, Ordering::Relaxed);
    }

    /// Under the same lock as `cancel`: drop the handle, then Err(Cancelled { sent }) if a
    /// cancel came first.
    pub(crate) fn finish(&self, sent: u64) -> Result<(), ImportError> {
        let mut handle = self.handle();
        *handle = None;
        if self.cancelled() {
            return Err(ImportError::Cancelled { sent });
        }
        Ok(())
    }

    fn handle(&self) -> std::sync::MutexGuard<'_, Option<CancelHandle>> {
        self.inner
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Why an import did not leave an open transaction.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The engine cannot write rows through Dbento.
    #[error("importing data is not available on this engine")]
    UnsupportedEngine,
    /// The relation cannot take rows in a transaction.
    #[error("the table cannot take an import: {reason}")]
    NotImportable {
        /// Why not.
        reason: NotEditable,
    },
    /// The mapping does not fit the file or the table.
    #[error(transparent)]
    Mapping(#[from] MapError),
    /// The file could not be opened, the options cannot read it, or the problem is the whole file's.
    #[error("{0}")]
    File(ReadError),
    /// The file holds no data record.
    #[error("the file has no data rows")]
    NoRows,
    /// The header line could not be read.
    #[error("the header (line {line}): {error}")]
    Header {
        /// The line the header starts on.
        line: u64,
        /// What went wrong.
        error: ReadError,
    },
    /// A record could not be read.
    #[error("record {record} (line {line}): {error}")]
    Read {
        /// The data record, counted from 1.
        record: u64,
        /// The line the record starts on.
        line: u64,
        /// What went wrong.
        error: ReadError,
    },
    /// The database refused the writes because the session is read-only.
    #[error("the connection is read-only, so nothing was imported")]
    ReadOnly,
    /// The database refused one record's value.
    #[error("record {record}{}: {message}", at_column(column.as_deref()))]
    Value {
        /// The data record, counted from 1.
        record: u64,
        /// The column the database named, if any.
        column: Option<String>,
        /// The database's message.
        message: String,
    },
    /// The database refused a batch without one record being found at fault.
    #[error("records {first} to {last} were refused together: {message}")]
    Batch {
        /// The batch's first data record.
        first: u64,
        /// The batch's last data record.
        last: u64,
        /// The database's message.
        message: String,
    },
    /// The database refused the import for another reason.
    #[error("{0}")]
    Database(String),
    /// The private session could not be opened.
    #[error(transparent)]
    Connect(#[from] ConnectError),
    /// BEGIN, a savepoint or a session setting failed.
    #[error("transaction control failed: {0}")]
    Session(ExecuteError),
    /// The table could not be described.
    #[error("the table could not be described: {0}")]
    Describe(IntrospectError),
    /// The import was stopped and rolled back.
    #[error("cancelled after {sent} rows were sent; nothing was imported")]
    Cancelled {
        /// Rows the database had taken when it stopped.
        sent: u64,
    },
}

/// `, column "n"` when a column is known, else nothing.
fn at_column(column: Option<&str>) -> String {
    column.map_or_else(String::new, |c| format!(", column \"{c}\""))
}

/// Describes `table` on a new session of `conn`, for choosing a mapping. Refuses an engine
/// that cannot edit rows and a relation no transaction can fill.
pub async fn describe(
    ws: &Workspace,
    conn: &ConnectionConfig,
    secret: Option<Secret>,
    options: SessionOptions,
    table: &RelationRef,
) -> Result<EditTarget, ImportError> {
    supported(conn.engine())?;
    let mut session = connect(ws, conn, secret, options).await?;
    let target = session.edit_target(table).await;
    let _ = session.close().await;
    let target = target.map_err(ImportError::Describe)?;
    importable(&target)?;
    Ok(target)
}

/// Inserts every record of `req.path` into `req.table` in one transaction on a new session of
/// `conn`, and returns it still open as [`Applied`] for the caller to commit or roll back.
/// On any error the transaction is rolled back and the session closed.
pub async fn import_file(
    ws: &Workspace,
    conn: &ConnectionConfig,
    secret: Option<Secret>,
    options: SessionOptions,
    req: ImportRequest,
    progress: &ImportProgress,
) -> Result<Applied, ImportError> {
    supported(conn.engine())?;
    let mut session = connect(ws, conn, secret, options).await?;
    progress.attach(session.cancel_handle());
    // Detaching re-checks the flag, so a cancel that lands after the last batch still
    // rolls the import back rather than being lost.
    let ran = run(&mut session, req, progress).await;
    let finished = progress.finish(progress.sent());
    match ran.and_then(|sent| finished.map(|()| sent)) {
        Ok(sent) => Ok(Applied::open(session, sent)),
        Err(e) => {
            // A lost connection rolls back on its own, so a failed ROLLBACK changes nothing.
            let _ = session.run_bound("ROLLBACK", &[]).await;
            let _ = session.close().await;
            Err(e)
        }
    }
}

fn supported(engine: Engine) -> Result<(), ImportError> {
    if engine.capabilities().edit_rows {
        Ok(())
    } else {
        Err(ImportError::UnsupportedEngine)
    }
}

/// A view or a keyless table may take rows; a sequence or a table that cannot roll back may not.
fn importable(target: &EditTarget) -> Result<(), ImportError> {
    match target.not_editable() {
        Some(
            reason @ (NotEditable::Sequence
            | NotEditable::NonTransactional { .. }
            | NotEditable::SystemVersioned),
        ) => Err(ImportError::NotImportable {
            reason: reason.clone(),
        }),
        Some(NotEditable::NoKey | NotEditable::View) | None => Ok(()),
    }
}

/// What the reader thread sends: the file's width once, then batches, then `Done` or the
/// error that ended the file. An empty file sends only `Done`.
pub(super) enum Msg {
    Width(usize),
    Chunk {
        first: u64,
        rows: Vec<Vec<Option<String>>>,
    },
    Failed(ImportError),
    Done,
}

/// The reader's next message. The channel closing before `Done` means the reader stopped
/// early (it panicked), which must not pass for the end of the file.
pub(super) async fn next_message(rx: &mut mpsc::Receiver<Msg>) -> Result<Msg, ImportError> {
    rx.recv().await.ok_or_else(|| {
        ImportError::File(ReadError::Io(
            "the file reader stopped before the end of the file".to_owned(),
        ))
    })
}

/// Everything up to the last batch: returns the rows sent with the transaction still open.
async fn run(
    session: &mut Session,
    req: ImportRequest,
    progress: &ImportProgress,
) -> Result<u64, ImportError> {
    let target = session
        .edit_target(&req.table)
        .await
        .map_err(ImportError::Describe)?;
    importable(&target)?;
    let engine = target.engine();
    let pairs = req.mapping.pairs();
    let indexes: Vec<usize> = pairs.iter().map(|(i, _)| *i).collect();
    let columns: Vec<String> = pairs.iter().map(|(_, c)| c.clone()).collect();
    // An unknown column counts as text here; `check` refuses it once the width is known.
    let fills: Vec<Fill> = columns
        .iter()
        .map(|name| match target.column(name) {
            Some(c) if binary(engine, c) => Fill::Binary,
            Some(c) if numeric_bool(engine, c) => Fill::NumericBool,
            _ => Fill::Text,
        })
        .collect();
    let per_batch = rows_per_batch(engine, columns.len());
    let rows = match req.format {
        FileFormat::Csv(options) => {
            let text = decode::open(&req.path, options.encoding).map_err(ImportError::File)?;
            Rows::Csv {
                records: CsvRecords::new(text.reader, &options)
                    .map_err(ImportError::File)?
                    .starting_at(text.start),
                header: options.header,
                null: options.null,
            }
        }
        FileFormat::Json(options) => {
            // A request built without a preview finds the columns the preview would have shown.
            let columns = if req.columns.is_empty() {
                let (path, scan) = (req.path.clone(), options.clone());
                tokio::task::spawn_blocking(move || discover_columns(&path, &scan))
                    .await
                    .map_err(|e| ImportError::File(ReadError::Io(e.to_string())))?
                    .map_err(ImportError::File)?
            } else {
                req.columns
            };
            let text = decode::open(&req.path, options.encoding).map_err(ImportError::File)?;
            Rows::Json {
                records: JsonRecords::new(text.reader, options.layout, text.start),
                keys: KeyIndex::new(&columns, &indexes, options.missing, options.extra),
                width: columns.len(),
            }
        }
    };

    // Two batches in flight bound the memory the reader can run ahead by.
    let (tx, mut rx) = mpsc::channel::<Msg>(2);
    let names = columns.clone();
    tokio::task::spawn_blocking(move || {
        read_batches(rows, &indexes, &fills, &names, per_batch, &tx);
    });

    match next_message(&mut rx).await? {
        Msg::Width(width) => req.mapping.check(&target, width)?,
        Msg::Failed(e) => return Err(e),
        Msg::Chunk { .. } | Msg::Done => return Err(ImportError::NoRows),
    }
    let mut msg = match next_message(&mut rx).await? {
        Msg::Done => return Err(ImportError::NoRows),
        other @ (Msg::Width(_) | Msg::Chunk { .. } | Msg::Failed(_)) => other,
    };
    let unstarted = |e| fail(e, progress, 0);
    pin_session(session, engine, target.pins())
        .await
        .map_err(unstarted)?;
    session
        .run_bound(begin_statement(engine, session.is_read_only()), &[])
        .await
        .map_err(unstarted)?;
    let mut sent = 0;
    loop {
        match msg {
            Msg::Chunk { first, rows } => {
                if progress.cancelled() {
                    return Err(ImportError::Cancelled { sent });
                }
                let n =
                    insert_batch(session, &target, &columns, first, &rows, progress, sent).await?;
                sent += n;
                progress.add(n);
            }
            Msg::Failed(e) => return Err(e),
            Msg::Done => return Ok(sent),
            Msg::Width(_) => {}
        }
        msg = next_message(&mut rx).await?;
    }
}

/// A file's records as cells per file column, whatever its format.
enum Rows {
    Csv {
        records: CsvRecords<Box<dyn Read + Send>>,
        header: bool,
        null: NullMarker,
    },
    Json {
        records: JsonRecords<Box<dyn Read + Send>>,
        keys: KeyIndex,
        width: usize,
    },
}

impl Rows {
    /// The next record's cells, or `None` at the end.
    fn next(&mut self) -> Option<Result<Vec<Cell>, ReadError>> {
        match self {
            Self::Csv { records, null, .. } => Some(records.next_record()?.map(|r| {
                r.fields
                    .into_iter()
                    .map(|f| field_value(f, null).map_or(Cell::Null, Cell::Text))
                    .collect()
            })),
            Self::Json { records, keys, .. } => {
                Some(records.next_record()?.and_then(|r| keys.row(r.entries)))
            }
        }
    }

    /// The line of the record being read, or last read.
    fn line(&self) -> u64 {
        match self {
            Self::Csv { records, .. } => records.line(),
            Self::Json { records, .. } => records.line(),
        }
    }

    /// Whether the first record is a header rather than data.
    fn has_header(&self) -> bool {
        match self {
            Self::Csv { header, .. } => *header,
            Self::Json { .. } => false,
        }
    }

    /// The file's width given its first record, and whether that record is a header.
    fn opening(&self, first: &[Cell]) -> (usize, bool) {
        match self {
            Self::Csv { .. } => (first.len(), self.has_header()),
            Self::Json { width, .. } => (*width, false),
        }
    }
}

/// The reader thread: sends the file's width, then the mapped records in batches of at most
/// `per_batch` rows or about `BATCH_BYTES` of text, then `Done`. Stops when the receiver is
/// gone, or after the width when the mapping reaches past it.
fn read_batches(
    mut records: Rows,
    indexes: &[usize],
    fills: &[Fill],
    columns: &[String],
    per_batch: usize,
    tx: &mpsc::Sender<Msg>,
) {
    let mut record = 0u64;
    // A whole-file fault is reported as the preview reports it, without a record or line.
    let failed = |record: u64, line: u64, error: ReadError| {
        Msg::Failed(if error.is_whole_file() {
            ImportError::File(error)
        } else {
            ImportError::Read {
                record,
                line,
                error,
            }
        })
    };
    // The header, or the first data record, gives the width; a header is not a record.
    let mut pending = None;
    let first = records.next();
    let width = match first {
        None => {
            let _ = tx.blocking_send(Msg::Done);
            return;
        }
        Some(Err(error)) => {
            let line = records.line();
            let msg = if records.has_header() {
                Msg::Failed(ImportError::Header { line, error })
            } else {
                failed(1, line, error)
            };
            let _ = tx.blocking_send(msg);
            return;
        }
        Some(Ok(cells)) => {
            let (width, header) = records.opening(&cells);
            if !header {
                pending = Some(cells);
            }
            width
        }
    };
    if tx.blocking_send(Msg::Width(width)).is_err() || indexes.iter().any(|&i| i >= width) {
        return;
    }
    let mut rows = Vec::new();
    let mut bytes = 0;
    let mut first = 1;
    loop {
        let cells = match pending.take() {
            Some(cells) => cells,
            None => match records.next() {
                None => break,
                Some(Ok(cells)) => cells,
                Some(Err(e)) => {
                    let _ = tx.blocking_send(failed(record + 1, records.line(), e));
                    return;
                }
            },
        };
        record += 1;
        let row = match mapped(cells, indexes, fills, columns) {
            Ok(row) => row,
            Err(e) => {
                let _ = tx.blocking_send(failed(record, records.line(), e));
                return;
            }
        };
        bytes += row.iter().flatten().map(String::len).sum::<usize>();
        rows.push(row);
        if rows.len() >= per_batch || bytes >= BATCH_BYTES {
            let chunk = Msg::Chunk {
                first,
                rows: std::mem::take(&mut rows),
            };
            if tx.blocking_send(chunk).is_err() {
                return;
            }
            first = record + 1;
            bytes = 0;
        }
    }
    if !rows.is_empty() && tx.blocking_send(Msg::Chunk { first, rows }).is_err() {
        return;
    }
    let _ = tx.blocking_send(Msg::Done);
}

/// How a target column takes a file cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fill {
    /// As text; a bool reads `true`/`false`.
    Text,
    /// As text; a bool reads `1`/`0`.
    NumericBool,
    /// As `\x` hex, passed on as its digits; anything else is refused.
    Binary,
}

/// The record cut to the mapped file columns in mapping order, each cell taken as `fills[k]`
/// says. Fails on the first binary value that is not `\x` hex, naming `columns[k]`.
pub(super) fn mapped(
    cells: Vec<Cell>,
    indexes: &[usize],
    fills: &[Fill],
    columns: &[String],
) -> Result<Vec<Option<String>>, ReadError> {
    // A file column's last use takes its cell; earlier uses clone it, so each target column
    // still sees the raw cell and spells a bool its own way.
    let mut taken = vec![false; cells.len()];
    let mut is_last = vec![false; indexes.len()];
    for (k, &i) in indexes.iter().enumerate().rev() {
        if let Some(seen) = taken.get_mut(i) {
            is_last[k] = !*seen;
            *seen = true;
        }
    }
    let mut cells: Vec<Option<Cell>> = cells.into_iter().map(Some).collect();
    indexes
        .iter()
        .zip(&is_last)
        .zip(fills.iter().zip(columns))
        .map(|((&i, &last), (&fill, column))| {
            let cell = if last {
                cells.get_mut(i).and_then(Option::take)
            } else {
                cells.get(i).cloned().flatten()
            };
            let Some(cell) = cell else { return Ok(None) };
            let invalid = || ReadError::InvalidHex {
                column: column.clone(),
            };
            Ok(Some(match (cell, fill) {
                (Cell::Null, _) => return Ok(None),
                (Cell::Text(text), Fill::Binary) => hex_digits(text).ok_or_else(invalid)?,
                (Cell::Bool(_), Fill::Binary) => return Err(invalid()),
                (Cell::Text(text), Fill::Text | Fill::NumericBool) => text,
                (Cell::Bool(b), Fill::NumericBool) => if b { "1" } else { "0" }.to_owned(),
                (Cell::Bool(b), Fill::Text) => b.to_string(),
            }))
        })
        .collect()
}

/// The digits of `\x` hex text, or `None` when anything but an even run of hex digits follows
/// the prefix. The database's own decoder turns bad hex into NULL, so this is the only guard.
fn hex_digits(mut text: String) -> Option<String> {
    let digits = text.strip_prefix("\\x")?;
    let even = digits.len() % 2 == 0;
    (even && digits.bytes().all(|b| b.is_ascii_hexdigit())).then(|| text.split_off(2))
}

/// A refusal of a batch's values, as opposed to a failure of the session. `code` is the
/// database's error code, empty when the statement itself succeeded.
struct Refusal {
    code: String,
    message: String,
}

/// Inserts one batch under a savepoint and returns its row count.
async fn insert_batch(
    session: &mut Session,
    target: &EditTarget,
    columns: &[String],
    first: u64,
    rows: &[Vec<Option<String>>],
    progress: &ImportProgress,
    sent: u64,
) -> Result<u64, ImportError> {
    let n = rows.len() as u64;
    session
        .run_bound("SAVEPOINT dbento_import", &[])
        .await
        .map_err(|e| fail(e, progress, sent))?;
    let insert = insert_rows(target, columns, rows);
    if let Some(refusal) = attempt(session, &insert, n, progress, sent).await? {
        let found = replay(session, target, columns, first, rows, progress, sent).await;
        return Err(found.unwrap_or(ImportError::Batch {
            first,
            last: first + n - 1,
            message: refusal.message,
        }));
    }
    session
        .run_bound("RELEASE SAVEPOINT dbento_import", &[])
        .await
        .map_err(|e| fail(e, progress, sent))?;
    Ok(n)
}

/// After a batch is refused: undoes it, then inserts its rows again one at a time, each under
/// its own savepoint, so the first row refused alone names its record and column. `None` when
/// every row passes alone. A cancel wins throughout.
async fn replay(
    session: &mut Session,
    target: &EditTarget,
    columns: &[String],
    first: u64,
    rows: &[Vec<Option<String>>],
    progress: &ImportProgress,
    sent: u64,
) -> Option<ImportError> {
    if progress.cancelled() {
        return Some(ImportError::Cancelled { sent });
    }
    if let Err(e) = session
        .run_bound("ROLLBACK TO SAVEPOINT dbento_import", &[])
        .await
    {
        return Some(fail(e, progress, sent));
    }
    for (record, row) in (first..).zip(rows) {
        if let Err(e) = session.run_bound("SAVEPOINT dbento_row", &[]).await {
            return Some(fail(e, progress, sent));
        }
        let insert = insert_rows(target, columns, std::slice::from_ref(row));
        let step = match attempt(session, &insert, 1, progress, sent).await {
            Err(e) => return Some(e),
            Ok(step) => step,
        };
        // A refused row's savepoint goes first: on Postgres nothing else runs until it is undone.
        let undo = if step.is_some() {
            "ROLLBACK TO SAVEPOINT dbento_row"
        } else {
            "RELEASE SAVEPOINT dbento_row"
        };
        if let Err(e) = session.run_bound(undo, &[]).await {
            return Some(fail(e, progress, sent));
        }
        if progress.cancelled() {
            return Some(ImportError::Cancelled { sent });
        }
        if let Some(Refusal { code, message }) = step {
            let column = match column_named(&message, target.relation().name(), columns) {
                Some(column) => Some(column),
                None => locate(session, target, columns, row, &code).await,
            };
            if progress.cancelled() {
                return Some(ImportError::Cancelled { sent });
            }
            return Some(ImportError::Value {
                record,
                column,
                message,
            });
        }
    }
    None
}

/// The column of a row Postgres refused with a data exception (SQLSTATE class 22) whose
/// message names none: each non-NULL cell is cast alone to the column's declared type, size
/// modifier included, under a savepoint, and the first cell the column would refuse names it.
async fn locate(
    session: &mut Session,
    target: &EditTarget,
    columns: &[String],
    row: &[Option<String>],
    code: &str,
) -> Option<String> {
    if session.engine() != Engine::Postgres || !code.starts_with("22") {
        return None;
    }
    for (name, cell) in columns.iter().zip(row) {
        let (Some(text), Some(column)) = (cell, target.column(name)) else {
            continue;
        };
        session
            .run_bound("SAVEPOINT dbento_probe", &[])
            .await
            .ok()?;
        // The outer cast keeps the answer a text column whatever the type, as Postgres
        // `query_bound` reads every column as text.
        let probe = format!("SELECT ($1::text::{})::text", column.meta().type_name());
        let refused = match session
            .query_bound(&probe, &[Param::Text(text.clone())])
            .await
        {
            Err(ExecuteError::Database { code, .. }) => code.starts_with("22"),
            Err(_) => true,
            Ok(rows) => cut_short(column.cast_type(), text, &rows),
        };
        let undo = if refused {
            "ROLLBACK TO SAVEPOINT dbento_probe"
        } else {
            "RELEASE SAVEPOINT dbento_probe"
        };
        session.run_bound(undo, &[]).await.ok()?;
        if refused {
            return Some(name.clone());
        }
    }
    None
}

/// Whether an explicit cast to a sized string or bit type cut or padded `text` where storing
/// it would have failed: a store into a string type drops only trailing spaces, and one into a
/// bit type keeps the length exactly, so the two differ when their right-trimmed texts do.
fn cut_short(cast_type: &str, text: &str, rows: &[Vec<EditValue>]) -> bool {
    // Bit input may also be hex or prefixed, which casts to different digits without a cut.
    let binary = !text.is_empty() && text.bytes().all(|b| b == b'0' || b == b'1');
    let sized = match cast_type.replace('"', "").as_str() {
        "pg_catalog.varchar" | "pg_catalog.bpchar" => true,
        "pg_catalog.bit" | "pg_catalog.varbit" => binary,
        _ => false,
    };
    let cast = match rows.first().and_then(|row| row.first()) {
        Some(EditValue::Text(cast)) => cast.as_str(),
        _ => return false,
    };
    sized && cast.trim_end_matches(' ') != text.trim_end_matches(' ')
}

/// Runs one INSERT. A value refusal, a MySQL Warning or Error row, or a row count other than
/// `expected` is a [`Refusal`]; any other failure ends the import.
async fn attempt(
    session: &mut Session,
    insert: &Insert,
    expected: u64,
    progress: &ImportProgress,
    sent: u64,
) -> Result<Option<Refusal>, ImportError> {
    let engine = session.engine();
    match session.run_bound(&insert.sql, &insert.params).await {
        Err(ExecuteError::Database {
            code,
            sqlstate,
            message,
            ..
        }) if row_error(engine, &code, sqlstate.as_deref()) => Ok(Some(Refusal { code, message })),
        Err(e) => Err(fail(e, progress, sent)),
        Ok(inserted) => {
            let warnings = session
                .bound_warnings()
                .await
                .map_err(|e| fail(e, progress, sent))?;
            Ok(
                statement_refusal(inserted, expected, &warnings).map(|message| Refusal {
                    code: String::new(),
                    message,
                }),
            )
        }
    }
}

/// Why a statement that ran still refused its rows: any Warning or Error row among
/// `(level, message)` warnings (Notes pass), else a row count other than `expected`.
pub(super) fn statement_refusal(
    inserted: u64,
    expected: u64,
    warnings: &[(String, String)],
) -> Option<String> {
    let failures: Vec<&str> = warnings
        .iter()
        .filter(|(level, _)| level == "Warning" || level == "Error")
        .map(|(_, message)| message.as_str())
        .collect();
    if !failures.is_empty() {
        return Some(failures.join("; "));
    }
    (inserted != expected).then(|| format!("{inserted} rows were inserted, expected {expected}"))
}

/// The import error for a failed statement; a cancel wins over whatever the statement reported.
fn fail(e: ExecuteError, progress: &ImportProgress, sent: u64) -> ImportError {
    if progress.cancelled() {
        return ImportError::Cancelled { sent };
    }
    match e {
        ExecuteError::Cancelled => ImportError::Cancelled { sent },
        ExecuteError::ReadOnlyViolation { .. } => ImportError::ReadOnly,
        ExecuteError::Database { message, .. } => ImportError::Database(message),
        other @ (ExecuteError::Timeout
        | ExecuteError::Unsupported { .. }
        | ExecuteError::Unreadable { .. }
        | ExecuteError::TransactionControl { .. }
        | ExecuteError::SessionClosed
        | ExecuteError::WriteUnconfirmed
        | ExecuteError::StoppedAtDrainCap
        | ExecuteError::ReadOnlyEscaped
        | ExecuteError::Syntax { .. }
        | ExecuteError::ResultExpired
        | ExecuteError::StopPending { .. }
        | ExecuteError::SessionEnded { .. }
        | ExecuteError::AnswerLost { .. }
        | ExecuteError::IncompleteResult { .. }
        | ExecuteError::UnboundParameters { .. }) => ImportError::Session(other),
    }
}
