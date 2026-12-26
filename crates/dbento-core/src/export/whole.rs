//! Whole-result export: re-running a result's statement under database-enforced read-only and
//! streaming every row to a temp file beside the destination, renamed over it only on success.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tempfile::NamedTempFile;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::RowWritten;
use super::{ExportError, ExportFormat, ExportOptions, ExportRefusal, ExportSummary, ExportWriter};
use crate::session::ReadOnlyMode;
use crate::{
    CancelHandle, CellRef, Classification, ColumnInfo, Engine, ExecuteError, Limits, ParamValues,
    ReadOnlyEnforcement, ResultBatch, Session, Writes,
};

mod count;
pub use count::{CountError, CountJob, CountRefusal, CountSummary, count_statement, result_count};

/// Whether a whole-result export may re-run a statement.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// The re-run is offered.
    Offered,
    /// The statement writes, so it is never re-run.
    Writes,
    /// The session cannot hold the re-run to read-only.
    NotEnforced,
}

/// Whether a whole-result export of a statement classified `writes` can run on a session of
/// `engine` at read-only `enforcement` (`None` = writable).
pub fn whole_result_export(
    engine: Engine,
    enforcement: Option<ReadOnlyEnforcement>,
    writes: Writes,
) -> Availability {
    // The key-value and object stores hold the re-run to their driver's own request gate at
    // every level, so only the classification decides; one they cannot classify never runs.
    let enforced = match engine {
        Engine::Redis | Engine::Dynamodb | Engine::S3 => {
            return match writes {
                Writes::No => Availability::Offered,
                Writes::Yes => Availability::Writes,
                Writes::Unknown => Availability::NotEnforced,
            };
        }
        // MySQL's driver fences the re-run at every level: a read-only session in its own fence,
        // a writable one in a read-only transaction, so best effort gets no less than writable.
        Engine::Mysql => true,
        Engine::Postgres | Engine::Sqlite | Engine::Duckdb => {
            matches!(enforcement, None | Some(ReadOnlyEnforcement::Database))
        }
        Engine::Mssql | Engine::Mongodb | Engine::Surrealdb | Engine::Libsql => {
            enforcement == Some(ReadOnlyEnforcement::Database)
        }
    };
    match (enforced, writes) {
        (false, Writes::No | Writes::Yes | Writes::Unknown) => Availability::NotEnforced,
        (true, Writes::Yes) => Availability::Writes,
        (true, Writes::No | Writes::Unknown) => Availability::Offered,
    }
}

/// Stops a whole-result export: the flag stops it between batches, and while an export has it
/// armed, the session's running statement is cancelled on the server too.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct ExportCancel {
    inner: Arc<CancelState>,
}

#[derive(Default)]
struct CancelState {
    flag: AtomicBool,
    handle: Mutex<Option<CancelHandle>>,
}

impl ExportCancel {
    /// A cancel nothing has fired yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the flag and, once armed, cancels the running statement on the server.
    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.slot().as_ref() {
            handle.cancel();
        }
    }

    /// Whether `cancel` has been called.
    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    /// Aims later cancels at `handle`; the flag is read under the lock, so a cancel racing
    /// the arm still reaches the server.
    fn arm(&self, handle: CancelHandle) {
        let mut slot = self.slot();
        if self.is_cancelled() {
            handle.cancel();
        }
        *slot = Some(handle);
    }

    fn disarm(&self) {
        *self.slot() = None;
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<CancelHandle>> {
        self.inner
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Disarms the cancel however the export ends, a dropped future included, so a late cancel
/// never reaches a later statement.
struct Disarm<'a>(&'a ExportCancel);

impl Drop for Disarm<'_> {
    fn drop(&mut self) {
        self.0.disarm();
    }
}

/// One statement to re-run and the file to stream its rows to.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ExportJob {
    sql: String,
    format: ExportFormat,
    path: PathBuf,
    options: ExportOptions,
    expect: Option<Vec<String>>,
    params: ParamValues,
    no_clobber: bool,
    private: bool,
    cut: Option<PathBuf>,
    refuse_categories: &'static [&'static str],
    refuse_object_reads: bool,
    #[cfg(test)]
    sheet_rows: Option<(u32, u32)>,
    #[cfg(test)]
    room: Option<u64>,
}

impl ExportJob {
    /// Exports `sql`'s rows as `format` to `path`.
    pub fn new(
        sql: impl Into<String>,
        format: ExportFormat,
        path: impl Into<PathBuf>,
        options: ExportOptions,
    ) -> Self {
        Self {
            sql: sql.into(),
            format,
            path: path.into(),
            options,
            expect: None,
            params: ParamValues::default(),
            no_clobber: false,
            private: false,
            cut: None,
            refuse_categories: &[],
            refuse_object_reads: false,
            #[cfg(test)]
            sheet_rows: None,
            #[cfg(test)]
            room: None,
        }
    }

    /// The column names an INSERT target was built for; a re-run with other names is
    /// `ColumnsChanged`.
    pub fn expect_columns(mut self, names: Vec<String>) -> Self {
        self.expect = Some(names);
        self
    }

    /// The values the result's run bound; the re-run binds those its statement takes and
    /// ignores the rest. Empty binds nothing.
    pub fn with_params(mut self, params: ParamValues) -> Self {
        self.params = params;
        self
    }

    /// Never replaces an existing file: a destination already taken is `Io(AlreadyExists)`.
    pub fn no_clobber(mut self) -> Self {
        self.no_clobber = true;
        self
    }

    /// The file is created owner-only (0600 on Unix), never taking an existing file's mode.
    pub fn private(mut self) -> Self {
        self.private = true;
        self
    }

    /// Stops after `rows` rows or `bytes` bytes, each cut at a row boundary.
    pub fn with_caps(mut self, rows: u64, bytes: u64) -> Self {
        self.options = self.options.with_caps(Some(rows), Some(bytes));
        self
    }

    /// A result cut by a cap commits to `path` instead of the job's own path.
    pub fn cut_to(mut self, path: impl Into<PathBuf>) -> Self {
        self.cut = Some(path.into());
        self
    }

    /// Refuses a command whose server ACL categories include any of `categories`.
    pub fn refuse_categories(mut self, categories: &'static [&'static str]) -> Self {
        self.refuse_categories = categories;
        self
    }

    /// Refuses an S3 script that reads an object's content (`cat`), before any request.
    pub fn refuse_object_reads(mut self) -> Self {
        self.refuse_object_reads = true;
        self
    }

    /// Test seam: the XLSX sheet's row count and the workbook's sheet count, passed to
    /// `ExportWriter::set_xlsx_sheet_rows` and `set_xlsx_sheets`.
    #[cfg(test)]
    pub(crate) fn with_sheet_limits(mut self, rows: u32, sheets: u32) -> Self {
        self.sheet_rows = Some((rows, sheets));
        self
    }

    /// Test seam: the bytes the temp file takes before a write fails as a full disk.
    #[cfg(test)]
    pub(crate) fn with_room(mut self, bytes: u64) -> Self {
        self.room = Some(bytes);
        self
    }
}

/// Rows written so far by a running export.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub struct ExportProgress {
    /// Rows handed to the writer.
    pub rows: u64,
}

/// Progress goes out on the first batch, then at most this often.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// Re-runs `job`'s one statement read-only on `session` and streams every row to its file,
/// which appears only once every row is written; any other end leaves the destination as it
/// was. The session is settled and its read-only mode undone before the file is committed.
pub async fn export_statement(
    session: &mut Session,
    job: ExportJob,
    cancel: &ExportCancel,
    progress: &(dyn Fn(ExportProgress) + Send + Sync),
) -> Result<ExportSummary, ExportError> {
    let server = session.cancel_handle();
    cancel.arm(server.clone());
    let _disarm = Disarm(cancel);
    let mode = session.begin_read_only().await?;
    let want = Want::File(&job);
    let pumped = pump(
        session,
        &job.sql,
        &job.params,
        want,
        &mode,
        cancel,
        &server,
        progress,
    )
    .await;
    // The session is made whole before the file can appear.
    let lost = told_first(&pumped, restore(session, mode).await);
    let Pumped { sink, rows, end } = match (pumped, lost) {
        (Ok(pumped), None) => pumped,
        (Ok(pumped), Some(e)) => {
            pumped.discard().await;
            return Err(ExportError::SessionLost(e));
        }
        (Err(_), Some(e)) => return Err(ExportError::SessionLost(e)),
        (Err(e), None) => return Err(e),
    };
    let Sink::File { tx, writer, .. } = sink else {
        return Err(ExportError::Cancelled { rows });
    };
    let extra_results = match end {
        End::Finished { extra_results } => extra_results,
        End::Full => 0,
        End::WriterGone => {
            drop(tx);
            return Err(written(writer, rows)
                .await
                .err()
                .unwrap_or(ExportError::Cancelled { rows }));
        }
        End::Cancelled => {
            discard(tx, writer).await;
            return Err(ExportError::Cancelled { rows });
        }
        End::Failed(e) => {
            discard(tx, writer).await;
            return Err(failed(e, cancel, rows));
        }
    };
    if cancel.is_cancelled() {
        discard(tx, writer).await;
        return Err(ExportError::Cancelled { rows });
    }
    // A writer that already failed has dropped its receiver; its own error is the answer.
    let _ = tx.send(ToWriter::Commit).await;
    drop(tx);
    let mut summary = written(writer, rows).await?;
    summary.extra_results = extra_results;
    Ok(summary)
}

/// Settles `session` and undoes its read-only `mode`, returning the error that lost the
/// session, if either step lost it. A wrapper's ROLLBACK is owed until the settle, SQLite's
/// query_only and MySQL's read-only variable until the restore; the caller reopens a lost one.
async fn restore(session: &mut Session, mode: ReadOnlyMode) -> Option<ExecuteError> {
    let settled = session.settle().await;
    let restored = session.end_read_only(mode).await;
    match (settled, restored) {
        (Err(e), _) if e.closes_session() => Some(e),
        (_, Err(e)) => Some(e),
        (Ok(()) | Err(_), Ok(())) => None,
    }
}

/// The error to tell of a session lost as `lost`. A statement that left its read-only transaction
/// closed the session itself, so the settle finds only a closed one and the escape is told instead.
fn told_first(
    pumped: &Result<Pumped, ExportError>,
    lost: Option<ExecuteError>,
) -> Option<ExecuteError> {
    let met = match pumped {
        Ok(Pumped {
            end: End::Failed(e),
            ..
        })
        | Err(ExportError::SessionLost(e) | ExportError::Execute(e)) => Some(e),
        Ok(_) | Err(_) => None,
    };
    match met {
        Some(ExecuteError::ReadOnlyEscaped) => Some(ExecuteError::ReadOnlyEscaped),
        _ => lost,
    }
}

/// How the pump stopped feeding its sink.
enum End {
    /// The statement's last row was sent.
    Finished { extra_results: u32 },
    /// The writer's sheet is full; what fits is committed.
    Full,
    /// The writer failed and dropped its end of the channel.
    WriterGone,
    /// The cancel flag was seen between batches.
    Cancelled,
    /// The statement failed mid-stream.
    Failed(ExecuteError),
}

/// Where the pump's batches go.
enum Sink {
    /// A writer streaming to a temp file, which it holds until `Commit` or a hang-up; `full`
    /// is raised once its sheet takes no more rows.
    File {
        tx: mpsc::Sender<ToWriter>,
        writer: JoinHandle<Result<ExportSummary, ExportError>>,
        full: Arc<AtomicBool>,
    },
    /// A counter: the loop's row tally is the answer, so each batch is dropped as it arrives.
    Count,
    /// A scalar count: the statement's one cell is the answer.
    Scalar(Scalar),
}

/// What a scalar count has read so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scalar {
    /// No row yet.
    Empty,
    /// The sole cell of the sole row, a non-negative whole number.
    Value(u64),
    /// Anything else: another row, another column, or a cell that is no count.
    NotACount,
}

impl Scalar {
    /// The state after `batch`: only one row of one column holding a `u64` is a count.
    fn read(self, batch: &ResultBatch) -> Self {
        match (self, batch.len()) {
            (state, 0) => state,
            (Scalar::Empty, 1) if batch.column_count() == 1 => match batch.cell(0, 0) {
                CellRef::Text(t) => t.parse().map_or(Scalar::NotACount, Scalar::Value),
                CellRef::Null | CellRef::Bytes(_) => Scalar::NotACount,
            },
            _ => Scalar::NotACount,
        }
    }
}

impl Sink {
    /// Whether the sink takes no more rows, so what it has is the answer.
    fn is_full(&self) -> bool {
        match self {
            Sink::File { full, .. } => full.load(Ordering::SeqCst),
            Sink::Count | Sink::Scalar(_) => false,
        }
    }

    /// Hands `batch` on; false when the sink has gone away.
    async fn feed(&mut self, batch: ResultBatch) -> bool {
        match self {
            Sink::File { tx, .. } => tx.send(ToWriter::Rows(Box::new(batch))).await.is_ok(),
            Sink::Count => true,
            Sink::Scalar(state) => {
                *state = state.read(&batch);
                true
            }
        }
    }
}

/// A pumped statement and the sink that still holds what it was fed.
struct Pumped {
    sink: Sink,
    rows: u64,
    end: End,
}

impl Pumped {
    async fn discard(self) {
        match self.sink {
            Sink::File { tx, writer, .. } => discard(tx, writer).await,
            Sink::Count | Sink::Scalar(_) => {}
        }
    }
}

/// Hangs up on the writer and waits for it, so its temp file is gone before the export ends.
async fn discard(
    tx: mpsc::Sender<ToWriter>,
    writer: JoinHandle<Result<ExportSummary, ExportError>>,
) {
    drop(tx);
    let _ = written(writer, 0).await;
}

/// The writer's answer; a panic in it is the caller's panic.
async fn written(
    writer: JoinHandle<Result<ExportSummary, ExportError>>,
    rows: u64,
) -> Result<ExportSummary, ExportError> {
    match writer.await {
        Ok(result) => result,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => Err(ExportError::Cancelled { rows }),
    }
}

/// What a re-run wants done with its rows, turned into a `Sink` once its columns are known.
enum Want<'a> {
    /// Write every row to the job's file.
    File(&'a ExportJob),
    /// Count the rows and keep none of them, or with `scalar` read the count from the
    /// statement's one cell.
    Count { scalar: bool },
}

/// Runs `sql` with `params` in `mode` and feeds its batches to the sink `want` asks for.
/// Everything that would refuse the statement is checked before it runs; the script is
/// dropped before returning.
#[allow(clippy::too_many_arguments)] // the re-run's text and binds are shared by every want
async fn pump(
    session: &mut Session,
    sql: &str,
    params: &ParamValues,
    want: Want<'_>,
    mode: &ReadOnlyMode,
    cancel: &ExportCancel,
    server: &CancelHandle,
    progress: &(dyn Fn(ExportProgress) + Send + Sync),
) -> Result<Pumped, ExportError> {
    // SQLite applies some pragmas while preparing, before any check below could refuse one;
    // only a lone row-returning pragma read of the allowlist is prepared at all.
    if session.engine() == Engine::Sqlite && names_pragma(sql) && !pragma_admitted(sql) {
        return Err(ExportError::Refused(ExportRefusal::NoColumns));
    }
    // An object's content is refused from the text alone, so no request reaches the store.
    if let Want::File(job) = &want
        && job.refuse_object_reads
        && session.engine() == Engine::S3
        && names_object_read(sql)
    {
        return Err(ExportError::Refused(ExportRefusal::ObjectRead));
    }
    let binds = matches!(session.engine(), Engine::Postgres | Engine::Sqlite);
    #[cfg(feature = "duckdb")]
    let on_duckdb = session.engine() == Engine::Duckdb;
    let mut script = session.read_only_script(sql, mode, params);
    let mut pending = match script.next().await {
        None => return Err(ExportError::Refused(ExportRefusal::NotOneStatement)),
        Some(Err(e)) => return Err(failed(e, cancel, 0)),
        Some(Ok(pending)) => pending,
    };
    if !pending.is_last().await {
        return Err(ExportError::Refused(ExportRefusal::NotOneStatement));
    }
    // Settings outlive the rollback and preparing runs all but the last statement, so the text
    // judged is the very one to be prepared; the user's can read otherwise with its blank pieces.
    // What a query calls only its plan tells, which the worker judges.
    #[cfg(feature = "duckdb")]
    let duck = on_duckdb.then(|| crate::duckdb::rerun(pending.sql()));
    #[cfg(feature = "duckdb")]
    if let Some(duck) = duck {
        if duck.statements > 1 {
            return Err(ExportError::Refused(ExportRefusal::NotOneStatement));
        }
        if duck.lead == crate::duckdb::Lead::Session {
            return Err(ExportError::Refused(ExportRefusal::NoColumns));
        }
    }
    let class = pending.classification();
    if let Want::File(job) = &want
        && let Some(category) = refused_category(class, job.refuse_categories)
    {
        return Err(ExportError::Refused(ExportRefusal::Category(category)));
    }
    if class.writes == Writes::Yes {
        return Err(ExportError::Refused(ExportRefusal::Writes));
    }
    // A read-only transaction still lets DuckDB write files and change settings, so a statement
    // that is not a query by its first word is never tried.
    #[cfg(feature = "duckdb")]
    if duck.is_some_and(|d| d.lead == crate::duckdb::Lead::Other) {
        return Err(ExportError::Refused(ExportRefusal::NoColumns));
    }
    // A gated store's ACL may admit a command Dbento cannot classify; the export never runs one.
    if class.writes == Writes::Unknown && matches!(mode, ReadOnlyMode::Gated) {
        return Err(ExportError::Refused(ExportRefusal::NotEnforced));
    }
    // A statement without columns never runs: SQLite's query_only still lets BEGIN, ATTACH
    // and PRAGMA query_only = 0 change the user's session.
    if class.transaction_control || pending.column_count() == Some(0) {
        return Err(ExportError::Refused(ExportRefusal::NoColumns));
    }
    // Values the engine would silently drop would export other rows than the result showed.
    if !binds && !params.is_empty() {
        return Err(ExportError::Refused(ExportRefusal::ParamsUnsupported));
    }
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled { rows: 0 });
    }
    let mut stream = pending
        .execute(Limits::default())
        .await
        .map_err(|e| failed(e, cancel, 0))?;
    let columns = stream.columns().to_vec();
    // An engine that cannot count columns before the run, on a database-enforced read-only
    // session, is only told here.
    if columns.is_empty() {
        return Err(ExportError::Refused(ExportRefusal::NoColumns));
    }
    let mut sink = match want {
        Want::File(job) => {
            if let (ExportFormat::Insert(_), Some(expect)) = (&job.format, &job.expect)
                && !columns
                    .iter()
                    .map(ColumnInfo::name)
                    .eq(expect.iter().map(String::as_str))
            {
                server.cancel();
                return Err(ExportError::Refused(ExportRefusal::ColumnsChanged));
            }
            let full = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::channel(2);
            let file = WriteFile {
                format: job.format.clone(),
                columns,
                options: job.options.clone(),
                dest: job.path.clone(),
                cut: job.cut.clone(),
                no_clobber: job.no_clobber,
                private: job.private,
                full: Arc::clone(&full),
                #[cfg(test)]
                sheet_rows: job.sheet_rows,
                #[cfg(test)]
                room: job.room,
            };
            let writer = tokio::task::spawn_blocking(move || file.run(rx));
            Sink::File { tx, writer, full }
        }
        Want::Count { scalar: false } => Sink::Count,
        Want::Count { scalar: true } => Sink::Scalar(Scalar::Empty),
    };
    // A scalar count's tally is one row, so it has no progress worth reporting.
    let reports = !matches!(sink, Sink::Scalar(_));
    let mut rows = 0u64;
    let mut reported: Option<Instant> = None;
    let end = loop {
        if cancel.is_cancelled() {
            break End::Cancelled;
        }
        if sink.is_full() {
            break End::Full;
        }
        match stream.next_batch().await {
            Ok(Some(batch)) => {
                let n = batch.len() as u64;
                if !sink.feed(batch).await {
                    break End::WriterGone;
                }
                rows += n;
                if reports && reported.is_none_or(|at| at.elapsed() >= PROGRESS_EVERY) {
                    progress(ExportProgress { rows });
                    reported = Some(Instant::now());
                }
            }
            Ok(None) => {
                let extra_results = stream.outcome().map_or(0, |o| o.extra_results);
                break End::Finished { extra_results };
            }
            Err(e) => break End::Failed(e),
        }
    };
    // A stream stopped before its end would otherwise be drained by the settle.
    if !matches!(end, End::Finished { .. }) {
        server.cancel();
    }
    Ok(Pumped { sink, rows, end })
}

/// Whether `sql` holds the word PRAGMA anywhere: any statement of the script is prepared
/// (the next one too, to tell whether it follows) and EXPLAIN prepares the one it explains.
/// Identifier characters bound the word, so `pragma_table_info` passes; a quoted or commented
/// "pragma" is refused too, which errs on the safe side. The text is only read.
fn names_pragma(sql: &str) -> bool {
    sql.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .any(|word| word.eq_ignore_ascii_case("pragma"))
}

/// Pragmas admitted with one argument: `name(arg)` sets nothing for these, it only names what
/// to read.
pub(crate) const ARG_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "index_info",
    "index_xinfo",
    "index_list",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
];

/// Pragmas admitted bare, as a read of their current value or list. `query_only` is left out:
/// the export turns it on, so its value would differ from the user's.
pub(crate) const BARE_PRAGMAS: &[&str] = &[
    "table_list",
    "database_list",
    "compile_options",
    "function_list",
    "collation_list",
    "module_list",
    "pragma_list",
    "user_version",
    "schema_version",
    "application_id",
    "data_version",
    "page_count",
    "page_size",
    "freelist_count",
    "encoding",
    "foreign_keys",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
];

/// Whether `sql` is exactly one allowlisted pragma read: `PRAGMA [schema.]name`, or an
/// argument pragma with one identifier, number or quoted literal in parentheses, then an
/// optional `;`. Comments, `=` and anything after the statement fail closed.
pub(crate) fn pragma_admitted(sql: &str) -> bool {
    let text = sql.trim();
    let text = text.strip_suffix(';').unwrap_or(text).trim_end();
    let mut p = PragmaText { rest: text };
    let Some(keyword) = p.ident() else {
        return false;
    };
    if !keyword.eq_ignore_ascii_case("pragma") || !p.space() {
        return false;
    }
    let Some(mut name) = p.ident() else {
        return false;
    };
    p.space();
    if p.eat('.') {
        p.space();
        let Some(after) = p.ident() else {
            return false;
        };
        name = after;
        p.space();
    }
    let name = name.to_ascii_lowercase();
    if p.rest.is_empty() {
        return BARE_PRAGMAS.contains(&name.as_str());
    }
    if !p.eat('(') {
        return false;
    }
    p.space();
    if !p.argument() {
        return false;
    }
    p.space();
    p.eat(')') && p.rest.is_empty() && ARG_PRAGMAS.contains(&name.as_str())
}

/// A cursor over pragma text, consuming one token at a time.
struct PragmaText<'a> {
    rest: &'a str,
}

impl<'a> PragmaText<'a> {
    /// Skips whitespace; whether there was any.
    fn space(&mut self) -> bool {
        let trimmed = self.rest.trim_start();
        let skipped = trimmed.len() != self.rest.len();
        self.rest = trimmed;
        skipped
    }

    fn eat(&mut self, c: char) -> bool {
        match self.rest.strip_prefix(c) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    /// A bare identifier: a letter or `_`, then letters, digits, `_` or `$`.
    fn ident(&mut self) -> Option<&'a str> {
        let first = self.rest.chars().next()?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
        let end = self
            .rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some(word)
    }

    /// One argument: an identifier, digits, or a quoted literal holding no quote of its kind.
    fn argument(&mut self) -> bool {
        if self.ident().is_some() {
            return true;
        }
        let digits = self
            .rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(self.rest.len());
        if digits > 0 {
            self.rest = &self.rest[digits..];
            return true;
        }
        for quote in ['\'', '"'] {
            if let Some(inner) = self.rest.strip_prefix(quote) {
                return match inner.find(quote) {
                    Some(close) if close > 0 => {
                        self.rest = &inner[close + 1..];
                        true
                    }
                    Some(_) | None => false,
                };
            }
        }
        false
    }
}

/// A statement's own failure, or the session lost under it.
fn execute_error(e: ExecuteError) -> ExportError {
    if e.closes_session() {
        ExportError::SessionLost(e)
    } else {
        ExportError::Execute(e)
    }
}

/// A statement's failure after `rows` rows: a cancel only while the flag says one was asked.
fn failed(e: ExecuteError, cancel: &ExportCancel, rows: u64) -> ExportError {
    if matches!(e, ExecuteError::Cancelled) && cancel.is_cancelled() {
        ExportError::Cancelled { rows }
    } else {
        execute_error(e)
    }
}

/// What the pump sends the writer; a batch is boxed so `Commit` stays small.
enum ToWriter {
    Rows(Box<ResultBatch>),
    Commit,
}

/// The blocking writer's half: everything it needs to own the temp file.
struct WriteFile {
    format: ExportFormat,
    columns: Vec<ColumnInfo>,
    options: ExportOptions,
    dest: PathBuf,
    /// Where a result cut by a cap commits instead of `dest`.
    cut: Option<PathBuf>,
    no_clobber: bool,
    private: bool,
    full: Arc<AtomicBool>,
    #[cfg(test)]
    sheet_rows: Option<(u32, u32)>,
    #[cfg(test)]
    room: Option<u64>,
}

impl WriteFile {
    /// Encodes batches into a temp file beside the destination and renames it over the
    /// destination on `Commit`; a hang-up without `Commit` deletes the temp file.
    fn run(self, mut rx: mpsc::Receiver<ToWriter>) -> Result<ExportSummary, ExportError> {
        let tmp = temp_beside(&self.dest, self.private)?;
        let out = TempOut {
            file: tmp.as_file().try_clone()?,
            #[cfg(test)]
            room: self.room,
        };
        // XLSX scratch files sit beside the destination, never in a tmpfs /tmp.
        let options = self.options.with_temp_dir(folder_of(&self.dest));
        let mut writer = ExportWriter::new(&self.format, &self.columns, options, out)?;
        #[cfg(test)]
        if let Some((rows, sheets)) = self.sheet_rows {
            writer.set_xlsx_sheet_rows(rows);
            writer.set_xlsx_sheets(sheets);
        }
        while let Some(message) = rx.blocking_recv() {
            match message {
                ToWriter::Rows(batch) => {
                    if !self.full.load(Ordering::SeqCst)
                        && writer.write_batch(&batch)? == RowWritten::Full
                    {
                        self.full.store(true, Ordering::SeqCst);
                    }
                }
                ToWriter::Commit => {
                    let summary = writer.finish()?;
                    tmp.as_file().sync_all()?;
                    let target = match (&self.cut, summary.truncated) {
                        (Some(cut), Some(_)) => cut,
                        _ => &self.dest,
                    };
                    // A failed persist hands the temp back, which deletes it as it drops.
                    if self.no_clobber {
                        tmp.persist_noclobber(target).map_err(|e| e.error)?;
                    } else {
                        tmp.persist(target).map_err(|e| e.error)?;
                    }
                    return Ok(summary);
                }
            }
        }
        // Hung up without Commit: `tmp` drops here and deletes the file; nobody reads this.
        Err(ExportError::Cancelled { rows: 0 })
    }
}

/// The temp file as the writer's output; a test can give it a disk that fills.
struct TempOut {
    file: std::fs::File,
    #[cfg(test)]
    room: Option<u64>,
}

impl Write for TempOut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        if let Some(room) = &mut self.room {
            let len = buf.len() as u64;
            if len > *room {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            *room -= len;
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// The folder a destination sits in; `.` for a bare file name.
fn folder_of(dest: &Path) -> &Path {
    match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// A `.dbento-export-` temp file beside `dest`. Its mode follows the umask as a new file's
/// would, or copies the file it will replace, since the rename carries it over; a `private`
/// one is owner-only and copies nothing.
fn temp_beside(dest: &Path, private: bool) -> std::io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".dbento-export-");
    // Off Unix there is no mode to set: the file takes its folder's access list.
    #[cfg(not(unix))]
    let _ = private;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if private { 0o600 } else { 0o666 };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    let tmp = builder.tempfile_in(folder_of(dest))?;
    #[cfg(unix)]
    if !private && let Ok(meta) = std::fs::metadata(dest) {
        tmp.as_file().set_permissions(meta.permissions())?;
    }
    Ok(tmp)
}

/// The first of `refuse` among the command's server ACL categories.
pub(crate) fn refused_category(
    class: &Classification,
    refuse: &[&'static str],
) -> Option<&'static str> {
    refuse
        .iter()
        .copied()
        .find(|r| class.categories.iter().any(|c| c == r))
}

/// Whether any statement of an S3 script, as the driver's own lexer reads it, is `cat`.
/// A statement that does not lex is never run, so it reads nothing.
pub(crate) fn names_object_read(sql: &str) -> bool {
    crate::s3::lex::parse_script(sql).iter().any(|s| {
        s.as_ref()
            .ok()
            .and_then(|s| s.words.first())
            .is_some_and(|w| w.eq_ignore_ascii_case("cat"))
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod my_tests;

#[cfg(test)]
mod opt_in_tests;

#[cfg(test)]
#[cfg(feature = "redis")]
mod gated_tests;

#[cfg(test)]
#[cfg(feature = "duckdb")]
mod duck_tests;
