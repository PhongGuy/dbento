//! The SQL Server hidden-column check: typed findings, the verdict that ranks them, and the
//! remedies they name.

use crate::ai_access::AiAccessError;
use crate::introspect::{quote_ident, quote_literal};
use crate::mssql::MssqlDriver;
use crate::workspace::{AiConfig, Engine, HiddenColumn};

mod pass_b;
mod reach;

/// One catalog statement with @P1.. bound as nvarchar(max); its rows as text cells.
pub(crate) trait MsCatalog {
    async fn rows(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<Option<String>>>, String>;
}

impl MsCatalog for MssqlDriver {
    async fn rows(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<Option<String>>>, String> {
        self.catalog(sql, params).await.map_err(|e| e.to_string())
    }
}

/// Pass B on a switched session: rules 0 to 7 for each `ai.hidden` entry that applies to the
/// session's database (`applies_on`). Empty `ai.hidden` passes. Pass A ran in `connect`.
pub(crate) async fn check(d: &mut MssqlDriver, ai: &AiConfig) -> Result<(), AiAccessError> {
    if ai.hidden().is_empty() {
        return Ok(());
    }
    let Some(ai_user) = ai.user() else {
        return Err(failed("no ai.user to check"));
    };
    let rows = d
        .rows("SELECT DB_NAME()", &[])
        .await
        .map_err(|e| failed(&e))?;
    let Some(database) = rows
        .into_iter()
        .next()
        .and_then(|r| r.into_iter().next().flatten())
    else {
        return Err(failed("the server did not name its database"));
    };
    // Each entry keeps its `ai.hidden` index, so the verdict names the column as written.
    let applying: Vec<(usize, &HiddenColumn)> = ai
        .hidden()
        .iter()
        .enumerate()
        .filter(|(_, h)| h.applies_on(Engine::Mssql, &database))
        .collect();
    if applying.is_empty() {
        return Ok(());
    }
    let (user, columns) = pass_b::fetch(d, &applying).await?;
    let mut findings = pass_b::findings(ai_user, &user, &columns);
    // Rules 4, 5 and 7 for each table the AI sees: what the AI can use is read once, then
    // judged against each hidden column's table owner; a finding two columns share counts once.
    let mut usable = None;
    for c in &columns {
        let pass_b::Seen::Table {
            object,
            object_id,
            owner,
        } = &c.seen
        else {
            continue;
        };
        let usable = match &mut usable {
            Some(u) => u,
            None => usable.insert(reach::fetch_usable(d).await?),
        };
        let mut found = reach::chain_findings(owner, usable, reach::SYNONYMS_CHAIN);
        let Some(h) = ai.hidden().get(c.index) else {
            return Err(failed("a finding names a column outside `ai.hidden`"));
        };
        let extras = reach::fetch_extras(d, object, object_id, h.column()).await?;
        found.extend(reach::copy_findings(c.index, &extras, |g| {
            ai.hides(
                Engine::Mssql,
                Some(&database),
                &object.schema,
                &object.name,
                g,
            )
        }));
        for f in found {
            if !findings.contains(&f) {
                findings.push(f);
            }
        }
    }
    match verdict(findings, ai.hidden(), ai_user) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// A schema-qualified object in the database the check runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Obj {
    pub(crate) schema: String,
    pub(crate) name: String,
}

/// A setting that lets an ownership chain or a context switch skip the AI's permissions;
/// the strings are database names.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "pass A constructs the rest"))]
pub(crate) enum Setting {
    ServerChaining,
    Chaining(String),
    Trustworthy(String),
    Guest(String),
}

/// A structure the server copies a column's values into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Copy {
    Cdc,
    FullText,
}

/// Where a table expression sits: a computed column, a CHECK or a DEFAULT constraint, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "pass A constructs the rest"))]
pub(crate) enum ExprPart {
    Computed(String),
    Check(String),
    Default(String),
}

/// One finding; `column` indexes `ai.hidden`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "pass A constructs the rest"))]
pub(crate) enum MsFinding {
    Failed {
        message: String,
    },
    Missing {
        column: usize,
    },
    Unseen {
        column: usize,
        table_visible: bool,
    },
    NotATable {
        column: usize,
        object: Obj,
    },
    Superuser {
        dbo: bool,
    },
    Server {
        privilege: String,
    },
    Setting(Setting),
    Database {
        privilege: String,
    },
    Column {
        column: usize,
        table: Obj,
    },
    View {
        object: Obj,
        permission: String,
    },
    Routine {
        object: Obj,
        permission: String,
    },
    Trigger {
        table: Obj,
    },
    Switching {
        database: String,
        object: Obj,
    },
    /// `callee` is None when the expression names something that does not resolve.
    Expression {
        database: String,
        table: Obj,
        part: ExprPart,
        callee: Option<Obj>,
    },
    Bound {
        database: String,
        table: Obj,
        column: String,
        object: Obj,
        rule: bool,
    },
    Copied {
        column: usize,
        copy: Copy,
    },
    Generated {
        column: usize,
        name: String,
    },
}

impl MsFinding {
    /// The verdict's sort key: rank, `ai.hidden` index (0 for findings without a column), then
    /// the object's name so equal findings order the same way every time.
    fn key(&self) -> (u8, usize, String) {
        let at = |o: &Obj| format!("{}.{}", o.schema, o.name);
        match self {
            MsFinding::Failed { message } => (0, 0, message.clone()),
            MsFinding::Missing { column } => (1, *column, String::new()),
            MsFinding::Unseen { column, .. } => (2, *column, String::new()),
            MsFinding::NotATable { column, object } => (2, *column, at(object)),
            MsFinding::Superuser { .. } => (3, 0, String::new()),
            MsFinding::Server { privilege } => (4, 0, privilege.clone()),
            MsFinding::Setting(s) => (
                5,
                0,
                match s {
                    Setting::ServerChaining => String::new(),
                    Setting::Chaining(d) | Setting::Trustworthy(d) | Setting::Guest(d) => d.clone(),
                },
            ),
            MsFinding::Database { privilege } => (6, 0, privilege.clone()),
            MsFinding::Column { column, table } => (7, *column, at(table)),
            MsFinding::View { object, .. } => (8, 0, at(object)),
            MsFinding::Routine { object, .. } => (9, 0, at(object)),
            MsFinding::Trigger { table } => (9, 0, at(table)),
            MsFinding::Switching { database, object } => {
                (9, 0, format!("{database}.{}", at(object)))
            }
            MsFinding::Expression {
                database, table, ..
            }
            | MsFinding::Bound {
                database, table, ..
            } => (9, 0, format!("{database}.{}", at(table))),
            MsFinding::Copied { column, .. } => (10, *column, String::new()),
            MsFinding::Generated { column, name } => (11, *column, name.clone()),
        }
    }
}

/// `ident` in brackets, closing brackets doubled.
fn q(ident: &str) -> String {
    quote_ident(Engine::Mssql, ident)
}

fn qobj(o: &Obj) -> String {
    format!("{}.{}", q(&o.schema), q(&o.name))
}

fn failed(message: &str) -> AiAccessError {
    AiAccessError::CheckFailed {
        message: message.to_owned(),
    }
}

/// The worst finding as the error the AI sees: lowest (rank, `ai.hidden` index, object name);
/// findings with no column name `ai.hidden[0]`. `user` is `ai.user`.
pub(crate) fn verdict(
    findings: Vec<MsFinding>,
    hidden: &[HiddenColumn],
    user: &str,
) -> Option<AiAccessError> {
    let worst = findings.into_iter().min_by(|a, b| a.key().cmp(&b.key()))?;
    // A check that could not run needs no column; anything else names one, and an index the
    // check did not take from `ai.hidden` refuses rather than guesses.
    let index = match &worst {
        MsFinding::Failed { message } => return Some(failed(message)),
        MsFinding::Missing { column }
        | MsFinding::Unseen { column, .. }
        | MsFinding::NotATable { column, .. }
        | MsFinding::Column { column, .. }
        | MsFinding::Copied { column, .. }
        | MsFinding::Generated { column, .. } => *column,
        MsFinding::Superuser { .. }
        | MsFinding::Server { .. }
        | MsFinding::Setting(_)
        | MsFinding::Database { .. }
        | MsFinding::View { .. }
        | MsFinding::Routine { .. }
        | MsFinding::Trigger { .. }
        | MsFinding::Switching { .. }
        | MsFinding::Expression { .. }
        | MsFinding::Bound { .. } => 0,
    };
    let Some(h) = hidden.get(index) else {
        return Some(failed("a finding names a column outside `ai.hidden`"));
    };
    let column = h.to_string();
    let who = q(user);
    let role = user.to_owned();
    let schema = h.schema().unwrap_or_default();
    let table = format!("{}.{}", q(schema), q(h.table()));
    let c = q(h.column());
    // A module reached by ownership chaining is closed by taking the permission away, or by
    // breaking the chain with a different owner.
    let unchain = |permission: &str, object: &str| {
        format!(
            "REVOKE {permission} ON OBJECT::{object} FROM {who}, or give {object} an owner other than the table's"
        )
    };
    Some(match worst {
        MsFinding::Failed { message } => failed(&message),
        MsFinding::Missing { .. } => AiAccessError::MissingColumn { column },
        MsFinding::Unseen { table_visible, .. } => AiAccessError::UnseenColumn {
            column,
            remedy: if table_visible {
                "fix the column name in `ai.hidden`".to_owned()
            } else {
                format!(
                    "GRANT VIEW DEFINITION ON OBJECT::{table} TO {who}, or fix the name in `ai.hidden`"
                )
            },
        },
        MsFinding::NotATable { object, .. } => AiAccessError::NotATable {
            column,
            object: qobj(&object),
        },
        MsFinding::Superuser { dbo } => AiAccessError::Superuser {
            column,
            role,
            remedy: if dbo {
                "set `ai.user` to a database user other than dbo".to_owned()
            } else {
                format!("ALTER ROLE [db_owner] DROP MEMBER {who}")
            },
        },
        MsFinding::Server { privilege } => AiAccessError::ServerPrivilege {
            column,
            role,
            remedy: format!(
                "revoke {privilege} from the server role public and from any login mapped to {who}"
            ),
            privilege,
        },
        MsFinding::Setting(setting) => {
            let (database, setting, remedy) = match setting {
                Setting::ServerChaining => (
                    "the server".to_owned(),
                    "cross db ownership chaining",
                    "EXEC sp_configure 'cross db ownership chaining', 0; RECONFIGURE".to_owned(),
                ),
                Setting::Chaining(d) => {
                    let d = q(&d);
                    let r = format!("ALTER DATABASE {d} SET DB_CHAINING OFF");
                    (d, "DB_CHAINING", r)
                }
                Setting::Trustworthy(d) => {
                    let d = q(&d);
                    let r = format!("ALTER DATABASE {d} SET TRUSTWORTHY OFF");
                    (d, "TRUSTWORTHY", r)
                }
                Setting::Guest(d) => {
                    let d = q(&d);
                    let r = format!("USE {d}; REVOKE CONNECT FROM guest");
                    (d, "guest access", r)
                }
            };
            AiAccessError::DatabaseSetting {
                column,
                database,
                setting: setting.to_owned(),
                remedy,
            }
        }
        MsFinding::Database { privilege } => AiAccessError::DatabasePrivilege {
            column,
            role,
            remedy: format!(
                "REVOKE {privilege} FROM {who}, and drop {who} from any role that grants it"
            ),
            privilege,
        },
        MsFinding::Column { table: t, .. } => {
            let t = qobj(&t);
            AiAccessError::ColumnPrivilege {
                column,
                role,
                remedy: format!("DENY SELECT ON OBJECT::{t} ({c}) TO {who}"),
                table: t,
            }
        }
        MsFinding::View { object, permission } => {
            let view = qobj(&object);
            AiAccessError::View {
                column,
                role,
                remedy: unchain(&permission, &view),
                view,
            }
        }
        MsFinding::Routine { object, permission } => {
            let routine = qobj(&object);
            AiAccessError::Routine {
                column,
                role,
                remedy: unchain(&permission, &routine),
                routine,
            }
        }
        MsFinding::Trigger { table: t } => {
            let t = qobj(&t);
            AiAccessError::Routine {
                column,
                role,
                routine: format!("the triggers on {t}"),
                remedy: unchain("INSERT, UPDATE, DELETE", &t),
            }
        }
        MsFinding::Switching { database, object } => {
            let d = q(&database);
            let o = qobj(&object);
            AiAccessError::Routine {
                column,
                role,
                routine: format!("{d}.{o}"),
                remedy: format!(
                    "in database {d}, drop the EXECUTE AS clause or signature of {o}, or drop the module"
                ),
            }
        }
        MsFinding::Expression {
            database,
            table: t,
            part,
            callee,
        } => {
            let d = q(&database);
            let t = qobj(&t);
            let (place, drop) = match part {
                ExprPart::Computed(n) => (
                    format!("computed column {}", q(&n)),
                    format!("DROP COLUMN {}", q(&n)),
                ),
                ExprPart::Check(n) => (
                    format!("CHECK constraint {}", q(&n)),
                    format!("DROP CONSTRAINT {}", q(&n)),
                ),
                ExprPart::Default(n) => (
                    format!("DEFAULT constraint {}", q(&n)),
                    format!("DROP CONSTRAINT {}", q(&n)),
                ),
            };
            let callee = callee.map_or_else(|| "an unresolved name".to_owned(), |o| qobj(&o));
            AiAccessError::Routine {
                column,
                role,
                routine: format!("{callee} in {place} of {d}.{t}"),
                remedy: format!(
                    "in database {d}, ALTER TABLE {t} {drop}, or redefine it without calling a module"
                ),
            }
        }
        MsFinding::Bound {
            database,
            table: t,
            column: bound,
            object,
            rule,
        } => {
            let d = q(&database);
            let target = format!("{}.{}", qobj(&t), q(&bound));
            let (kind, unbind) = if rule {
                ("rule", "sp_unbindrule")
            } else {
                ("default", "sp_unbindefault")
            };
            AiAccessError::Routine {
                column,
                role,
                routine: format!("{kind} {} bound to {d}.{target}", qobj(&object)),
                remedy: format!(
                    "in database {d}, EXEC {unbind} {}",
                    quote_literal(Engine::Mssql, &target)
                ),
            }
        }
        MsFinding::Copied { copy, .. } => {
            let (copy, remedy) = match copy {
                Copy::Cdc => (
                    format!("the change data capture table of {table}"),
                    format!(
                        "EXEC sys.sp_cdc_disable_table @source_schema = {}, @source_name = {}, @capture_instance = N'all'",
                        quote_literal(Engine::Mssql, schema),
                        quote_literal(Engine::Mssql, h.table())
                    ),
                ),
                Copy::FullText => (
                    format!("the full-text index on {table}"),
                    format!("ALTER FULLTEXT INDEX ON {table} DROP ({c})"),
                ),
            };
            AiAccessError::CopiedColumn {
                column,
                copy,
                remedy,
            }
        }
        MsFinding::Generated { name, .. } => {
            let generated = HiddenColumn::new(
                h.database().map(str::to_owned),
                h.schema().map(str::to_owned),
                h.table(),
                name.as_str(),
            )
            .to_string();
            AiAccessError::GeneratedColumn {
                column,
                remedy: format!(
                    "add {generated} to `ai.hidden`, or DENY SELECT ON OBJECT::{table} ({}) TO {who}",
                    q(&name)
                ),
                generated,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{Copy, ExprPart, MsFinding as F, Obj, Setting, verdict};
    use crate::ai_access::AiAccessError as E;
    use crate::workspace::{Engine, HiddenColumn};

    const U: &str = "dbento_ai";

    fn hidden() -> Vec<HiddenColumn> {
        ["dbo.t.email", "dbo.t.ssn"]
            .iter()
            .map(|h| HiddenColumn::parse(h, Engine::Mssql).unwrap())
            .collect()
    }
    fn obj(s: &str, n: &str) -> Obj {
        Obj {
            schema: s.into(),
            name: n.into(),
        }
    }
    fn one(f: F) -> E {
        verdict(vec![f], &hidden(), U).unwrap()
    }
    fn s(t: &str) -> String {
        t.to_owned()
    }

    #[test]
    fn no_finding_passes_and_an_index_outside_the_list_fails() {
        assert_eq!(verdict(vec![], &hidden(), U), None);
        assert!(matches!(
            one(F::Missing { column: 5 }),
            E::CheckFailed { .. }
        ));
    }

    #[test]
    fn each_finding_names_its_fix() {
        let c = s("dbo.t.email");
        let cases = vec![
            (
                F::Failed { message: s("m") },
                E::CheckFailed { message: s("m") },
            ),
            (
                F::Missing { column: 1 },
                E::MissingColumn {
                    column: s("dbo.t.ssn"),
                },
            ),
            (
                F::Unseen {
                    column: 0,
                    table_visible: false,
                },
                E::UnseenColumn {
                    column: c.clone(),
                    remedy: s(
                        "GRANT VIEW DEFINITION ON OBJECT::[dbo].[t] TO [dbento_ai], or fix the name in `ai.hidden`",
                    ),
                },
            ),
            (
                F::Unseen {
                    column: 0,
                    table_visible: true,
                },
                E::UnseenColumn {
                    column: c.clone(),
                    remedy: s("fix the column name in `ai.hidden`"),
                },
            ),
            (
                F::NotATable {
                    column: 0,
                    object: obj("dbo", "v"),
                },
                E::NotATable {
                    column: c.clone(),
                    object: s("[dbo].[v]"),
                },
            ),
            (
                F::Superuser { dbo: false },
                E::Superuser {
                    column: c.clone(),
                    role: s(U),
                    remedy: s("ALTER ROLE [db_owner] DROP MEMBER [dbento_ai]"),
                },
            ),
            (
                F::Superuser { dbo: true },
                E::Superuser {
                    column: c.clone(),
                    role: s(U),
                    remedy: s("set `ai.user` to a database user other than dbo"),
                },
            ),
            (
                F::Server {
                    privilege: s("VIEW SERVER STATE"),
                },
                E::ServerPrivilege {
                    column: c.clone(),
                    role: s(U),
                    privilege: s("VIEW SERVER STATE"),
                    remedy: s(
                        "revoke VIEW SERVER STATE from the server role public and from any login mapped to [dbento_ai]",
                    ),
                },
            ),
            (
                F::Setting(Setting::ServerChaining),
                E::DatabaseSetting {
                    column: c.clone(),
                    database: s("the server"),
                    setting: s("cross db ownership chaining"),
                    remedy: s("EXEC sp_configure 'cross db ownership chaining', 0; RECONFIGURE"),
                },
            ),
            (
                F::Setting(Setting::Chaining(s("shop"))),
                E::DatabaseSetting {
                    column: c.clone(),
                    database: s("[shop]"),
                    setting: s("DB_CHAINING"),
                    remedy: s("ALTER DATABASE [shop] SET DB_CHAINING OFF"),
                },
            ),
            (
                F::Setting(Setting::Trustworthy(s("shop"))),
                E::DatabaseSetting {
                    column: c.clone(),
                    database: s("[shop]"),
                    setting: s("TRUSTWORTHY"),
                    remedy: s("ALTER DATABASE [shop] SET TRUSTWORTHY OFF"),
                },
            ),
            (
                F::Setting(Setting::Guest(s("crm"))),
                E::DatabaseSetting {
                    column: c.clone(),
                    database: s("[crm]"),
                    setting: s("guest access"),
                    remedy: s("USE [crm]; REVOKE CONNECT FROM guest"),
                },
            ),
            (
                F::Database {
                    privilege: s("ALTER"),
                },
                E::DatabasePrivilege {
                    column: c.clone(),
                    role: s(U),
                    privilege: s("ALTER"),
                    remedy: s(
                        "REVOKE ALTER FROM [dbento_ai], and drop [dbento_ai] from any role that grants it",
                    ),
                },
            ),
            (
                F::Column {
                    column: 0,
                    table: obj("dbo", "t_history"),
                },
                E::ColumnPrivilege {
                    column: c.clone(),
                    role: s(U),
                    table: s("[dbo].[t_history]"),
                    remedy: s("DENY SELECT ON OBJECT::[dbo].[t_history] ([email]) TO [dbento_ai]"),
                },
            ),
            (
                F::View {
                    object: obj("dbo", "v"),
                    permission: s("SELECT"),
                },
                E::View {
                    column: c.clone(),
                    role: s(U),
                    view: s("[dbo].[v]"),
                    remedy: s(
                        "REVOKE SELECT ON OBJECT::[dbo].[v] FROM [dbento_ai], or give [dbo].[v] an owner other than the table's",
                    ),
                },
            ),
            (
                F::Routine {
                    object: obj("dbo", "p"),
                    permission: s("EXECUTE"),
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("[dbo].[p]"),
                    remedy: s(
                        "REVOKE EXECUTE ON OBJECT::[dbo].[p] FROM [dbento_ai], or give [dbo].[p] an owner other than the table's",
                    ),
                },
            ),
            (
                F::Trigger {
                    table: obj("dbo", "w"),
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("the triggers on [dbo].[w]"),
                    remedy: s(
                        "REVOKE INSERT, UPDATE, DELETE ON OBJECT::[dbo].[w] FROM [dbento_ai], or give [dbo].[w] an owner other than the table's",
                    ),
                },
            ),
            (
                F::Switching {
                    database: s("shop"),
                    object: obj("xs", "f2"),
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("[shop].[xs].[f2]"),
                    remedy: s(
                        "in database [shop], drop the EXECUTE AS clause or signature of [xs].[f2], or drop the module",
                    ),
                },
            ),
            (
                F::Expression {
                    database: s("shop"),
                    table: obj("dbo", "u"),
                    part: ExprPart::Computed(s("e")),
                    callee: Some(obj("dbo", "f")),
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("[dbo].[f] in computed column [e] of [shop].[dbo].[u]"),
                    remedy: s(
                        "in database [shop], ALTER TABLE [dbo].[u] DROP COLUMN [e], or redefine it without calling a module",
                    ),
                },
            ),
            (
                F::Expression {
                    database: s("shop"),
                    table: obj("dbo", "u"),
                    part: ExprPart::Check(s("ck")),
                    callee: None,
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("an unresolved name in CHECK constraint [ck] of [shop].[dbo].[u]"),
                    remedy: s(
                        "in database [shop], ALTER TABLE [dbo].[u] DROP CONSTRAINT [ck], or redefine it without calling a module",
                    ),
                },
            ),
            (
                F::Expression {
                    database: s("shop"),
                    table: obj("dbo", "u"),
                    part: ExprPart::Default(s("df")),
                    callee: Some(obj("dbo", "f")),
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("[dbo].[f] in DEFAULT constraint [df] of [shop].[dbo].[u]"),
                    remedy: s(
                        "in database [shop], ALTER TABLE [dbo].[u] DROP CONSTRAINT [df], or redefine it without calling a module",
                    ),
                },
            ),
            (
                F::Bound {
                    database: s("shop"),
                    table: obj("dbo", "u"),
                    column: s("v"),
                    object: obj("dbo", "d_old"),
                    rule: false,
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("default [dbo].[d_old] bound to [shop].[dbo].[u].[v]"),
                    remedy: s("in database [shop], EXEC sp_unbindefault N'[dbo].[u].[v]'"),
                },
            ),
            (
                F::Bound {
                    database: s("shop"),
                    table: obj("dbo", "u"),
                    column: s("v"),
                    object: obj("dbo", "r_old"),
                    rule: true,
                },
                E::Routine {
                    column: c.clone(),
                    role: s(U),
                    routine: s("rule [dbo].[r_old] bound to [shop].[dbo].[u].[v]"),
                    remedy: s("in database [shop], EXEC sp_unbindrule N'[dbo].[u].[v]'"),
                },
            ),
            (
                F::Copied {
                    column: 0,
                    copy: Copy::Cdc,
                },
                E::CopiedColumn {
                    column: c.clone(),
                    copy: s("the change data capture table of [dbo].[t]"),
                    remedy: s(
                        "EXEC sys.sp_cdc_disable_table @source_schema = N'dbo', @source_name = N't', @capture_instance = N'all'",
                    ),
                },
            ),
            (
                F::Copied {
                    column: 0,
                    copy: Copy::FullText,
                },
                E::CopiedColumn {
                    column: c.clone(),
                    copy: s("the full-text index on [dbo].[t]"),
                    remedy: s("ALTER FULLTEXT INDEX ON [dbo].[t] DROP ([email])"),
                },
            ),
            (
                F::Generated {
                    column: 0,
                    name: s("g"),
                },
                E::GeneratedColumn {
                    column: c.clone(),
                    generated: s("dbo.t.g"),
                    remedy: s(
                        "add dbo.t.g to `ai.hidden`, or DENY SELECT ON OBJECT::[dbo].[t] ([g]) TO [dbento_ai]",
                    ),
                },
            ),
        ];
        for (f, want) in cases {
            assert_eq!(one(f.clone()), want, "{f:?}");
        }
    }

    #[test]
    fn the_worst_finding_wins_in_either_order() {
        let ladder = vec![
            F::Failed { message: s("x") },
            F::Missing { column: 1 },
            F::Unseen {
                column: 0,
                table_visible: true,
            },
            F::Superuser { dbo: false },
            F::Server {
                privilege: s("ALTER ANY LOGIN"),
            },
            F::Setting(Setting::Chaining(s("shop"))),
            F::Database {
                privilege: s("ALTER"),
            },
            F::Column {
                column: 0,
                table: obj("dbo", "t"),
            },
            F::View {
                object: obj("dbo", "v"),
                permission: s("SELECT"),
            },
            F::Routine {
                object: obj("dbo", "p"),
                permission: s("EXECUTE"),
            },
            F::Copied {
                column: 0,
                copy: Copy::Cdc,
            },
            F::Generated {
                column: 0,
                name: s("g"),
            },
        ];
        for i in 0..ladder.len() {
            let alone = one(ladder[i].clone());
            let mut rest = ladder[i..].to_vec();
            assert_eq!(
                verdict(rest.clone(), &hidden(), U),
                Some(alone.clone()),
                "{i}"
            );
            rest.reverse();
            assert_eq!(verdict(rest, &hidden(), U), Some(alone), "{i} reversed");
        }
        let lower = verdict(
            vec![
                F::Missing { column: 1 },
                F::Unseen {
                    column: 0,
                    table_visible: true,
                },
            ],
            &hidden(),
            U,
        );
        assert!(matches!(lower, Some(E::MissingColumn { .. })));
        let first_column = verdict(
            vec![
                F::Column {
                    column: 1,
                    table: obj("dbo", "t"),
                },
                F::Column {
                    column: 0,
                    table: obj("dbo", "t"),
                },
            ],
            &hidden(),
            U,
        );
        assert!(
            matches!(first_column, Some(E::ColumnPrivilege { column, .. }) if column == "dbo.t.email")
        );
    }

    #[test]
    fn names_are_bracket_quoted() {
        let odd = vec![HiddenColumn::new(
            Some(s("app")),
            Some(s("s p")),
            "t]x",
            "c]",
        )];
        let e = verdict(
            vec![F::Column {
                column: 0,
                table: obj("s p", "t]x"),
            }],
            &odd,
            "o]b",
        )
        .unwrap();
        assert_eq!(
            e,
            E::ColumnPrivilege {
                column: odd[0].to_string(),
                role: s("o]b"),
                table: s("[s p].[t]]x]"),
                remedy: s("DENY SELECT ON OBJECT::[s p].[t]]x] ([c]]]) TO [o]]b]")
            }
        );
        let g = verdict(
            vec![F::Generated {
                column: 0,
                name: s("g"),
            }],
            &odd,
            U,
        )
        .unwrap();
        assert!(matches!(g, E::GeneratedColumn { generated, .. } if generated == "app.s p.t]x.g"));
    }
}
