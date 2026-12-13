//! The statement loop shared by `query` and `run`, reporting each event to a [`Sink`].

use std::io::{self, IsTerminal};
use std::ops::Range;
use std::time::{Duration, Instant};

use dbento_core::export::{ExportFormatKind, InsertTarget};
use dbento_core::{
    CancelHandle, Classification, ColumnInfo, ConnectError, ConnectionConfig, Engine, ExecuteError,
    Limits, Outcome, ParamValues, ReadOnlyEnforcement, RelationRef, ResultBatch, Secret, Session,
    SessionOptions, Workspace, connect, default_schema, proxy_password_env_var, proxy_secret_for,
    read_only_residual, release_secret, resolve_key_passphrase, result_ranges, single_source,
    ssh_secrets_for, statement_count, write_question,
};

use crate::Exit;
use crate::confirm::{Refusal, Why, confirm};
use crate::csv::CsvSink;
use crate::export_sink::{ExportSink, parse_table, xlsx_refusal};
use crate::interrupt::Interrupt;
use crate::json::{JsonSink, described};
use crate::table::TableSink;

/// Options shared by `query` and `run`.
#[derive(clap::Args)]
pub(crate) struct ExecArgs {
    /// The output format.
    #[arg(long, value_enum, default_value_t = Format::Table)]
    pub format: Format,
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

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum Format {
    Table,
    Json,
    Csv,
    Jsonl,
    Markdown,
    Sql,
    Xlsx,
}

/// Rows a table collects when `--max-rows` is absent, since it buffers a whole result to align it.
const TABLE_DEFAULT_ROWS: u64 = 1000;

/// Receives the events of one run in order; an `Err` ends the run.
pub(crate) trait Sink {
    fn begin(&mut self, connection: &str) -> io::Result<()>;
    fn started(&mut self, index: usize, sql: &str, columns: &[ColumnInfo]) -> io::Result<()>;
    fn batch(&mut self, batch: &ResultBatch) -> io::Result<()>;
    fn finished(&mut self, outcome: &Outcome, elapsed: Duration) -> io::Result<()>;
    /// `sql` is None only when the statement's text is unknown.
    fn failed(
        &mut self,
        index: usize,
        sql: Option<&str>,
        error: &ExecuteError,
        elapsed: Duration,
    ) -> io::Result<()>;
    /// The statement was not run because nobody confirmed it.
    fn refused(&mut self, index: usize, sql: &str, refusal: &Refusal) -> io::Result<()>;
    /// `closing` is a failure the session reported only on close, such as a cut-short
    /// write's failed commit; it belongs to the run, since its statement was already reported.
    fn end(&mut self, closing: Option<&ExecuteError>) -> io::Result<()>;
}

/// Runs `sql` on `conn`, statement by statement, writing the chosen format to stdout.
/// A parameter or connect failure is an `Err` (exit 3); a statement or output failure is exit 1.
pub(crate) async fn execute(
    ws: &Workspace,
    conn: &ConnectionConfig,
    sql: &str,
    args: &ExecArgs,
) -> anyhow::Result<Exit> {
    // Parameters are checked against the text alone, so a bad flag never connects.
    let params = crate::params::values(conn.engine(), sql, &args.param, &args.param_null)?;
    let table = insert_table(conn, sql, args)?;
    let mut options = SessionOptions::default();
    options.force_read_only = args.read_only;
    options.statement_timeout = args.timeout;
    // Ctrl-C is taken over first, so a press during a slow connect abandons it cleanly.
    let interrupt =
        Interrupt::install().map_err(|e| anyhow::Error::new(e).context("cannot handle Ctrl-C"))?;
    let session = match open(ws, conn, options, &interrupt).await {
        Ok(session) => session,
        Err(e) if e.is::<Interrupted>() => return Ok(Exit::Failed),
        Err(e) => return Err(e),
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
    limits.max_rows = args.max_rows.or(match args.format {
        Format::Table => Some(TABLE_DEFAULT_ROWS),
        Format::Json
        | Format::Csv
        | Format::Jsonl
        | Format::Markdown
        | Format::Sql
        | Format::Xlsx => None,
    });
    let out = io::BufWriter::new(io::stdout());
    let name = conn.name();
    let engine = conn.engine();
    let run = Run {
        connection: name,
        sql,
        limits,
        yes: args.yes,
        confirm_writes: conn.confirms_writes(),
        production: conn.is_production(),
        params: &params,
        stop: &stop,
    };
    let exit = match args.format {
        Format::Table => {
            let mut sink =
                TableSink::new(out, io::stderr(), engine).with_default_cap(args.max_rows.is_none());
            run_and_close(session, &run, &mut sink).await
        }
        Format::Json => run_and_close(session, &run, &mut JsonSink::new(out, engine)).await,
        Format::Csv => {
            run_and_close(session, &run, &mut CsvSink::new(out, io::stderr(), engine)).await
        }
        Format::Jsonl => export(session, &run, ExportFormatKind::JsonLines, None).await,
        Format::Markdown => export(session, &run, ExportFormatKind::Markdown, None).await,
        Format::Sql => export(session, &run, ExportFormatKind::Insert, table).await,
        Format::Xlsx => export(session, &run, ExportFormatKind::Xlsx, None).await,
    };
    Ok(exit)
}

/// Runs the script into one core export writer per result on stdout.
async fn export(
    session: Session,
    run: &Run<'_>,
    kind: ExportFormatKind,
    table: Option<RelationRef>,
) -> Exit {
    let engine = session.engine();
    run_and_close(
        session,
        run,
        &mut ExportSink::new(kind, table, engine, io::stderr()),
    )
    .await
}

/// Checks the export formats' arguments before connecting: the table `--format sql` inserts
/// into, from `--table` or the one table a one-statement `sql` reads, and that `--format xlsx`
/// has a redirected stdout and one statement. An `Err` is a usage error.
fn insert_table(
    conn: &ConnectionConfig,
    sql: &str,
    args: &ExecArgs,
) -> anyhow::Result<Option<RelationRef>> {
    let engine = conn.engine();
    let sql_format = matches!(args.format, Format::Sql);
    if args.table.is_some() && !sql_format {
        anyhow::bail!("--table works only with --format sql");
    }
    if matches!(args.format, Format::Xlsx)
        && let Some(why) = xlsx_refusal(io::stdout().is_terminal(), statement_count(engine, sql))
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
    let (result, settled) = match run_script(&mut session, run, sink).await {
        Ok((exit, settled)) => (Ok(exit), settled),
        Err(e) => (Err(e), None),
    };
    let engine = session.engine();
    if let Some(s) = &settled {
        eprintln!(
            "error: after statement {}: {}",
            s.after,
            described(&s.error, engine)
        );
    }
    // Close drains a cut-short write, so its failed commit is only known here.
    let closed = session.close().await.err();
    if let Some(e) = &closed {
        eprintln!("error: after the last statement: {}", described(e, engine));
    }
    // The run has one error slot; the settle's stop is the one that ended the script.
    let closing = settled.as_ref().map(|s| &s.error).or(closed.as_ref());
    let failed = closing.is_some();
    // An output failure already broke the stream, so the sink is not ended after one.
    let ended = result.and_then(|exit| sink.end(closing).map(|()| exit));
    let exit = ended.unwrap_or_else(|e| {
        eprintln!("error: cannot write the output: {e}");
        Exit::Failed
    });
    if failed { exit.max(Exit::Failed) } else { exit }
}

/// A failure settling what a finished statement left owed, such as its drain past the cap,
/// met while preparing the next one. It belongs to the run, not to a statement.
struct Settled {
    /// The finished statement it follows, counted from 1.
    after: usize,
    error: ExecuteError,
}

/// The Ctrl-C state and the handle that stops the session's statement.
struct Stop<'a> {
    interrupt: &'a Interrupt,
    cancel: &'a CancelHandle,
}

/// Streams every statement to `sink`, stopping at the first failure or Ctrl-C; the caller
/// ends the sink with the [`Settled`] failure, if any.
async fn run_script(
    session: &mut Session,
    run: &Run<'_>,
    sink: &mut impl Sink,
) -> io::Result<(Exit, Option<Settled>)> {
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
                // Past the script's end, inside the previous result's unit, or stopped at the
                // drain cap (only a drain raises it), the error settled what came before.
                let (text, continues) = prepare_failure(sql, &ranges, index);
                let settling =
                    text.is_none() || continues || matches!(e, ExecuteError::StoppedAtDrainCap);
                if settling && index > 0 {
                    settled = Some(Settled {
                        after: index,
                        error: e,
                    });
                } else {
                    sink.failed(index, text, &e, started.elapsed())?;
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
        let mut stream = match pending.execute(limits).await {
            Ok(s) => s,
            Err(e) => {
                sink.failed(index, Some(&text), &e, started.elapsed())?;
                exit = Exit::Failed;
                break;
            }
        };
        // A press between the check above and `execute` marked the previous statement;
        // repeating the cancel reaches this one.
        if stop.interrupt.stopped() {
            stop.cancel.cancel();
        }
        sink.started(index, &text, stream.columns())?;
        while let Some(batch) = match stream.next_batch().await {
            Ok(b) => b,
            Err(e) => {
                sink.failed(index, Some(&text), &e, started.elapsed())?;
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
                started.elapsed(),
            )?;
            exit = Exit::Failed;
            break;
        };
        sink.finished(&outcome, started.elapsed())?;
        index += 1;
    }
    if stop.interrupt.stopped() {
        eprintln!("interrupted");
        exit = exit.max(Exit::Failed);
    }
    Ok((exit, settled))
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
}
