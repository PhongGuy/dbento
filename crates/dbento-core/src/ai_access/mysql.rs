//! The MySQL and MariaDB hidden-column check: typed findings, the verdict that ranks them,
//! the remedies they name, and the session checks around the role walk.

use crate::ai_access::AiAccessError;
use crate::ai_access::my_grants::{GrantLine, Privilege, Target, classify, server_privilege};
use crate::introspect::{IntrospectError, quote_ident};
use crate::mysql::MysqlDriver;
use crate::mysql::catalog::{cell, text};
use crate::session::ExecuteError;
use crate::workspace::{AiConfig, Engine, HiddenColumn};
use crate::{Flavor, ServerInfo};

/// One finding in one role state; `column` indexes `ai.hidden`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MyFinding {
    Missing {
        column: usize,
    },
    Unseen {
        column: usize,
    },
    Server {
        privilege: Privilege,
        global: bool,
    },
    Handler {
        column: usize,
    },
    Column {
        column: usize,
    },
    View {
        schema: String,
        name: String,
    },
    /// `kind`: "PROCEDURE", "FUNCTION", "PACKAGE" or "PACKAGE BODY".
    /// `seen`: listed in ROUTINES as DEFINER; otherwise known only from a grant line.
    Routine {
        schema: String,
        name: String,
        kind: &'static str,
        seen: bool,
    },
    Histogram {
        column: usize,
    },
    Generated {
        column: usize,
        name: String,
    },
}

impl MyFinding {
    /// The verdict's sort key: rank, `ai.hidden` index (0 for state-wide findings), kind
    /// (unseen before missing on one column), then the object's `schema.name`.
    fn key(&self) -> (u8, usize, u8, String) {
        match self {
            MyFinding::Unseen { column } => (0, *column, 0, String::new()),
            MyFinding::Missing { column } => (0, *column, 1, String::new()),
            MyFinding::Server { .. } => (1, 0, 0, String::new()),
            MyFinding::Handler { column } => (2, *column, 0, String::new()),
            MyFinding::Column { column } => (3, *column, 0, String::new()),
            MyFinding::View { schema, name } => (4, 0, 0, format!("{schema}.{name}")),
            MyFinding::Routine { schema, name, .. } => (5, 0, 0, format!("{schema}.{name}")),
            MyFinding::Histogram { column } => (6, *column, 0, String::new()),
            MyFinding::Generated { column, .. } => (7, *column, 0, String::new()),
        }
    }
}

/// The worst finding of one state, ranked by [`MyFinding::key`]. `account` is CURRENT_USER()
/// (`user@host`); `role` the MariaDB role this state set.
pub(crate) fn verdict(
    findings: Vec<MyFinding>,
    hidden: &[HiddenColumn],
    account: &str,
    role: Option<&str>,
) -> Option<AiAccessError> {
    let worst = findings.into_iter().min_by(|a, b| a.key().cmp(&b.key()))?;
    let login = account_sql(account);
    // A role state names the bare role and revokes from it; otherwise the login itself.
    let (holder, who) = match role {
        Some(r) => (r.to_owned(), quote_ident(Engine::Mysql, r)),
        None => (account.to_owned(), login.clone()),
    };
    // A privilege held only through the role is closed by taking the role away.
    let drop_role = role.map(|r| format!("REVOKE {} FROM {login}", quote_ident(Engine::Mysql, r)));
    // State-wide findings name the first hidden column; an index the check did not take from
    // `ai.hidden` refuses rather than guesses.
    let at = |i: usize| hidden.get(i);
    let Some(first) = at(0) else {
        return Some(failed("no hidden column to report"));
    };
    let index = match &worst {
        MyFinding::Missing { column }
        | MyFinding::Unseen { column }
        | MyFinding::Handler { column }
        | MyFinding::Column { column }
        | MyFinding::Histogram { column }
        | MyFinding::Generated { column, .. } => *column,
        MyFinding::Server { .. } | MyFinding::View { .. } | MyFinding::Routine { .. } => 0,
    };
    let Some(h) = at(index) else {
        return Some(failed("a finding names a column outside `ai.hidden`"));
    };
    let column = h.to_string();
    let database = h.schema().unwrap_or_default();
    let table = format!(
        "{}.{}",
        quote_ident(Engine::Mysql, database),
        quote_ident(Engine::Mysql, h.table())
    );
    let c = quote_ident(Engine::Mysql, h.column());
    let object = |schema: &str, name: &str| {
        format!(
            "{}.{}",
            quote_ident(Engine::Mysql, schema),
            quote_ident(Engine::Mysql, name)
        )
    };
    Some(match worst {
        MyFinding::Missing { .. } => AiAccessError::MissingColumn { column },
        MyFinding::Unseen { .. } => AiAccessError::UnseenColumn {
            column,
            remedy: format!(
                "GRANT REFERENCES ({c}) ON {table} TO {login}, or fix the name in `ai.hidden`"
            ),
        },
        MyFinding::Server { privilege, global } => {
            let remedy = match (global, &privilege) {
                (true, Privilege::Known(p)) => format!(
                    "REVOKE {p} ON *.* FROM {who}; grant data privileges per database or table instead"
                ),
                (true, Privilege::Unknown) => format!(
                    "revoke every global privilege except USAGE and SHOW DATABASES from {who}"
                ),
                (false, Privilege::Known(_) | Privilege::Unknown) => format!(
                    "revoke every grant to {who} on the mysql, performance_schema and sys databases, wildcard database grants that match them included"
                ),
            };
            AiAccessError::ServerPrivilege {
                column: first.to_string(),
                role: holder,
                privilege: match privilege {
                    Privilege::Known(p) => p.to_owned(),
                    Privilege::Unknown => "an unrecognised privilege".to_owned(),
                },
                remedy,
            }
        }
        MyFinding::Handler { .. } => AiAccessError::HandlerRead {
            column,
            role: holder,
            remedy: drop_role.unwrap_or_else(|| {
                format!(
                    "REVOKE SELECT ON {table} FROM {who}, then GRANT REFERENCES ({c}) ON {table} TO {who}; on MariaDB the AI login may select no column of a table that holds a hidden one"
                )
            }),
            table,
        },
        MyFinding::Column { .. } => AiAccessError::ColumnPrivilege {
            column,
            role: holder,
            remedy: drop_role.unwrap_or_else(|| {
                format!(
                    "REVOKE SELECT ON {table} FROM {who}, then GRANT SELECT (the visible columns), REFERENCES ({c}) ON {table} TO {who}"
                )
            }),
            table,
        },
        MyFinding::View { schema, name } => {
            let view = object(&schema, &name);
            AiAccessError::View {
                column: first.to_string(),
                role: holder,
                remedy: format!(
                    "recreate {view} with SQL SECURITY INVOKER, or REVOKE SELECT ON {view} FROM {who}"
                ),
                view,
            }
        }
        MyFinding::Routine {
            schema,
            name,
            kind,
            seen,
        } => {
            let routine = object(&schema, &name);
            let remedy = if seen {
                format!(
                    "REVOKE EXECUTE ON {kind} {routine} FROM {who}, or ALTER {kind} {routine} SQL SECURITY INVOKER"
                )
            } else {
                format!(
                    "REVOKE EXECUTE ON {kind} {routine} FROM {who} or the role that grants it; if it is SQL SECURITY INVOKER, grant EXECUTE to {who} directly instead, since MySQL hides routines granted only through a role from the check"
                )
            };
            AiAccessError::Routine {
                column: first.to_string(),
                role: holder,
                remedy,
                routine,
            }
        }
        MyFinding::Histogram { .. } => AiAccessError::Histogram {
            column,
            remedy: format!("ANALYZE TABLE {table} DROP HISTOGRAM ON {c}"),
            table,
        },
        MyFinding::Generated { name, .. } => {
            let generated =
                HiddenColumn::new(None, Some(database.to_owned()), h.table(), name).to_string();
            AiAccessError::GeneratedColumn {
                column,
                remedy: format!(
                    "add `{generated}` to `ai.hidden` and revoke its SELECT from {who}"
                ),
                generated,
            }
        }
    })
}

/// Rule 0: MySQL before 8.0.13, or CURRENT_USER()'s user part (before its last `@`) not `ai_user`.
pub(crate) fn rule_zero(
    server: ServerInfo,
    current_user: &str,
    ai_user: &str,
) -> Result<(), AiAccessError> {
    // Older MySQL lacks the role and histogram catalogs the check reads, so it cannot judge them.
    if server.flavor == Flavor::Mysql && server.version < (8, 0, 13) {
        let (major, minor, patch) = server.version;
        return Err(failed(&format!(
            "MySQL {major}.{minor}.{patch} is older than 8.0.13, which the check needs"
        )));
    }
    match current_user.rsplit_once('@') {
        Some((user, _)) if user == ai_user => Ok(()),
        Some(_) | None => Err(failed(&format!(
            "the server matched this login to account {current_user}, not the `ai.user` login"
        ))),
    }
}

/// The statement restoring what CURRENT_ROLE() read before the check (None = SQL NULL).
pub(crate) fn restore_sql(flavor: Flavor, recorded: Option<&str>) -> String {
    match recorded {
        None | Some("NONE") => "SET ROLE NONE".to_owned(),
        // MySQL's CURRENT_ROLE() is already a quoted `role`@`host` list; MariaDB's is one bare name.
        Some(roles) if flavor == Flavor::Mysql => format!("SET ROLE {roles}"),
        Some(role) => format!("SET ROLE {}", quote_ident(Engine::Mysql, role)),
    }
}

/// `` `user`@`host` `` from CURRENT_USER()'s `user@host`.
pub(crate) fn account_sql(current_user: &str) -> String {
    match current_user.rsplit_once('@') {
        Some((user, host)) => quote_account(user, host),
        None => quote_ident(Engine::Mysql, current_user),
    }
}

/// An account name for SQL shown to the user. Backtick identifiers read the same in every
/// sql_mode, where a backslash in a single-quoted name is an escape only without
/// NO_BACKSLASH_ESCAPES.
pub(crate) fn quote_account(user: &str, host: &str) -> String {
    format!(
        "{}@{}",
        quote_ident(Engine::Mysql, user),
        quote_ident(Engine::Mysql, host)
    )
}

fn failed(message: &str) -> AiAccessError {
    AiAccessError::CheckFailed {
        message: message.to_owned(),
    }
}

fn catalog_failed(e: IntrospectError) -> AiAccessError {
    failed(&e.to_string())
}

/// The MySQL and MariaDB check: rule 0, then rules 1 to 9 in each role state, then the role
/// restore.
pub(crate) async fn check(d: &mut MysqlDriver, ai: &AiConfig) -> Result<(), AiAccessError> {
    if ai.hidden().is_empty() {
        return Ok(());
    }
    let Some(ai_user) = ai.user() else {
        return Err(failed("no ai.user to check"));
    };
    // Rule 0 first: an old MySQL has no CURRENT_ROLE(), so reading it would fail with a
    // function error instead of naming the version.
    let server = d.server();
    let rows = d
        .catalog("SELECT CURRENT_USER()")
        .await
        .map_err(catalog_failed)?;
    let account = rows
        .first()
        .map(|r| text(r, 0))
        .transpose()
        .map_err(catalog_failed)?
        .unwrap_or_default();
    rule_zero(server, &account, ai_user)?;
    let rows = d
        .catalog("SELECT CURRENT_ROLE()")
        .await
        .map_err(catalog_failed)?;
    let recorded = rows
        .first()
        .map(|r| cell(r, 0))
        .transpose()
        .map_err(catalog_failed)?
        .flatten();

    // Every state below changes the active role, so the restore runs whatever they return.
    let found = walk_states(d, ai, server.flavor, &account).await;
    let restored = restore(d, server.flavor, recorded.as_deref()).await;
    match (found, restored) {
        // A finding or a failed walk is what the user must fix first; the session is refused
        // either way, so a failed restore behind it changes nothing.
        (Err(e), _) => Err(e),
        (Ok(()), restored) => restored,
    }
}

/// Runs the rules in each role state the login can reach and returns the first state's verdict.
async fn walk_states(
    d: &mut MysqlDriver,
    ai: &AiConfig,
    flavor: Flavor,
    account: &str,
) -> Result<(), AiAccessError> {
    // MySQL: one state with every granted role active. MariaDB: no role, then each role
    // granted directly to this account, sorted, since SET ROLE takes one role at a time.
    let mut states: Vec<(String, Option<String>)> = Vec::new();
    if flavor == Flavor::Mysql {
        states.push(("SET ROLE ALL".to_owned(), None));
    } else {
        states.push(("SET ROLE NONE".to_owned(), None));
        let rows = d
            .catalog_bound(
                "SELECT ROLE_NAME FROM information_schema.APPLICABLE_ROLES WHERE GRANTEE = ?",
                &[account],
            )
            .await
            .map_err(catalog_failed)?;
        let mut roles = rows
            .iter()
            .map(|r| text(r, 0))
            .collect::<Result<Vec<_>, _>>()
            .map_err(catalog_failed)?;
        roles.sort();
        roles.dedup();
        for r in roles {
            states.push((
                format!("SET ROLE {}", quote_ident(Engine::Mysql, &r)),
                Some(r),
            ));
        }
    }
    for (set, role) in &states {
        d.catalog(set).await.map_err(catalog_failed)?;
        let findings = state_findings(d, ai, flavor, account).await?;
        if let Some(e) = verdict(findings, ai.hidden(), account, role.as_deref()) {
            return Err(e);
        }
    }
    Ok(())
}

/// Puts back the recorded role and proves it took: a mismatch or error refuses the session.
async fn restore(
    d: &mut MysqlDriver,
    flavor: Flavor,
    recorded: Option<&str>,
) -> Result<(), AiAccessError> {
    d.catalog(&restore_sql(flavor, recorded))
        .await
        .map_err(catalog_failed)?;
    let rows = d
        .catalog("SELECT CURRENT_ROLE()")
        .await
        .map_err(catalog_failed)?;
    let now = rows
        .first()
        .map(|r| cell(r, 0))
        .transpose()
        .map_err(catalog_failed)?
        .flatten();
    // MySQL prints NONE for no role, never NULL.
    let same = if flavor == Flavor::Mysql {
        now.as_deref().unwrap_or("NONE") == recorded.unwrap_or("NONE")
    } else {
        now.as_deref() == recorded
    };
    if same {
        Ok(())
    } else {
        Err(failed("the check could not put the session's role back"))
    }
}

/// Rules 1 to 9 in the current role state: the state-wide rules once, then each hidden column.
async fn state_findings(
    d: &mut MysqlDriver,
    ai: &AiConfig,
    flavor: Flavor,
    account: &str,
) -> Result<Vec<MyFinding>, AiAccessError> {
    let mut findings = Vec::new();
    let routines = grant_findings(d, &mut findings).await?;
    definer_findings(d, account, &routines, &mut findings).await?;
    for (ix, hidden) in ai.hidden().iter().enumerate() {
        let (Some(schema), table) = (hidden.schema(), hidden.table()) else {
            return Err(failed(&format!("hidden column {hidden} has no database")));
        };
        // Rule 1: the column must be visible. The catalog's `=` may fold case, so the exact
        // database and table compare happens here; the column ignores ASCII case.
        let rows = d
            .catalog_bound(
                "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, PRIVILEGES, GENERATION_EXPRESSION \
                 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                &[schema, table],
            )
            .await
            .map_err(catalog_failed)?;
        let mut columns = Vec::new();
        for row in &rows {
            let (s, t) = (
                text(row, 0).map_err(catalog_failed)?,
                text(row, 1).map_err(catalog_failed)?,
            );
            if s == schema && t == table {
                columns.push((
                    text(row, 2).map_err(catalog_failed)?,
                    cell(row, 3).map_err(catalog_failed)?.unwrap_or_default(),
                    cell(row, 4).map_err(catalog_failed)?.unwrap_or_default(),
                ));
            }
        }
        let Some(column) = columns
            .iter()
            .find(|(c, ..)| c.eq_ignore_ascii_case(hidden.column()))
            .map(|(c, ..)| c.clone())
        else {
            findings.push(MyFinding::Unseen { column: ix });
            continue;
        };
        // Rule 2: the server must refuse to read it. Denied (1142, 1143) is the pass; an
        // unknown column (1054) means the name drifted; anything else is not a verdict.
        match probe(d, schema, table, &column).await? {
            Probe::Read => findings.push(MyFinding::Column { column: ix }),
            Probe::Denied => {}
            Probe::Unknown => findings.push(MyFinding::Missing { column: ix }),
        }
        // Rule 3: MariaDB's HANDLER reads every column of a table once any one is selectable.
        if flavor == Flavor::Mariadb
            && columns.iter().any(|(_, privileges, _)| {
                privileges
                    .split(',')
                    .any(|p| p.trim().eq_ignore_ascii_case("select"))
            })
        {
            findings.push(MyFinding::Handler { column: ix });
        }
        // Rule 6: a MySQL histogram stores sample values of the column for anyone to read.
        if flavor == Flavor::Mysql {
            let rows = d
                .catalog_bound(
                    "SELECT SCHEMA_NAME, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMN_STATISTICS \
                     WHERE SCHEMA_NAME = ? AND TABLE_NAME = ?",
                    &[schema, table],
                )
                .await
                .map_err(catalog_failed)?;
            for row in &rows {
                let (s, t, c) = (
                    text(row, 0).map_err(catalog_failed)?,
                    text(row, 1).map_err(catalog_failed)?,
                    text(row, 2).map_err(catalog_failed)?,
                );
                if s == schema && t == table && c.eq_ignore_ascii_case(hidden.column()) {
                    findings.push(MyFinding::Histogram { column: ix });
                }
            }
        }
        // Rule 7: a generated column may compute the hidden value, so one the AI can read and
        // `ai.hidden` does not list is a leak. Plain columns have '' (MySQL) or NULL (MariaDB).
        for (name, _, expression) in &columns {
            if expression.is_empty() || ai.hides(Engine::Mysql, None, schema, table, name) {
                continue;
            }
            match probe(d, schema, table, name).await? {
                Probe::Read => findings.push(MyFinding::Generated {
                    column: ix,
                    name: name.clone(),
                }),
                Probe::Denied => {}
                Probe::Unknown => {
                    return Err(failed("a generated column vanished while the check ran"));
                }
            }
        }
    }
    Ok(findings)
}

/// What a `LIMIT 0` read of one column told the check.
enum Probe {
    Read,
    Denied,
    Unknown,
}

async fn probe(
    d: &mut MysqlDriver,
    schema: &str,
    table: &str,
    column: &str,
) -> Result<Probe, AiAccessError> {
    let sql = format!(
        "SELECT {} FROM {}.{} LIMIT 0",
        quote_ident(Engine::Mysql, column),
        quote_ident(Engine::Mysql, schema),
        quote_ident(Engine::Mysql, table),
    );
    match d.catalog(&sql).await {
        Ok(_) => Ok(Probe::Read),
        Err(IntrospectError::Execute(ExecuteError::Database { code, .. }))
            if code == "1142" || code == "1143" =>
        {
            Ok(Probe::Denied)
        }
        Err(IntrospectError::Execute(ExecuteError::Database { code, .. })) if code == "1054" => {
            Ok(Probe::Unknown)
        }
        Err(e) => Err(catalog_failed(e)),
    }
}

/// A routine some grant line names: kind, database and name.
type GrantedRoutine = (&'static str, String, String);

/// Rules 4 and 5 over `SHOW GRANTS`, which in a role state includes the active roles'
/// privileges, returning the routines the lines grant for rule 9. A line of unknown shape
/// refuses, since it could grant anything.
async fn grant_findings(
    d: &mut MysqlDriver,
    findings: &mut Vec<MyFinding>,
) -> Result<Vec<GrantedRoutine>, AiAccessError> {
    let mut routines = Vec::new();
    let rows = d.catalog("SHOW GRANTS").await.map_err(catalog_failed)?;
    for row in &rows {
        // Never echo the line: on MariaDB it can carry the password hash.
        let line = text(row, 0).map_err(catalog_failed)?;
        let Ok(grant) = classify(&line) else {
            return Err(failed(
                "a SHOW GRANTS line has a shape the check does not know",
            ));
        };
        if let Some((privilege, global)) = server_privilege(&grant) {
            findings.push(MyFinding::Server { privilege, global });
        }
        if let GrantLine::Object {
            database,
            target: Target::Routine { kind, name },
            ..
        } = grant
        {
            routines.push((kind, database, name));
        }
    }
    Ok(routines)
}

/// Rules 8 and 9: a view or routine running with another account's rights can read what this
/// login cannot. One defined by this very account adds nothing it could not read itself.
async fn definer_findings(
    d: &mut MysqlDriver,
    account: &str,
    granted: &[GrantedRoutine],
    findings: &mut Vec<MyFinding>,
) -> Result<(), AiAccessError> {
    let rows = d
        .catalog(
            "SELECT TABLE_SCHEMA, TABLE_NAME, DEFINER FROM information_schema.VIEWS \
             WHERE SECURITY_TYPE = 'DEFINER'",
        )
        .await
        .map_err(catalog_failed)?;
    for row in &rows {
        if text(row, 2).map_err(catalog_failed)? != account {
            findings.push(MyFinding::View {
                schema: text(row, 0).map_err(catalog_failed)?,
                name: text(row, 1).map_err(catalog_failed)?,
            });
        }
    }
    // Every routine row is read, so a granted routine that ROUTINES shows is judged by its row;
    // one ROUTINES leaves out (MySQL, granted through a role) is judged by its grant alone.
    let rows = d
        .catalog(
            "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, DEFINER, ROUTINE_TYPE, SECURITY_TYPE \
             FROM information_schema.ROUTINES",
        )
        .await
        .map_err(catalog_failed)?;
    let mut listed = Vec::new();
    for row in &rows {
        let kind = match text(row, 3).map_err(catalog_failed)?.as_str() {
            "FUNCTION" => "FUNCTION",
            "PACKAGE" => "PACKAGE",
            "PACKAGE BODY" => "PACKAGE BODY",
            _ => "PROCEDURE",
        };
        let (schema, name) = (
            text(row, 0).map_err(catalog_failed)?,
            text(row, 1).map_err(catalog_failed)?,
        );
        if text(row, 4).map_err(catalog_failed)? == "DEFINER"
            && text(row, 2).map_err(catalog_failed)? != account
        {
            findings.push(MyFinding::Routine {
                schema: schema.clone(),
                name: name.clone(),
                kind,
                seen: true,
            });
        }
        listed.push((kind, schema, name));
    }
    for (kind, schema, name) in granted {
        let shown = listed
            .iter()
            .any(|(k, s, n)| k == kind && s == schema && n.eq_ignore_ascii_case(name));
        if !shown {
            findings.push(MyFinding::Routine {
                schema: schema.clone(),
                name: name.clone(),
                kind,
                seen: false,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MyFinding, account_sql, restore_sql, rule_zero, verdict};
    use crate::ai_access::AiAccessError;
    use crate::ai_access::my_grants::Privilege;
    use crate::workspace::{Engine, HiddenColumn};
    use crate::{Flavor, ServerInfo};

    const ME: &str = "dbento_ai@%";
    fn hidden() -> Vec<HiddenColumn> {
        ["shop.users.email", "shop.users.ssn"]
            .iter()
            .map(|n| HiddenColumn::parse(n, Engine::Mysql).unwrap())
            .collect()
    }
    fn one(f: MyFinding) -> AiAccessError {
        verdict(vec![f], &hidden(), ME, None).unwrap()
    }
    fn view() -> MyFinding {
        MyFinding::View {
            schema: "shop".into(),
            name: "v".into(),
        }
    }

    #[test]
    fn the_verdict_follows_the_rule_order() {
        // Worst last, so each pop removes the finding just reported.
        let mut left = vec![
            MyFinding::Generated {
                column: 0,
                name: "gv".into(),
            },
            MyFinding::Histogram { column: 0 },
            MyFinding::Routine {
                schema: "shop".into(),
                name: "peek".into(),
                kind: "PROCEDURE",
                seen: true,
            },
            view(),
            MyFinding::Column { column: 0 },
            MyFinding::Handler { column: 0 },
            MyFinding::Server {
                privilege: Privilege::Known("FILE"),
                global: true,
            },
            MyFinding::Unseen { column: 1 },
        ];
        let order: [fn(&AiAccessError) -> bool; 8] = [
            |e| matches!(e, AiAccessError::UnseenColumn { .. }),
            |e| matches!(e, AiAccessError::ServerPrivilege { .. }),
            |e| matches!(e, AiAccessError::HandlerRead { .. }),
            |e| matches!(e, AiAccessError::ColumnPrivilege { .. }),
            |e| matches!(e, AiAccessError::View { .. }),
            |e| matches!(e, AiAccessError::Routine { .. }),
            |e| matches!(e, AiAccessError::Histogram { .. }),
            |e| matches!(e, AiAccessError::GeneratedColumn { .. }),
        ];
        for is in order {
            let e = verdict(left.clone(), &hidden(), ME, None).unwrap();
            assert!(is(&e), "{e}");
            left.pop();
        }
        assert_eq!(verdict(vec![], &hidden(), ME, None), None);
        assert_eq!(
            verdict(
                vec![
                    MyFinding::Unseen { column: 1 },
                    MyFinding::Missing { column: 0 }
                ],
                &hidden(),
                ME,
                None
            ),
            Some(AiAccessError::MissingColumn {
                column: "shop.users.email".into()
            })
        );
        // The same column found both ways reports as unseen, in either input order.
        for both in [
            vec![
                MyFinding::Missing { column: 0 },
                MyFinding::Unseen { column: 0 },
            ],
            vec![
                MyFinding::Unseen { column: 0 },
                MyFinding::Missing { column: 0 },
            ],
        ] {
            let e = verdict(both, &hidden(), ME, None).unwrap();
            assert!(
                matches!(&e, AiAccessError::UnseenColumn { column, .. } if column == "shop.users.email"),
                "{e}"
            );
        }
        // Equal rank and column: the object name decides.
        let routine = |name: &str| MyFinding::Routine {
            schema: "shop".into(),
            name: name.into(),
            kind: "FUNCTION",
            seen: true,
        };
        let e = verdict(vec![routine("zz"), routine("aa")], &hidden(), ME, None).unwrap();
        assert!(
            matches!(&e, AiAccessError::Routine { routine, .. } if routine == "`shop`.`aa`"),
            "{e}"
        );
    }

    #[test]
    fn each_finding_names_the_column_and_its_fix() {
        let e = one(MyFinding::Unseen { column: 0 });
        assert!(e.to_string().contains("shop.users.email"), "{e}");
        assert_eq!(
            e.remedy(),
            Some(
                "GRANT REFERENCES (`email`) ON `shop`.`users` TO `dbento_ai`@`%`, or fix the name in `ai.hidden`"
            )
        );
        let e = one(MyFinding::Column { column: 1 });
        assert!(
            matches!(&e, AiAccessError::ColumnPrivilege { role, table, .. } if role == ME && table == "`shop`.`users`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "REVOKE SELECT ON `shop`.`users` FROM `dbento_ai`@`%`, then GRANT SELECT (the visible columns), REFERENCES (`ssn`) ON `shop`.`users` TO `dbento_ai`@`%`"
            )
        );
        assert_eq!(
            one(MyFinding::Handler { column: 0 }).remedy(),
            Some(
                "REVOKE SELECT ON `shop`.`users` FROM `dbento_ai`@`%`, then GRANT REFERENCES (`email`) ON `shop`.`users` TO `dbento_ai`@`%`; on MariaDB the AI login may select no column of a table that holds a hidden one"
            )
        );
        let e = one(MyFinding::Server {
            privilege: Privilege::Known("FILE"),
            global: true,
        });
        assert!(
            matches!(&e, AiAccessError::ServerPrivilege { privilege, .. } if privilege == "FILE"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "REVOKE FILE ON *.* FROM `dbento_ai`@`%`; grant data privileges per database or table instead"
            )
        );
        let e = one(MyFinding::Server {
            privilege: Privilege::Unknown,
            global: true,
        });
        assert!(
            matches!(&e, AiAccessError::ServerPrivilege { privilege, .. } if privilege == "an unrecognised privilege"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "revoke every global privilege except USAGE and SHOW DATABASES from `dbento_ai`@`%`"
            )
        );
        assert_eq!(
            one(MyFinding::Server {
                privilege: Privilege::Known("SELECT"),
                global: false
            })
            .remedy(),
            Some(
                "revoke every grant to `dbento_ai`@`%` on the mysql, performance_schema and sys databases, wildcard database grants that match them included"
            )
        );
        let e = one(view());
        assert!(
            matches!(&e, AiAccessError::View { view, .. } if view == "`shop`.`v`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "recreate `shop`.`v` with SQL SECURITY INVOKER, or REVOKE SELECT ON `shop`.`v` FROM `dbento_ai`@`%`"
            )
        );
        for kind in ["PROCEDURE", "FUNCTION"] {
            let e = one(MyFinding::Routine {
                schema: "shop".into(),
                name: "peek".into(),
                kind,
                seen: true,
            });
            assert!(
                matches!(&e, AiAccessError::Routine { routine, .. } if routine == "`shop`.`peek`"),
                "{e}"
            );
            assert_eq!(
                e.remedy().unwrap(),
                format!(
                    "REVOKE EXECUTE ON {kind} `shop`.`peek` FROM `dbento_ai`@`%`, or ALTER {kind} `shop`.`peek` SQL SECURITY INVOKER"
                )
            );
        }
        // A routine granted through a MySQL role is missing from ROUTINES, so its security
        // type is unknown and the fix covers both.
        let e = one(MyFinding::Routine {
            schema: "shop".into(),
            name: "peek".into(),
            kind: "FUNCTION",
            seen: false,
        });
        assert!(
            matches!(&e, AiAccessError::Routine { routine, .. } if routine == "`shop`.`peek`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some(
                "REVOKE EXECUTE ON FUNCTION `shop`.`peek` FROM `dbento_ai`@`%` or the role that grants it; if it is SQL SECURITY INVOKER, grant EXECUTE to `dbento_ai`@`%` directly instead, since MySQL hides routines granted only through a role from the check"
            )
        );
        let e = one(MyFinding::Histogram { column: 0 });
        assert!(
            matches!(&e, AiAccessError::Histogram { table, .. } if table == "`shop`.`users`"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some("ANALYZE TABLE `shop`.`users` DROP HISTOGRAM ON `email`")
        );
        let e = one(MyFinding::Generated {
            column: 0,
            name: "gv".into(),
        });
        assert!(
            matches!(&e, AiAccessError::GeneratedColumn { generated, .. } if generated == "shop.users.gv"),
            "{e}"
        );
        assert_eq!(
            e.remedy(),
            Some("add `shop.users.gv` to `ai.hidden` and revoke its SELECT from `dbento_ai`@`%`")
        );
    }

    #[test]
    fn a_mariadb_role_state_names_the_role() {
        let in_role = |f| verdict(vec![f], &hidden(), ME, Some("r_outer")).unwrap();
        let e = in_role(MyFinding::Handler { column: 0 });
        assert!(
            matches!(&e, AiAccessError::HandlerRead { role, .. } if role == "r_outer"),
            "{e}"
        );
        assert_eq!(e.remedy(), Some("REVOKE `r_outer` FROM `dbento_ai`@`%`"));
        assert_eq!(
            in_role(MyFinding::Column { column: 0 }).remedy(),
            Some("REVOKE `r_outer` FROM `dbento_ai`@`%`")
        );
        assert_eq!(
            in_role(view()).remedy(),
            Some(
                "recreate `shop`.`v` with SQL SECURITY INVOKER, or REVOKE SELECT ON `shop`.`v` FROM `r_outer`"
            )
        );
        assert_eq!(
            in_role(MyFinding::Server {
                privilege: Privilege::Known("FILE"),
                global: true
            })
            .remedy(),
            Some(
                "REVOKE FILE ON *.* FROM `r_outer`; grant data privileges per database or table instead"
            )
        );
    }

    #[test]
    fn rule_zero_refuses_old_mysql_and_any_other_account() {
        let my = |version| ServerInfo {
            flavor: Flavor::Mysql,
            version,
        };
        let maria = ServerInfo {
            flavor: Flavor::Mariadb,
            version: (10, 11, 19),
        };
        assert_eq!(rule_zero(my((8, 0, 13)), "ai@%", "ai"), Ok(()));
        assert_eq!(rule_zero(maria, "ai@10.0.%", "ai"), Ok(()));
        assert_eq!(rule_zero(my((8, 4, 13)), "a@b@%", "a@b"), Ok(()));
        for (server, user) in [
            (my((8, 0, 12)), "ai@%"),
            (my((5, 7, 44)), "ai@%"),
            (my((8, 4, 13)), "@%"),
            (maria, "@localhost"),
            (my((8, 4, 13)), "Ai@%"),
        ] {
            let e = rule_zero(server, user, "ai").unwrap_err();
            assert!(
                matches!(e, AiAccessError::CheckFailed { .. }),
                "{user}: {e}"
            );
        }
    }

    #[test]
    fn the_restore_puts_back_what_current_role_read() {
        assert_eq!(restore_sql(Flavor::Mysql, Some("NONE")), "SET ROLE NONE");
        assert_eq!(restore_sql(Flavor::Mysql, None), "SET ROLE NONE");
        assert_eq!(
            restore_sql(Flavor::Mysql, Some("`ra`@`%`,`rb`@`%`")),
            "SET ROLE `ra`@`%`,`rb`@`%`"
        );
        assert_eq!(restore_sql(Flavor::Mariadb, None), "SET ROLE NONE");
        assert_eq!(
            restore_sql(Flavor::Mariadb, Some("r_out`er")),
            "SET ROLE `r_out``er`"
        );
    }

    #[test]
    fn the_account_is_backtick_quoted_so_no_sql_mode_rereads_it() {
        assert_eq!(account_sql("o'brien@10.0.%"), "`o'brien`@`10.0.%`");
        assert_eq!(account_sql("a@b@%"), "`a@b`@`%`");
        assert_eq!(account_sql(r"ai\x@%"), r"`ai\x`@`%`");
        assert_eq!(account_sql("a`b@h`t"), "`a``b`@`h``t`");
        assert_eq!(account_sql("bare"), "`bare`");
    }
}
