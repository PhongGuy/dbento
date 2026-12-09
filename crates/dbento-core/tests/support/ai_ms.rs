//! A SQL Server database with `dbo.t(id, name, email)` holding one row and user `dbento_ai`
//! (without a login) that may read `id` and `name` and is denied `email`, and AI sessions on it.
use std::path::{Path, PathBuf};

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
            Err(ConnectError::AiAccess { error, .. }) => Err(error),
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
}
