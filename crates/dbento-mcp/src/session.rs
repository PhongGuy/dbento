//! What every tool call shares: the session it opened, cancellation and the history.

use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::LazyLock;
use std::time::Duration;

use dbento_core::{
    CancelHandle, ConnectionConfig, Engine, ExecuteError, History, HistoryEntry,
    ReadOnlyEnforcement, Session, read_only_residual,
};
use rmcp::RoleServer;
use rmcp::service::RequestContext;

use crate::error::ToolError;

const ENFORCED: &str = "Read-only sessions on this connection are enforced by the database.";

// What the m1 spec records as outside `BEGIN READ ONLY`.
const POSTGRES: &str = "Read-only sessions on this connection are enforced by the database: each \
    statement runs in `BEGIN READ ONLY`. The server still lets a few things through: functions \
    that open their own connections, such as `dblink_exec` where the dblink extension is \
    installed, and admin functions whose effect is not transactional, such as \
    `pg_terminate_backend`, `pg_cancel_backend` and `pg_stat_reset`. For a production database, \
    use a role without the privileges the rest need; it can still cancel or terminate backends of \
    its own role.";

// The level follows the server, so the text names both. MariaDB is the same engine and takes it.
const MYSQL: &str = "The level of a read-only session on this connection follows its server and is \
    known only after connecting: `database` where the server offers XA transactions, because \
    Dbento then holds each statement in one that the statement cannot end, and `best_effort` on \
    Galera and on servers without them, where each statement runs in a read-only transaction that \
    some statements can get past. At either level the server still lets a few things through: \
    `SELECT ... INTO OUTFILE` and `DUMPFILE`, `SET GLOBAL` and `SET PERSIST`, and `GET_LOCK`. On \
    MariaDB an account with administrative rights, or one that can read the server's statement \
    logs, can still get around the protection. The best protection is an account granted only \
    SELECT. Each `query` result carries the level.";

// The claims below are measured, and the forms BEST_EFFORT quotes are pinned in
// classify/mssql/tests.rs; a claim added here needs a measurement first.
const SQL_SERVER_READER: &str = "Read-only sessions on this connection are enforced by the \
    database: they run as the `read_only_user` principal, so permission checks refuse writes. \
    Not closed: procedures granted to public that write through ownership chaining, here or in \
    master and msdb (`msdb.dbo.sp_sysdac_delete_history` runs for any login), and the principal's \
    own DEFAULT_SCHEMA unless the setup denies ALTER ANY USER. A hidden commit followed by an \
    error keeps such a write and reports only the error.";

const BEST_EFFORT: &str = "Read-only sessions on this connection are best effort, not enforced \
    by the database: without `read_only_user`, Dbento fences each batch in a transaction it \
    rolls back and refuses the batches it can parse as writes, a lone EXEC included. A login \
    with the rights can get past the fence with a hidden commit in a batch the parser rejects: \
    `SELECT 1 AS one EXEC('COMMIT COMMIT DROP DATABASE victim')` drops the database, \
    `SELECT 1 AS one EXEC('COMMIT COMMIT KILL 999')` reaches KILL, and \
    `EXEC('COMMIT COMMIT') SHUTDOWN WITH NOWAIT` stops the server, with SHUTDOWN as a top-level \
    statement (the server refuses it inside an EXEC string). Ordinary writes in such a batch \
    persist too, and Dbento does not always report them: not when the batch then raises an \
    error or is stopped, and not when the commit sits in the part of a response a cut discards. \
    Some effects need no commit: UPDATE STATISTICS, sequence values and identity values move \
    although the fence rolls back, as do server-level side effects the login's privileges allow. \
    By decision SHUTDOWN stays out of Dbento's refusals (layer 3): `read_only_user` is the \
    answer. The session then runs as a reader principal, which holds none of those rights.";

// The level follows the login, so the text names both and leaves the answer to each `query`;
// the residual is core's, shared with the CLI and the app.
static SURREALDB: LazyLock<String> = LazyLock::new(|| {
    format!(
        "The level of a read-only session on this connection depends on its login and is known \
         only after connecting: `database` for a VIEWER login, whose writes the server refuses, \
         and `best_effort` for any other, where Dbento runs each statement in a transaction it \
         cancels and refuses statements it reads as writes. Each `query` result carries the \
         level. {}",
        read_only_residual(Engine::Surrealdb).unwrap_or_default()
    )
});

// As SurrealDB's, the level follows who connects: here the privileges of the URI's user.
const MONGODB: &str = "The level of a read-only session on this connection follows the \
    privileges of the user in its `uri` and is known only after connecting: `database` when \
    every privilege is a read action, so the server refuses writes, and `best_effort` otherwise, \
    where Dbento refuses every statement it reads as a write or cannot classify before sending \
    it but the user itself can write. Each `query` result carries the level.";

// As MongoDB's, the level follows the credential: here the claims of the connection's token.
const LIBSQL: &str = "The level of a read-only session on this connection follows its token and \
    is known only after connecting: `database` for a read-only token (`turso db tokens create \
    --read-only`), whose writes the server refuses, and `best_effort` for any other, where \
    Dbento refuses ATTACH, DETACH, PRAGMA and every statement the server describes as a write \
    before sending it. Each `query` result carries the level.";

// As SurrealDB's, the level follows the login: here the ACL of the connection's user.
static REDIS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "The level of a read-only session on this connection follows the ACL of its user and is \
         known only after connecting: `database` for a user such as `dbento_ro` whose ACL \
         allows only read commands, so the server refuses writes, and `best_effort` for any \
         other, where Dbento refuses every command it reads as a write. Each `query` result \
         carries the level. {}",
        read_only_residual(Engine::Redis).unwrap_or_default()
    )
});

// DynamoDB's level is always best effort: only IAM, which Dbento cannot see, refuses writes, so
// the text names the reader policy through core's residual rather than SQL Server's remedy.
static DYNAMODB: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Dbento sends only reads on this connection and refuses every statement it reads as a \
         write or cannot classify. {}",
        read_only_residual(Engine::Dynamodb).unwrap_or_default()
    )
});

// S3 likewise: the driver has no operation that writes, and only IAM stops another tool.
static S3: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Dbento sends only listing and read calls on this connection; it has no operation that \
         writes. {}",
        read_only_residual(Engine::S3).unwrap_or_default()
    )
});

/// The level's name in `list_connections`.
pub(crate) fn enforcement_name(level: ReadOnlyEnforcement) -> &'static str {
    match level {
        ReadOnlyEnforcement::Database => "database",
        ReadOnlyEnforcement::BestEffort => "best_effort",
    }
}

/// What a read-only session at `level` on `engine` does and does not stop, in words for a client.
fn session_description(engine: Engine, level: ReadOnlyEnforcement) -> &'static str {
    match level {
        ReadOnlyEnforcement::Database if engine == Engine::Mssql => SQL_SERVER_READER,
        ReadOnlyEnforcement::Database if engine == Engine::Postgres => POSTGRES,
        ReadOnlyEnforcement::Database => ENFORCED,
        ReadOnlyEnforcement::BestEffort if engine == Engine::Dynamodb => DYNAMODB.as_str(),
        ReadOnlyEnforcement::BestEffort if engine == Engine::S3 => S3.as_str(),
        ReadOnlyEnforcement::BestEffort => BEST_EFFORT,
    }
}

/// The level name and text `list_connections` shows for a connection configured at `level`.
/// SurrealDB's, MongoDB's, Redis's and libSQL's levels follow the login or token, and MySQL's
/// the server, which only a connection reveals.
pub(crate) fn listed_level(
    engine: Engine,
    level: ReadOnlyEnforcement,
) -> (&'static str, &'static str) {
    if engine == Engine::Surrealdb {
        return ("unknown", SURREALDB.as_str());
    }
    if engine == Engine::Mongodb {
        return ("unknown", MONGODB);
    }
    if engine == Engine::Redis {
        return ("unknown", REDIS.as_str());
    }
    if engine == Engine::Libsql {
        return ("unknown", LIBSQL);
    }
    if engine == Engine::Mysql {
        return ("unknown", MYSQL);
    }
    (enforcement_name(level), session_description(engine, level))
}

/// The server's timeout or the connection's own, whichever is shorter.
pub(crate) fn effective_timeout(flag: Duration, own: Option<Duration>) -> Duration {
    own.map_or(flag, |own| own.min(flag))
}

/// What a client's cancel answers on `engine`, worded for what the stop kept.
fn cancelled(engine: Engine) -> ToolError {
    ToolError::from_execute_on(&ExecuteError::Cancelled, engine)
}

/// Runs `work` until it ends or the client cancels the request; a cancel fires `cancel` and
/// answers `cancelled` in `engine`'s words.
pub(crate) async fn until_cancelled<T>(
    context: &RequestContext<RoleServer>,
    cancel: &CancelHandle,
    engine: Engine,
    work: impl Future<Output = Result<T, ToolError>>,
) -> Result<T, ToolError> {
    // rmcp keeps the handler running after a client cancel, so the statement is stopped in
    // the database here; dropping the work alone would leave it running server side.
    match first_cancel(context.ct.cancelled(), work).await {
        Some(r) => r,
        None => {
            cancel.cancel();
            Err(cancelled(engine))
        }
    }
}

/// `work`'s output, or None once `cancelled` resolves; a cancel already fired wins without
/// `work` ever being polled.
pub(crate) async fn first_cancel<T>(
    cancelled: impl Future<Output = ()>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancelled => None,
        r = work => Some(r),
    }
}

/// The longest engine bound on a stop (10 s), plus 2 s for its answer to arrive.
pub(crate) const STOP_WAIT: Duration = Duration::from_secs(12);

/// `work`'s own answer, even once the client cancels the request: the cancel fires `cancel` and
/// `work` then has `STOP_WAIT` to say what really happened. `None` when it did not, with `work`
/// dropped; a cancel seen before `work` started answers `not_sent` and never starts it.
pub(crate) async fn until_answered<T>(
    context: &RequestContext<RoleServer>,
    cancel: &CancelHandle,
    work: impl Future<Output = Result<T, ToolError>>,
) -> Option<Result<T, ToolError>> {
    answered_within(context.ct.cancelled(), || cancel.cancel(), STOP_WAIT, work).await
}

/// `until_answered` with its cancel, stop and bound given.
pub(crate) async fn answered_within<T>(
    cancelled: impl Future<Output = ()>,
    stop: impl FnOnce(),
    wait: Duration,
    work: impl Future<Output = Result<T, ToolError>>,
) -> Option<Result<T, ToolError>> {
    let mut work = pin!(work);
    let mut started = false;
    // Biased, so a cancel that came first leaves the work unstarted and nothing sent.
    tokio::select! {
        biased;
        () = cancelled => {}
        r = poll_fn(|cx| {
            started = true;
            work.as_mut().poll(cx)
        }) => return Some(r),
    }
    if !started {
        return Some(Err(ToolError::not_sent()));
    }
    stop();
    tokio::time::timeout(wait, work).await.ok()
}

/// A session on one exposed connection, with where it came from.
pub(crate) struct Opened {
    /// The workspace folder the connection was read from.
    pub dir: PathBuf,
    /// The connection as configured when the call started.
    pub conn: ConnectionConfig,
    /// The open session; the caller closes it.
    pub session: Session,
}

/// Appends `entry` off the async runtime; a failure goes to stderr, never to the client.
pub(crate) async fn record(path: &Path, entry: HistoryEntry) {
    let path = path.to_path_buf();
    let written = tokio::task::spawn_blocking(move || History::open(&path)?.append(&entry))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    if let Err(e) = written {
        eprintln!("dbento mcp: cannot write the query history: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::error::RunClass;

    #[test]
    fn a_libsql_listing_says_the_level_follows_the_token() {
        let (name, text) = listed_level(Engine::Libsql, ReadOnlyEnforcement::BestEffort);
        assert_eq!(name, "unknown");
        for word in [
            "token",
            "turso db tokens create --read-only",
            "`database`",
            "`best_effort`",
            "PRAGMA",
        ] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert!(!text.contains("read_only_user"), "{text}");
    }

    #[test]
    fn the_shorter_timeout_wins() {
        let s = Duration::from_secs;
        assert_eq!(effective_timeout(s(30), None), s(30));
        assert_eq!(
            effective_timeout(s(30), Some(Duration::from_millis(300))),
            Duration::from_millis(300)
        );
        assert_eq!(effective_timeout(s(1), Some(s(10))), s(1));
    }

    #[tokio::test]
    async fn a_cancel_already_fired_wins_without_polling_the_work() {
        // An unbiased select picks a ready branch at random, so many rounds catch it.
        for _ in 0..64 {
            let polled = std::cell::Cell::new(false);
            let work = async {
                polled.set(true);
                1
            };
            assert_eq!(first_cancel(std::future::ready(()), work).await, None);
            assert!(!polled.get(), "the work was polled after the cancel");
        }
    }

    #[tokio::test]
    async fn work_that_ends_first_is_returned() {
        assert_eq!(
            first_cancel(std::future::pending(), async { 7 }).await,
            Some(7)
        );
    }

    /// A cancel that arrives once the work has started.
    async fn cancel_after_the_start() {
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn a_cancel_already_fired_answers_not_sent_without_polling_the_work() {
        // An unbiased select picks a ready branch at random, so many rounds catch it.
        for _ in 0..64 {
            let (polled, stops) = (Cell::new(false), Cell::new(0));
            let work = async {
                polled.set(true);
                Ok(1)
            };
            let answer = answered_within(
                std::future::ready(()),
                || stops.set(stops.get() + 1),
                Duration::from_secs(5),
                work,
            )
            .await;
            let Some(Err(e)) = answer else {
                panic!("{answer:?}");
            };
            assert_eq!(e.run_class(), Some(RunClass::NotSent));
            assert!(!polled.get(), "the work was polled after the cancel");
            assert_eq!(stops.get(), 0, "there was nothing to stop");
        }
    }

    #[tokio::test]
    async fn work_that_answers_after_the_stop_is_believed() {
        for refused in [false, true] {
            let stops = Cell::new(0);
            let (stopped, heard) = tokio::sync::oneshot::channel();
            let work = async {
                heard.await.unwrap();
                if refused {
                    Err(ToolError::new("database", "refused".to_owned()))
                } else {
                    Ok(7)
                }
            };
            let answer = answered_within(
                cancel_after_the_start(),
                || {
                    stops.set(stops.get() + 1);
                    stopped.send(()).unwrap();
                },
                Duration::from_secs(5),
                work,
            )
            .await;
            match answer {
                Some(Ok(7)) if !refused => {}
                Some(Err(e)) if refused => assert_eq!(e.code(), "database"),
                other => panic!("{other:?}"),
            }
            assert_eq!(stops.get(), 1);
        }
    }

    #[tokio::test]
    async fn work_silent_past_the_bound_is_given_up() {
        let stops = Cell::new(0);
        let answer = answered_within::<()>(
            cancel_after_the_start(),
            || stops.set(stops.get() + 1),
            Duration::from_millis(50),
            std::future::pending(),
        )
        .await;
        assert!(answer.is_none(), "{answer:?}");
        assert_eq!(stops.get(), 1);
    }

    #[tokio::test]
    async fn nothing_is_stopped_without_a_cancel() {
        let stops = Cell::new(0);
        let work = async {
            tokio::task::yield_now().await;
            Ok(7)
        };
        let answer = answered_within(
            std::future::pending(),
            || stops.set(stops.get() + 1),
            Duration::ZERO,
            work,
        )
        .await;
        assert!(matches!(answer, Some(Ok(7))), "{answer:?}");
        assert_eq!(stops.get(), 0);
    }

    #[test]
    fn a_client_cancel_on_sql_server_says_what_the_batch_may_have_kept() {
        let on_mssql = cancelled(Engine::Mssql);
        assert_eq!(on_mssql.code(), "cancelled");
        assert!(
            on_mssql.message().contains("may have kept"),
            "{}",
            on_mssql.message()
        );
        assert_eq!(
            cancelled(Engine::Postgres).message(),
            "the statement was cancelled"
        );
    }

    // The exact text is the contract: the standing decision says what a client must be told.
    #[test]
    fn a_best_effort_session_states_the_hole_with_its_true_forms_and_the_fix() {
        assert_eq!(
            session_description(Engine::Mssql, ReadOnlyEnforcement::BestEffort),
            "Read-only sessions on this connection are best effort, not enforced by the database: \
             without `read_only_user`, Dbento fences each batch in a transaction it rolls back and \
             refuses the batches it can parse as writes, a lone EXEC included. A login with the \
             rights can get past the fence with a hidden commit in a batch the parser rejects: \
             `SELECT 1 AS one EXEC('COMMIT COMMIT DROP DATABASE victim')` drops the database, \
             `SELECT 1 AS one EXEC('COMMIT COMMIT KILL 999')` reaches KILL, and \
             `EXEC('COMMIT COMMIT') SHUTDOWN WITH NOWAIT` stops the server, with SHUTDOWN as a \
             top-level statement (the server refuses it inside an EXEC string). Ordinary writes in \
             such a batch persist too, and Dbento does not always report them: not when the batch \
             then raises an error or is stopped, and not when the commit sits in the part of a \
             response a cut discards. Some effects need no commit: UPDATE STATISTICS, sequence \
             values and identity values move although the fence rolls back, as do server-level \
             side effects the login's privileges allow. By decision SHUTDOWN stays out of \
             Dbento's refusals (layer \
             3): `read_only_user` is the answer. The session then runs as a reader principal, \
             which holds none of those rights."
        );
    }

    #[test]
    fn a_postgres_session_lists_what_the_server_still_lets_through() {
        assert_eq!(
            session_description(Engine::Postgres, ReadOnlyEnforcement::Database),
            "Read-only sessions on this connection are enforced by the database: each statement \
             runs in `BEGIN READ ONLY`. The server still lets a few things through: functions \
             that open their own connections, such as `dblink_exec` where the dblink extension \
             is installed, and admin functions whose effect is not transactional, such as \
             `pg_terminate_backend`, \
             `pg_cancel_backend` and `pg_stat_reset`. For a production database, use a role \
             without the privileges the rest need; it can still cancel or terminate backends of \
             its own role."
        );
    }

    // MariaDB shares this arm: `mariadb` is an alias of the `mysql` engine.
    #[test]
    fn a_mysql_listing_leaves_the_level_open_and_names_what_still_passes() {
        for level in [
            ReadOnlyEnforcement::Database,
            ReadOnlyEnforcement::BestEffort,
        ] {
            let (name, text) = listed_level(Engine::Mysql, level);
            assert_eq!(name, "unknown");
            for word in [
                "`database`",
                "`best_effort`",
                "XA transactions",
                "Galera",
                "`SELECT ... INTO OUTFILE`",
                "`DUMPFILE`",
                "`SET GLOBAL`",
                "`SET PERSIST`",
                "`GET_LOCK`",
                "MariaDB",
                "statement logs",
                "only SELECT",
                "Each `query` result carries the level",
            ] {
                assert!(text.contains(word), "{word}: {text}");
            }
            for word in ["read_only_user", "FLUSH", "detect"] {
                assert!(!text.contains(word), "{word}: {text}");
            }
        }
    }

    #[test]
    fn a_database_session_says_who_enforces_it_and_a_reader_its_documented_limit() {
        assert_eq!(
            session_description(Engine::Sqlite, ReadOnlyEnforcement::Database),
            "Read-only sessions on this connection are enforced by the database."
        );
        assert_eq!(
            session_description(Engine::Mssql, ReadOnlyEnforcement::Database),
            "Read-only sessions on this connection are enforced by the database: they run as the \
             `read_only_user` principal, so permission checks refuse writes. Not closed: procedures \
             granted to public that write through ownership chaining, here or in master and msdb \
             (`msdb.dbo.sp_sysdac_delete_history` runs for any login), and the principal's own \
             DEFAULT_SCHEMA unless the setup denies ALTER ANY USER. A hidden commit followed by an \
             error keeps such a write and reports only the error."
        );
        assert_eq!(enforcement_name(ReadOnlyEnforcement::Database), "database");
        assert_eq!(
            enforcement_name(ReadOnlyEnforcement::BestEffort),
            "best_effort"
        );
    }

    #[test]
    fn a_dynamodb_listing_says_best_effort_in_iam_terms() {
        let (name, text) = listed_level(Engine::Dynamodb, ReadOnlyEnforcement::BestEffort);
        assert_eq!(name, "best_effort");
        for word in ["only reads", "IAM", "dynamodb:PartiQLSelect"] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert!(!text.contains("read_only_user"), "{text}");
    }

    #[test]
    fn an_s3_listing_says_best_effort_with_no_write_operation() {
        let (name, text) = listed_level(Engine::S3, ReadOnlyEnforcement::BestEffort);
        assert_eq!(name, "best_effort");
        for word in ["listing and read calls", "IAM", "s3:GetObject"] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert!(
            !text.contains("read_only_user") && !text.contains("EXEC"),
            "{text}"
        );
    }
}
