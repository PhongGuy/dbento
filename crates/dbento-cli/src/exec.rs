//! The statement loop shared by `query` and `run`, reporting each event to a [`Sink`].

use std::io::{self, IsTerminal};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dbento_core::export::{ExportFormatKind, InsertTarget};
use dbento_core::{
    CancelHandle, Classification, ColumnInfo, ConnectError, ConnectionConfig, Engine, ExecuteError,
    Limits, Outcome, ParamValues, ReadOnlyEnforcement, RelationRef, ResultBatch, RunTrail, Secret,
    Session, SessionOptions, Workspace, Writes, connect, default_schema, proxy_password_env_var,
    proxy_secret_for, read_only_residual, release_secret, resolve_key_passphrase, result_ranges,
    single_source, ssh_secrets_for, statement_count, unasked_note, write_question,
};

use crate::Exit;
use crate::confirm::{Refusal, Why, confirm};
use crate::csv::CsvSink;
use crate::export_sink::{ExportSink, parse_table, xlsx_refusal};
use crate::interrupt::Interrupt;
use crate::json::{JsonSink, hinted};
use crate::output_file::{OutputFile, Unwritable};
use crate::table::TableSink;
use crate::temp_files::swept_records;

/// Options shared by `query` and `run`.
#[derive(clap::Args)]
pub(crate) struct ExecArgs {
    /// The output format; a table unless `--output`'s extension names one.
    #[arg(long, value_enum)]
    pub format: Option<Format>,
    /// Write the output to this file instead of stdout, only once the run succeeds.
    #[arg(short, long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub output: Option<PathBuf>,
    /// Replace the `--output` file when it already exists; a database file never is.
    #[arg(long)]
    pub force: bool,
    /// Stop collecting a result after N rows and mark it truncated.
    #[arg(long, value_name = "N")]
    pub max_rows: Option<u64>,
    /// Run read-only even when the connection allows writes.
    #[arg(long)]
    pub read_only: bool,
    /// Stop any statement that runs longer than this, for example `30s` or `500ms`.
    #[arg(long, value_parser = dbento_core::parse_duration, value_name = "DUR")]
    pub timeout: Option<Duration>,
    /// Run an UPDATE or DELETE without WHERE, a DROP, a TRUNCATE, or a write on a connection
    /// that confirms writes, without asking.
    #[arg(long)]
    pub yes: bool,
    /// The table `--format sql` inserts into.
    #[arg(long, value_name = "[SCHEMA.]NAME")]
    pub table: Option<String>,
    /// Bind a parameter: `id=42`, `:id=42`, `$1=42`, `2=x`. Repeatable; the value may be empty.
    // Raw strings, split by `params::values`: a clap value parser would quote a malformed value
    // in its error.
    #[arg(long = "param", value_name = "NAME=VALUE")]
    pub param: Vec<String>,
    /// Bind a parameter to NULL. Repeatable.
    #[arg(long = "param-null", value_name = "NAME")]
    pub param_null: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    Table,
    Json,
    Csv,
    Jsonl,
    Markdown,
    Sql,
    Xlsx,
}

/// The format to write: `--format` when given, else the extension of `--output`, else a
/// table. An `Err` is a usage error: a `--format` the extension contradicts, or no way to tell.
fn resolve_format(format: Option<Format>, output: Option<&Path>) -> anyhow::Result<Format> {
    let Some(path) = output else {
        return Ok(format.unwrap_or(Format::Table));
    };
    let shown = path.display();
    let implied = match ExportFormatKind::from_extension(path) {
        None => None,
        Some(ExportFormatKind::Tsv) => {
            anyhow::bail!("{shown}: no tsv format; use --format csv with a .csv file")
        }
        Some(ExportFormatKind::Csv) => Some(Format::Csv),
        Some(ExportFormatKind::Json) => Some(Format::Json),
        Some(ExportFormatKind::JsonLines) => Some(Format::Jsonl),
        Some(ExportFormatKind::Markdown) => Some(Format::Markdown),
        Some(ExportFormatKind::Insert) => Some(Format::Sql),
        Some(ExportFormatKind::Xlsx) => Some(Format::Xlsx),
        Some(_) => None,
    };
    match (format, implied) {
        (Some(given), Some(implied)) if given != implied => anyhow::bail!(
            "--format {} does not match the extension of {shown}",
            format_name(given)
        ),
        (Some(given), _) => Ok(given),
        (None, Some(implied)) => Ok(implied),
        (None, None) => anyhow::bail!("cannot tell the format of {shown}; pass --format"),
    }
}

/// The name `--format` takes for `format`.
fn format_name(format: Format) -> String {
    clap::ValueEnum::to_possible_value(&format)
        .map_or_else(String::new, |v| v.get_name().to_owned())
}

/// Rows a table collects when `--max-rows` is absent, since it buffers a whole result to align it.
const TABLE_DEFAULT_ROWS: u64 = 1000;

/// What a statement's error says of its write, as the whole text to show.
#[derive(Debug)]
pub(crate) enum WriteFate {
    /// It may or may not have been saved.
    Unsure(String),
    /// A stop surely undid it.
    Undone(String),
}

impl WriteFate {
    /// What the error `e` of statement `stmt` says; None when its own text says it all.
    fn of(trail: &RunTrail, stmt: usize, engine: Engine, e: &ExecuteError) -> Option<WriteFate> {
        let unsure = trail.unsure_of(stmt, engine, e).map(WriteFate::Unsure);
        unsure.or_else(|| trail.undone_of(stmt, engine, e).map(WriteFate::Undone))
    }

    pub(crate) fn text(&self) -> &str {
        match self {
            WriteFate::Unsure(text) | WriteFate::Undone(text) => text,
        }
    }
}

/// Receives the events of one run in order; an `Err` ends the run.
pub(crate) trait Sink {
    fn begin(&mut self, connection: &str) -> io::Result<()>;
    fn started(&mut self, index: usize, sql: &str, columns: &[ColumnInfo]) -> io::Result<()>;
    fn batch(&mut self, batch: &ResultBatch) -> io::Result<()>;
    fn finished(&mut self, outcome: &Outcome, elapsed: Duration) -> io::Result<()>;
    /// `sql` is None only when the statement's text is unknown; `fate` is the error's text when
    /// it says what became of the statement's write.
    fn failed(
        &mut self,
        index: usize,
        sql: Option<&str>,
        error: &ExecuteError,
        fate: Option<&WriteFate>,
        elapsed: Duration,
    ) -> io::Result<()>;
    /// The statement was not run because nobody confirmed it.
    fn refused(&mut self, index: usize, sql: &str, refusal: &Refusal) -> io::Result<()>;
    /// `closing` is a failure the session reported only on close, such as a cut-short
    /// write's failed commit; it belongs to the run, since its statement was already reported.
    /// `unsure` is its text when it leaves a write in doubt.
    fn end(&mut self, closing: Option<&ExecuteError>, unsure: Option<&str>) -> io::Result<()>;
}

/// Runs `sql` on `conn`, statement by statement, writing the chosen format to stdout or to
/// `--output`. A usage or connect failure is an `Err` (exit 3); an existing `--output` without
/// `--force`, or one that may never be replaced (a database, a broken link, a pipe or device), is
/// exit 2; a statement or output failure is exit 1.
pub(crate) async fn execute(
    ws: &Workspace,
    conn: &ConnectionConfig,
    sql: &str,
    args: &ExecArgs,
) -> anyhow::Result<Exit> {
    if args.force && args.output.is_none() {
        anyhow::bail!("--force works only with --output");
    }
    let format = resolve_format(args.format, args.output.as_deref())?;
    // Parameters are checked against the text alone, so a bad flag never connects.
    let params = crate::params::values(conn.engine(), sql, &args.param, &args.param_null)?;
    let table = insert_table(conn, sql, args, format)?;
    // Ctrl-C is taken over first, so a press during a slow connect abandons it cleanly and a
    // second press or a TERM finds the temp file registered for removal.
    let interrupt =
        Interrupt::install().map_err(|e| anyhow::Error::new(e).context("cannot handle Ctrl-C"))?;
    // The destination is checked, and its temp file made, before anything connects.
    let file = match args
        .output
        .as_deref()
        .map(|path| OutputFile::create(path, args.force, swept_records().as_ref()))
        .transpose()
    {
        Ok(file) => file,
        Err(Unwritable::Usage(why)) => anyhow::bail!(why),
        Err(Unwritable::Refused(why)) => {
            eprintln!("error: {why}");
            return Ok(Exit::Refused);
        }
    };
    let mut options = SessionOptions::default();
    options.force_read_only = args.read_only;
    options.statement_timeout = args.timeout;
    let session = match open(ws, conn, options, &interrupt).await {
        Ok(session) => session,
        Err(e) if e.is::<Interrupted>() => {
            return Ok(file.map_or(Exit::Failed, |f| f.finish(Exit::Failed)));
        }
        // Printed here as main would, so the file's line can follow it.
        Err(e) => {
            let Some(file) = file else { return Err(e) };
            eprintln!("error: {e:#}");
            return Ok(file.finish(Exit::Usage));
        }
    };
    if let Some(w) = session.server_warning() {
        eprintln!("warning: {w}");
    }
    if let Some(level) = session.read_only_enforcement() {
        for note in read_only_notes(session.engine(), conn.name(), level) {
            eprintln!("{note}");
        }
    }
    let cancel = session.cancel_handle();
    interrupt.arm(cancel.clone());
    let stop = Stop {
        interrupt: &interrupt,
        cancel: &cancel,
    };
    let mut limits = Limits::default();
    limits.max_rows = args.max_rows.or(match format {
        Format::Table => Some(TABLE_DEFAULT_ROWS),
        Format::Json
        | Format::Csv
        | Format::Jsonl
        | Format::Markdown
        | Format::Sql
        | Format::Xlsx => None,
    });
    let run = Run {
        connection: conn.name(),
        sql,
        limits,
        yes: args.yes,
        confirm_writes: conn.confirms_writes(),
        production: conn.is_production(),
        params: &params,
        stop: &stop,
    };
    let output = Output {
        format,
        table,
        default_cap: args.max_rows.is_none(),
    };
    let Some(file) = file else {
        let stdout = io::stdout();
        return Ok(emit(session, &run, output, &stdout, None).await);
    };
    let folder = file.folder().to_owned();
    let exit = emit(session, &run, output, file.file(), Some(folder)).await;
    Ok(file.finish(exit))
}

/// How the run's results are written, whatever they are written into.
struct Output {
    format: Format,
    /// The table `--format sql` inserts into.
    table: Option<RelationRef>,
    /// A table stops at its default row cap, since `--max-rows` was not given.
    default_cap: bool,
}

/// Runs the script into `out` as `output.format`; XLSX keeps its scratch files in `temp_dir`.
async fn emit<O: io::Write + Copy + Send>(
    session: Session,
    run: &Run<'_>,
    output: Output,
    out: O,
    temp_dir: Option<PathBuf>,
) -> Exit {
    let (engine, read_only) = (session.engine(), session.is_read_only());
    let buffered = io::BufWriter::new(out);
    let kind = match output.format {
        Format::Table => {
            let mut sink = TableSink::new(buffered, io::stderr(), engine, read_only)
                .with_default_cap(output.default_cap);
            return run_and_close(session, run, &mut sink).await;
        }
        Format::Json => {
            return run_and_close(
                session,
                run,
                &mut JsonSink::new(buffered, engine, read_only),
            )
            .await;
        }
        Format::Csv => {
            let mut sink = CsvSink::new(buffered, io::stderr(), engine, read_only);
            return run_and_close(session, run, &mut sink).await;
        }
        Format::Jsonl => ExportFormatKind::JsonLines,
        Format::Markdown => ExportFormatKind::Markdown,
        Format::Sql => ExportFormatKind::Insert,
        Format::Xlsx => ExportFormatKind::Xlsx,
    };
    // The core export writers buffer for themselves, so they take `out` directly.
    let mut sink = ExportSink::new(kind, output.table, engine, read_only, out, io::stderr())
        .with_temp_dir(temp_dir);
    run_and_close(session, run, &mut sink).await
}

/// Checks the export formats' arguments before connecting: the table `--format sql` inserts
/// into, from `--table` or the one table a one-statement `sql` reads, and that `--format xlsx`
/// has one statement and a file or a redirected stdout. An `Err` is a usage error.
fn insert_table(
    conn: &ConnectionConfig,
    sql: &str,
    args: &ExecArgs,
    format: Format,
) -> anyhow::Result<Option<RelationRef>> {
    let engine = conn.engine();
    let sql_format = format == Format::Sql;
    if args.table.is_some() && !sql_format {
        anyhow::bail!("--table works only with --format sql");
    }
    let terminal = args.output.is_none() && io::stdout().is_terminal();
    if format == Format::Xlsx
        && let Some(why) = xlsx_refusal(terminal, statement_count(engine, sql))
    {
        anyhow::bail!(why);
    }
    if !sql_format {
        return Ok(None);
    }
    if !InsertTarget::supports(engine) {
        anyhow::bail!(
            "{} has no SQL INSERT output; use another --format",
            engine.name()
        );
    }
    // SQL Server's login may default to another schema, so a bare name there is never guessed.
    let default = match engine {
        Engine::Mssql => None,
        _ => default_schema(engine, conn),
    };
    let table = match &args.table {
        Some(text) => Some(
            parse_table(engine, text, default.as_deref()).ok_or_else(|| {
                anyhow::anyhow!(
                    "--table {text:?} is not a [SCHEMA.]NAME this connection can resolve"
                )
            })?,
        ),
        None if engine == Engine::Mssql => None,
        None => single_source(engine, sql, default.as_deref()),
    };
    table
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("--format sql needs --table"))
}

/// A Ctrl-C press abandoned the connect; `open` has already said so.
#[derive(Debug)]
pub(crate) struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// Resolves `conn`'s secrets and connects, abandoning the connect on Ctrl-C with
/// [`Interrupted`]. A failure with no secret supplied carries the hint on how to supply one.
pub(crate) async fn open(
    ws: &Workspace,
    conn: &ConnectionConfig,
    options: SessionOptions,
    interrupt: &Interrupt,
) -> anyhow::Result<Session> {
    let (secret, options) = connect_inputs(ws, conn, options)?;
    let supplied = secret.is_some();
    let connected = tokio::select! {
        r = connect(ws, conn, secret, options) => r,
        () = interrupt.wait() => {
            eprintln!("interrupted");
            return Err(Interrupted.into());
        }
    };
    connected.map_err(|e| explain_connect(ws, conn, e, supplied))
}

/// The secret and session options a connect of `conn` needs: its password, TLS key
/// passphrase, SSH and proxy secrets, from the keychain or the environment.
pub(crate) fn connect_inputs(
    ws: &Workspace,
    conn: &ConnectionConfig,
    mut options: SessionOptions,
) -> anyhow::Result<(Option<Secret>, SessionOptions)> {
    let store = crate::secret::store();
    let targets = crate::secret::env_targets();
    let released = release_secret(ws, conn, &store, &|v| std::env::var(v).ok(), &targets)
        .map_err(crate::secret::explain)?;
    options.ca = released.ca;
    options.key_passphrase = resolve_key_passphrase(ws, conn, &store, &|v| std::env::var(v).ok())?;
    options.ssh_env = crate::ssh::ssh_env();
    options.ssh_prompter = crate::ssh_prompt::terminal_prompter();
    if conn.ssh().is_some()
        && let Some(env) = &options.ssh_env
    {
        options.ssh_secrets =
            ssh_secrets_for(ws, conn, env, &store, &|v| std::env::var(v).ok(), &targets)
                .map_err(crate::secret::explain)?;
    }
    options.proxy_secret = proxy_secret_for(ws, conn, &store, &|v| std::env::var(v).ok(), &targets)
        .map_err(crate::secret::explain)?;
    Ok((released.secret, options))
}

/// A failed connect of `conn` with the fix the user needs, when one is known; `supplied` says
/// whether a secret was sent, since only a missing one gets the hint on how to store it.
pub(crate) fn explain_connect(
    ws: &Workspace,
    conn: &ConnectionConfig,
    e: ConnectError,
    supplied: bool,
) -> anyhow::Error {
    // An unknown host key needs trusting whatever the secrets were, so it comes first.
    if let ConnectError::SshHostKeyUnknown { key, .. } = &e {
        let hint = format!(
            "check {} with the server's admin, then run `dbento ssh trust {}`",
            key.fingerprint(),
            conn.name()
        );
        return crate::secret::with_hint(e, Some(hint));
    }
    // A refused or missing proxy login is fixed the same way whether a password was found.
    if let ConnectError::ProxyAuth { .. } = &e {
        let owner = conn.secret_owner();
        let hint = format!(
            "store it with `dbento secret set {owner} --proxy-password` or set {}",
            proxy_password_env_var(owner)
        );
        return crate::secret::with_hint(e, Some(hint));
    }
    if let ConnectError::SshPromptUnavailable { .. } = &e {
        return anyhow::anyhow!(
            "{e}; run it in a terminal or open the connection in the Dbento app"
        );
    }
    let hint = if supplied {
        None
    } else {
        crate::secret::connect_hint(ws, conn, &crate::secret::store())
    };
    crate::secret::with_hint(e, hint)
}

/// What one run executes, and on which connection.
struct Run<'a> {
    connection: &'a str,
    sql: &'a str,
    limits: Limits,
    yes: bool,
    /// The connection asks before any statement that may write.
    confirm_writes: bool,
    /// The connection is red, so its questions say "production".
    production: bool,
    /// The values bound to the script's placeholders, already checked against it.
    params: &'a ParamValues,
    stop: &'a Stop<'a>,
}

/// Runs the script, closes the session, then ends the sink, so a failure known only at close
/// still reaches the output before it is finished.
async fn run_and_close(mut session: Session, run: &Run<'_>, sink: &mut impl Sink) -> Exit {
    let mut trail = RunTrail::default();
    let (result, settled) = match run_script(&mut session, run, sink, &mut trail).await {
        Ok((exit, settled)) => (Ok(exit), settled),
        Err(e) => (Err(e), None),
    };
    let (engine, read_only) = (session.engine(), session.is_read_only());
    if let Some(s) = &settled {
        let text = s.text(engine, read_only);
        eprintln!("error: after {}: {text}", place(s.after));
    }
    // Close drains a cut-short write, so its failed commit is only known here.
    let closed = session.close().await.err().map(|error| Late {
        after: trail.blamed(&error),
        unsure: trail.unsure(engine, &error, true),
        error,
    });
    if let Some(c) = &closed {
        let text = c.text(engine, read_only);
        eprintln!("error: after {}: {text}", place(c.after));
        // Whether the other statements' work survived depends on the script's transactions, so
        // the note stays unless all of it surely went with one that was rolled back.
        if c.after != trail.last() && !trail.rolled_back_whole(engine, &c.error) {
            eprintln!("note: other statements ran; check what was saved");
        }
    }
    let closing = run_error(settled.as_ref(), closed.as_ref());
    let failed = closing.is_some();
    // An output failure already broke the stream, so the sink is not ended after one.
    let unsure = closing.and_then(|c| c.unsure.as_deref());
    let ended = result.and_then(|exit| {
        sink.end(closing.map(|c| &c.error), unsure)?;
        Ok(exit)
    });
    let exit = ended.unwrap_or_else(|e| {
        eprintln!("error: cannot write the output: {e}");
        Exit::Failed
    });
    if failed { exit.max(Exit::Failed) } else { exit }
}

/// How a late error's message names the statement it follows, given counted from 0; `None` is
/// one nobody can name.
fn place(stmt: Option<usize>) -> String {
    match stmt {
        Some(n) => format!("statement {}", n + 1),
        None => "the script".to_owned(),
    }
}

/// The one error the run reports, from what settling and closing answered: one that leaves a
/// statement's own write in doubt, else one that says what a lost transaction kept, else the
/// settle's, since that one ended the script.
fn run_error<'e>(settled: Option<&'e Late>, closed: Option<&'e Late>) -> Option<&'e Late> {
    let doubts = |l: &&Late| l.unsure.is_some() || l.error.write_unconfirmed();
    let kept = |l: &&Late| l.error.may_keep_writes();
    let doubted = closed.filter(doubts).or(settled.filter(doubts));
    let kept = closed.filter(kept).or(settled.filter(kept));
    doubted.or(kept).or(settled).or(closed)
}

/// A failure of what a finished statement left owed, such as its drain past the cap, met while
/// preparing the next one or closing the session. It belongs to the run, not to a statement.
struct Late {
    /// The statement it follows, counted from 0; `None` when nobody can name one.
    after: Option<usize>,
    error: ExecuteError,
    /// The error's text when it leaves a write in doubt.
    unsure: Option<String>,
}

impl Late {
    fn text(&self, engine: Engine, read_only: bool) -> String {
        let text = match self.unsure.clone() {
            Some(text) => self.error.with_code(text),
            None => self.error.message_for(engine),
        };
        hinted(&self.error, text, read_only)
    }
}

/// The Ctrl-C state and the handle that stops the session's statement.
struct Stop<'a> {
    interrupt: &'a Interrupt,
    cancel: &'a CancelHandle,
}

/// Streams every statement to `sink` and records it in `trail`, stopping at the first failure
/// or Ctrl-C; the caller ends the sink with the [`Late`] failure, if any.
async fn run_script(
    session: &mut Session,
    run: &Run<'_>,
    sink: &mut impl Sink,
    trail: &mut RunTrail,
) -> io::Result<(Exit, Option<Late>)> {
    let Run {
        connection,
        sql,
        limits,
        yes,
        confirm_writes: _,
        production: _,
        params,
        stop,
    } = *run;
    sink.begin(connection)?;
    // A read-only session needs no prompt: the write is refused, by the engine, or by Dbento
    // itself on a best-effort SQL Server session.
    let ask = !session.is_read_only();
    let mut exit = Exit::Ok;
    // A statement that fails to prepare has no `Pending`, so its text comes from the ranges.
    let engine = session.engine();
    let ranges = result_ranges(engine, sql);
    // The values were checked before connecting, so a refusal here is only a safety net.
    let mut script = match session.script_with(sql, params) {
        Ok(script) => script,
        Err(e) => {
            eprintln!("error: {e}");
            return Ok((Exit::Usage, None));
        }
    };
    let mut index = 0;
    let mut settled = None;
    'statements: loop {
        if stop.interrupt.stopped() {
            break;
        }
        let Some(next) = script.next().await else {
            break;
        };
        let started = Instant::now();
        let pending = match next {
            Ok(p) => p,
            Err(e) => {
                exit = Exit::Failed;
                let (text, continues) = prepare_failure(sql, &ranges, index);
                if let Some(after) =
                    settles_earlier(trail, engine, &e, text, continues, script.failed_settling())
                {
                    let unsure = after.and_then(|n| trail.unsure_late(n, engine, &e));
                    settled = Some(Late {
                        after,
                        error: e,
                        unsure,
                    });
                } else {
                    sink.failed(index, text, &e, None, started.elapsed())?;
                }
                break;
            }
        };
        let text = pending.sql().to_owned();
        if let Some(refusal) = ask
            .then(|| question(engine, &text, pending.classification(), run))
            .flatten()
            && !confirm(&refusal.prompt(), yes, stop.interrupt).await
        {
            pending.skip();
            sink.refused(index, &text, &refusal)?;
            exit = Exit::Refused;
            break;
        }
        let writes = pending.classification().writes;
        trail.sending(index, &pending);
        let mut stream = match pending.execute(limits).await {
            Ok(s) => s,
            Err(e) => {
                trail.failed(engine, &e);
                let fate = WriteFate::of(trail, index, engine, &e);
                sink.failed(index, Some(&text), &e, fate.as_ref(), started.elapsed())?;
                warn_unasked(engine, writes, script.uncounted(), !ask);
                exit = Exit::Failed;
                break;
            }
        };
        // Told now, so a result that fails or is cut later cannot lose it.
        warn_unasked(engine, writes, stream.uncounted(), !ask);
        // A press between the check above and `execute` marked the previous statement;
        // repeating the cancel reaches this one, unless the press already did.
        if stop.interrupt.stopped() {
            stop.cancel.cancel_unless_stopping();
        }
        sink.started(index, &text, stream.columns())?;
        while let Some(batch) = match stream.next_batch().await {
            Ok(b) => b,
            Err(e) => {
                trail.failed(engine, &e);
                let fate = WriteFate::of(trail, index, engine, &e);
                sink.failed(index, Some(&text), &e, fate.as_ref(), started.elapsed())?;
                exit = Exit::Failed;
                break 'statements;
            }
        } {
            sink.batch(&batch)?;
        }
        // The driver always ends a finished stream with an outcome; reaching this is a bug
        // in it, not a write failure.
        let Some(outcome) = stream.outcome().cloned() else {
            eprintln!("error: statement {index} finished without an outcome");
            // Reported through the sink as well, so a started JSON statement is closed.
            sink.failed(
                index,
                Some(&text),
                &ExecuteError::SessionClosed,
                None,
                started.elapsed(),
            )?;
            exit = Exit::Failed;
            break;
        };
        if outcome.truncated {
            trail.cut(index);
        }
        sink.finished(&outcome, started.elapsed())?;
        index += 1;
    }
    if stop.interrupt.stopped() {
        eprintln!("interrupted");
        exit = exit.max(Exit::Failed);
    }
    Ok((exit, settled))
}

/// The statement an error from preparing statement `text` belongs to when it settled what ran
/// before it: an error the trail owns, `settling` included, or one past the script's end or
/// inside the previous result's unit. `None` when it is `text`'s own, `Some(None)` when nothing
/// was executed.
fn settles_earlier(
    trail: &RunTrail,
    engine: Engine,
    e: &ExecuteError,
    text: Option<&str>,
    continues: bool,
    settling: bool,
) -> Option<Option<usize>> {
    trail.owns(engine, e, settling).or_else(|| {
        let ran = trail.last().is_some() && (text.is_none() || continues);
        ran.then(|| trail.last())
    })
}

/// The one question to ask before `sql` runs, or None when it needs no yes: its first unguarded
/// kind wins, else a possible write on a connection that confirms writes.
fn question(
    engine: Engine,
    sql: &str,
    classification: &Classification,
    run: &Run<'_>,
) -> Option<Refusal> {
    let production = run.confirm_writes.then_some(run.production);
    if let Some(&kind) = classification.unguarded.first() {
        return Some(Refusal::new(
            Why::Unguarded(kind),
            run.connection,
            production,
        ));
    }
    run.confirm_writes
        .then(|| write_question(engine, sql, classification))
        .flatten()
        .map(|q| Refusal::write(q, run.connection, run.production))
}

/// Warns of `more` statements the server counted that nobody was asked about.
fn warn_unasked(engine: Engine, writes: Writes, more: u64, read_only: bool) {
    if let Some(note) = unasked_note(engine, writes, more, read_only) {
        eprintln!("warning: {note}");
    }
}

/// The text of result `index` when preparing it failed, and whether that result continues the
/// previous result's unit, whose call the failure then belongs to.
fn prepare_failure<'s>(
    sql: &'s str,
    ranges: &[Range<usize>],
    index: usize,
) -> (Option<&'s str>, bool) {
    let Some(range) = ranges.get(index) else {
        return (None, false);
    };
    let continues = index > 0 && ranges.get(index - 1) == Some(range);
    (Some(sql[range.clone()].trim()), continues)
}

/// The stderr notes for a read-only session at `level`: the best-effort note, then on an engine
/// with a residual `note: <residual>`; at `Database` level only engines with a residual print,
/// first `note: '<name>' is read-only, enforced by the database for this login`.
fn read_only_notes(engine: Engine, connection: &str, level: ReadOnlyEnforcement) -> Vec<String> {
    let residual = read_only_residual(engine);
    let mut notes = match level {
        ReadOnlyEnforcement::BestEffort => vec![best_effort_note(engine, connection)],
        _ if residual.is_some() => vec![format!(
            "note: '{connection}' is read-only, enforced by the database for this login"
        )],
        _ => Vec::new(),
    };
    notes.extend(residual.map(|r| format!("note: {r}")));
    notes
}

/// The warning for a best-effort read-only session, naming the engine's own remedy.
fn best_effort_note(engine: Engine, connection: &str) -> String {
    let remedy = match engine {
        Engine::Mongodb => {
            "MongoDB refuses writes in the database only for a user whose privileges only read; \
             use such a user for production"
        }
        Engine::Surrealdb => {
            "SurrealDB refuses writes in the database only for a VIEWER login; use one for \
             production"
        }
        Engine::Redis => {
            "Redis refuses writes in the database only for an ACL user without write commands; \
             use one like dbento_ro (-@all +@read +ping +echo +time +hello +select +command \
             +multi +exec +discard +client|setname +client|setinfo +client|id +client|info) \
             for production"
        }
        Engine::Dynamodb => {
            "Dbento sends DynamoDB only reads, but IAM decides what the credentials may do; \
             for production grant only the reader actions (dynamodb:ListTables, \
             dynamodb:DescribeTable, dynamodb:Scan, dynamodb:Query, dynamodb:GetItem, \
             dynamodb:BatchGetItem, dynamodb:PartiQLSelect)"
        }
        Engine::S3 => {
            "Dbento sends S3 only reads, but IAM decides what the credentials may do; for \
             production grant only s3:ListAllMyBuckets, s3:ListBucket and s3:GetObject"
        }
        Engine::Mysql => {
            "MySQL and MariaDB hold a session to reads only where the server offers XA \
             transactions, which Galera does not; for production use an account granted only \
             SELECT"
        }
        Engine::Libsql => {
            "libSQL refuses writes in the database only for a read-only token; create one with \
             `turso db tokens create --read-only` for production"
        }
        _ => {
            "SQL Server refuses writes in the database only with read_only_user; set \
             read_only_user or use a reader login for production"
        }
    };
    format!("note: '{connection}' is read-only by best effort: {remedy}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbento_core::result_ranges;

    /// Notes how each statement ended, and cancels as the first one finishes.
    #[cfg(feature = "libsql")]
    struct CancelsAfterTheFirst {
        cancel: CancelHandle,
        ends: Vec<String>,
    }

    #[cfg(feature = "libsql")]
    impl Sink for CancelsAfterTheFirst {
        fn begin(&mut self, _: &str) -> io::Result<()> {
            Ok(())
        }
        fn started(&mut self, _: usize, _: &str, _: &[ColumnInfo]) -> io::Result<()> {
            Ok(())
        }
        fn batch(&mut self, _: &ResultBatch) -> io::Result<()> {
            Ok(())
        }
        fn finished(&mut self, _: &Outcome, _: Duration) -> io::Result<()> {
            if self.ends.is_empty() {
                self.cancel.cancel_unless_stopping();
            }
            self.ends.push("finished".to_owned());
            Ok(())
        }
        fn failed(
            &mut self,
            _: usize,
            _: Option<&str>,
            error: &ExecuteError,
            _: Option<&WriteFate>,
            _: Duration,
        ) -> io::Result<()> {
            self.ends.push(error.to_string());
            Ok(())
        }
        fn refused(&mut self, _: usize, _: &str, _: &Refusal) -> io::Result<()> {
            Ok(())
        }
        fn end(&mut self, _: Option<&ExecuteError>, _: Option<&str>) -> io::Result<()> {
            Ok(())
        }
    }

    /// The press comes after the loop looked for one, and its cancel is spent as the second
    /// statement is prepared, so only the repeat after `execute` can stop that statement.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn a_press_between_two_statements_stops_the_second_on_libsql() {
        let server = dbento_testkit::libsql_server().await;
        let (press, pressed) = tokio::sync::watch::channel(false);
        let front = dbento_testkit::LibsqlFront::start(&server, move |call| {
            if call.runs("SELECT 2") {
                press.send_replace(true);
            }
            call.pass()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dbento.toml");
        let toml = format!("dbento = 1\n{}", front.connection_toml(&server, "lq"));
        std::fs::write(file, toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let token = Secret::new(server.mint(&serde_json::json!({})));
        let conn = ws.declared("lq").unwrap();
        let mut session = connect(&ws, conn, Some(token), SessionOptions::default())
            .await
            .unwrap();
        let cancel = session.cancel_handle();
        let mut sink = CancelsAfterTheFirst {
            cancel: cancel.clone(),
            ends: Vec::new(),
        };
        let run = Run {
            connection: "lq",
            sql: "SELECT 1; SELECT 2; SELECT 3",
            limits: Limits::default(),
            yes: false,
            confirm_writes: false,
            production: false,
            params: &ParamValues::default(),
            stop: &Stop {
                interrupt: &Interrupt::pressed_by(pressed),
                cancel: &cancel,
            },
        };
        let mut trail = RunTrail::default();
        let script = run_script(&mut session, &run, &mut sink, &mut trail);
        let (exit, _) = tokio::time::timeout(Duration::from_secs(30), script)
            .await
            .expect("the script ends")
            .unwrap();
        assert_eq!(exit, Exit::Failed);
        assert_eq!(
            sink.ends,
            ["finished".to_owned(), ExecuteError::Cancelled.to_string()]
        );
    }

    #[test]
    fn an_unconfirmed_write_belongs_to_the_statement_that_ran() {
        let next = Some("SELECT 2");
        let mut trail = RunTrail::default();
        trail.executed(0);
        trail.executed(1);
        let pg = Engine::Postgres;
        let settles = |e: &ExecuteError| settles_earlier(&trail, pg, e, next, false, false);
        assert_eq!(settles(&ExecuteError::WriteUnconfirmed), Some(Some(1)));
        for open in [true, false] {
            let lost = ExecuteError::answer_lost("lost", open);
            assert_eq!(settles(&lost), Some(Some(1)));
        }
        assert_eq!(settles(&ExecuteError::StoppedAtDrainCap), Some(Some(1)));
        let closed = &ExecuteError::SessionClosed;
        assert_eq!(settles(closed), None);
        let first = RunTrail::default();
        assert_eq!(settles_earlier(&first, pg, closed, None, true, false), None);
        assert_eq!(
            settles_earlier(&trail, pg, closed, None, false, false),
            Some(Some(1))
        );
        assert_eq!(
            settles_earlier(&trail, pg, closed, next, true, false),
            Some(Some(1))
        );
    }

    /// The fence judges a batch as the next one is asked for, and that one was never sent.
    #[test]
    fn a_fence_verdict_belongs_to_the_batch_that_ran_and_not_to_the_unsent_one() {
        let mut trail = RunTrail::default();
        trail.executed(0);
        let mut verdict = ExecuteError::read_only("writes may have committed");
        let settles = |e: &ExecuteError| {
            settles_earlier(&trail, Engine::Mssql, e, Some("SELECT 2"), false, false)
        };
        assert_eq!(
            settles(&verdict),
            None,
            "a refusal of the next batch itself"
        );
        if let ExecuteError::ReadOnlyViolation { unconfirmed, .. } = &mut verdict {
            *unconfirmed = true;
        }
        assert_eq!(settles(&verdict), Some(Some(0)));
    }

    #[test]
    fn a_stop_answered_to_the_next_batch_belongs_to_the_cut_one_on_sql_server() {
        let mut trail = RunTrail::default();
        trail.executed(0);
        let settles = |trail: &RunTrail, engine| {
            settles_earlier(
                trail,
                engine,
                &ExecuteError::Cancelled,
                Some("SELECT 2"),
                false,
                false,
            )
        };
        assert_eq!(settles(&trail, Engine::Mssql), None);
        trail.cut(0);
        assert_eq!(settles(&trail, Engine::Mssql), Some(Some(0)));
        assert_eq!(settles(&trail, Engine::Postgres), None);
    }

    /// The `error` object of a JSON run whose write `sql` failed with `e`.
    fn failed_write_json(engine: Engine, sql: &str, e: &ExecuteError) -> serde_json::Value {
        let mut trail = RunTrail::default();
        trail.executed(0);
        trail.wrote(0, sql);
        let fate = WriteFate::of(&trail, 0, engine, e);
        let mut out = Vec::new();
        let mut sink = crate::json::JsonSink::new(&mut out, engine, false);
        sink.begin("c").unwrap();
        sink.failed(0, Some(sql), e, fate.as_ref(), Duration::ZERO)
            .unwrap();
        sink.end(None, None).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&out).unwrap();
        doc["statements"][0]["error"].clone()
    }

    #[test]
    fn the_json_mark_of_an_unconfirmed_write_follows_the_cores_verdict() {
        let sql = "INSERT INTO t VALUES (1)";
        let proved = || {
            let mut e = ExecuteError::database("1", "refused");
            if let ExecuteError::Database { saved_nothing, .. } = &mut e {
                *saved_nothing = true;
            }
            e
        };
        let refusal = |proved: bool, doubted: bool| {
            let mut e = ExecuteError::read_only("no");
            if let ExecuteError::ReadOnlyViolation {
                saved_nothing,
                unconfirmed,
                ..
            } = &mut e
            {
                *saved_nothing = proved;
                *unconfirmed = doubted;
            }
            e
        };
        for engine in [
            Engine::Postgres,
            Engine::Sqlite,
            Engine::Mysql,
            Engine::Mssql,
            Engine::Duckdb,
            Engine::Mongodb,
            Engine::Surrealdb,
            Engine::Redis,
            Engine::Dynamodb,
            Engine::S3,
            Engine::Libsql,
        ] {
            // Their own words for the cap tell the open outcome, or their driver never raises it.
            let cap_tells = matches!(
                engine,
                Engine::Mssql
                    | Engine::Surrealdb
                    | Engine::Mongodb
                    | Engine::Redis
                    | Engine::Dynamodb
                    | Engine::S3
            );
            for (e, unmarked) in [
                (ExecuteError::database("1", "refused"), false),
                (proved(), false),
                (refusal(false, false), false),
                (refusal(true, false), false),
                (refusal(false, true), false),
                (ExecuteError::Cancelled, false),
                (ExecuteError::Timeout, false),
                (ExecuteError::StoppedAtDrainCap, cap_tells),
                (ExecuteError::unreadable("not UTF-8", true), false),
                (ExecuteError::unreadable("not UTF-8", false), false),
                (ExecuteError::WriteUnconfirmed, false),
                (ExecuteError::ReadOnlyEscaped, false),
                (ExecuteError::answer_lost("lost", true), false),
                (ExecuteError::SessionClosed, true),
                (ExecuteError::ResultExpired, true),
            ] {
                let fate = e.write_fate(engine, sql);
                let error = failed_write_json(engine, sql, &e);
                let marked = error["write_unconfirmed"] == true;
                let want = fate == dbento_core::WriteFate::Unknown && !unmarked;
                assert_eq!(marked, want, "{engine:?} {fate:?}: {error}");
                if matches!(e, ExecuteError::ReadOnlyViolation { .. }) {
                    assert_eq!(error["code"], "read_only", "{error}");
                }
            }
        }
    }

    #[test]
    fn a_late_error_in_doubt_keeps_its_code() {
        let error = ExecuteError::database("P0001", "stopped half way");
        let unsure = error.unsure_write(Engine::Postgres, "CALL p()");
        let late = |unsure| Late {
            after: Some(0),
            error: ExecuteError::database("P0001", "stopped half way"),
            unsure,
        };
        let text = late(unsure).text(Engine::Postgres, false);
        assert!(text.contains("may or may not have committed"), "{text}");
        assert!(text.ends_with(" (P0001)"), "{text}");
        let plain = late(None).text(Engine::Postgres, false);
        assert_eq!(plain, "stopped half way (P0001)");
    }

    #[test]
    fn the_run_error_is_the_unconfirmed_write_whichever_step_met_it() {
        let late = |error: ExecuteError, unsure: Option<&str>| Late {
            after: Some(0),
            error,
            unsure: unsure.map(str::to_owned),
        };
        let lost = &late(ExecuteError::WriteUnconfirmed, None);
        let unanswered = &late(ExecuteError::answer_lost("lost", false), None);
        let timed_out = &late(ExecuteError::Timeout, Some("it may have been saved"));
        let stop = &late(ExecuteError::StoppedAtDrainCap, None);
        let closed = &late(ExecuteError::SessionClosed, None);
        let is = |got: Option<&Late>, want| got.is_some_and(|l| std::ptr::eq(l, want));
        assert!(is(run_error(Some(stop), Some(closed)), stop));
        assert!(is(run_error(None, Some(closed)), closed));
        assert!(is(run_error(Some(stop), None), stop));
        assert!(run_error(None, None).is_none());
        let reason = dbento_core::KEPT_WITHOUT_TRANSACTIONS.to_owned();
        let kept = &late(ExecuteError::SessionEnded { reason }, None);
        for doubt in [lost, unanswered, timed_out, kept] {
            assert!(is(run_error(Some(doubt), Some(closed)), doubt));
            assert!(is(run_error(Some(stop), Some(doubt)), doubt));
        }
        // What the statement itself left in doubt says more than the rows its block kept.
        let capped = &late(ExecuteError::StoppedAtDrainCap, Some("it may stand"));
        for doubt in [lost, unanswered, timed_out, capped] {
            assert!(is(run_error(Some(doubt), Some(kept)), doubt));
            assert!(is(run_error(Some(kept), Some(doubt)), doubt));
        }
    }

    #[test]
    fn the_format_comes_from_the_flag_or_the_output_s_extension() {
        let ok = |format, path: Option<&str>| resolve_format(format, path.map(Path::new)).ok();
        assert_eq!(ok(None, None), Some(Format::Table));
        assert_eq!(ok(Some(Format::Csv), None), Some(Format::Csv));
        for (path, want) in [
            ("a.csv", Format::Csv),
            ("a.JSON", Format::Json),
            ("a.jsonl", Format::Jsonl),
            ("a.ndjson", Format::Jsonl),
            ("a.md", Format::Markdown),
            ("a.markdown", Format::Markdown),
            ("a.sql", Format::Sql),
            ("dir/a.xlsx", Format::Xlsx),
        ] {
            assert_eq!(ok(None, Some(path)), Some(want), "{path}");
            assert_eq!(ok(Some(want), Some(path)), Some(want), "{path}");
        }
        assert_eq!(ok(Some(Format::Table), Some("a.txt")), Some(Format::Table));
        assert_eq!(ok(Some(Format::Csv), Some("a")), Some(Format::Csv));
        let err = |format, path: &str| {
            resolve_format(format, Some(Path::new(path)))
                .unwrap_err()
                .to_string()
        };
        assert!(err(Some(Format::Json), "a.csv").contains("a.csv"));
        assert!(err(Some(Format::Table), "a.md").contains("--format"));
        assert_eq!(
            err(None, "a.txt"),
            "cannot tell the format of a.txt; pass --format"
        );
        assert_eq!(err(None, "a"), "cannot tell the format of a; pass --format");
        assert!(err(None, "a.tsv").contains("no tsv format"));
        assert!(err(Some(Format::Csv), "a.tsv").contains("no tsv format"));
    }

    #[test]
    fn a_failure_preparing_a_later_statement_of_a_unit_belongs_to_that_unit() {
        let sql = "BEGIN; CREATE a:1; COMMIT; RETURN 1";
        let ranges = result_ranges(Engine::Surrealdb, sql);
        let tx = Some("BEGIN; CREATE a:1; COMMIT;");
        assert_eq!(prepare_failure(sql, &ranges, 0), (tx, false));
        assert_eq!(prepare_failure(sql, &ranges, 1), (tx, true));
        assert_eq!(prepare_failure(sql, &ranges, 3), (Some("RETURN 1"), false));
        assert_eq!(prepare_failure(sql, &ranges, 4), (None, false));
        let pg = "SELECT 1; SELECT 2";
        let ranges = result_ranges(Engine::Postgres, pg);
        assert_eq!(prepare_failure(pg, &ranges, 1), (Some("SELECT 2"), false));
    }

    #[test]
    fn a_surrealdb_session_states_its_level_and_the_residual() {
        let best = read_only_notes(Engine::Surrealdb, "sr", ReadOnlyEnforcement::BestEffort);
        assert_eq!(best.len(), 2, "{best:?}");
        assert!(
            best[0].contains("best effort") && best[0].contains("VIEWER"),
            "{best:?}"
        );
        assert!(
            best[1].starts_with("note: ") && best[1].contains("ALTER SYSTEM"),
            "{best:?}"
        );
        let viewer = read_only_notes(Engine::Surrealdb, "sr", ReadOnlyEnforcement::Database);
        assert_eq!(viewer.len(), 2, "{viewer:?}");
        assert!(
            viewer[0].contains("'sr'") && viewer[0].contains("enforced by the database"),
            "{viewer:?}"
        );
        assert!(viewer[1].contains("sequences"), "{viewer:?}");
        assert!(read_only_notes(Engine::Postgres, "pg", ReadOnlyEnforcement::Database).is_empty());
        assert_eq!(
            read_only_notes(Engine::Mssql, "ms", ReadOnlyEnforcement::BestEffort).len(),
            1
        );
    }

    #[test]
    fn the_best_effort_note_names_the_engine_s_own_remedy() {
        let mongo = best_effort_note(Engine::Mongodb, "docs");
        assert!(
            mongo.contains("'docs'") && mongo.contains("best effort"),
            "{mongo}"
        );
        assert!(mongo.contains("MongoDB"), "{mongo}");
        assert!(!mongo.contains("read_only_user"), "{mongo}");

        let mssql = best_effort_note(Engine::Mssql, "prod");
        assert!(
            mssql.contains("best effort") && mssql.contains("read_only_user"),
            "{mssql}"
        );
    }

    #[test]
    fn the_mysql_best_effort_note_names_the_lock_and_the_select_only_account() {
        let note = best_effort_note(Engine::Mysql, "shop");
        for word in [
            "'shop'",
            "best effort",
            "XA transactions",
            "Galera",
            "only SELECT",
        ] {
            assert!(note.contains(word), "{word}: {note}");
        }
        assert!(
            !note.contains("read_only_user") && !note.contains("SQL Server"),
            "{note}"
        );
        assert!(read_only_notes(Engine::Mysql, "shop", ReadOnlyEnforcement::Database).is_empty());
    }

    #[test]
    fn the_redis_best_effort_note_names_the_reader_acl() {
        let note = best_effort_note(Engine::Redis, "cache");
        assert!(
            note.contains("'cache'") && note.contains("best effort"),
            "{note}"
        );
        assert!(
            note.contains("dbento_ro") && note.contains("-@all +@read") && note.contains("+exec"),
            "{note}"
        );
        assert!(!note.contains("read_only_user"), "{note}");
    }

    #[test]
    fn the_dynamodb_best_effort_note_names_iam_not_sql_server() {
        let note = best_effort_note(Engine::Dynamodb, "orders");
        assert!(
            note.contains("'orders'") && note.contains("best effort"),
            "{note}"
        );
        assert!(
            note.contains("IAM") && note.contains("dynamodb:PartiQLSelect"),
            "{note}"
        );
        assert!(
            !note.contains("read_only_user") && !note.contains("SQL Server"),
            "{note}"
        );
        let notes = read_only_notes(Engine::Dynamodb, "orders", ReadOnlyEnforcement::BestEffort);
        assert_eq!(notes.len(), 2, "{notes:?}");
    }

    #[test]
    fn the_s3_best_effort_note_names_iam_and_the_reader_actions() {
        let note = best_effort_note(Engine::S3, "assets");
        assert!(
            note.contains("'assets'") && note.contains("best effort"),
            "{note}"
        );
        for want in [
            "IAM",
            "s3:ListAllMyBuckets",
            "s3:ListBucket",
            "s3:GetObject",
        ] {
            assert!(note.contains(want), "{want}: {note}");
        }
        assert!(
            !note.contains("read_only_user") && !note.contains("SQL Server"),
            "{note}"
        );
        assert_eq!(
            read_only_notes(Engine::S3, "assets", ReadOnlyEnforcement::BestEffort).len(),
            2
        );
    }

    #[test]
    fn the_libsql_best_effort_note_names_the_read_only_token() {
        let note = best_effort_note(Engine::Libsql, "edge");
        assert!(
            note.contains("'edge'") && note.contains("best effort"),
            "{note}"
        );
        assert!(
            note.contains("turso db tokens create --read-only"),
            "{note}"
        );
        assert!(
            !note.contains("read_only_user") && !note.contains("SQL Server"),
            "{note}"
        );
        assert!(read_only_notes(Engine::Libsql, "edge", ReadOnlyEnforcement::Database).is_empty());
    }

    #[test]
    fn a_stop_met_while_settling_belongs_to_the_statement_that_ran() {
        let mut trail = RunTrail::default();
        trail.executed(0);
        for e in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            let of = |settling| {
                settles_earlier(&trail, Engine::Mysql, &e, Some("SELECT 2"), false, settling)
            };
            assert_eq!(of(true), Some(Some(0)), "{e}");
            assert_eq!(of(false), None, "{e}");
        }
    }

    #[test]
    fn a_late_stop_at_the_cap_keeps_its_doubt_and_names_the_flag_once() {
        let hint = "; use --read-only for plain reads";
        let error = || ExecuteError::StoppedAtDrainCap;
        let unsure = error().unsure_write(Engine::Mysql, "INSERT INTO t VALUES (1)");
        assert!(unsure.is_some());
        for unsure in [None, unsure] {
            let doubted = unsure.is_some();
            let late = Late {
                after: Some(0),
                error: error(),
                unsure,
            };
            assert!(!late.text(Engine::Mysql, true).contains("--read-only"));
            let text = late.text(Engine::Mysql, false);
            assert_eq!(text.matches(hint).count(), 1, "{text}");
            assert_eq!(
                text.contains("check before running it again"),
                doubted,
                "{text}"
            );
        }
    }
}
