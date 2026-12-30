//! The hidden-column access check: proves that the AI login cannot read a column listed in
//! `ai.hidden`, and names the grant to undo when it can.

use crate::Session;
use crate::introspect::IntrospectError;
use crate::postgres::{PgDriver, cell};
use crate::workspace::AiConfig;

pub(crate) mod mssql;
pub(crate) mod my_grants;
pub(crate) mod mysql;
pub(crate) mod sqlite;

/// Checks that the session's login cannot read any `ai.hidden` column that applies to its
/// database.
pub async fn verify_ai_access(session: &mut Session, ai: &AiConfig) -> Result<(), AiAccessError> {
    session.ai_check(ai).await
}

/// The Postgres check: runs the findings query for every hidden column of this database and
/// reports the worst finding of the first column that has one.
pub(crate) async fn postgres(d: &mut PgDriver, ai: &AiConfig) -> Result<(), AiAccessError> {
    let failed = |e: IntrospectError| AiAccessError::CheckFailed {
        message: e.to_string(),
    };
    // The login is quote_ident-ed like the roles the findings name, so the two compare equal.
    let rows = d
        .catalog(
            "SELECT quote_ident(session_user::text), current_database()::text, \
             current_setting('server_version_num')::int",
            &[],
        )
        .await
        .map_err(failed)?;
    let Some(row) = rows.first() else {
        return Err(AiAccessError::CheckFailed {
            message: "the server did not name its login".to_owned(),
        });
    };
    let login: String = cell(row, 0).map_err(failed)?;
    let database: String = cell(row, 1).map_err(failed)?;
    let version: i32 = cell(row, 2).map_err(failed)?;
    let sql = findings_sql(version);
    for hidden in ai.hidden().iter().filter(|h| h.applies_to(&database)) {
        let column = hidden.to_string();
        // Validation gives every Postgres name a schema; a name without one is refused, not guessed.
        let Some(schema) = hidden.schema() else {
            return Err(AiAccessError::CheckFailed {
                message: format!("hidden column {column} has no schema"),
            });
        };
        let rows = d
            .catalog(&sql, &[&schema, &hidden.table(), &hidden.column()])
            .await
            .map_err(failed)?;
        let findings = rows
            .iter()
            .map(|r| {
                Ok(Finding {
                    rule: cell(r, 0)?,
                    role: cell(r, 1)?,
                    object: cell(r, 2)?,
                    detail: cell(r, 3)?,
                })
            })
            .collect::<Result<Vec<_>, IntrospectError>>()
            .map_err(failed)?;
        if let Some(error) = worst(findings, &column, &login, version) {
            return Err(error);
        }
    }
    Ok(())
}

/// Why a connection's hidden columns are not safe to serve to the AI. Every variant's text
/// names the column (`column`, as written in `ai.hidden`) and never a secret.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AiAccessError {
    /// The hidden column, or its table, does not exist.
    #[error("hidden column {column} does not exist; fix its name in `ai.hidden`")]
    MissingColumn {
        /// The hidden column as written in `ai.hidden`.
        column: String,
    },
    /// The hidden name's relation is a view, virtual or shadow table, or other relation that
    /// is not an ordinary table.
    #[error(
        "hidden column {column} names {object}, which is not an ordinary table; only an ordinary table's columns can be hidden"
    )]
    NotATable {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The relation the hidden name points at.
        object: String,
    },
    /// A role the AI login can act as is a superuser.
    #[error("hidden column {column} is readable: role {role} is a superuser; run: {remedy}")]
    Superuser {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The role that holds the path.
        role: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A role the AI login can act as holds a role that reaches the server's files or programs,
    /// and so the data files underneath every privilege.
    #[error(
        "hidden column {column} is readable: role {role} holds {server_role}, which reaches the server's files outside SQL privileges; run: {remedy}"
    )]
    ServerFiles {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The role that holds the path.
        role: String,
        /// The predefined role that reaches the server's files or programs.
        server_role: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A role the AI login can act as has CREATEROLE on a server before Postgres 16.
    #[error(
        "hidden column {column} is readable: role {role} has CREATEROLE before Postgres 16 and can grant itself any role; run: {remedy}"
    )]
    CreateRole {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The role that holds the path.
        role: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A role the AI login can act as may select the column.
    #[error("hidden column {column} is readable by role {role} on table {table}; run: {remedy}")]
    ColumnPrivilege {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The role that holds the path.
        role: String,
        /// The table the path goes through.
        table: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A view that reads the column runs with its owner's rights and the AI login may select it.
    #[error("hidden column {column} is readable by role {role} through view {view}; run: {remedy}")]
    View {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The role that holds the path.
        role: String,
        /// The view that exposes the column.
        view: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A SECURITY DEFINER routine whose owner reads the column is executable by the AI login.
    #[error(
        "hidden column {column} is readable by role {role} through SECURITY DEFINER routine {routine}; run: {remedy}"
    )]
    Routine {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The role that holds the path.
        role: String,
        /// The routine's signature.
        routine: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// Extended statistics expose the column's values to any reader of the table.
    #[error(
        "hidden column {column} has values visible in extended statistics on {table}; {remedy}"
    )]
    ExtendedStats {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The table the path goes through.
        table: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A generated column computes from the hidden column.
    #[error("hidden column {column} is readable through generated column {generated}; {remedy}")]
    GeneratedColumn {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The generated column that reads it.
        generated: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// The column is not visible to the AI login, so the check cannot confirm it exists.
    #[error(
        "hidden column {column} is not visible to the AI login, so the check cannot confirm it exists; run: {remedy}"
    )]
    UnseenColumn {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// The login holds a global privilege beyond USAGE and SHOW DATABASES, or a grant reaching
    /// mysql, performance_schema or sys.
    #[error(
        "hidden column {column} is readable: {role} holds {privilege} on the whole server or its system databases; run: {remedy}"
    )]
    ServerPrivilege {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The account or role that holds the path.
        role: String,
        /// The privilege, or "an unrecognised privilege".
        privilege: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// MariaDB: HANDLER reads every column of a table on which the login may select any column.
    #[error(
        "hidden column {column} is readable by {role} through HANDLER on {table}, which MariaDB opens with any SELECT on the table; run: {remedy}"
    )]
    HandlerRead {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The account or role that holds the path.
        role: String,
        /// The table the path goes through.
        table: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A MySQL histogram holds the column's values.
    #[error("hidden column {column} has values in a histogram on {table}; run: {remedy}")]
    Histogram {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The table the histogram belongs to.
        table: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A database permission beyond reading and running lets the AI create or change what reads the column.
    #[error(
        "hidden column {column} is readable: {role} holds {privilege} on the database; run: {remedy}"
    )]
    DatabasePrivilege {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The database user that holds the path.
        role: String,
        /// The database permission.
        privilege: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// A database or server setting lets a chain or a context switch skip the AI's permissions.
    #[error(
        "hidden column {column} is not protected while {database} has {setting} on; run: {remedy}"
    )]
    DatabaseSetting {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The database, quoted, or "the server".
        database: String,
        /// The setting that is on.
        setting: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// The column's values are copied into another structure the AI may read.
    #[error("hidden column {column} has values copied into {copy}; run: {remedy}")]
    CopiedColumn {
        /// The hidden column as written in `ai.hidden`.
        column: String,
        /// The structure that holds the copy.
        copy: String,
        /// The statement or step that closes the path.
        remedy: String,
    },
    /// The check itself could not run.
    #[error("the hidden column check could not run, so the session is refused: {message}")]
    CheckFailed {
        /// Why the check could not run.
        message: String,
    },
    /// Any of the above on a connection with a field that may hold a login: the kind of finding
    /// alone, since its names and its SQL come from the server.
    #[error("{reason} {}", crate::session::withheld::because(field))]
    Withheld {
        /// The flagged field's key in `dbento.toml`, never its value.
        field: &'static str,
        /// The kind of finding, in fixed words.
        reason: &'static str,
    },
}

impl AiAccessError {
    /// The kind of this finding alone, for a connection whose `field` may hold a login.
    pub(crate) fn withheld(self, field: &'static str) -> AiAccessError {
        let reason = match &self {
            AiAccessError::MissingColumn { .. } => {
                "a hidden column does not exist; fix its name in `ai.hidden`."
            }
            AiAccessError::NotATable { .. } => "a hidden column is not in an ordinary table.",
            AiAccessError::Superuser { .. } => "a hidden column is readable by a superuser role.",
            AiAccessError::ServerFiles { .. } => {
                "a hidden column is readable by a role that reaches the server's files."
            }
            AiAccessError::CreateRole { .. } => {
                "a hidden column is readable by a role with CREATEROLE."
            }
            AiAccessError::ColumnPrivilege { .. } => "a hidden column is readable by a role.",
            AiAccessError::View { .. } => "a hidden column is readable through a view.",
            AiAccessError::Routine { .. } => {
                "a hidden column is readable through a SECURITY DEFINER routine."
            }
            AiAccessError::ExtendedStats { .. } => {
                "a hidden column has values visible in extended statistics."
            }
            AiAccessError::GeneratedColumn { .. } => {
                "a hidden column is readable through a generated column."
            }
            AiAccessError::UnseenColumn { .. } => {
                "a hidden column is not visible to the AI login, so the check cannot confirm it exists."
            }
            AiAccessError::ServerPrivilege { .. } => {
                "a hidden column is readable through a privilege on the whole server."
            }
            AiAccessError::HandlerRead { .. } => "a hidden column is readable through HANDLER.",
            AiAccessError::Histogram { .. } => "a hidden column has values in a histogram.",
            AiAccessError::DatabasePrivilege { .. } => {
                "a hidden column is readable through a permission on the database."
            }
            AiAccessError::DatabaseSetting { .. } => {
                "a hidden column is not protected while a database or server setting is on."
            }
            AiAccessError::CopiedColumn { .. } => {
                "a hidden column has values copied into another structure."
            }
            AiAccessError::CheckFailed { .. } => {
                "the hidden column check could not run, so the session is refused."
            }
            AiAccessError::Withheld { reason, .. } => reason,
        };
        AiAccessError::Withheld { field, reason }
    }

    /// The statement or step that closes the path, for variants that carry one.
    pub fn remedy(&self) -> Option<&str> {
        match self {
            AiAccessError::Superuser { remedy, .. }
            | AiAccessError::ServerFiles { remedy, .. }
            | AiAccessError::CreateRole { remedy, .. }
            | AiAccessError::ColumnPrivilege { remedy, .. }
            | AiAccessError::View { remedy, .. }
            | AiAccessError::Routine { remedy, .. }
            | AiAccessError::ExtendedStats { remedy, .. }
            | AiAccessError::GeneratedColumn { remedy, .. }
            | AiAccessError::UnseenColumn { remedy, .. }
            | AiAccessError::ServerPrivilege { remedy, .. }
            | AiAccessError::HandlerRead { remedy, .. }
            | AiAccessError::Histogram { remedy, .. }
            | AiAccessError::DatabasePrivilege { remedy, .. }
            | AiAccessError::DatabaseSetting { remedy, .. }
            | AiAccessError::CopiedColumn { remedy, .. } => Some(remedy),
            AiAccessError::MissingColumn { .. }
            | AiAccessError::NotATable { .. }
            | AiAccessError::CheckFailed { .. }
            | AiAccessError::Withheld { .. } => None,
        }
    }
}

/// One row of the findings query: (rule, role, object, detail).
pub(crate) struct Finding {
    pub(crate) rule: String,
    pub(crate) role: Option<String>,
    pub(crate) object: Option<String>,
    pub(crate) detail: Option<String>,
}

/// The findings query for `server_version_num` `version`: one row per way a role the session
/// login can act as reaches column `$3` of table `$1.$2`.
pub(crate) fn findings_sql(version: i32) -> String {
    // Before 16 every member may SET ROLE; from 16 the SET option says so.
    let become_ = if version >= 160000 { "SET" } else { "MEMBER" };
    // `readers` is every role that reads the column by a grant, an owner-rights view, or a
    // SECURITY DEFINER routine owned by a reader; a routine counts when its owner is one.
    let mut sql = format!(
        "WITH RECURSIVE
roles AS (
  SELECT r.oid, r.rolname, r.rolsuper, r.rolcreaterole FROM pg_roles r
  WHERE pg_has_role(session_user, r.oid, '{become_}')
     OR pg_has_role(session_user, r.oid, 'MEMBER WITH ADMIN OPTION')),
base AS (
  SELECT c.oid, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
  WHERE n.nspname = $1::text AND c.relname = $2::text),
up(oid) AS (SELECT oid FROM base UNION SELECT i.inhparent FROM pg_inherits i JOIN up ON i.inhrelid = up.oid),
down(oid) AS (SELECT oid FROM base UNION SELECT i.inhrelid FROM pg_inherits i JOIN down ON i.inhparent = down.oid),
tree AS (
  SELECT x.oid FROM (SELECT oid FROM up UNION SELECT oid FROM down) x
  JOIN pg_attribute a ON a.attrelid = x.oid AND a.attname = $3::text AND a.attnum > 0 AND NOT a.attisdropped),
views(oid) AS (
  SELECT rw.ev_class FROM pg_depend d JOIN pg_rewrite rw ON rw.oid = d.objid
  WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass
    AND d.refobjid IN (SELECT oid FROM tree) AND rw.ev_class <> d.refobjid
  UNION
  SELECT rw.ev_class FROM views v
  JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass AND d.refobjid = v.oid
  JOIN pg_rewrite rw ON rw.oid = d.objid AND rw.ev_class <> v.oid),
exposed AS (
  SELECT c.oid, c.relkind FROM (SELECT DISTINCT oid FROM views) v JOIN pg_class c ON c.oid = v.oid
  WHERE NOT EXISTS (SELECT 1 FROM pg_options_to_table(c.reloptions) o
                    WHERE CASE WHEN o.option_name = 'security_invoker' THEN o.option_value::boolean ELSE false END)),
readers(oid) AS (
  SELECT r.oid FROM pg_roles r
  WHERE EXISTS (SELECT 1 FROM tree t WHERE has_column_privilege(r.oid, t.oid, $3::text, 'SELECT'))
     OR EXISTS (SELECT 1 FROM exposed e WHERE has_any_column_privilege(r.oid, e.oid, 'SELECT'))
  UNION
  SELECT r.oid FROM readers rd
  JOIN pg_proc p ON p.proowner = rd.oid AND p.prosecdef
  JOIN pg_roles r ON has_function_privilege(r.oid, p.oid, 'EXECUTE'))
SELECT 'missing'::text AS rule, NULL::text AS role, format('%I.%I', $1::text, $2::text) AS object, NULL::text AS detail
  WHERE NOT EXISTS (SELECT 1 FROM base b JOIN pg_attribute a ON a.attrelid = b.oid
                    AND a.attname = $3::text AND a.attnum > 0 AND NOT a.attisdropped)
UNION ALL
SELECT 'nottable', NULL, format('%I.%I', $1::text, $2::text), b.relkind::text FROM base b
  WHERE b.relkind NOT IN ('r', 'p')
UNION ALL
SELECT 'superuser', quote_ident(r.rolname), NULL, NULL FROM roles r WHERE r.rolsuper
UNION ALL
SELECT 'serverfiles', quote_ident(r.rolname), s.rolname::text,
       CASE WHEN EXISTS (SELECT 1 FROM pg_auth_members m WHERE m.roleid = s.oid AND m.member = r.oid)
            THEN 'direct' END
  FROM roles r JOIN pg_roles s
    ON s.rolname IN ('pg_execute_server_program', 'pg_read_server_files', 'pg_write_server_files')
  WHERE pg_has_role(r.oid, s.oid, 'MEMBER')
UNION ALL
SELECT 'column', quote_ident(r.rolname), t.oid::regclass::text, NULL FROM roles r CROSS JOIN tree t
  WHERE has_column_privilege(r.oid, t.oid, $3::text, 'SELECT')
UNION ALL
SELECT 'view', quote_ident(r.rolname), e.oid::regclass::text, e.relkind::text
  FROM exposed e CROSS JOIN roles r
  WHERE has_any_column_privilege(r.oid, e.oid, 'SELECT')
UNION ALL
SELECT 'routine', quote_ident(r.rolname), p.oid::regprocedure::text, NULL
  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace CROSS JOIN roles r
  WHERE p.prosecdef AND n.nspname NOT IN ('pg_catalog', 'information_schema')
    AND has_function_privilege(r.oid, p.oid, 'EXECUTE')
    AND p.proowner IN (SELECT oid FROM readers)
"
    );
    if version < 160000 {
        sql.push_str(
            "UNION ALL\nSELECT 'createrole', quote_ident(r.rolname), NULL, NULL FROM roles r WHERE r.rolcreaterole\n",
        );
    }
    // Each statistics view is queried only where it exists: pg_stats_ext from 12, the
    // expression view from 14.
    let stats = |view: &str| {
        format!(
            "UNION ALL\nSELECT 'stats', NULL, format('%I.%I', s.schemaname, s.tablename), NULL FROM {view} s
  JOIN pg_namespace n ON n.nspname = s.schemaname
  JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = s.tablename
  WHERE c.oid IN (SELECT oid FROM tree)\n"
        )
    };
    if version >= 120000 {
        sql.push_str(&stats("pg_stats_ext"));
    }
    if version >= 140000 {
        sql.push_str(&stats("pg_stats_ext_exprs"));
    }
    sql
}

/// Where a rule sits in the verdict order; the lowest rank is the finding reported.
fn rank(rule: &str) -> Option<u8> {
    match rule {
        "missing" => Some(0),
        "nottable" => Some(1),
        "superuser" => Some(2),
        "serverfiles" => Some(3),
        "createrole" => Some(4),
        "column" => Some(5),
        "view" => Some(6),
        "routine" => Some(7),
        "stats" => Some(8),
        _ => None,
    }
}

/// The finding to report for `column`, or None: lowest rule order missing, nottable, superuser,
/// serverfiles, createrole, column, view, routine, stats; among equals the direct grantee first
/// for serverfiles, the login first for superuser and createrole and last otherwise, then by
/// role and object.
pub(crate) fn worst(
    findings: Vec<Finding>,
    column: &str,
    login: &str,
    version: i32,
) -> Option<AiAccessError> {
    // A rule the query never emits means the query and this code disagree: refuse rather
    // than guess, since an ignored row could be the only path to the column.
    if let Some(odd) = findings.iter().find(|f| rank(&f.rule).is_none()) {
        return Some(AiAccessError::CheckFailed {
            message: format!("unexpected finding {:?}", odd.rule),
        });
    }
    // For role attributes the login's own is the direct fix; for grants another role is the
    // one to revoke, so the login's own grant goes last.
    let key = |f: &Finding| {
        let rank = rank(&f.rule).unwrap_or(u8::MAX);
        let is_login = f.role.as_deref() == Some(login);
        let demoted = match f.rule.as_str() {
            // The role holding the server-file grant itself is the one to revoke it from.
            "serverfiles" => f.detail.as_deref() != Some("direct"),
            "superuser" | "createrole" => !is_login,
            _ => is_login,
        };
        (rank, demoted, f.role.clone(), f.object.clone())
    };
    let found = findings.into_iter().min_by_key(key)?;
    Some(verdict(found, column, login, version))
}

/// The revoke for a server-file role, with what that role lets its holder do.
fn server_files_remedy(server_role: &str, role: &str) -> String {
    let why = match server_role {
        "pg_execute_server_program" => {
            "it lets COPY ... PROGRAM run any command as the server's operating system user"
        }
        "pg_read_server_files" => {
            "it lets COPY ... FROM read any file the server can, its data files included"
        }
        "pg_write_server_files" => {
            "it lets COPY ... TO write any file the server can, its configuration included"
        }
        _ => "it reaches the server's files",
    };
    format!("REVOKE {server_role} FROM {role}; {why}")
}

/// The error for one finding, with the statement that closes its path.
fn verdict(found: Finding, column: &str, login: &str, version: i32) -> AiAccessError {
    let column = column.to_owned();
    let role = found.role.unwrap_or_default();
    let object = found.object.unwrap_or_default();
    let own = role == login;
    let revoke_role = || {
        if version >= 160000 {
            format!(
                "REVOKE {role} FROM {login}, or GRANT {role} TO {login} WITH INHERIT FALSE, SET FALSE"
            )
        } else {
            format!("REVOKE {role} FROM {login}")
        }
    };
    match found.rule.as_str() {
        "missing" => AiAccessError::MissingColumn { column },
        "nottable" => AiAccessError::NotATable { column, object },
        "superuser" => AiAccessError::Superuser {
            remedy: if own {
                format!("ALTER ROLE {role} NOSUPERUSER")
            } else {
                format!("REVOKE {role} FROM {login}")
            },
            column,
            role,
        },
        "serverfiles" => AiAccessError::ServerFiles {
            remedy: server_files_remedy(&object, &role),
            column,
            role,
            server_role: object,
        },
        "createrole" => AiAccessError::CreateRole {
            remedy: if own {
                format!("ALTER ROLE {role} NOCREATEROLE")
            } else {
                format!("REVOKE {role} FROM {login}")
            },
            column,
            role,
        },
        "column" => AiAccessError::ColumnPrivilege {
            remedy: if own {
                format!(
                    "REVOKE SELECT ON {object} FROM {role}, PUBLIC, then GRANT SELECT (the visible columns) ON {object} TO {role}"
                )
            } else {
                revoke_role()
            },
            column,
            role,
            table: object,
        },
        "view" => AiAccessError::View {
            // security_invoker exists from 15, and only on plain views.
            remedy: if version >= 150000 && found.detail.as_deref() == Some("v") {
                format!(
                    "ALTER VIEW {object} SET (security_invoker = true), or REVOKE SELECT ON {object} FROM {role}"
                )
            } else {
                format!("REVOKE SELECT ON {object} FROM {role}")
            },
            column,
            role,
            view: object,
        },
        "routine" => AiAccessError::Routine {
            remedy: format!("REVOKE EXECUTE ON ROUTINE {object} FROM PUBLIC, {role}"),
            column,
            role,
            routine: object,
        },
        "stats" => AiAccessError::ExtendedStats {
            column,
            table: object,
            remedy: "apply the CVE-2024-4317 fix to this cluster (Postgres 14.12, 15.7 and 16.3 release notes)"
                .to_owned(),
        },
        other => AiAccessError::CheckFailed {
            message: format!("unexpected finding {other:?}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{AiAccessError, Finding, findings_sql, worst};

    fn f(rule: &str, role: Option<&str>, object: Option<&str>, detail: Option<&str>) -> Finding {
        Finding {
            rule: rule.to_owned(),
            role: role.map(str::to_owned),
            object: object.map(str::to_owned),
            detail: detail.map(str::to_owned),
        }
    }

    const C: &str = "public.t.email";

    fn remedy(e: AiAccessError) -> String {
        match e {
            AiAccessError::Superuser { remedy, .. }
            | AiAccessError::ServerFiles { remedy, .. }
            | AiAccessError::CreateRole { remedy, .. }
            | AiAccessError::ColumnPrivilege { remedy, .. }
            | AiAccessError::View { remedy, .. }
            | AiAccessError::Routine { remedy, .. }
            | AiAccessError::ExtendedStats { remedy, .. }
            | AiAccessError::UnseenColumn { remedy, .. }
            | AiAccessError::ServerPrivilege { remedy, .. }
            | AiAccessError::HandlerRead { remedy, .. }
            | AiAccessError::Histogram { remedy, .. }
            | AiAccessError::DatabasePrivilege { remedy, .. }
            | AiAccessError::DatabaseSetting { remedy, .. }
            | AiAccessError::CopiedColumn { remedy, .. } => remedy,
            other @ (AiAccessError::MissingColumn { .. }
            | AiAccessError::NotATable { .. }
            | AiAccessError::GeneratedColumn { .. }
            | AiAccessError::CheckFailed { .. }
            | AiAccessError::Withheld { .. }) => panic!("no remedy: {other}"),
        }
    }

    #[test]
    fn the_findings_query_follows_the_server_version() {
        let v17 = findings_sql(170000);
        assert!(
            v17.contains("pg_has_role(session_user, r.oid, 'SET')")
                && !v17.contains("pg_has_role(session_user, r.oid, 'MEMBER')"),
            "{v17}"
        );
        assert!(!v17.contains("'createrole'"));
        assert!(v17.contains("'nottable'"));
        assert!(v17.contains("pg_stats_ext s") && v17.contains("pg_stats_ext_exprs"));
        let v15 = findings_sql(150000);
        assert!(v15.contains("'MEMBER'") && !v15.contains("'SET'"));
        assert!(v15.contains("'createrole'") && v15.contains("pg_stats_ext_exprs"));
        let v13 = findings_sql(130000);
        assert!(v13.contains("pg_stats_ext s") && !v13.contains("pg_stats_ext_exprs"));
        let v11 = findings_sql(110000);
        assert!(!v11.contains("pg_stats_ext"));
        // ADMIN OPTION counts on every version: the login can grant itself the role.
        for sql in [&v17, &v15, &v13, &v11] {
            assert!(sql.contains("'MEMBER WITH ADMIN OPTION'"));
            assert!(sql.contains("CASE WHEN o.option_name = 'security_invoker'"));
            // A routine counts when its owner reads the column by any path, and the server-file
            // roles count wherever they sit in the role graph.
            assert!(sql.contains("p.proowner IN (SELECT oid FROM readers)"));
            assert!(sql.contains("'serverfiles'") && sql.contains("pg_execute_server_program"));
        }
    }

    #[test]
    fn the_worst_finding_wins() {
        assert_eq!(worst(vec![], C, "ai", 170000), None);
        let e = worst(
            vec![
                f("column", Some("ai"), Some("t"), None),
                f("missing", None, Some("public.t"), None),
            ],
            C,
            "ai",
            170000,
        );
        assert_eq!(
            e,
            Some(AiAccessError::MissingColumn {
                column: C.to_owned()
            })
        );
        let e = worst(
            vec![f("nottable", None, Some("public.v"), Some("v"))],
            "public.v.email",
            "ai",
            170000,
        );
        assert_eq!(
            e,
            Some(AiAccessError::NotATable {
                column: "public.v.email".to_owned(),
                object: "public.v".to_owned()
            })
        );
        let e = worst(
            vec![
                f("superuser", Some("postgres"), None, None),
                f("superuser", Some("ai"), None, None),
            ],
            C,
            "ai",
            170000,
        )
        .unwrap();
        assert!(
            matches!(&e, AiAccessError::Superuser { role, .. } if role == "ai"),
            "{e}"
        );
        assert_eq!(remedy(e), "ALTER ROLE ai NOSUPERUSER");
        let both = vec![
            f("column", Some("ai"), Some("t"), None),
            f("column", Some("pg_read_all_data"), Some("t"), None),
        ];
        let e = worst(both, C, "ai", 170000).unwrap();
        assert!(e.to_string().contains(C), "{e}");
        assert!(
            matches!(&e, AiAccessError::ColumnPrivilege { role, table, .. } if role == "pg_read_all_data" && table == "t")
        );
        assert_eq!(
            remedy(e),
            "REVOKE pg_read_all_data FROM ai, or GRANT pg_read_all_data TO ai WITH INHERIT FALSE, SET FALSE"
        );
    }

    #[test]
    fn a_server_file_role_names_the_direct_grant() {
        let esp = "pg_execute_server_program";
        let e = worst(
            vec![
                f("column", Some("ai"), Some("t"), None),
                f("serverfiles", Some("ai"), Some(esp), None),
                f("serverfiles", Some(esp), Some(esp), None),
                f("serverfiles", Some("mid"), Some(esp), Some("direct")),
            ],
            C,
            "ai",
            170000,
        )
        .unwrap();
        assert!(
            matches!(&e, AiAccessError::ServerFiles { role, server_role, .. } if role == "mid" && server_role == esp),
            "{e}"
        );
        assert!(remedy(e).starts_with("REVOKE pg_execute_server_program FROM mid;"));
        let e = worst(
            vec![
                f("serverfiles", Some("ai"), Some(esp), Some("direct")),
                f("superuser", Some("ai"), None, None),
            ],
            C,
            "ai",
            170000,
        )
        .unwrap();
        assert!(matches!(e, AiAccessError::Superuser { .. }), "{e}");
        let texts: Vec<String> = [esp, "pg_read_server_files", "pg_write_server_files"]
            .into_iter()
            .map(|s| {
                let e = worst(
                    vec![f("serverfiles", Some("ai"), Some(s), Some("direct"))],
                    C,
                    "ai",
                    150000,
                );
                let text = remedy(e.unwrap());
                assert!(text.starts_with(&format!("REVOKE {s} FROM ai;")), "{text}");
                text
            })
            .collect();
        assert!(texts[0] != texts[1] && texts[1] != texts[2] && texts[0] != texts[2]);
    }

    #[test]
    fn each_finding_carries_its_remedy() {
        let one =
            |rule: &str, role: Option<&str>, object: &str, detail: Option<&str>, version: i32| {
                remedy(worst(vec![f(rule, role, Some(object), detail)], C, "ai", version).unwrap())
            };
        assert_eq!(
            one("superuser", Some("boss"), "", None, 170000),
            "REVOKE boss FROM ai"
        );
        assert_eq!(
            one("createrole", Some("ai"), "", None, 150000),
            "ALTER ROLE ai NOCREATEROLE"
        );
        assert_eq!(
            one("column", Some("ai"), "t", None, 170000),
            "REVOKE SELECT ON t FROM ai, PUBLIC, then GRANT SELECT (the visible columns) ON t TO ai"
        );
        assert_eq!(
            one("column", Some("r"), "t", None, 150000),
            "REVOKE r FROM ai"
        );
        assert_eq!(
            one("view", Some("ai"), "v", Some("v"), 170000),
            "ALTER VIEW v SET (security_invoker = true), or REVOKE SELECT ON v FROM ai"
        );
        assert_eq!(
            one("view", Some("ai"), "v", Some("v"), 140000),
            "REVOKE SELECT ON v FROM ai"
        );
        assert_eq!(
            one("view", Some("ai"), "mv", Some("m"), 170000),
            "REVOKE SELECT ON mv FROM ai"
        );
        assert_eq!(
            one("routine", Some("ai"), "peek(integer)", None, 170000),
            "REVOKE EXECUTE ON ROUTINE peek(integer) FROM PUBLIC, ai"
        );
        assert!(one("stats", None, "public.t", None, 150000).contains("CVE-2024-4317"));
    }
}
