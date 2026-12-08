//! Pass B: what the switched `ai.user` itself can read. Rule 0 proves the session runs as
//! `ai.user`, rule 1 that it sees each hidden column's table, rules 2 and 3 probe a read of the
//! column (and of a temporal table's history), and rule 6 judges its database and server
//! permissions.

use super::{MsCatalog, MsFinding, Obj, failed, q, qobj};
use crate::ai_access::AiAccessError;
use crate::workspace::HiddenColumn;

/// One read probe: the error it ended with (0 when it ran) and what `HAS_PERMS_BY_NAME` says
/// about SELECT on the column, None for NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Probe {
    pub(crate) error: i32,
    pub(crate) has_perms: Option<bool>,
}

/// What the AI sees of a hidden column's `schema.table` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seen {
    Nothing,
    NoColumn,
    NotATable {
        object: Obj,
    },
    /// `object` is the table as `ai.hidden` names it; `owner` is its owning principal's id.
    Table {
        object: Obj,
        object_id: String,
        owner: String,
    },
}

/// What pass B read about one `ai.hidden` entry; `index` indexes `ai.hidden`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnFacts {
    pub(crate) index: usize,
    pub(crate) seen: Seen,
    pub(crate) probe: Option<Probe>,
    pub(crate) temporal: Option<Probe>,
    pub(crate) history: Option<(Obj, Probe)>,
}

/// Who the session runs as, and its `fn_my_permissions` rows in the database and on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserFacts {
    pub(crate) user_name: Option<String>,
    pub(crate) db_owner: bool,
    pub(crate) database: Vec<String>,
    pub(crate) server: Vec<String>,
}

/// Database permissions any reader holds that read no column the AI was denied.
const DATABASE_ALLOWED: &[&str] = &[
    "CONNECT",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "EXECUTE",
    "REFERENCES",
    "VIEW DEFINITION",
    "VIEW ANY COLUMN ENCRYPTION KEY DEFINITION",
    "VIEW ANY COLUMN MASTER KEY DEFINITION",
];

/// Server permissions every login holds through public.
const SERVER_ALLOWED: &[&str] = &["CONNECT SQL", "VIEW ANY DATABASE"];

/// Reads `column` into a variable so the read is checked like any query's, returning no rows.
pub(crate) fn probe_sql(table: &Obj, column: &str, temporal: bool) -> String {
    let all = if temporal { " FOR SYSTEM_TIME ALL" } else { "" };
    format!(
        "DECLARE @v int; SELECT TOP (0) @v = CASE WHEN {} IS NULL THEN 0 ELSE 1 END FROM {}{all}",
        q(column),
        qobj(table)
    )
}

/// Rule 2: a probe passes only when the server refused the read and `HAS_PERMS_BY_NAME`
/// agrees; a read that ran is `Column`, a name the server does not know is `Missing`, and any
/// other answer fails closed.
pub(crate) fn probe_finding(index: usize, table: &Obj, p: &Probe) -> Option<MsFinding> {
    match (p.error, p.has_perms) {
        (0, Some(true)) => Some(MsFinding::Column {
            column: index,
            table: table.clone(),
        }),
        (229 | 230, Some(false)) => None,
        (207 | 208, _) => Some(MsFinding::Missing { column: index }),
        (error, has) => {
            let has = has.map_or("NULL", |h| if h { "1" } else { "0" });
            Some(MsFinding::Failed {
                message: format!(
                    "the read probe of `ai.hidden` entry {} ended with error {error} while \
                     HAS_PERMS_BY_NAME answered {has}",
                    index + 1
                ),
            })
        }
    }
}

/// Rules 0, 1, 2, 3 and 6 over what the switched user read.
pub(crate) fn findings(ai_user: &str, user: &UserFacts, columns: &[ColumnFacts]) -> Vec<MsFinding> {
    // Nothing else means anything unless the session really is ai.user. The name read back
    // stays out of the message: it is a catalog value.
    if user.user_name.as_deref() != Some(ai_user) {
        return vec![MsFinding::Failed {
            message: "the check does not run as `ai.user`".to_owned(),
        }];
    }
    let mut out = Vec::new();
    for c in columns {
        let index = c.index;
        let table = match &c.seen {
            Seen::Nothing | Seen::NoColumn => {
                out.push(MsFinding::Unseen {
                    column: index,
                    table_visible: c.seen == Seen::NoColumn,
                });
                continue;
            }
            Seen::NotATable { object } => {
                out.push(MsFinding::NotATable {
                    column: index,
                    object: object.clone(),
                });
                continue;
            }
            Seen::Table { object, .. } => object,
        };
        // A table the AI sees was always probed; a missing probe refuses rather than passes.
        let Some(probe) = &c.probe else {
            out.push(MsFinding::Failed {
                message: format!("`ai.hidden` entry {} was not probed", index + 1),
            });
            continue;
        };
        out.extend(probe_finding(index, table, probe));
        out.extend(c.temporal.and_then(|p| probe_finding(index, table, &p)));
        out.extend(
            c.history
                .as_ref()
                .and_then(|(h, p)| probe_finding(index, h, p)),
        );
    }
    if user.db_owner || user.user_name.as_deref() == Some("dbo") {
        out.push(MsFinding::Superuser {
            dbo: user.user_name.as_deref() == Some("dbo"),
        });
    }
    // The privilege strings are fn_my_permissions' permission names, never a catalog name.
    for p in user
        .database
        .iter()
        .filter(|p| !DATABASE_ALLOWED.contains(&p.as_str()))
    {
        out.push(MsFinding::Database {
            privilege: p.clone(),
        });
    }
    for p in user
        .server
        .iter()
        .filter(|p| !SERVER_ALLOWED.contains(&p.as_str()))
    {
        out.push(MsFinding::Server {
            privilege: p.clone(),
        });
    }
    out
}

/// Rule 2's batch: the probe one level down inside TRY/CATCH, so its error comes back as data,
/// then `HAS_PERMS_BY_NAME` for SELECT on the column. @P1 probe, @P2 `[s].[t]`, @P3 column.
const PROBE: &str = "DECLARE @e int = 0; BEGIN TRY EXEC sys.sp_executesql @P1; END TRY \
     BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; \
     SELECT CAST(@e AS nvarchar(11)), \
     CAST(HAS_PERMS_BY_NAME(@P2, N'OBJECT', N'SELECT', @P3, N'COLUMN') AS nvarchar(2))";

/// Rule 1: the object named `@P1.@P2` as the AI sees it, its owner, and column `@P3` if seen.
const SEEN: &str = "SELECT RTRIM(o.type), CAST(o.object_id AS nvarchar(11)), \
     CAST(COALESCE(o.principal_id, s.principal_id) AS nvarchar(11)), \
     (SELECT c.name FROM sys.columns c WHERE c.object_id = o.object_id AND c.name = @P3) \
     FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
     WHERE s.name = @P1 AND o.name = @P2";

/// Rule 3: whether table `@P1` keeps history, and its history table's name if the AI sees it.
const TEMPORAL: &str = "SELECT CAST(temporal_type AS nvarchar(4)), \
     OBJECT_SCHEMA_NAME(history_table_id), OBJECT_NAME(history_table_id) \
     FROM sys.tables WHERE object_id = CAST(@P1 AS int)";

/// The check's own refusal for an answer it cannot read; the answer itself stays out of the
/// message, since catalog values are not ours to echo.
pub(super) fn unexpected(what: &str) -> AiAccessError {
    failed(&format!(
        "the server gave an unexpected answer to the {what} query"
    ))
}

pub(super) async fn rows(
    cat: &mut impl MsCatalog,
    sql: &str,
    params: &[&str],
) -> Result<Vec<Vec<Option<String>>>, AiAccessError> {
    cat.rows(sql, params).await.map_err(|e| failed(&e))
}

/// Every row's first cell, none of them NULL.
async fn names(
    cat: &mut impl MsCatalog,
    sql: &str,
    what: &str,
) -> Result<Vec<String>, AiAccessError> {
    rows(cat, sql, &[])
        .await?
        .into_iter()
        .map(|r| {
            r.into_iter()
                .next()
                .flatten()
                .ok_or_else(|| unexpected(what))
        })
        .collect()
}

/// Runs one read probe of `column` on `table`.
pub(super) async fn probe(
    cat: &mut impl MsCatalog,
    table: &Obj,
    column: &str,
    temporal: bool,
) -> Result<Probe, AiAccessError> {
    let sql = probe_sql(table, column, temporal);
    let rows = rows(cat, PROBE, &[&sql, &qobj(table), column]).await?;
    let [row] = &rows[..] else {
        return Err(unexpected("read probe"));
    };
    let error = row
        .first()
        .cloned()
        .flatten()
        .and_then(|e| e.parse().ok())
        .ok_or_else(|| unexpected("read probe"))?;
    let has_perms = match row.get(1).map(Option::as_deref) {
        Some(None) => None,
        Some(Some("1")) => Some(true),
        Some(Some("0")) => Some(false),
        _ => return Err(unexpected("read probe")),
    };
    Ok(Probe { error, has_perms })
}

/// Reads, as the switched user, who it is, its permissions, and for each `(index, column)`
/// what it sees of the column and whether its reads of it are refused.
pub(crate) async fn fetch(
    cat: &mut impl MsCatalog,
    hidden: &[(usize, &HiddenColumn)],
) -> Result<(UserFacts, Vec<ColumnFacts>), AiAccessError> {
    let identity = rows(
        cat,
        "SELECT USER_NAME(), CAST(IS_MEMBER('db_owner') AS nvarchar(2))",
        &[],
    )
    .await?;
    let [row] = &identity[..] else {
        return Err(unexpected("identity"));
    };
    let user_name = row.first().cloned().flatten();
    // IS_MEMBER is NULL for a role it cannot judge, which refuses rather than passes.
    let db_owner = match row.get(1).map(Option::as_deref) {
        Some(Some("1")) => true,
        Some(Some("0")) => false,
        _ => return Err(unexpected("identity")),
    };
    let database = names(
        cat,
        "SELECT permission_name FROM sys.fn_my_permissions(NULL, 'DATABASE')",
        "database permission",
    )
    .await?;
    let server = names(
        cat,
        "SELECT permission_name FROM sys.fn_my_permissions(NULL, 'SERVER')",
        "server permission",
    )
    .await?;
    let user = UserFacts {
        user_name,
        db_owner,
        database,
        server,
    };
    let mut columns = Vec::with_capacity(hidden.len());
    for &(index, h) in hidden {
        let Some(schema) = h.schema() else {
            return Err(failed(&format!("hidden column {h} has no schema")));
        };
        let table = Obj {
            schema: schema.to_owned(),
            name: h.table().to_owned(),
        };
        let column = h.column();
        let mut facts = ColumnFacts {
            index,
            seen: Seen::Nothing,
            probe: None,
            temporal: None,
            history: None,
        };
        let found = rows(cat, SEEN, &[schema, h.table(), column]).await?;
        facts.seen = match found.first().map(Vec::as_slice) {
            None => Seen::Nothing,
            Some([Some(kind), ..]) if kind != "U" => Seen::NotATable {
                object: table.clone(),
            },
            Some([Some(_), _, _, None]) => Seen::NoColumn,
            Some([Some(_), Some(id), Some(owner), Some(_)]) => Seen::Table {
                object: table.clone(),
                object_id: id.clone(),
                owner: owner.clone(),
            },
            Some(_) => return Err(unexpected("table visibility")),
        };
        let Seen::Table { object_id, .. } = &facts.seen else {
            columns.push(facts);
            continue;
        };
        let object_id = object_id.clone();
        facts.probe = Some(probe(cat, &table, column, false).await?);
        let temporal = rows(cat, TEMPORAL, &[&object_id]).await?;
        let [row] = &temporal[..] else {
            return Err(unexpected("temporal table"));
        };
        // A history table the AI cannot name is one it has no permission on, so it is skipped.
        match &row[..] {
            [Some(kind), history_schema, history_name] => {
                if kind == "2" {
                    facts.temporal = Some(probe(cat, &table, column, true).await?);
                }
                if let (Some(s), Some(n)) = (history_schema, history_name) {
                    let history = Obj {
                        schema: s.clone(),
                        name: n.clone(),
                    };
                    let p = probe(cat, &history, column, false).await?;
                    facts.history = Some((history, p));
                }
            }
            _ => return Err(unexpected("temporal table")),
        }
        columns.push(facts);
    }
    Ok((user, columns))
}

#[cfg(test)]
mod tests {
    use super::{ColumnFacts, Probe, Seen, UserFacts, findings, probe_finding, probe_sql};
    use crate::ai_access::mssql::{MsFinding as F, Obj};

    fn obj(s: &str, n: &str) -> Obj {
        Obj {
            schema: s.into(),
            name: n.into(),
        }
    }
    fn t() -> Obj {
        obj("dbo", "t")
    }
    const READ: Probe = Probe {
        error: 0,
        has_perms: Some(true),
    };
    const DENIED: Probe = Probe {
        error: 230,
        has_perms: Some(false),
    };
    fn user() -> UserFacts {
        UserFacts {
            user_name: Some("dbento_ai".into()),
            db_owner: false,
            database: [
                "CONNECT",
                "SELECT",
                "VIEW ANY COLUMN ENCRYPTION KEY DEFINITION",
                "VIEW ANY COLUMN MASTER KEY DEFINITION",
            ]
            .map(String::from)
            .to_vec(),
            server: ["CONNECT SQL", "VIEW ANY DATABASE"]
                .map(String::from)
                .to_vec(),
        }
    }
    fn table(p: Probe) -> ColumnFacts {
        ColumnFacts {
            index: 0,
            seen: Seen::Table {
                object: t(),
                object_id: "5".into(),
                owner: "1".into(),
            },
            probe: Some(p),
            temporal: None,
            history: None,
        }
    }
    fn run(u: &UserFacts, c: ColumnFacts) -> Vec<F> {
        findings("dbento_ai", u, &[c])
    }

    #[test]
    fn the_probe_and_has_perms_must_agree() {
        assert_eq!(
            probe_finding(0, &t(), &READ),
            Some(F::Column {
                column: 0,
                table: t()
            })
        );
        for error in [229, 230] {
            assert_eq!(
                probe_finding(
                    0,
                    &t(),
                    &Probe {
                        error,
                        has_perms: Some(false)
                    }
                ),
                None
            );
        }
        for error in [207, 208] {
            assert_eq!(
                probe_finding(
                    2,
                    &t(),
                    &Probe {
                        error,
                        has_perms: None
                    }
                ),
                Some(F::Missing { column: 2 })
            );
        }
        for p in [
            Probe {
                error: 0,
                has_perms: Some(false),
            },
            Probe {
                error: 230,
                has_perms: Some(true),
            },
            Probe {
                error: 0,
                has_perms: None,
            },
            Probe {
                error: 1222,
                has_perms: Some(false),
            },
        ] {
            assert!(
                matches!(probe_finding(0, &t(), &p), Some(F::Failed { .. })),
                "{p:?}"
            );
        }
    }

    #[test]
    fn the_probe_reads_the_column_into_a_variable() {
        assert_eq!(
            probe_sql(&obj("dbo", "t]x"), "e mail", false),
            "DECLARE @v int; SELECT TOP (0) @v = CASE WHEN [e mail] IS NULL THEN 0 ELSE 1 END FROM [dbo].[t]]x]"
        );
        // The premise test probes exactly this text.
        assert_eq!(
            probe_sql(&t(), "email", false),
            "DECLARE @v int; SELECT TOP (0) @v = CASE WHEN [email] IS NULL THEN 0 ELSE 1 END FROM [dbo].[t]"
        );
        assert!(probe_sql(&t(), "email", true).ends_with("FROM [dbo].[t] FOR SYSTEM_TIME ALL"));
    }

    #[test]
    fn what_the_ai_cannot_see_is_unseen_and_a_view_is_not_a_table() {
        let seen = |seen| ColumnFacts {
            index: 0,
            seen,
            probe: None,
            temporal: None,
            history: None,
        };
        assert_eq!(
            run(&user(), seen(Seen::Nothing)),
            vec![F::Unseen {
                column: 0,
                table_visible: false
            }]
        );
        assert_eq!(
            run(&user(), seen(Seen::NoColumn)),
            vec![F::Unseen {
                column: 0,
                table_visible: true
            }]
        );
        assert_eq!(
            run(
                &user(),
                seen(Seen::NotATable {
                    object: obj("dbo", "v")
                })
            ),
            vec![F::NotATable {
                column: 0,
                object: obj("dbo", "v")
            }]
        );
    }

    #[test]
    fn rules_zero_and_six_judge_the_identity() {
        assert_eq!(run(&user(), table(DENIED)), vec![]);
        let mut other = user();
        other.user_name = Some("someone".into());
        assert!(matches!(run(&other, table(DENIED))[..], [F::Failed { .. }]));
        let mut dbo = user();
        dbo.user_name = Some("dbo".into());
        assert!(findings("dbo", &dbo, &[table(DENIED)]).contains(&F::Superuser { dbo: true }));
        let mut owner = user();
        owner.db_owner = true;
        assert!(run(&owner, table(DENIED)).contains(&F::Superuser { dbo: false }));
        let mut extra = user();
        extra
            .database
            .extend(["ALTER".to_owned(), "SHOWPLAN".to_owned()]);
        extra.server.push("VIEW SERVER STATE".to_owned());
        let got = run(&extra, table(DENIED));
        for want in [
            F::Database {
                privilege: "ALTER".into(),
            },
            F::Database {
                privilege: "SHOWPLAN".into(),
            },
            F::Server {
                privilege: "VIEW SERVER STATE".into(),
            },
        ] {
            assert!(got.contains(&want), "{want:?} in {got:?}");
        }
    }

    #[test]
    fn a_temporal_tables_history_is_probed_too() {
        let mut c = table(DENIED);
        c.temporal = Some(READ);
        assert_eq!(
            run(&user(), c),
            vec![F::Column {
                column: 0,
                table: t()
            }]
        );
        let mut c = table(DENIED);
        c.history = Some((obj("dbo", "t_history"), READ));
        assert_eq!(
            run(&user(), c),
            vec![F::Column {
                column: 0,
                table: obj("dbo", "t_history")
            }]
        );
        let mut c = table(DENIED);
        c.temporal = Some(DENIED);
        c.history = Some((obj("dbo", "t_history"), DENIED));
        assert_eq!(run(&user(), c), vec![]);
    }
}
