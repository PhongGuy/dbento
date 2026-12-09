//! Which table column a "Hide from AI" names, whether `ai.hidden` already hides it, and the
//! Postgres, MySQL or SQL Server grants that make the AI login's privileges match the list.

mod mssql;

use crate::introspect::{RelationKind, RelationRef, quote_ident};
use crate::workspace::{ConnectionConfig, Engine, HiddenColumn, Workspace};

/// What hiding a tree column from the AI would do.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiColumnState {
    /// Not hidden yet; this entry would hide it.
    Hideable(HiddenColumn),
    /// Already hidden; this is the entry that names it.
    Hidden(HiddenColumn),
    /// The column cannot be hidden from here.
    Refused(AiHideRefusal),
}

/// Why a column cannot be hidden from the AI.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AiHideRefusal {
    /// The connection is not in the workspace.
    #[error("no such connection")]
    UnknownConnection,
    /// Only Postgres, SQLite, MySQL and MariaDB columns can be hidden.
    #[error("hidden columns need Postgres, SQLite, MySQL or MariaDB")]
    Unsupported,
    /// The AI login cannot use the connection's client certificate.
    #[error("a connection with a client certificate cannot have an AI login")]
    ClientCertificate,
    /// Only a table's columns can be hidden.
    #[error("only a table's columns can be hidden")]
    NotATable,
    /// SQLite hides columns of the main schema only.
    #[error("only tables in the main schema can be hidden")]
    NotMainSchema,
    /// A connection with `databases` needs the session's database to name the column.
    #[error("the connection names no database")]
    NoDatabase,
}

/// The `ai.hidden` entry for `column` of `rel` on `connection`, and whether it is hidden already.
pub fn ai_column_state(
    ws: &Workspace,
    connection: &str,
    rel: &RelationRef,
    kind: RelationKind,
    column: &str,
) -> AiColumnState {
    let Some(conn) = ws.connection(connection) else {
        return AiColumnState::Refused(AiHideRefusal::UnknownConnection);
    };
    let target = match target(ws, &conn, rel, kind, column) {
        Ok(target) => target,
        Err(refusal) => return AiColumnState::Refused(refusal),
    };
    let hidden = conn.ai().is_some_and(|ai| {
        ai.hides(
            conn.engine(),
            conn.database(),
            rel.schema(),
            rel.name(),
            column,
        )
    });
    if hidden {
        AiColumnState::Hidden(target)
    } else {
        AiColumnState::Hideable(target)
    }
}

// The entry naming the column. A Postgres or SQL Server entry carries the database when the declared entry
// that owns `ai` has `databases`, since its list then serves every child database.
fn target(
    ws: &Workspace,
    conn: &ConnectionConfig,
    rel: &RelationRef,
    kind: RelationKind,
    column: &str,
) -> Result<HiddenColumn, AiHideRefusal> {
    let engine = conn.engine();
    match engine {
        Engine::Postgres | Engine::Sqlite | Engine::Mysql | Engine::Mssql => {}
        Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => return Err(AiHideRefusal::Unsupported),
    }
    if conn.tls_cert().is_some() {
        return Err(AiHideRefusal::ClientCertificate);
    }
    match kind {
        RelationKind::Table => {}
        RelationKind::View
        | RelationKind::MaterializedView
        | RelationKind::ForeignTable
        | RelationKind::Other => return Err(AiHideRefusal::NotATable),
    }
    // A MySQL entry is `database.table.column`; the tree's schema is the database.
    if engine == Engine::Mysql {
        return Ok(HiddenColumn::new(
            None,
            Some(rel.schema().to_owned()),
            rel.name(),
            column,
        ));
    }
    if engine == Engine::Sqlite {
        if !rel.schema().eq_ignore_ascii_case("main") {
            return Err(AiHideRefusal::NotMainSchema);
        }
        return Ok(HiddenColumn::new(None, None, rel.name(), column));
    }
    let has_databases = ws
        .declared(conn.secret_owner())
        .is_some_and(|owner| owner.databases().is_some());
    let database = if has_databases {
        Some(conn.database().ok_or(AiHideRefusal::NoDatabase)?.to_owned())
    } else {
        None
    };
    Ok(HiddenColumn::new(
        database,
        Some(rel.schema().to_owned()),
        rel.name(),
        column,
    ))
}

/// The statements that leave the AI login reading exactly the columns of `rel` that
/// `ai.hidden` does not hide, `columns` in table order. None unless Postgres, MySQL or SQL
/// Server with `ai.user`.
pub fn ai_guidance(
    conn: &ConnectionConfig,
    rel: &RelationRef,
    columns: &[String],
) -> Option<String> {
    match conn.engine() {
        Engine::Postgres => {}
        Engine::Mysql => return mysql_guidance(conn, rel, columns),
        Engine::Mssql => return mssql::guidance(conn, rel, columns),
        Engine::Sqlite
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => return None,
    }
    let ai = conn.ai()?;
    let q = |ident: &str| quote_ident(Engine::Postgres, ident);
    let login = q(ai.user()?);
    let table = format!("{}.{}", q(rel.schema()), q(rel.name()));
    let (hidden, visible): (Vec<&String>, Vec<&String>) = columns.iter().partition(|c| {
        ai.hides(
            Engine::Postgres,
            conn.database(),
            rel.schema(),
            rel.name(),
            c,
        )
    });
    let list = |cols: &[&String]| cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");

    // A table-wide SELECT outranks any column revoke, so it is revoked first; the column grants
    // then name only what the AI may read.
    let mut lines = Vec::new();
    if let (Some(_), Some(db)) = (conn.parent(), conn.database()) {
        lines.push(format!("-- run in database {}", q(db)));
    }
    lines.push(format!("REVOKE SELECT ON TABLE {table} FROM {login};"));
    if !hidden.is_empty() {
        lines.push(format!(
            "REVOKE SELECT ({}) ON TABLE {table} FROM {login};",
            list(&hidden)
        ));
    }
    if !visible.is_empty() {
        lines.push(format!(
            "GRANT SELECT ({}) ON TABLE {table} TO {login};",
            list(&visible)
        ));
    }
    Some(lines.join("\n"))
}

// MySQL keeps a column from the AI by leaving it out of the column SELECT grant, and the check
// wants a REFERENCES marker on each hidden column to prove the grant was meant. MariaDB's
// HANDLER reads every column once any is selectable, so there the table gets markers only.
fn mysql_guidance(
    conn: &ConnectionConfig,
    rel: &RelationRef,
    columns: &[String],
) -> Option<String> {
    let ai = conn.ai()?;
    let user = ai.user()?;
    let mariadb = conn.engine_label() == "mariadb";
    let q = |ident: &str| quote_ident(Engine::Mysql, ident);
    let login = crate::ai_access::mysql::quote_account(user, "%");
    let table = format!("{}.{}", q(rel.schema()), q(rel.name()));
    let (hidden, visible): (Vec<&String>, Vec<&String>) = columns
        .iter()
        .partition(|c| ai.hides(Engine::Mysql, conn.database(), rel.schema(), rel.name(), c));
    let list = |cols: &[&String]| cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");

    let mut lines = vec![
        "-- change `%` if the AI login has another host".to_owned(),
        "-- error 1147 on the REVOKE only means there was no table-wide SELECT to revoke"
            .to_owned(),
    ];
    if !hidden.is_empty() {
        if mariadb {
            lines.push(
                "-- MariaDB hides the whole table: HANDLER reads every column once the login can select any"
                    .to_owned(),
            );
            lines.push(
                "-- keep this REFERENCES grant: a MariaDB login with no grant on the database cannot connect to it"
                    .to_owned(),
            );
        } else {
            lines.push(
                "-- a MariaDB server needs REFERENCES alone: the check refuses any SELECT on the table there"
                    .to_owned(),
            );
        }
    }
    lines.push(format!("REVOKE SELECT ON {table} FROM {login};"));
    let markers_only = mariadb && !hidden.is_empty();
    let mut privileges = Vec::new();
    if !visible.is_empty() && !markers_only {
        privileges.push(format!("SELECT ({})", list(&visible)));
    }
    if !hidden.is_empty() {
        privileges.push(format!("REFERENCES ({})", list(&hidden)));
    }
    if !privileges.is_empty() {
        lines.push(format!(
            "GRANT {} ON {table} TO {login};",
            privileges.join(", ")
        ));
    }
    Some(lines.join("\n"))
}
