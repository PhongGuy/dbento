//! Pass A: what the main login must rule out before the switch, because the AI cannot see it.
//! A0 proves the main login sees every database in scope, A1 finds context-switching modules,
//! A2 and A3 the settings that carry a chain or a guest across databases, and A4 the modules a
//! table expression calls. Full-text and change data capture copies of a hidden column are
//! flagged here too, read as the main login.

use super::pass_b::{rows, unexpected};
use super::reach::flag;
use super::{Copy, ExprPart, MsCatalog, MsFinding, Obj, Setting, failed, q, verdict};
use crate::ai_access::AiAccessError;
use crate::workspace::{Engine, HiddenColumn};

/// What pass A read in one database in scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeDb {
    pub(crate) name: String,
    pub(crate) current: bool,
    pub(crate) can_view: bool,
    pub(crate) opened: bool,
    pub(crate) deps_readable: bool,
    pub(crate) chaining: bool,
    pub(crate) trustworthy: bool,
    pub(crate) guest: bool,
    pub(crate) switching: Vec<Obj>,
    pub(crate) expressions: Vec<ExprRow>,
    pub(crate) bound: Vec<BoundRow>,
    pub(crate) copies: Vec<CopyRow>,
}

/// What one `sys.sql_expression_dependencies` row of a table expression refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExprTarget {
    Object {
        object: Obj,
        kind: String,
        shipped: bool,
    },
    AssemblyType(Obj),
    Other,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExprRow {
    pub(crate) table: Obj,
    pub(crate) part: ExprPart,
    pub(crate) target: ExprTarget,
}

/// A column with an old-style rule (`rule`) or stand-alone default bound to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundRow {
    pub(crate) table: Obj,
    pub(crate) column: String,
    pub(crate) object: Obj,
    pub(crate) rule: bool,
}

/// A copy the server keeps: a table tracked by change data capture (every column), or one
/// column in a full-text index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CopyRow {
    Cdc(Obj),
    FullText { table: Obj, column: String },
}

/// `unopened`: online databases the main login cannot open (`HAS_DBACCESS = 0`), by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PassAFacts {
    pub(crate) login: String,
    pub(crate) view_any_database: bool,
    pub(crate) server_chaining: bool,
    pub(crate) unopened: Vec<String>,
    pub(crate) databases: Vec<ScopeDb>,
}

/// The databases every session may reach whatever guest says.
const SYSTEM: &[&str] = &["master", "msdb", "tempdb"];

/// The system databases A2's chaining check and A3 leave alone.
const SYSTEM_WITH_MODEL: &[&str] = &["master", "msdb", "tempdb", "model"];

/// Pass A runs for every session of a connection that hides anything, even when no entry
/// applies to the session's own database: a guest-reachable database may hold the column.
pub(crate) fn needs_pass_a(hidden: &[HiddenColumn]) -> bool {
    !hidden.is_empty()
}

/// The current database, master, msdb and tempdb, and every database guest can connect to.
pub(crate) fn in_scope(name: &str, current: bool, guest: bool) -> bool {
    current || guest || SYSTEM.contains(&name)
}

/// A1's statement for one database: its non-Microsoft modules with EXECUTE AS, a signature or a
/// CLR body, database DDL triggers included.
pub(crate) fn switching_sql(database: &str) -> String {
    let d = q(database);
    let switches = |id: &str| {
        format!(
            "(EXISTS (SELECT 1 FROM {d}.sys.sql_modules m WHERE m.object_id = {id} \
               AND m.execute_as_principal_id IS NOT NULL) \
             OR EXISTS (SELECT 1 FROM {d}.sys.assembly_modules a WHERE a.object_id = {id}) \
             OR EXISTS (SELECT 1 FROM {d}.sys.crypt_properties c WHERE c.class = 1 \
               AND c.major_id = {id}))"
        )
    };
    format!(
        "SELECT s.name, o.name FROM {d}.sys.objects o JOIN {d}.sys.schemas s \
         ON s.schema_id = o.schema_id WHERE o.is_ms_shipped = 0 AND {} \
         UNION SELECT N'dbo', t.name FROM {d}.sys.triggers t \
         WHERE t.parent_class = 0 AND t.is_ms_shipped = 0 AND {} ORDER BY 1, 2",
        switches("o.object_id"),
        switches("t.object_id")
    )
}

/// A4's statement for one database: the dependency rows of each non-shipped table's computed
/// columns (`CC`) and CHECK (`C`) and DEFAULT (`D`) constraints, with what each row refers to
/// and a flag for a reference that does not resolve to one object here.
pub(crate) fn expressions_sql(database: &str) -> String {
    let d = q(database);
    format!(
        "SELECT ts.name, t.name, p.kind, p.name, CAST(x.referenced_class AS nvarchar(4)), \
           rs.name, ro.name, RTRIM(ro.type), CAST(ro.is_ms_shipped AS nvarchar(2)), \
           ys.name, y.name, CAST(y.is_assembly_type AS nvarchar(2)), \
           CAST(CASE WHEN x.referenced_id IS NULL OR x.is_ambiguous = 1 \
             OR x.is_caller_dependent = 1 OR x.referenced_database_name IS NOT NULL \
             OR x.referenced_server_name IS NOT NULL THEN 1 ELSE 0 END AS nvarchar(2)) \
         FROM {d}.sys.sql_expression_dependencies x \
         CROSS APPLY (SELECT N'CC' AS kind, cc.object_id AS table_id, cc.name \
             FROM {d}.sys.computed_columns cc \
             WHERE cc.object_id = x.referencing_id AND cc.column_id = x.referencing_minor_id \
           UNION ALL SELECT RTRIM(k.type), k.parent_object_id, k.name FROM {d}.sys.objects k \
             WHERE k.object_id = x.referencing_id AND k.type IN ('C', 'D') \
               AND k.parent_object_id <> 0) p \
         JOIN {d}.sys.objects t ON t.object_id = p.table_id AND t.is_ms_shipped = 0 \
         JOIN {d}.sys.schemas ts ON ts.schema_id = t.schema_id \
         LEFT JOIN {d}.sys.objects ro ON x.referenced_class = 1 AND ro.object_id = x.referenced_id \
         LEFT JOIN {d}.sys.schemas rs ON rs.schema_id = ro.schema_id \
         LEFT JOIN {d}.sys.types y ON x.referenced_class = 6 AND y.user_type_id = x.referenced_id \
         LEFT JOIN {d}.sys.schemas ys ON ys.schema_id = y.schema_id \
         WHERE x.referencing_class = 1"
    )
}

/// A4's statement for the old-style rules and stand-alone defaults bound to a column of a
/// non-shipped table, which keep no dependency rows.
pub(crate) fn bound_sql(database: &str) -> String {
    let d = q(database);
    format!(
        "SELECT ts.name, t.name, c.name, os.name, o.name, \
           CAST(CASE WHEN o.object_id = c.rule_object_id THEN 1 ELSE 0 END AS nvarchar(2)) \
         FROM {d}.sys.columns c \
         JOIN {d}.sys.objects t ON t.object_id = c.object_id AND t.is_ms_shipped = 0 \
         JOIN {d}.sys.schemas ts ON ts.schema_id = t.schema_id \
         JOIN {d}.sys.objects o ON (o.object_id = c.rule_object_id \
           OR o.object_id = c.default_object_id) AND o.parent_object_id = 0 \
         JOIN {d}.sys.schemas os ON os.schema_id = o.schema_id"
    )
}

/// The copies the server keeps in one database: CDC-tracked tables (no column) and full-text
/// indexed columns.
fn copies_sql(database: &str) -> String {
    let d = q(database);
    format!(
        "SELECT s.name, t.name, CAST(NULL AS sysname) FROM {d}.sys.tables t \
           JOIN {d}.sys.schemas s ON s.schema_id = t.schema_id WHERE t.is_tracked_by_cdc = 1 \
         UNION ALL SELECT s.name, t.name, c.name FROM {d}.sys.fulltext_index_columns f \
           JOIN {d}.sys.tables t ON t.object_id = f.object_id \
           JOIN {d}.sys.schemas s ON s.schema_id = t.schema_id \
           JOIN {d}.sys.columns c ON c.object_id = f.object_id AND c.column_id = f.column_id"
    )
}

/// A4 for one row: Some(`Expression`) unless it names a user table (`U`), a sequence (`SO`), a
/// shipped object or another class.
pub(crate) fn expression_finding(database: &str, row: &ExprRow) -> Option<MsFinding> {
    let callee = match &row.target {
        ExprTarget::Object {
            object,
            kind,
            shipped,
        } => {
            if *shipped || matches!(kind.as_str(), "U" | "SO") {
                return None;
            }
            Some(object.clone())
        }
        ExprTarget::AssemblyType(t) => Some(t.clone()),
        ExprTarget::Unresolved => None,
        ExprTarget::Other => return None,
    };
    Some(MsFinding::Expression {
        database: database.to_owned(),
        table: row.table.clone(),
        part: row.part.clone(),
        callee,
    })
}

/// A0's refusal for the first thing the main login cannot see, if any. Nothing else pass A
/// reads means anything past it.
fn blind_spot(f: &PassAFacts) -> Option<String> {
    let who = q(&f.login);
    if !f.view_any_database {
        return Some(format!(
            "the main login {who} lacks VIEW ANY DATABASE, so the check cannot list the \
             databases the AI could reach; GRANT VIEW ANY DATABASE TO {who} and revoke any \
             DENY of it, or GRANT VIEW ANY DEFINITION TO {who}"
        ));
    }
    if let Some(d) = f.unopened.first() {
        let d = q(d);
        return Some(format!(
            "the main login {who} cannot open database {d}, so the check cannot tell whether \
             guest reaches it; in {d}, CREATE USER {who} FOR LOGIN {who}, or make {who} a \
             sysadmin, or retry if {d} was only briefly unavailable"
        ));
    }
    for db in &f.databases {
        let d = q(&db.name);
        let grant = format!(
            "GRANT VIEW ANY DEFINITION TO {who}, or GRANT VIEW DEFINITION in {d} and in each \
             other database in scope (master, msdb, tempdb, the connection's database and any \
             database guest can connect to)"
        );
        if !db.opened {
            return Some(format!(
                "the main login {who} could not read database {d}; {grant}, or retry if {d} \
                 was only briefly unavailable"
            ));
        }
        if !db.can_view {
            return Some(format!(
                "the main login {who} cannot see every definition in database {d}; {grant}"
            ));
        }
        if !db.deps_readable {
            return Some(format!(
                "the main login {who} cannot read sys.sql_expression_dependencies in database \
                 {d}; in {d}, GRANT SELECT ON sys.sql_expression_dependencies TO the main \
                 login's user (CREATE USER {who} FOR LOGIN {who} first if it has none)"
            ));
        }
    }
    None
}

/// A0 to A4 over what the main login read.
pub(crate) fn findings(f: &PassAFacts) -> Vec<MsFinding> {
    if let Some(message) = blind_spot(f) {
        return vec![MsFinding::Failed { message }];
    }
    let mut out = Vec::new();
    if f.server_chaining {
        out.push(MsFinding::Setting(Setting::ServerChaining));
    }
    for db in &f.databases {
        let system = SYSTEM_WITH_MODEL.contains(&db.name.as_str());
        out.extend(db.switching.iter().map(|o| MsFinding::Switching {
            database: db.name.clone(),
            object: o.clone(),
        }));
        if db.chaining && !system {
            out.push(MsFinding::Setting(Setting::Chaining(db.name.clone())));
        }
        if db.trustworthy && db.name != "msdb" {
            out.push(MsFinding::Setting(Setting::Trustworthy(db.name.clone())));
        }
        if db.guest && !db.current && !system {
            out.push(MsFinding::Setting(Setting::Guest(db.name.clone())));
        }
        out.extend(
            db.expressions
                .iter()
                .filter_map(|r| expression_finding(&db.name, r)),
        );
        out.extend(db.bound.iter().map(|b| MsFinding::Bound {
            database: db.name.clone(),
            table: b.table.clone(),
            column: b.column.clone(),
            object: b.object.clone(),
            rule: b.rule,
        }));
    }
    out
}

/// Each `ai.hidden` entry that a scanned database keeps a full-text or CDC copy of, matched as
/// SQL Server names match: ignoring ASCII case.
pub(crate) fn copied_findings(f: &PassAFacts, hidden: &[HiddenColumn]) -> Vec<MsFinding> {
    let mut out: Vec<MsFinding> = Vec::new();
    for db in &f.databases {
        for c in &db.copies {
            let (table, column, copy) = match c {
                CopyRow::Cdc(t) => (t, None, Copy::Cdc),
                CopyRow::FullText { table, column } => (table, Some(column), Copy::FullText),
            };
            for (index, h) in hidden.iter().enumerate() {
                let hit = h.applies_on(Engine::Mssql, &db.name)
                    && h.schema()
                        .is_some_and(|s| s.eq_ignore_ascii_case(&table.schema))
                    && h.table().eq_ignore_ascii_case(&table.name)
                    && column.is_none_or(|c| h.column().eq_ignore_ascii_case(c));
                let found = MsFinding::Copied {
                    column: index,
                    copy,
                };
                if hit && !out.contains(&found) {
                    out.push(found);
                }
            }
        }
    }
    out
}

/// What the tail of an `expressions_sql` row refers to: class, object schema, name, type and
/// shipped flag, type schema, name and assembly flag, then the unresolved flag. None for a row
/// the check cannot read.
pub(crate) fn expr_target(cells: &[Option<String>]) -> Option<ExprTarget> {
    let [
        Some(class),
        o_schema,
        o_name,
        o_kind,
        o_shipped,
        t_schema,
        t_name,
        t_assembly,
        Some(unresolved),
    ] = cells
    else {
        return None;
    };
    let bit = |c: Option<&String>| flag(c, "").ok();
    if bit(Some(unresolved))? {
        return Some(ExprTarget::Unresolved);
    }
    // A referenced object or type the catalog no longer lists is as unknown as a bad name.
    Some(match class.as_str() {
        "1" => match (o_schema, o_name, o_kind) {
            (Some(s), Some(n), Some(k)) => ExprTarget::Object {
                object: Obj {
                    schema: s.clone(),
                    name: n.clone(),
                },
                kind: k.clone(),
                shipped: bit(o_shipped.as_ref())?,
            },
            _ => ExprTarget::Unresolved,
        },
        "6" => match (t_schema, t_name) {
            (Some(s), Some(n)) if bit(t_assembly.as_ref())? => ExprTarget::AssemblyType(Obj {
                schema: s.clone(),
                name: n.clone(),
            }),
            (Some(_), Some(_)) => ExprTarget::Other,
            _ => ExprTarget::Unresolved,
        },
        _ => ExprTarget::Other,
    })
}

/// The one-row, one-cell answer of `sql`, as a 0/1 flag.
async fn one_flag(
    cat: &mut impl MsCatalog,
    sql: &str,
    params: &[&str],
    what: &str,
) -> Result<bool, AiAccessError> {
    let found = rows(cat, sql, params).await?;
    let [row] = &found[..] else {
        return Err(unexpected(what));
    };
    let [cell] = &row[..] else {
        return Err(unexpected(what));
    };
    flag(cell.as_ref(), what)
}

fn obj(schema: Option<&String>, name: Option<&String>) -> Option<Obj> {
    Some(Obj {
        schema: schema?.clone(),
        name: name?.clone(),
    })
}

/// A1, A4 and the copies for one database in scope, plus whether the main login can read it.
async fn fetch_scope(cat: &mut impl MsCatalog, db: &mut ScopeDb) -> Result<(), AiAccessError> {
    const WHAT: &str = "pass A";
    let name = db.name.as_str();
    db.can_view = one_flag(
        cat,
        "SELECT CAST(ISNULL(HAS_PERMS_BY_NAME(@P1, N'DATABASE', N'VIEW DEFINITION'), 0) \
         AS nvarchar(2))",
        &[name],
        "database permission",
    )
    .await?;
    let deps = format!(
        "EXEC {}.sys.sp_executesql N'SELECT CAST(ISNULL(HAS_PERMS_BY_NAME(\
         N''sys.sql_expression_dependencies'', N''OBJECT'', N''SELECT''), 0) AS nvarchar(2))'",
        q(name)
    );
    db.deps_readable = one_flag(cat, &deps, &[], "dependency permission").await?;
    // A0 refuses this database anyway; reading on would fail and hide the grant it needs.
    if !db.can_view || !db.deps_readable {
        return Ok(());
    }
    for row in rows(cat, &switching_sql(name), &[]).await? {
        let [s, n] = &row[..] else {
            return Err(unexpected(WHAT));
        };
        db.switching
            .push(obj(s.as_ref(), n.as_ref()).ok_or_else(|| unexpected(WHAT))?);
    }
    for row in rows(cat, &expressions_sql(name), &[]).await? {
        let [s, n, kind, part, rest @ ..] = &row[..] else {
            return Err(unexpected(WHAT));
        };
        let (Some(table), Some(kind), Some(part)) = (obj(s.as_ref(), n.as_ref()), kind, part)
        else {
            return Err(unexpected(WHAT));
        };
        let part = match kind.as_str() {
            "CC" => ExprPart::Computed(part.clone()),
            "C" => ExprPart::Check(part.clone()),
            "D" => ExprPart::Default(part.clone()),
            _ => return Err(unexpected(WHAT)),
        };
        let target = expr_target(rest).ok_or_else(|| unexpected(WHAT))?;
        db.expressions.push(ExprRow {
            table,
            part,
            target,
        });
    }
    for row in rows(cat, &bound_sql(name), &[]).await? {
        let [s, n, Some(column), os, on, rule] = &row[..] else {
            return Err(unexpected(WHAT));
        };
        let (Some(table), Some(object)) =
            (obj(s.as_ref(), n.as_ref()), obj(os.as_ref(), on.as_ref()))
        else {
            return Err(unexpected(WHAT));
        };
        db.bound.push(BoundRow {
            table,
            column: column.clone(),
            object,
            rule: flag(rule.as_ref(), WHAT)?,
        });
    }
    for row in rows(cat, &copies_sql(name), &[]).await? {
        let [s, n, column] = &row[..] else {
            return Err(unexpected(WHAT));
        };
        let table = obj(s.as_ref(), n.as_ref()).ok_or_else(|| unexpected(WHAT))?;
        db.copies.push(match column {
            None => CopyRow::Cdc(table),
            Some(c) => CopyRow::FullText {
                table,
                column: c.clone(),
            },
        });
    }
    Ok(())
}

/// A database's state, access mode and the main login's access to it, re-read when the list
/// showed it unopenable or reading it failed.
const STATE_SQL: &str = "SELECT CAST(state AS nvarchar(3)), user_access_desc, \
     CAST(HAS_DBACCESS(name) AS nvarchar(2)) FROM sys.databases WHERE name = @P1";

/// What a re-read of one database says about reading it now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recheck {
    /// Dropped, or no longer ONLINE: nobody, the AI included, can use it now.
    Gone,
    /// ONLINE and the main login may open it.
    Readable,
    /// ONLINE in SINGLE_USER mode, which pass A never opens.
    SingleUser,
    /// Anything else, including an answer the check cannot read: kept for A0 to refuse.
    Refused,
}

/// STATE_SQL's answer as a Recheck. RESTRICTED_USER is judged like MULTI_USER, by access alone.
fn recheck(rows: &[Vec<Option<String>>]) -> Recheck {
    let [row] = rows else {
        return if rows.is_empty() {
            Recheck::Gone
        } else {
            Recheck::Refused
        };
    };
    let [Some(state), access_mode, access] = &row[..] else {
        return Recheck::Refused;
    };
    match (
        state.parse::<u8>(),
        access_mode.as_deref(),
        access.as_deref(),
    ) {
        (Ok(0), Some(SINGLE_USER), _) => Recheck::SingleUser,
        (Ok(0), _, Some("1")) => Recheck::Readable,
        (Ok(0), _, _) | (Err(_), _, _) => Recheck::Refused,
        (Ok(_), _, _) => Recheck::Gone,
    }
}

/// Re-reads `name` once; a failed re-read is Refused.
async fn settle(cat: &mut impl MsCatalog, name: &str) -> Recheck {
    match cat.rows(STATE_SQL, &[name]).await {
        Ok(rows) => recheck(&rows),
        Err(_) => Recheck::Refused,
    }
}

const SINGLE_USER: &str = "SINGLE_USER";

/// The refusal for a SINGLE_USER database: opening it as the main login could take its only
/// connection. It never carries a failed read's error text.
fn single_user(name: &str) -> AiAccessError {
    failed(&format!(
        "database {} is in {SINGLE_USER} mode, and the check does not open it because that \
         could take its only connection; retry once it is back in MULTI_USER mode",
        q(name)
    ))
}

/// Whether guest reaches `db`, then, when it is in scope, A1, A4 and the copies in it. Ok(false)
/// when it is out of scope.
async fn read_db(cat: &mut impl MsCatalog, db: &mut ScopeDb) -> Result<bool, AiAccessError> {
    let guest = format!(
        "SELECT CAST(CASE WHEN COUNT(*) > 0 THEN 1 ELSE 0 END AS nvarchar(2)) \
         FROM {d}.sys.database_permissions p JOIN {d}.sys.database_principals u \
         ON u.principal_id = p.grantee_principal_id WHERE u.name = N'guest' \
         AND p.permission_name = N'CONNECT' AND p.state IN ('G', 'W')",
        d = q(&db.name)
    );
    db.guest = one_flag(cat, &guest, &[], "guest access").await?;
    if !in_scope(&db.name, db.current, db.guest) {
        return Ok(false);
    }
    fetch_scope(cat, db).await?;
    Ok(true)
}

/// Reads, as the main login, the server's settings and every online database, then A0, A1, A4
/// and the copies in each database in scope. A SINGLE_USER database refuses the check unopened.
/// One that cannot be opened or read is re-read once: skipped once dropped or not ONLINE, read
/// again once readable, and otherwise kept for A0 to refuse.
pub(crate) async fn fetch(cat: &mut impl MsCatalog) -> Result<PassAFacts, AiAccessError> {
    const SERVER: &str = "server settings";
    const DATABASES: &str = "database list";
    let server = rows(
        cat,
        "SELECT SUSER_SNAME(), DB_NAME(), \
         CAST(HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DATABASE') AS nvarchar(2)), \
         (SELECT CAST(value_in_use AS nvarchar(2)) FROM sys.configurations \
           WHERE name = N'cross db ownership chaining')",
        &[],
    )
    .await?;
    let [row] = &server[..] else {
        return Err(unexpected(SERVER));
    };
    let [Some(login), Some(current), view_any, chaining] = &row[..] else {
        return Err(unexpected(SERVER));
    };
    let mut facts = PassAFacts {
        login: login.clone(),
        view_any_database: flag(view_any.as_ref(), SERVER)?,
        server_chaining: flag(chaining.as_ref(), SERVER)?,
        unopened: Vec::new(),
        databases: Vec::new(),
    };
    // Only ONLINE databases: nobody, the AI included, can use the others now.
    let list = rows(
        cat,
        "SELECT name, CAST(is_db_chaining_on AS nvarchar(2)), \
         CAST(is_trustworthy_on AS nvarchar(2)), CAST(HAS_DBACCESS(name) AS nvarchar(2)), \
         user_access_desc FROM sys.databases WHERE state = 0 ORDER BY name",
        &[],
    )
    .await?;
    for row in list {
        let [Some(name), chaining, trustworthy, access, access_mode] = &row[..] else {
            return Err(unexpected(DATABASES));
        };
        if access_mode.as_deref() == Some(SINGLE_USER) {
            return Err(single_user(name));
        }
        if access.as_deref() != Some("1") {
            match settle(cat, name).await {
                Recheck::Gone => continue,
                Recheck::SingleUser => return Err(single_user(name)),
                Recheck::Refused => {
                    facts.unopened.push(name.clone());
                    continue;
                }
                Recheck::Readable => {}
            }
        }
        // A failed read is tried once more after the re-read calls the database readable; a
        // second failure keeps it, unread, for A0 to refuse.
        let mut retried = false;
        loop {
            let mut db = ScopeDb {
                name: name.clone(),
                current: name == current,
                can_view: false,
                opened: true,
                deps_readable: false,
                chaining: flag(chaining.as_ref(), DATABASES)?,
                trustworthy: flag(trustworthy.as_ref(), DATABASES)?,
                guest: false,
                switching: Vec::new(),
                expressions: Vec::new(),
                bound: Vec::new(),
                copies: Vec::new(),
            };
            match read_db(cat, &mut db).await {
                Ok(true) => facts.databases.push(db),
                Ok(false) => {}
                Err(_) => match settle(cat, name).await {
                    Recheck::Gone => {}
                    Recheck::SingleUser => return Err(single_user(name)),
                    Recheck::Readable if !retried => {
                        retried = true;
                        continue;
                    }
                    Recheck::Readable | Recheck::Refused => {
                        db.opened = false;
                        facts.databases.push(db);
                    }
                },
            }
            break;
        }
    }
    Ok(facts)
}

/// Pass A: fetch, findings, verdict against `hidden` and `ai_user`.
pub(crate) async fn run(
    cat: &mut impl MsCatalog,
    hidden: &[HiddenColumn],
    ai_user: &str,
) -> Result<(), AiAccessError> {
    if !needs_pass_a(hidden) {
        return Ok(());
    }
    let facts = fetch(cat).await?;
    // An A0 refusal outranks any copy in the verdict, so the copies need no guard.
    let mut found = findings(&facts);
    found.extend(copied_findings(&facts, hidden));
    match verdict(found, hidden, ai_user) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoundRow, CopyRow, ExprRow, ExprTarget, PassAFacts, ScopeDb, bound_sql, copied_findings,
        expr_target, expression_finding, expressions_sql, findings, in_scope, needs_pass_a,
        switching_sql,
    };
    use super::{Recheck, STATE_SQL, fetch, recheck};
    use crate::ai_access::AiAccessError;
    use crate::ai_access::mssql::{Copy, ExprPart, MsCatalog, MsFinding as F, Obj, Setting};
    use crate::workspace::{Engine, HiddenColumn};

    fn db(name: &str, current: bool) -> ScopeDb {
        ScopeDb {
            name: name.into(),
            current,
            can_view: true,
            opened: true,
            deps_readable: true,
            chaining: false,
            trustworthy: name == "msdb",
            guest: false,
            switching: vec![],
            expressions: vec![],
            bound: vec![],
            copies: vec![],
        }
    }
    fn o(n: &str) -> Obj {
        Obj {
            schema: "dbo".into(),
            name: n.into(),
        }
    }
    fn row(target: ExprTarget) -> ExprRow {
        ExprRow {
            table: o("u"),
            part: ExprPart::Computed("e".into()),
            target,
        }
    }
    fn clean() -> PassAFacts {
        PassAFacts {
            login: "app".into(),
            view_any_database: true,
            server_chaining: false,
            unopened: vec![],
            databases: vec![
                db("shop", true),
                db("master", false),
                db("msdb", false),
                db("tempdb", false),
            ],
        }
    }
    fn failed_with(f: &PassAFacts, words: &[&str]) {
        match &findings(f)[..] {
            [F::Failed { message }] => {
                for w in words {
                    assert!(message.contains(w), "{w}: {message}")
                }
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_clean_server_passes() {
        assert_eq!(findings(&clean()), vec![]);
    }

    #[test]
    fn what_the_main_login_cannot_see_fails_the_check() {
        let mut f = clean();
        f.view_any_database = false;
        failed_with(
            &f,
            &["VIEW ANY DATABASE", "GRANT VIEW ANY DEFINITION TO [app]"],
        );
        let mut f = clean();
        f.databases[1].can_view = false;
        failed_with(&f, &["master", "GRANT VIEW ANY DEFINITION TO [app]"]);
        let mut f = clean();
        f.databases[3].opened = false;
        failed_with(&f, &["tempdb", "retry"]);
        let mut f = clean();
        f.databases[2].deps_readable = false;
        f.databases[2].switching = vec![o("p")];
        failed_with(
            &f,
            &["[msdb]", "GRANT SELECT ON sys.sql_expression_dependencies"],
        );
    }

    #[test]
    fn an_online_database_the_main_login_cannot_open_fails_closed() {
        let mut f = clean();
        f.unopened = vec!["crm".into(), "zeta".into()];
        f.databases[1].can_view = false;
        failed_with(
            &f,
            &[
                "cannot open database [crm]",
                "CREATE USER [app] FOR LOGIN [app]",
                "retry",
            ],
        );
    }

    #[test]
    fn a_module_or_an_unresolved_name_in_a_table_expression_is_a_routine() {
        let module = |kind: &str, shipped| ExprTarget::Object {
            object: o("f"),
            kind: kind.into(),
            shipped,
        };
        let expr = |callee| {
            Some(F::Expression {
                database: "shop".into(),
                table: o("u"),
                part: ExprPart::Computed("e".into()),
                callee,
            })
        };
        for kind in [
            "FN", "IF", "TF", "FS", "FT", "AF", "P", "PC", "X", "V", "SN",
        ] {
            assert_eq!(
                expression_finding("shop", &row(module(kind, false))),
                expr(Some(o("f"))),
                "{kind}"
            );
        }
        assert_eq!(
            expression_finding("shop", &row(ExprTarget::AssemblyType(o("geo")))),
            expr(Some(o("geo")))
        );
        assert_eq!(
            expression_finding("shop", &row(ExprTarget::Unresolved)),
            expr(None)
        );
        for target in [
            module("U", false),
            module("SO", false),
            module("FN", true),
            ExprTarget::Other,
        ] {
            assert_eq!(
                expression_finding("shop", &row(target.clone())),
                None,
                "{target:?}"
            );
        }
    }

    #[test]
    fn a4_hits_anywhere_in_scope_are_findings() {
        let mut f = clean();
        f.databases[3].expressions = vec![row(ExprTarget::Unresolved), row(ExprTarget::Other)];
        f.databases[0].bound = vec![BoundRow {
            table: o("u"),
            column: "v".into(),
            object: o("d_old"),
            rule: false,
        }];
        let got = findings(&f);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            got.contains(&F::Expression {
                database: "tempdb".into(),
                table: o("u"),
                part: ExprPart::Computed("e".into()),
                callee: None
            }),
            "{got:?}"
        );
        assert!(
            got.contains(&F::Bound {
                database: "shop".into(),
                table: o("u"),
                column: "v".into(),
                object: o("d_old"),
                rule: false
            }),
            "{got:?}"
        );
    }

    #[test]
    fn the_a4_statements_read_their_database_and_skip_shipped_tables() {
        let e = expressions_sql("d]x");
        for part in [
            "[d]]x].sys.sql_expression_dependencies",
            "[d]]x].sys.computed_columns",
            "is_ms_shipped = 0",
            "is_caller_dependent",
            "is_ambiguous",
            "referenced_database_name",
            "is_assembly_type",
        ] {
            assert!(e.contains(part), "{part}: {e}");
        }
        let b = bound_sql("d]x");
        for part in [
            "[d]]x].sys.columns",
            "rule_object_id",
            "default_object_id",
            "parent_object_id = 0",
            "is_ms_shipped = 0",
        ] {
            assert!(b.contains(part), "{part}: {b}");
        }
    }

    #[test]
    fn a_switching_module_anywhere_in_scope_fails() {
        let mut f = clean();
        f.databases[3].switching = vec![Obj {
            schema: "dbo".into(),
            name: "p".into(),
        }];
        assert_eq!(
            findings(&f),
            vec![F::Switching {
                database: "tempdb".into(),
                object: Obj {
                    schema: "dbo".into(),
                    name: "p".into()
                }
            }]
        );
    }

    #[test]
    fn settings_fail_except_msdb_trustworthy() {
        let mut f = clean();
        f.server_chaining = true;
        f.databases[0].chaining = true;
        f.databases[0].trustworthy = true;
        f.databases[1].chaining = true;
        f.databases[3].chaining = true;
        let got = findings(&f);
        for want in [
            Setting::ServerChaining,
            Setting::Chaining("shop".into()),
            Setting::Trustworthy("shop".into()),
        ] {
            assert!(
                got.contains(&F::Setting(want.clone())),
                "{want:?} in {got:?}"
            );
        }
        assert_eq!(got.len(), 3, "{got:?}");
    }

    #[test]
    fn another_guest_database_fails_but_the_current_and_system_ones_do_not() {
        let mut f = clean();
        for d in &mut f.databases {
            d.guest = true;
        }
        let mut crm = db("crm", false);
        crm.guest = true;
        f.databases.push(crm);
        assert_eq!(findings(&f), vec![F::Setting(Setting::Guest("crm".into()))]);
    }

    #[test]
    fn the_scope_is_the_current_and_system_databases_and_every_guest_one() {
        assert!(in_scope("shop", true, false), "current");
        for d in ["master", "msdb", "tempdb"] {
            assert!(in_scope(d, false, false), "{d}");
        }
        assert!(!in_scope("model", false, false), "model");
        assert!(in_scope("crm", false, true), "guest");
        assert!(!in_scope("crm", false, false), "no guest");
    }

    #[test]
    fn the_switching_statement_reads_every_kind_of_switch_in_its_database() {
        let sql = switching_sql("d]x");
        for part in [
            "[d]]x].sys.sql_modules",
            "execute_as_principal_id IS NOT NULL",
            "[d]]x].sys.assembly_modules",
            "[d]]x].sys.crypt_properties",
            "is_ms_shipped = 0",
            "[d]]x].sys.triggers",
            "parent_class = 0",
        ] {
            assert!(sql.contains(part), "{part}: {sql}");
        }
    }

    fn hidden(entries: &[&str]) -> Vec<HiddenColumn> {
        entries
            .iter()
            .map(|h| HiddenColumn::parse(h, Engine::Mssql).unwrap())
            .collect()
    }

    #[test]
    fn pass_a_runs_for_any_hidden_entry_even_one_for_another_database() {
        assert!(!needs_pass_a(&[]), "nothing hidden");
        assert!(
            needs_pass_a(&hidden(&["crm.dbo.t.ssn"])),
            "another database"
        );
        assert!(needs_pass_a(&hidden(&["dbo.t.ssn"])), "any database");
    }

    #[test]
    fn a_full_text_index_or_cdc_on_a_hidden_column_is_a_copy() {
        let mut f = clean();
        let t = |s: &str, n: &str| Obj {
            schema: s.into(),
            name: n.into(),
        };
        f.databases[0].copies = vec![
            CopyRow::FullText {
                table: t("DBO", "T"),
                column: "EMAIL".into(),
            },
            CopyRow::FullText {
                table: t("dbo", "t"),
                column: "name".into(),
            },
            CopyRow::Cdc(t("dbo", "other")),
        ];
        f.databases[3].copies = vec![CopyRow::Cdc(t("dbo", "t"))];
        let list = hidden(&["dbo.t.email", "crm.dbo.other.x", "shop.dbo.other.y"]);
        assert_eq!(
            copied_findings(&f, &list),
            vec![
                F::Copied {
                    column: 0,
                    copy: Copy::FullText
                },
                F::Copied {
                    column: 2,
                    copy: Copy::Cdc
                },
                F::Copied {
                    column: 0,
                    copy: Copy::Cdc
                },
            ]
        );
        assert_eq!(copied_findings(&clean(), &list), vec![]);
    }

    #[test]
    fn an_expression_row_that_does_not_resolve_fails_closed() {
        let s = |v: &str| Some(v.to_owned());
        let cells = |class: &str, flag: &str, obj: [Option<String>; 4], ty: [Option<String>; 3]| {
            let [os, on, ok, oshipped] = obj;
            let [ts, tn, ta] = ty;
            vec![s(class), os, on, ok, oshipped, ts, tn, ta, s(flag)]
        };
        let none4 = [None, None, None, None];
        let none3 = [None, None, None];
        let f = [s("dbo"), s("f"), s("FN"), s("0")];
        assert_eq!(
            expr_target(&cells("1", "0", f.clone(), none3.clone())),
            Some(ExprTarget::Object {
                object: o("f"),
                kind: "FN".into(),
                shipped: false
            })
        );
        assert_eq!(
            expr_target(&cells("1", "1", f, none3.clone())),
            Some(ExprTarget::Unresolved),
            "flagged"
        );
        assert_eq!(
            expr_target(&cells("1", "0", none4.clone(), none3.clone())),
            Some(ExprTarget::Unresolved),
            "missing object"
        );
        assert_eq!(
            expr_target(&cells(
                "6",
                "0",
                none4.clone(),
                [s("dbo"), s("geo"), s("1")]
            )),
            Some(ExprTarget::AssemblyType(o("geo")))
        );
        assert_eq!(
            expr_target(&cells(
                "6",
                "0",
                none4.clone(),
                [s("dbo"), s("money2"), s("0")]
            )),
            Some(ExprTarget::Other)
        );
        assert_eq!(
            expr_target(&cells("6", "0", none4.clone(), none3.clone())),
            Some(ExprTarget::Unresolved),
            "missing type"
        );
        assert_eq!(
            expr_target(&cells("7", "0", none4.clone(), none3)),
            Some(ExprTarget::Other)
        );
        assert_eq!(expr_target(&[s("1")]), None, "short row");
    }

    /// A server where the main login sees `shop` but holds no SELECT on its dependency view,
    /// so reading that view is refused as it would be by the server.
    struct NoDeps;

    impl MsCatalog for NoDeps {
        async fn rows(
            &mut self,
            sql: &str,
            _params: &[&str],
        ) -> Result<Vec<Vec<Option<String>>>, String> {
            let cells = |v: &[&str]| vec![v.iter().map(|c| Some((*c).to_owned())).collect()];
            if sql.starts_with("SELECT SUSER_SNAME()") {
                Ok(cells(&["app", "shop", "1", "0"]))
            } else if sql.contains("FROM sys.databases") {
                Ok(cells(&["shop", "0", "0", "1", "MULTI_USER"]))
            } else if sql.contains("sql_expression_dependencies'', N''OBJECT''") {
                Ok(cells(&["0"]))
            } else if sql.contains("sys.sql_expression_dependencies") {
                Err("The SELECT permission was denied (229)".to_owned())
            } else if sql.contains("VIEW DEFINITION") || sql.contains("COUNT(*)") {
                Ok(cells(&[if sql.contains("COUNT(*)") { "0" } else { "1" }]))
            } else {
                Ok(vec![])
            }
        }
    }

    #[tokio::test]
    async fn a_login_without_the_dependency_view_is_told_to_grant_it() {
        let facts = fetch(&mut NoDeps).await.unwrap();
        failed_with(
            &facts,
            &["[shop]", "GRANT SELECT ON sys.sql_expression_dependencies"],
        );
    }

    /// One row of STATE_SQL: state, user_access_desc, HAS_DBACCESS.
    type State = (&'static str, &'static str, &'static str);
    const ONLINE: State = ("0", "MULTI_USER", "1");
    const SOLO: State = ("0", "SINGLE_USER", "0");

    fn cells(v: &[&str]) -> Vec<Vec<Option<String>>> {
        vec![v.iter().map(|c| Some((*c).to_owned())).collect()]
    }

    /// A server where reading one database fails (any statement containing `fail`), and the
    /// re-read of its state answers `state`: no row when dropped, Err when that fails too.
    struct Vanishing {
        fail: &'static str,
        state: Result<Option<State>, ()>,
    }

    impl MsCatalog for Vanishing {
        async fn rows(
            &mut self,
            sql: &str,
            params: &[&str],
        ) -> Result<Vec<Vec<Option<String>>>, String> {
            if sql == STATE_SQL {
                assert_eq!(params, ["gone"], "the re-read names the failed database");
                return match self.state {
                    Ok(Some((st, ua, acc))) => Ok(cells(&[st, ua, acc])),
                    Ok(None) => Ok(vec![]),
                    Err(()) => Err("the re-read failed".to_owned()),
                };
            }
            if sql.contains(self.fail) {
                return Err("Database 'gone' cannot be opened (911)".to_owned());
            }
            if sql.starts_with("SELECT SUSER_SNAME()") {
                Ok(cells(&["app", "shop", "1", "0"]))
            } else if sql.contains("FROM sys.databases") {
                let mut list = cells(&["gone", "0", "0", "1", "MULTI_USER"]);
                list.extend(cells(&["shop", "0", "0", "1", "MULTI_USER"]));
                Ok(list)
            } else if sql.contains("VIEW DEFINITION") || sql.contains("N''SELECT''") {
                Ok(cells(&["1"]))
            } else if sql.contains("COUNT(*)") {
                // guest reaches `gone`, so a failure in its scope read is reached too.
                Ok(cells(&[if sql.contains("[gone]") { "1" } else { "0" }]))
            } else {
                Ok(vec![])
            }
        }
    }

    #[tokio::test]
    async fn a_database_that_errors_is_skipped_only_once_it_is_gone_or_offline() {
        for fail in ["[gone].sys.database_permissions", "[gone].sys.sql_modules"] {
            for (state, kept) in [
                (Ok(None), false),
                (Ok(Some(("6", "MULTI_USER", "0"))), false),
                (Ok(Some(ONLINE)), true),
                (Ok(Some(("x", "MULTI_USER", "1"))), true),
                (Err(()), true),
            ] {
                let facts = fetch(&mut Vanishing { fail, state })
                    .await
                    .unwrap_or_else(|e| panic!("{fail} {state:?}: {e}"));
                let gone: Vec<&ScopeDb> = facts
                    .databases
                    .iter()
                    .filter(|d| d.name == "gone")
                    .collect();
                match (&gone[..], kept) {
                    ([d], true) => assert!(!d.opened, "{fail} {state:?}: refused"),
                    ([], false) => {}
                    _ => panic!("{fail} {state:?}: {} kept", gone.len()),
                }
                assert!(
                    facts.databases.iter().any(|d| d.name == "shop" && d.opened),
                    "{fail} {state:?}: the other database is still read"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_read_that_fails_on_a_now_single_user_database_refuses_without_its_error() {
        let fail = "[gone].sys.sql_modules";
        let got = fetch(&mut Vanishing {
            fail,
            state: Ok(Some(SOLO)),
        })
        .await;
        match got {
            Err(AiAccessError::CheckFailed { message }) => {
                for want in ["[gone]", "SINGLE_USER", "retry"] {
                    assert!(message.contains(want), "{want}: {message}");
                }
                assert!(
                    !message.contains("911"),
                    "the read's error leaked: {message}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    /// A server whose list shows `solo` in `mode` with HAS_DBACCESS `access`; every statement
    /// it is sent is logged.
    struct Solo {
        mode: &'static str,
        access: &'static str,
        sent: Vec<String>,
    }

    impl MsCatalog for Solo {
        async fn rows(
            &mut self,
            sql: &str,
            _params: &[&str],
        ) -> Result<Vec<Vec<Option<String>>>, String> {
            self.sent.push(sql.to_owned());
            if sql == STATE_SQL {
                return Ok(cells(&["0", self.mode, "1"]));
            }
            if sql.starts_with("SELECT SUSER_SNAME()") {
                Ok(cells(&["app", "shop", "1", "0"]))
            } else if sql.contains("FROM sys.databases") {
                let mut list = cells(&["shop", "0", "0", "1", "MULTI_USER"]);
                list.extend(cells(&["solo", "0", "0", self.access, self.mode]));
                Ok(list)
            } else if sql.contains("VIEW DEFINITION") || sql.contains("N''SELECT''") {
                Ok(cells(&["1"]))
            } else if sql.contains("COUNT(*)") {
                Ok(cells(&["0"]))
            } else {
                Ok(vec![])
            }
        }
    }

    #[tokio::test]
    async fn a_single_user_database_is_refused_at_once_without_being_opened() {
        for access in ["0", "1"] {
            let mut cat = Solo {
                mode: "SINGLE_USER",
                access,
                sent: vec![],
            };
            match fetch(&mut cat).await {
                Err(AiAccessError::CheckFailed { message }) => {
                    for want in ["[solo]", "SINGLE_USER", "retry"] {
                        assert!(message.contains(want), "{access} {want}: {message}");
                    }
                }
                other => panic!("{access}: {other:?}"),
            }
            assert!(
                !cat.sent
                    .iter()
                    .any(|s| s.contains("[solo]") || s == STATE_SQL),
                "{access}: opened or re-read solo: {:?}",
                cat.sent
            );
        }
        let mut cat = Solo {
            mode: "MULTI_USER",
            access: "1",
            sent: vec![],
        };
        fetch(&mut cat).await.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            cat.sent.iter().any(|s| s.contains("[solo]")),
            "a MULTI_USER database is read: {:?}",
            cat.sent
        );
    }

    #[tokio::test]
    async fn an_unopenable_database_that_turns_single_user_on_the_reread_is_refused() {
        // The list says MULTI_USER without access; the re-read then finds SINGLE_USER.
        struct Turned(Solo);
        impl MsCatalog for Turned {
            async fn rows(
                &mut self,
                sql: &str,
                params: &[&str],
            ) -> Result<Vec<Vec<Option<String>>>, String> {
                if sql.contains("FROM sys.databases") && sql != STATE_SQL {
                    let mut list = cells(&["shop", "0", "0", "1", "MULTI_USER"]);
                    list.extend(cells(&["solo", "0", "0", "0", "MULTI_USER"]));
                    return Ok(list);
                }
                self.0.rows(sql, params).await
            }
        }
        let mut turned = Turned(Solo {
            mode: "SINGLE_USER",
            access: "0",
            sent: vec![],
        });
        match fetch(&mut turned).await {
            Err(AiAccessError::CheckFailed { message }) => {
                for want in ["[solo]", "SINGLE_USER", "retry"] {
                    assert!(message.contains(want), "{want}: {message}");
                }
            }
            other => panic!("{other:?}"),
        }
        let reads = turned.0.sent.iter().filter(|s| *s == STATE_SQL).count();
        assert_eq!(reads, 1, "re-read solo {reads} times");
    }

    #[test]
    fn a_reread_says_whether_the_database_is_gone_readable_single_user_or_refused() {
        let row = |st: Option<&str>, ua: &str, acc: &str| {
            vec![vec![
                st.map(str::to_owned),
                Some(ua.to_owned()),
                Some(acc.to_owned()),
            ]]
        };
        assert_eq!(recheck(&[]), Recheck::Gone, "dropped");
        assert_eq!(
            recheck(&row(Some("6"), "MULTI_USER", "0")),
            Recheck::Gone,
            "offline"
        );
        assert_eq!(
            recheck(&row(Some("1"), "MULTI_USER", "0")),
            Recheck::Gone,
            "restoring"
        );
        assert_eq!(
            recheck(&row(Some("0"), "SINGLE_USER", "0")),
            Recheck::SingleUser,
            "single user, in use"
        );
        assert_eq!(
            recheck(&row(Some("0"), "SINGLE_USER", "1")),
            Recheck::SingleUser,
            "single user, free: still never opened"
        );
        assert_eq!(
            recheck(&row(Some("0"), "MULTI_USER", "1")),
            Recheck::Readable,
            "released to multi user"
        );
        assert_eq!(
            recheck(&row(Some("0"), "RESTRICTED_USER", "1")),
            Recheck::Readable,
            "restricted user, as multi user"
        );
        assert_eq!(
            recheck(&row(Some("0"), "RESTRICTED_USER", "0")),
            Recheck::Refused,
            "restricted user without access, as multi user"
        );
        assert_eq!(
            recheck(&row(Some("0"), "MULTI_USER", "0")),
            Recheck::Refused,
            "no access"
        );
        assert_eq!(
            recheck(&row(None, "MULTI_USER", "1")),
            Recheck::Refused,
            "NULL state"
        );
        assert_eq!(
            recheck(&row(Some("abc"), "MULTI_USER", "1")),
            Recheck::Refused,
            "bad state"
        );
        let mut two = row(Some("6"), "MULTI_USER", "0");
        two.extend(row(Some("6"), "MULTI_USER", "0"));
        assert_eq!(recheck(&two), Recheck::Refused, "two rows");
    }

    #[test]
    fn a_denied_view_any_database_names_its_own_grant() {
        let mut f = clean();
        f.view_any_database = false;
        failed_with(&f, &["GRANT VIEW ANY DATABASE TO [app]", "DENY"]);
    }
}
