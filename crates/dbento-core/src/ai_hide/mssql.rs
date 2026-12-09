//! The SQL Server grants that leave the AI user reading only the columns `ai.hidden` allows.

use crate::introspect::{RelationRef, quote_ident};
use crate::workspace::{ConnectionConfig, Engine};

/// The statements for `rel` with `columns` in table order. None without `ai.user`.
pub(super) fn guidance(
    conn: &ConnectionConfig,
    rel: &RelationRef,
    columns: &[String],
) -> Option<String> {
    let ai = conn.ai()?;
    let q = |ident: &str| quote_ident(Engine::Mssql, ident);
    let user = q(ai.user()?);
    let table = format!("OBJECT::{}.{}", q(rel.schema()), q(rel.name()));
    let (hidden, visible): (Vec<&String>, Vec<&String>) = columns
        .iter()
        .partition(|c| ai.hides(Engine::Mssql, conn.database(), rel.schema(), rel.name(), c));
    let list = |cols: &[&String]| cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");

    // A table-wide SELECT would outlast column grants, so it is revoked first; the DENY comes
    // last because a later table-wide GRANT or REVOKE undoes it. With every column hidden the
    // check still needs the AI to see the table, hence VIEW DEFINITION.
    let mut lines = Vec::new();
    if let (Some(_), Some(db)) = (conn.parent(), conn.database()) {
        lines.push(format!("USE {};", q(db)));
    }
    lines.push(format!("REVOKE SELECT ON {table} FROM {user};"));
    if !visible.is_empty() {
        lines.push(format!(
            "GRANT SELECT ON {table} ({}) TO {user};",
            list(&visible)
        ));
    }
    if !hidden.is_empty() {
        lines.push(format!(
            "DENY SELECT ON {table} ({}) TO {user};",
            list(&hidden)
        ));
        lines.push(
            "-- a later table-wide GRANT SELECT undoes this DENY, so run the DENY again after one"
                .to_owned(),
        );
    }
    if visible.is_empty() && !hidden.is_empty() {
        lines.push(format!("GRANT VIEW DEFINITION ON {table} TO {user};"));
    }
    Some(lines.join("\n"))
}
