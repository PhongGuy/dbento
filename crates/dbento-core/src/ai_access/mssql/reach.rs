//! Pass B rules 4, 5 and 7: what reaches a hidden column around the AI's own column
//! permission. Rule 4 is an ownership chain through the table owner's views and routines (and
//! every synonym), rule 5 the owner's triggers on a table the AI may write, and rule 7 the
//! copies the server keeps of the column: change data capture, full-text, and computed columns.

use super::pass_b::{Probe, probe, probe_finding, rows, unexpected};
use super::{Copy, MsCatalog, MsFinding, Obj};
use crate::ai_access::AiAccessError;

/// Whether a synonym takes part in an ownership chain. It does: the AI read a column denied to
/// it through a synonym over the table, so every synonym the AI can use is a finding.
pub(crate) const SYNONYMS_CHAIN: bool = true;

/// An object the AI can see, and what it may do with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Usable {
    pub(crate) object: Obj,
    /// `sys.objects.type`, trimmed.
    pub(crate) kind: String,
    /// The effective owner's principal_id.
    pub(crate) owner: String,
    /// The first held of SELECT, EXECUTE, INSERT, UPDATE and DELETE.
    pub(crate) permission: Option<String>,
    /// INSERT, UPDATE or DELETE is held.
    pub(crate) writable: bool,
    pub(crate) indexed: bool,
    pub(crate) triggers: bool,
    /// A synonym whose base is a user table in this database.
    pub(crate) local_table: bool,
}

/// The copies the server keeps of one hidden column: change data capture, full-text (None when
/// the server would not say), and each computed column of the table with its read probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Extras {
    pub(crate) cdc: bool,
    pub(crate) fulltext: Option<bool>,
    pub(crate) computed: Vec<(String, Probe)>,
}

/// Module kinds that run with their owner's rights over what they read.
const ROUTINES: &[&str] = &["IF", "TF", "FN", "P", "AF", "FS", "FT", "PC", "X"];

/// Rules 4 and 5 against the table owner `owner`.
pub(crate) fn chain_findings(
    owner: &str,
    usable: &[Usable],
    synonyms_chain: bool,
) -> Vec<MsFinding> {
    let mut out = Vec::new();
    for u in usable {
        let same = u.owner == owner;
        // Rule 4: a module the AI may use that the table's owner also owns reads the column
        // without the server checking the AI. An indexed view stores its rows, so it counts
        // whoever owns it, and a synonym counts whenever synonyms chain, as they do.
        if let Some(permission) = &u.permission {
            let view = || MsFinding::View {
                object: u.object.clone(),
                permission: permission.clone(),
            };
            match u.kind.as_str() {
                "V" if same || u.indexed => out.push(view()),
                "SN" if !u.local_table || synonyms_chain => out.push(view()),
                k if same && ROUTINES.contains(&k) => out.push(MsFinding::Routine {
                    object: u.object.clone(),
                    permission: permission.clone(),
                }),
                _ => {}
            }
        }
        // Rule 5: a write the AI may make fires the owner's trigger, which reads as the owner.
        if same && u.writable && u.triggers && matches!(u.kind.as_str(), "U" | "V") {
            out.push(MsFinding::Trigger {
                table: u.object.clone(),
            });
        }
    }
    out
}

/// Rule 7 for `ai.hidden[index]`; `hides(g)` says whether computed column `g` is hidden.
pub(crate) fn copy_findings(
    index: usize,
    extras: &Extras,
    hides: impl Fn(&str) -> bool,
) -> Vec<MsFinding> {
    let mut out = Vec::new();
    if extras.cdc {
        out.push(MsFinding::Copied {
            column: index,
            copy: Copy::Cdc,
        });
    }
    match extras.fulltext {
        Some(true) => out.push(MsFinding::Copied {
            column: index,
            copy: Copy::FullText,
        }),
        Some(false) => {}
        None => out.push(MsFinding::Failed {
            message: format!(
                "the server would not say whether `ai.hidden` entry {} is full-text indexed",
                index + 1
            ),
        }),
    }
    // Only the probe's verdict matters here, so the table it names is left blank.
    let blank = Obj {
        schema: String::new(),
        name: String::new(),
    };
    for (name, p) in &extras.computed {
        if hides(name) {
            continue;
        }
        let Some(f) = probe_finding(index, &blank, p) else {
            continue;
        };
        // The probe's own refusal names the hidden column's probe, so a computed column's
        // failure gets its own message; a column the server just listed cannot be missing.
        out.push(if matches!(f, MsFinding::Column { .. }) {
            MsFinding::Generated {
                column: index,
                name: name.clone(),
            }
        } else {
            let has = p.has_perms.map_or("NULL", |h| if h { "1" } else { "0" });
            MsFinding::Failed {
                message: format!(
                    "the read probe of a computed column next to `ai.hidden` entry {} ended \
                     with error {} while HAS_PERMS_BY_NAME answered {has}",
                    index + 1,
                    p.error
                ),
            }
        });
    }
    out
}

/// Rules 4 and 5's facts: every non-shipped object the AI can see, in one statement. SELECT and
/// UPDATE also count when held on a single column only, since a column grant is enough to read
/// through a chain or fire a trigger.
const USABLE: &str = "SELECT s.name, o.name, RTRIM(o.type), \
     CAST(COALESCE(o.principal_id, s.principal_id) AS nvarchar(11)), \
     CASE WHEN HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'SELECT') = 1 OR cp.sel = 1 THEN N'SELECT' \
          WHEN HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'EXECUTE') = 1 THEN N'EXECUTE' \
          WHEN HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'INSERT') = 1 THEN N'INSERT' \
          WHEN HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'UPDATE') = 1 OR cp.upd = 1 THEN N'UPDATE' \
          WHEN HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'DELETE') = 1 THEN N'DELETE' END, \
     CAST(CASE WHEN HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'INSERT') = 1 \
               OR HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'UPDATE') = 1 OR cp.upd = 1 \
               OR HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'DELETE') = 1 THEN 1 ELSE 0 END AS nvarchar(2)), \
     CAST(ISNULL(OBJECTPROPERTY(o.object_id, 'IsIndexed'), 0) AS nvarchar(2)), \
     CAST(CASE WHEN OBJECTPROPERTY(o.object_id, 'HasAfterTrigger') = 1 \
               OR OBJECTPROPERTY(o.object_id, 'HasInsteadOfTrigger') = 1 THEN 1 ELSE 0 END AS nvarchar(2)), \
     CAST(CASE WHEN o.type = 'SN' AND OBJECTPROPERTY(OBJECT_ID(sn.base_object_name), 'IsUserTable') = 1 \
               AND ISNULL(PARSENAME(sn.base_object_name, 3), DB_NAME()) = DB_NAME() \
               AND PARSENAME(sn.base_object_name, 4) IS NULL \
               THEN 1 ELSE 0 END AS nvarchar(2)) \
     FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
     CROSS APPLY (SELECT QUOTENAME(s.name) + N'.' + QUOTENAME(o.name) AS n) q \
     CROSS APPLY (SELECT \
       CASE WHEN EXISTS (SELECT 1 FROM sys.columns c WHERE c.object_id = o.object_id \
         AND HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'SELECT', c.name, N'COLUMN') = 1) THEN 1 ELSE 0 END AS sel, \
       CASE WHEN EXISTS (SELECT 1 FROM sys.columns c WHERE c.object_id = o.object_id \
         AND HAS_PERMS_BY_NAME(q.n, N'OBJECT', N'UPDATE', c.name, N'COLUMN') = 1) THEN 1 ELSE 0 END AS upd) cp \
     LEFT JOIN sys.synonyms sn ON sn.object_id = o.object_id \
     WHERE o.is_ms_shipped = 0 AND o.type IN ('U','V','IF','TF','FN','P','AF','FS','FT','PC','X','SN')";

/// Rule 7: whether table `@P2` is tracked by change data capture, and whether its column `@P1`
/// is in a full-text index. The catalog view exists whether or not full-text is installed.
const COPIES: &str = "SELECT CAST(t.is_tracked_by_cdc AS nvarchar(2)), \
     CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.fulltext_index_columns f \
       JOIN sys.columns c ON c.object_id = f.object_id AND c.column_id = f.column_id \
       WHERE f.object_id = t.object_id AND c.name = @P1) THEN 1 ELSE 0 END AS nvarchar(2)) \
     FROM sys.tables t WHERE t.object_id = CAST(@P2 AS int)";

/// Rule 7: the computed columns of table `@P1`.
const COMPUTED: &str = "SELECT name FROM sys.computed_columns WHERE object_id = CAST(@P1 AS int)";

/// A "0" or "1" flag cell; anything else is an answer the check cannot read.
pub(super) fn flag(cell: Option<&String>, what: &str) -> Result<bool, AiAccessError> {
    match cell.map(String::as_str) {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => Err(unexpected(what)),
    }
}

/// Every object the switched user can see, with what it may do with it.
pub(crate) async fn fetch_usable(cat: &mut impl MsCatalog) -> Result<Vec<Usable>, AiAccessError> {
    const WHAT: &str = "usable objects";
    let mut out = Vec::new();
    for row in rows(cat, USABLE, &[]).await? {
        let [
            Some(schema),
            Some(name),
            Some(kind),
            Some(owner),
            permission,
            writable,
            indexed,
            triggers,
            local_table,
        ] = &row[..]
        else {
            return Err(unexpected(WHAT));
        };
        out.push(Usable {
            object: Obj {
                schema: schema.clone(),
                name: name.clone(),
            },
            kind: kind.clone(),
            owner: owner.clone(),
            permission: permission.clone(),
            writable: flag(writable.as_ref(), WHAT)?,
            indexed: flag(indexed.as_ref(), WHAT)?,
            triggers: flag(triggers.as_ref(), WHAT)?,
            local_table: flag(local_table.as_ref(), WHAT)?,
        });
    }
    Ok(out)
}

/// Rule 7's facts for `column` of `table` (whose object_id is `object_id`): its copies, and a
/// read probe of each of the table's computed columns.
pub(crate) async fn fetch_extras(
    cat: &mut impl MsCatalog,
    table: &Obj,
    object_id: &str,
    column: &str,
) -> Result<Extras, AiAccessError> {
    const WHAT: &str = "column copies";
    let copies = rows(cat, COPIES, &[column, object_id]).await?;
    let [row] = &copies[..] else {
        return Err(unexpected(WHAT));
    };
    let [cdc, fulltext] = &row[..] else {
        return Err(unexpected(WHAT));
    };
    let cdc = flag(cdc.as_ref(), WHAT)?;
    let fulltext = Some(flag(fulltext.as_ref(), WHAT)?);
    let mut computed = Vec::new();
    for row in rows(cat, COMPUTED, &[object_id]).await? {
        let [Some(name)] = &row[..] else {
            return Err(unexpected("computed columns"));
        };
        computed.push((name.clone(), probe(cat, table, name, false).await?));
    }
    Ok(Extras {
        cdc,
        fulltext,
        computed,
    })
}

#[cfg(test)]
mod tests {
    use super::{Extras, SYNONYMS_CHAIN, Usable, chain_findings, copy_findings};
    use crate::ai_access::mssql::pass_b::Probe;
    use crate::ai_access::mssql::{Copy, MsFinding as F, Obj};

    fn obj(n: &str) -> Obj {
        Obj {
            schema: "dbo".into(),
            name: n.into(),
        }
    }
    fn u(name: &str, kind: &str, owner: &str, permission: Option<&str>) -> Usable {
        Usable {
            object: obj(name),
            kind: kind.into(),
            owner: owner.into(),
            permission: permission.map(String::from),
            writable: false,
            indexed: false,
            triggers: false,
            local_table: false,
        }
    }
    const READ: Probe = Probe {
        error: 0,
        has_perms: Some(true),
    };
    const DENIED: Probe = Probe {
        error: 230,
        has_perms: Some(false),
    };

    #[test]
    fn a_usable_object_of_the_tables_owner_is_a_chain() {
        let usable = [
            u("v", "V", "1", Some("SELECT")),
            u("p", "P", "1", Some("EXECUTE")),
            u("tvf", "IF", "1", Some("SELECT")),
            u("f", "FN", "1", Some("EXECUTE")),
            u("mtvf", "TF", "1", Some("SELECT")),
            u("clr", "PC", "1", Some("EXECUTE")),
            u("other", "V", "7", Some("SELECT")),
            u("unused", "P", "1", None),
            u("t2", "U", "1", Some("SELECT")),
        ];
        assert_eq!(
            chain_findings("1", &usable, false),
            vec![
                F::View {
                    object: obj("v"),
                    permission: "SELECT".into()
                },
                F::Routine {
                    object: obj("p"),
                    permission: "EXECUTE".into()
                },
                F::Routine {
                    object: obj("tvf"),
                    permission: "SELECT".into()
                },
                F::Routine {
                    object: obj("f"),
                    permission: "EXECUTE".into()
                },
                F::Routine {
                    object: obj("mtvf"),
                    permission: "SELECT".into()
                },
                F::Routine {
                    object: obj("clr"),
                    permission: "EXECUTE".into()
                },
            ]
        );
    }

    #[test]
    fn an_indexed_view_is_a_finding_whoever_owns_it() {
        let mut v = u("iv", "V", "7", Some("SELECT"));
        v.indexed = true;
        assert_eq!(
            chain_findings("1", &[v], false),
            vec![F::View {
                object: obj("iv"),
                permission: "SELECT".into()
            }]
        );
    }

    #[test]
    fn every_usable_synonym_is_a_finding() {
        let mut local = u("s", "SN", "1", Some("SELECT"));
        local.local_table = true;
        let remote = u("r", "SN", "7", Some("SELECT"));
        let view = |name: &str| F::View {
            object: obj(name),
            permission: "SELECT".into(),
        };
        assert_eq!(
            chain_findings("1", &[local.clone(), remote.clone()], SYNONYMS_CHAIN),
            vec![view("s"), view("r")]
        );
        assert_eq!(
            chain_findings("1", &[local, remote], false),
            vec![view("r")],
            "without chaining only a synonym over something other than a local table counts"
        );
    }

    #[test]
    fn a_writable_same_owner_table_with_a_trigger_is_a_routine() {
        let mut w = u("w", "U", "1", Some("INSERT"));
        (w.writable, w.triggers) = (true, true);
        assert_eq!(
            chain_findings("1", &[w.clone()], false),
            vec![F::Trigger { table: obj("w") }]
        );
        let mut other = w.clone();
        other.owner = "7".into();
        let mut quiet = w.clone();
        quiet.triggers = false;
        let mut read_only = w;
        read_only.writable = false;
        assert_eq!(
            chain_findings("1", &[other, quiet, read_only], false),
            vec![]
        );
    }

    #[test]
    fn copies_and_computed_columns() {
        let none = |_: &str| false;
        let e = |cdc, fulltext, computed| Extras {
            cdc,
            fulltext,
            computed,
        };
        assert_eq!(
            copy_findings(0, &e(false, Some(false), vec![]), none),
            vec![]
        );
        assert_eq!(
            copy_findings(0, &e(true, Some(false), vec![]), none),
            vec![F::Copied {
                column: 0,
                copy: Copy::Cdc
            }]
        );
        assert_eq!(
            copy_findings(1, &e(false, Some(true), vec![]), none),
            vec![F::Copied {
                column: 1,
                copy: Copy::FullText
            }]
        );
        assert!(matches!(
            copy_findings(0, &e(false, None, vec![]), none)[..],
            [F::Failed { .. }]
        ));
        let g = vec![("g".to_owned(), READ), ("h".to_owned(), DENIED)];
        assert_eq!(
            copy_findings(0, &e(false, Some(false), g.clone()), none),
            vec![F::Generated {
                column: 0,
                name: "g".into()
            }]
        );
        assert_eq!(
            copy_findings(0, &e(false, Some(false), g), |c| c == "g"),
            vec![]
        );
    }
}
