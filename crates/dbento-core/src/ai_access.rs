//! The hidden-column access check: proves that the AI login cannot read a column listed in
//! `ai.hidden`, and names the grant to undo when it can.

use crate::Session;
use crate::introspect::IntrospectError;
use crate::postgres::{PgDriver, cell};
use crate::workspace::AiConfig;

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
    /// The hidden name's relation is a view or other non-table relation.
    #[error(
        "hidden column {column} names {object}, which is not a table; name the table that stores the column"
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
    /// The check itself could not run.
    #[error("the hidden column check could not run, so the session is refused: {message}")]
    CheckFailed {
        /// Why the check could not run.
        message: String,
    },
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
  JOIN pg_rewrite rw ON rw.oid = d.objid AND rw.ev_class <> v.oid)
SELECT 'missing'::text AS rule, NULL::text AS role, format('%I.%I', $1::text, $2::text) AS object, NULL::text AS detail
  WHERE NOT EXISTS (SELECT 1 FROM base b JOIN pg_attribute a ON a.attrelid = b.oid
                    AND a.attname = $3::text AND a.attnum > 0 AND NOT a.attisdropped)
UNION ALL
SELECT 'nottable', NULL, format('%I.%I', $1::text, $2::text), b.relkind::text FROM base b
  WHERE b.relkind NOT IN ('r', 'p')
UNION ALL
SELECT 'superuser', quote_ident(r.rolname), NULL, NULL FROM roles r WHERE r.rolsuper
UNION ALL
SELECT 'column', quote_ident(r.rolname), t.oid::regclass::text, NULL FROM roles r CROSS JOIN tree t
  WHERE has_column_privilege(r.oid, t.oid, $3::text, 'SELECT')
UNION ALL
SELECT 'view', quote_ident(r.rolname), c.oid::regclass::text, c.relkind::text
  FROM (SELECT DISTINCT oid FROM views) v JOIN pg_class c ON c.oid = v.oid CROSS JOIN roles r
  WHERE NOT EXISTS (SELECT 1 FROM pg_options_to_table(c.reloptions) o
                    WHERE CASE WHEN o.option_name = 'security_invoker' THEN o.option_value::boolean ELSE false END)
    AND has_any_column_privilege(r.oid, c.oid, 'SELECT')
UNION ALL
SELECT 'routine', quote_ident(r.rolname), p.oid::regprocedure::text, NULL
  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace CROSS JOIN roles r
  WHERE p.prosecdef AND n.nspname NOT IN ('pg_catalog', 'information_schema')
    AND has_function_privilege(r.oid, p.oid, 'EXECUTE')
    AND EXISTS (SELECT 1 FROM tree t WHERE has_column_privilege(p.proowner, t.oid, $3::text, 'SELECT'))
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
        "createrole" => Some(3),
        "column" => Some(4),
        "view" => Some(5),
        "routine" => Some(6),
        "stats" => Some(7),
        _ => None,
    }
}

/// The finding to report for `column`, or None: lowest rule order missing, nottable, superuser,
/// createrole, column, view, routine, stats; among equals the login first for superuser and
/// createrole and last otherwise, then by role and object.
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
        let login_last = if rank <= 3 { !is_login } else { is_login };
        (rank, login_last, f.role.clone(), f.object.clone())
    };
    let found = findings.into_iter().min_by_key(key)?;
    Some(verdict(found, column, login, version))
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
            | AiAccessError::CreateRole { remedy, .. }
            | AiAccessError::ColumnPrivilege { remedy, .. }
            | AiAccessError::View { remedy, .. }
            | AiAccessError::Routine { remedy, .. }
            | AiAccessError::ExtendedStats { remedy, .. } => remedy,
            other @ (AiAccessError::MissingColumn { .. }
            | AiAccessError::NotATable { .. }
            | AiAccessError::GeneratedColumn { .. }
            | AiAccessError::CheckFailed { .. }) => panic!("no remedy: {other}"),
        }
    }

    #[test]
    fn the_findings_query_follows_the_server_version() {
        let v17 = findings_sql(170000);
        assert!(v17.contains("'SET'") && !v17.contains("'MEMBER'"), "{v17}");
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
