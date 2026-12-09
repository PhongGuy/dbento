//! A SQL Server database with `dbo.t(id, name, email)` holding one row and user `dbento_ai`
//! (without a login) that may read `id` and `name` and is denied `email`, and AI sessions on it.
//! Tests whose verdict rests on pass A's server-wide scan run their cases with `run_cases!` on
//! one throwaway server per file.
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::FutureExt;

use dbento_core::{AiAccessError, ConnectError, Secret, Session, Workspace, connect};
use dbento_testkit::{MS_SECRET_VAR, MsDb};

use crate::support::ai_my::ai_options;

pub const AI: &str = "dbento_ai";
pub const EMAIL: &[&str] = &["dbo.t.email"];

pub const AI_SETUP: &[&str] = &[
    "CREATE TABLE dbo.t (id int PRIMARY KEY, name nvarchar(20), email nvarchar(50))",
    "INSERT dbo.t VALUES (1, N'n1', N'alice@x.com')",
    "CREATE USER dbento_ai WITHOUT LOGIN",
    "GRANT SELECT ON dbo.t (id, name) TO dbento_ai",
    "DENY SELECT ON dbo.t (email) TO dbento_ai",
];

/// The check's probe batch for `select`: run one level down so its error is caught, then the
/// error number (0 when it ran) and HAS_PERMS_BY_NAME for SELECT on `column` of `table`.
pub fn probe(table: &str, column: &str, select: &str) -> String {
    let q = |s: &str| s.replace('\'', "''");
    format!(
        "DECLARE @e int = 0; BEGIN TRY EXEC sys.sp_executesql N'{}'; END TRY \
         BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; \
         SELECT CAST(@e AS nvarchar(11)), \
         CAST(HAS_PERMS_BY_NAME(N'{}', N'OBJECT', N'SELECT', N'{}', N'COLUMN') AS nvarchar(2))",
        q(select),
        q(table),
        q(column)
    )
}

pub struct AiMs {
    pub db: MsDb,
}

impl AiMs {
    pub async fn new() -> AiMs {
        AiMs::on(dbento_testkit::mssql_db().await).await
    }

    /// The fixture in a fresh database of its own on `server`.
    pub async fn on_server(server: &MsDb) -> AiMs {
        AiMs::on(server.sibling().await).await
    }

    pub async fn on(db: MsDb) -> AiMs {
        let fx = AiMs { db };
        for sql in AI_SETUP {
            fx.exec(sql).await;
        }
        fx
    }

    /// Runs one batch as the harness login on the test database; panics naming it on error.
    pub async fn exec(&self, sql: &str) {
        let mut c = self.db.client().await;
        c.simple_query(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .into_results()
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// Runs one batch in master, where server-level grants must be made.
    pub async fn master(&self, sql: &str) {
        let q = sql.replace('\'', "''");
        self.exec(&format!("EXEC master.sys.sp_executesql N'{q}'"))
            .await;
    }

    /// Connection `ms` logging in as `user`, `extra` on its table, `ai.user` = dbento_ai.
    pub fn workspace_as(&self, user: &str, extra: &str, hidden: &[&str]) -> Workspace {
        let list: Vec<String> = hidden.iter().map(|h| format!("'{h}'")).collect();
        let text = format!(
            "dbento = 1\n[connections.ms]\nengine = \"mssql\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{user}\"\nsecret = {{ env = \"{MS_SECRET_VAR}\" }}\ntls = \"off\"\n{extra}\n[connections.ms.ai]\nuser = \"{AI}\"\nhidden = [{}]\n",
            self.db.host(),
            self.db.port(),
            self.db.database(),
            list.join(", ")
        );
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
            .unwrap_or_else(|e| panic!("the fixture workspace: {e}"))
    }

    /// An AI session as `user`, read-only when `read_only`.
    pub async fn try_ai_as(
        &self,
        user: &str,
        password: &str,
        extra: &str,
        hidden: &[&str],
        read_only: bool,
    ) -> Result<Session, ConnectError> {
        let ws = self.workspace_as(user, extra, hidden);
        let conn = ws
            .declared("ms")
            .unwrap_or_else(|| panic!("the fixture declares no connection ms"));
        let mut opts = ai_options(None);
        opts.force_read_only = read_only;
        connect(&ws, conn, Some(Secret::new(password)), opts).await
    }

    /// An AI session as the harness login.
    pub async fn try_ai(
        &self,
        extra: &str,
        hidden: &[&str],
        read_only: bool,
    ) -> Result<Session, ConnectError> {
        let (user, password) = (self.db.user().to_owned(), self.db.password().to_owned());
        self.try_ai_as(&user, &password, extra, hidden, read_only)
            .await
    }

    pub async fn ai(&self, hidden: &[&str], read_only: bool) -> Session {
        self.try_ai("", hidden, read_only)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// The check's verdict as `user`: Ok once a read-only AI session opens, else its finding.
    pub async fn check_as(
        &self,
        user: &str,
        password: &str,
        hidden: &[&str],
    ) -> Result<(), AiAccessError> {
        match self.try_ai_as(user, password, "", hidden, true).await {
            Ok(s) => {
                s.close().await.unwrap_or_else(|e| panic!("close: {e}"));
                Ok(())
            }
            Err(ConnectError::AiAccess { mut error, .. }) => {
                if let AiAccessError::CheckFailed { message, .. } = &mut error
                    && let Some(name) = named_database(message)
                {
                    // The harness client opens the fixture's own database, which may be the
                    // one at fault, so a failed diagnosis must not hide the verdict.
                    let seen = AssertUnwindSafe(self.diagnose(&name))
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|_| "the diagnosis itself failed".to_owned());
                    message.push_str(&format!("\n[test diagnostics for {name}]\n{seen}"));
                }
                Err(error)
            }
            Err(e) => panic!("not a check verdict: {e}"),
        }
    }

    pub async fn check(&self, hidden: &[&str]) -> Result<(), AiAccessError> {
        let (user, password) = (self.db.user().to_owned(), self.db.password().to_owned());
        self.check_as(&user, &password, hidden).await
    }

    /// Each of `sqls` on one raw client switched to dbento_ai WITH NO REVERT: the first result's
    /// cells as text (each must be a string type), or the server's error number.
    pub async fn as_ai_all(&self, sqls: &[&str]) -> Vec<Result<Vec<Vec<Option<String>>>, u32>> {
        let mut c = self.db.client().await;
        let switch = format!("EXECUTE AS USER = N'{AI}' WITH NO REVERT");
        c.simple_query(&switch)
            .await
            .unwrap_or_else(|e| panic!("{switch}: {e}"))
            .into_results()
            .await
            .unwrap_or_else(|e| panic!("{switch}: {e}"));
        let mut out = Vec::new();
        for sql in sqls {
            #[allow(
                clippy::wildcard_enum_match_arm,
                reason = "only a server error carries a number; the rest fail the test"
            )]
            let code = |e: tiberius::error::Error| match e {
                tiberius::error::Error::Server(t) => t.code(),
                other => panic!("{sql}: {other}"),
            };
            let rows = match c.simple_query(*sql).await {
                Ok(stream) => stream.into_first_result().await.map_err(code),
                Err(e) => Err(code(e)),
            };
            out.push(rows.map(|rows| {
                rows.iter()
                    .map(|r| {
                        (0..r.len())
                            .map(|i| {
                                r.try_get::<&str, usize>(i)
                                    .unwrap_or_else(|e| panic!("{sql}: cell {i}: {e}"))
                                    .map(str::to_owned)
                            })
                            .collect()
                    })
                    .collect()
            }));
        }
        out
    }

    pub async fn as_ai(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, u32> {
        self.as_ai_all(&[sql]).await.remove(0)
    }

    /// Every row of `sql` as text (each cell must be a string type), or the error as text.
    async fn texts(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
        let mut c = self.db.client().await;
        let rows = c
            .simple_query(sql)
            .await
            .map_err(|e| e.to_string())?
            .into_first_result()
            .await
            .map_err(|e| e.to_string())?;
        rows.iter()
            .map(|r| {
                (0..r.len())
                    .map(|i| {
                        r.try_get::<&str, usize>(i)
                            .map(|c| c.map(str::to_owned))
                            .map_err(|e| e.to_string())
                    })
                    .collect()
            })
            .collect()
    }

    /// What sa sees of database `name` now: its sys.databases row and access, its state again a
    /// second later, and the sessions, requests and locks in it with each holder's input buffer.
    async fn diagnose(&self, name: &str) -> String {
        let lit = name.replace('\'', "''");
        let mut out = String::new();
        let mut line = |label: &str, got: &Result<Vec<Vec<Option<String>>>, String>| {
            out.push_str(&format!("{label}: {got:?}\n"));
        };
        let row = self
            .texts(&format!(
                "SELECT state_desc, user_access_desc, CAST(is_auto_close_on AS nvarchar(2)), \
                 CONVERT(nvarchar(30), create_date, 126), CAST(HAS_DBACCESS(name) AS nvarchar(2)), \
                 CAST(database_id AS nvarchar(11)) FROM sys.databases WHERE name = N'{lit}'"
            ))
            .await;
        line(
            "state, user_access, auto_close, created, HAS_DBACCESS, id",
            &row,
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        let again = self
            .texts(&format!(
                "SELECT state_desc FROM sys.databases WHERE name = N'{lit}'"
            ))
            .await;
        line("state 1 s later", &again);
        let Some(id) = row
            .ok()
            .and_then(|r| r.first().and_then(|c| c.get(5).cloned().flatten()))
            .and_then(|id| id.parse::<i32>().ok())
        else {
            return out;
        };
        let mut holders = Vec::new();
        for (label, sql) in [
            (
                "sessions (id, login, status, program)",
                format!(
                    "SELECT CAST(session_id AS nvarchar(11)), login_name, status, program_name \
                     FROM sys.dm_exec_sessions WHERE database_id = {id}"
                ),
            ),
            (
                "requests (session, command, wait_type, blocked by)",
                format!(
                    "SELECT CAST(session_id AS nvarchar(11)), command, wait_type, \
                     CAST(blocking_session_id AS nvarchar(11)) \
                     FROM sys.dm_exec_requests WHERE database_id = {id}"
                ),
            ),
            (
                "locks (session, resource, mode, status)",
                format!(
                    "SELECT CAST(request_session_id AS nvarchar(11)), resource_type, \
                     request_mode, request_status FROM sys.dm_tran_locks \
                     WHERE resource_database_id = {id}"
                ),
            ),
        ] {
            let got = self.texts(&sql).await;
            for r in got.iter().flatten() {
                if let Some(Ok(sid)) = r.first().cloned().flatten().map(|s| s.parse::<i32>())
                    && !holders.contains(&sid)
                {
                    holders.push(sid);
                }
            }
            line(label, &got);
        }
        for sid in holders {
            let got = self
                .texts(&format!(
                    "SELECT event_info FROM sys.dm_exec_input_buffer({sid}, NULL)"
                ))
                .await;
            line(&format!("input buffer of session {sid}"), &got);
        }
        out
    }
}

/// The unbracketed name of the first `database [...]` a check message names, if any.
fn named_database(message: &str) -> Option<String> {
    let rest = &message[message.find("database [")? + "database [".len()..];
    Some(rest[..rest.find(']')?].to_owned())
}

/// Runs the case `start` makes, true when it finished without a panic; the panic's own message
/// is printed by the hook as usual.
pub async fn passes<F: Future<Output = ()>>(start: impl FnOnce() -> F) -> bool {
    // The case's future is made in this frame and moved to the heap, so the caller running many
    // cases holds only a closure and a pointer per case, never every case's state inline.
    AssertUnwindSafe(Box::pin(start()))
        .catch_unwind()
        .await
        .is_ok()
}

/// Runs each named case on `$server` in turn, every one even after a failure, then fails
/// naming every case that panicked.
#[allow(
    unused_macros,
    reason = "only the files that run cases on their own server use it"
)]
macro_rules! run_cases {
    ($server:expr; $($case:ident),+ $(,)?) => {{
        let mut failed: Vec<&str> = Vec::new();
        $(
            if !crate::support::ai_ms::passes(|| $case($server)).await {
                failed.push(stringify!($case));
            }
        )+
        assert!(failed.is_empty(), "failed cases: {failed:?}");
    }};
}
#[allow(
    unused_imports,
    reason = "only the files that run cases on their own server use it"
)]
pub(crate) use run_cases;
