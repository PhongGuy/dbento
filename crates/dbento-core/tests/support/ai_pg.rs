//! A Postgres database with table `t(id, name, email)` holding one row, and an AI login that
//! may read `id` and `name` only.
use std::path::{Path, PathBuf};

use dbento_core::{AiAccessError, Secret, SessionOptions, Workspace, connect, verify_ai_access};
use dbento_testkit::PgDb;

pub struct AiPg {
    pub db: PgDb,
    pub login: String,
}

impl AiPg {
    pub async fn new() -> AiPg {
        AiPg::on(dbento_testkit::pg_db().await).await
    }

    pub async fn on(db: PgDb) -> AiPg {
        AiPg::named(db, "ai").await
    }

    /// The fixture with the AI login made by `db.role(suffix, ..)`, so a suffix that needs
    /// quoting gives a login that does too.
    pub async fn named(db: PgDb, suffix: &str) -> AiPg {
        let login = db.role(suffix, "LOGIN").await;
        let fx = AiPg { db, login };
        fx.admin(
            "CREATE TABLE t(id int, name text, email text);
             INSERT INTO t VALUES (1, 'n1', 'alice@x.com');
             GRANT USAGE ON SCHEMA public TO {ai};
             GRANT SELECT (id, name) ON t TO {ai}",
        )
        .await;
        fx
    }

    /// Runs `sql` as the server's admin in the test database, `{ai}` standing for the login.
    pub async fn admin(&self, sql: &str) {
        let sql = sql.replace("{ai}", &format!("\"{}\"", self.login));
        self.db
            .admin()
            .await
            .batch_execute(&sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    pub async fn version(&self) -> i32 {
        self.db
            .scalar("SHOW server_version_num")
            .await
            .unwrap()
            .parse()
            .unwrap()
    }

    pub fn secret(&self) -> Secret {
        Secret::new(self.db.password())
    }

    /// A workspace whose connection `pg` logs in as `user`, with `ai.user` the AI login and
    /// `ai.hidden` the names in `hidden` (written as TOML literal strings).
    pub fn workspace(&self, user: &str, hidden: &[&str]) -> Workspace {
        let list: Vec<String> = hidden.iter().map(|h| format!("'{h}'")).collect();
        let text = format!(
            "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{user}\"\n[connections.pg.ai]\nuser = \"{}\"\nhidden = [{}]\n",
            self.db.host(),
            self.db.port(),
            self.db.database(),
            self.login,
            list.join(", ")
        );
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
    }

    /// The check for `hidden`, in a session logged in directly as the AI login.
    pub async fn check(&self, hidden: &[&str]) -> Result<(), AiAccessError> {
        let ws = self.workspace(&self.login, hidden);
        let conn = ws.declared("pg").unwrap();
        let mut s = connect(&ws, conn, Some(self.secret()), SessionOptions::default())
            .await
            .unwrap();
        let checked = verify_ai_access(&mut s, conn.ai().unwrap()).await;
        s.close().await.unwrap();
        checked
    }
}
