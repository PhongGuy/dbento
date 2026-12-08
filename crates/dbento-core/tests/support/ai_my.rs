//! A MySQL or MariaDB database with `t(id, name, email)` holding one row and an AI login with
//! what its flavor needs to hide `email`: MySQL SELECT (id, name) and REFERENCES (email),
//! MariaDB REFERENCES (email) alone.
use std::path::{Path, PathBuf};

use dbento_core::{
    AiAccessError, AiLogin, Limits, Secret, Session, SessionOptions, Workspace, connect,
    verify_ai_access,
};
use dbento_testkit::{MyDb, MyFlavor};
use mysql_async::prelude::Queryable;

use crate::support::{Cell, run};

pub struct AiMy {
    pub db: MyDb,
    pub login: String,
}

impl AiMy {
    pub async fn new(flavor: MyFlavor) -> AiMy {
        AiMy::on(match flavor {
            MyFlavor::Mysql => dbento_testkit::mysql_db().await,
            MyFlavor::Mariadb => dbento_testkit::mariadb_db().await,
        })
        .await
    }

    pub async fn on(db: MyDb) -> AiMy {
        let login = db.login("ai").await;
        let fx = AiMy { db, login };
        fx.admin("CREATE TABLE {db}.t(id INT PRIMARY KEY, name VARCHAR(20), email VARCHAR(50)); INSERT INTO {db}.t VALUES (1, 'n1', 'alice@x.com')").await;
        match fx.db.flavor() {
            MyFlavor::Mysql => {
                fx.admin("GRANT SELECT (id, name), REFERENCES (email) ON {db}.t TO {ai}")
                    .await
            }
            MyFlavor::Mariadb => fx.admin("GRANT REFERENCES (email) ON {db}.t TO {ai}").await,
        }
        fx
    }

    /// Runs `sql` as the admin; `{ai}` is the AI account, `{db}` the quoted test database.
    pub async fn admin(&self, sql: &str) {
        let sql = sql
            .replace("{ai}", &self.account())
            .replace("{db}", &format!("`{}`", self.db.database()));
        let mut c = self.db.admin().await;
        c.query_drop(&sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        c.disconnect().await.unwrap();
    }

    pub fn account(&self) -> String {
        format!("'{}'@'%'", self.login)
    }
    pub fn current_user(&self) -> String {
        format!("{}@%", self.login)
    }
    pub fn secret(&self) -> Secret {
        Secret::new(self.db.login_password())
    }
    pub fn main_secret(&self) -> Secret {
        Secret::new(self.db.password())
    }
    /// `table.column` names in the test database.
    pub fn names(&self, hidden: &[&str]) -> Vec<String> {
        hidden
            .iter()
            .map(|h| format!("{}.{h}", self.db.database()))
            .collect()
    }

    /// Connection `my` on the test database as `user`, `ai.user` the AI login, `ai.hidden` = `hidden`.
    pub fn workspace_names(&self, user: &str, hidden: &[String]) -> Workspace {
        let list: Vec<String> = hidden.iter().map(|h| format!("'{h}'")).collect();
        let text = format!(
            "dbento = 1\n[connections.my]\nengine = \"mysql\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{user}\"\n[connections.my.ai]\nuser = \"{}\"\nhidden = [{}]\n",
            self.db.host(),
            self.db.port(),
            self.db.database(),
            self.login,
            list.join(", ")
        );
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
    }
    pub fn workspace(&self, user: &str, hidden: &[&str]) -> Workspace {
        self.workspace_names(user, &self.names(hidden))
    }

    /// A session logged in directly as the AI login, and the check's verdict on it.
    pub async fn checked(&self, hidden: &[String]) -> (Session, Result<(), AiAccessError>) {
        let ws = self.workspace_names(&self.login, hidden);
        let conn = ws.declared("my").unwrap();
        let mut s = connect(&ws, conn, Some(self.secret()), SessionOptions::default())
            .await
            .unwrap();
        let checked = verify_ai_access(&mut s, conn.ai().unwrap()).await;
        (s, checked)
    }
    pub async fn check_names(&self, hidden: &[String]) -> Result<(), AiAccessError> {
        let (s, checked) = self.checked(hidden).await;
        s.close().await.unwrap();
        checked
    }
    pub async fn check(&self, hidden: &[&str]) -> Result<(), AiAccessError> {
        self.check_names(&self.names(hidden)).await
    }
}

pub fn ai_options(secret: Option<Secret>) -> SessionOptions {
    let mut o = SessionOptions::default();
    o.ai = Some(AiLogin::new(secret));
    o
}

/// The first cell of `sql`: Some(text), or None for NULL.
pub async fn cell(s: &mut Session, sql: &str) -> Option<String> {
    let ran = run(s, sql, Limits::default())
        .await
        .remove(0)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    match &ran.rows[0][0] {
        Cell::Text(t) => Some(t.clone()),
        Cell::Null => None,
        Cell::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}
pub async fn current_role(s: &mut Session) -> Option<String> {
    cell(s, "SELECT CURRENT_ROLE()").await
}
pub async fn refused(s: &mut Session, sql: &str) -> String {
    match run(s, sql, Limits::default()).await.remove(0) {
        Ok(_) => panic!("allowed: {sql}"),
        Err(e) => e.to_string(),
    }
}
