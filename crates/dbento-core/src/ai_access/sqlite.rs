//! The SQLite side of the hidden-column guarantee: an authorizer that refuses every read of a
//! hidden column at prepare time, and the connect-time check that the names are sound.

use std::collections::HashSet;

use rusqlite::hooks::AuthAction;
use rusqlite::{Connection, OptionalExtension, ffi};

use crate::AiAccessError;
use crate::workspace::HiddenColumn;

/// The rule an authorizer denies by, never ignores: true for a Read of a hidden (table, column)
/// compared ignoring ASCII case, any Read of sqlite_stat3 or sqlite_stat4, Attach in either
/// form, and AlterTable on a table holding a hidden column.
pub(crate) fn hides(
    hidden: &[HiddenColumn],
) -> impl Fn(&AuthAction<'_>) -> bool + Send + 'static + use<> {
    // Deny, not Ignore: Ignore would turn the column into NULL and serve the row anyway. A
    // rowid alias reaches the authorizer under its declared column name, so `rowid` is covered.
    let columns: HashSet<(String, String)> = hidden
        .iter()
        .map(|h| {
            (
                h.table().to_ascii_lowercase(),
                h.column().to_ascii_lowercase(),
            )
        })
        .collect();
    let tables: HashSet<String> = columns.iter().map(|(t, _)| t.clone()).collect();
    move |action| {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "AuthAction is non_exhaustive; every other action is allowed"
        )]
        match *action {
            AuthAction::Read {
                table_name,
                column_name,
            } => {
                let table = table_name.to_ascii_lowercase();
                holds_samples(&table)
                    || columns.contains(&(table, column_name.to_ascii_lowercase()))
            }
            AuthAction::Attach { .. } => true,
            // An ATTACH whose file name is an expression comes without one.
            AuthAction::Unknown { code, .. } => code == ffi::SQLITE_ATTACH,
            AuthAction::AlterTable { table_name, .. } => {
                tables.contains(&table_name.to_ascii_lowercase())
            }
            _ => false,
        }
    }
}

/// Whether `table` is one where ANALYZE keeps sample values of the indexed columns.
pub(crate) fn holds_samples(table: &str) -> bool {
    ["sqlite_stat3", "sqlite_stat4"]
        .iter()
        .any(|t| table.eq_ignore_ascii_case(t))
}

/// Every hidden column exists on an ordinary table in `main` (not a view, virtual or shadow
/// table), no table holding one has a generated column (`PRAGMA table_xinfo` hidden 2 or 3)
/// that is not itself hidden, and no virtual table's definition names that table or a view
/// over it.
pub(crate) fn check(
    conn: &Connection,
    hidden: &[HiddenColumn],
) -> rusqlite::Result<Result<(), AiAccessError>> {
    let vtables = definitions(
        conn,
        "SELECT l.name, m.sql FROM pragma_table_list AS l
         JOIN main.sqlite_master AS m ON m.name = l.name
         WHERE l.schema = 'main' AND l.type = 'virtual'",
    )?;
    let views = definitions(
        conn,
        "SELECT name, sql FROM main.sqlite_master WHERE type = 'view'",
    )?;
    for h in hidden {
        let column = h.to_string();
        let kind: Option<String> = conn
            .query_row(
                "SELECT type FROM pragma_table_list
                 WHERE schema = 'main' AND name = ?1 COLLATE NOCASE",
                [h.table()],
                |r| r.get(0),
            )
            .optional()?;
        // A shadow table is reported as one only while its module is loaded, so a table named
        // `<virtual table>_...` is taken for a shadow table whatever the module.
        let table = h.table().to_ascii_lowercase();
        let shadow = vtables
            .iter()
            .any(|(name, _)| table.starts_with(&format!("{}_", name.to_ascii_lowercase())));
        match kind.as_deref() {
            None => return Ok(Err(AiAccessError::MissingColumn { column })),
            Some("table") if !shadow => {}
            Some(_) => {
                return Ok(Err(AiAccessError::NotATable {
                    column,
                    object: h.table().to_owned(),
                }));
            }
        }
        let mut st = conn.prepare("SELECT name, hidden FROM pragma_table_xinfo(?1, 'main')")?;
        let cols = st
            .query_map([h.table()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !cols.iter().any(|(n, _)| n.eq_ignore_ascii_case(h.column())) {
            return Ok(Err(AiAccessError::MissingColumn { column }));
        }
        // A generated column computes from other columns of its row, so reading it can reveal
        // a hidden one; it must be hidden too.
        let unhidden = cols.iter().find(|(name, kind)| {
            matches!(kind, 2 | 3)
                && !hidden.iter().any(|o| {
                    o.table().eq_ignore_ascii_case(h.table())
                        && o.column().eq_ignore_ascii_case(name)
                })
        });
        if let Some((name, _)) = unhidden {
            let generated = format!("{}.{}", written(h.table()), written(name));
            return Ok(Err(AiAccessError::GeneratedColumn {
                column,
                remedy: format!("add `{generated}` to `ai.hidden`"),
                generated,
            }));
        }
        // A virtual table can index the table's rows, as FTS5 `content=` does, directly or
        // through views; any definition naming the table or such a view counts, strictly.
        let mut reach = vec![table];
        while let Some((name, _)) = views.iter().find(|(name, sql)| {
            !reach.contains(&name.to_ascii_lowercase()) && reach.iter().any(|r| names(sql, r))
        }) {
            reach.push(name.to_ascii_lowercase());
        }
        if let Some((name, _)) = vtables
            .iter()
            .find(|(_, sql)| reach.iter().any(|r| names(sql, r)))
        {
            let vtable = written(name);
            return Ok(Err(AiAccessError::CopiedColumn {
                column,
                copy: format!("virtual table {vtable}"),
                remedy: format!("DROP TABLE {vtable}"),
            }));
        }
    }
    Ok(Ok(()))
}

// Each (name, sql) row a schema query returns.
fn definitions(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare(sql)?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?
        .collect()
}

// Whether `sql` holds the ASCII-lowercase `name` as a whole identifier, as written or with a
// `"` or `'` in it doubled by quoting; no identifier character (ASCII alphanumeric, `_` or
// any non-ASCII) may touch it. Case folds as SQLite folds it, ASCII only.
fn names(sql: &str, name: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii();
    let forms = [
        name.to_owned(),
        name.replace('"', "\"\""),
        name.replace('\'', "''"),
    ];
    forms.iter().any(|form| {
        sql.match_indices(form.as_str()).any(|(at, _)| {
            !sql[..at].chars().next_back().is_some_and(ident)
                && !sql[at + form.len()..].chars().next().is_some_and(ident)
        })
    })
}

// One part of a name as `ai.hidden` would write it: double-quoted when it holds `.` or `"`.
fn written(part: &str) -> String {
    if part.contains(['.', '"']) {
        format!("\"{}\"", part.replace('"', "\"\""))
    } else {
        part.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::{check, hides};
    use crate::AiAccessError;
    use crate::workspace::{Engine, HiddenColumn};
    use rusqlite::Connection;
    use rusqlite::hooks::{AuthContext, Authorization};

    const SCHEMA: &str = "CREATE TABLE t(id INT, name TEXT, email TEXT);
        WITH RECURSIVE s(v) AS (SELECT 1 UNION ALL SELECT v + 1 FROM s WHERE v < 300)
        INSERT INTO t SELECT v, 'n' || v, CASE WHEN v % 3 = 0 THEN 'alice@x.com' ELSE 'bob' || v || '@y.com' END FROM s;
        CREATE INDEX t_email ON t(email);
        CREATE TABLE r(id INTEGER PRIMARY KEY, x TEXT); INSERT INTO r VALUES (42, 'a');
        CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL,
                        gs TEXT GENERATED ALWAYS AS (upper(email)) STORED);
        CREATE VIEW v AS SELECT id, email FROM t; CREATE VIEW v_id AS SELECT id FROM t;
        CREATE TABLE ins(a); CREATE TABLE sink(x); CREATE TABLE other(a INT);
        CREATE TRIGGER trg AFTER INSERT ON ins BEGIN INSERT INTO sink SELECT email FROM t LIMIT 1; END;
        ANALYZE;";

    fn hidden(names: &[&str]) -> Vec<HiddenColumn> {
        names
            .iter()
            .map(|n| HiddenColumn::parse(n, Engine::Sqlite).unwrap())
            .collect()
    }

    /// A file built with SCHEMA, then opened fresh so its schema and statistics load under
    /// the authorizer, as a session's connection does.
    fn guarded(names: &[&str]) -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(SCHEMA)
            .unwrap();
        let mut conn = Connection::open(&path).unwrap();
        let hides = hides(&hidden(names));
        let deny = move |ctx: AuthContext<'_>| {
            if hides(&ctx.action) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        };
        conn.authorizer(Some(deny)).unwrap();
        (dir, conn)
    }

    fn first_row(conn: &Connection, sql: &str) {
        let mut st = conn.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let mut rows = st.query([]).unwrap();
        rows.next().unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    #[test]
    fn every_read_of_a_hidden_column_is_refused_at_prepare() {
        let (_d, c) = guarded(&["t.email"]);
        for sql in [
            "SELECT * FROM t",
            "SELECT email FROM t",
            "SELECT EMAIL FROM T",
            "SELECT \"email\" FROM main.t",
            "SELECT id FROM t WHERE email LIKE 'a%'",
            "SELECT id FROM t WHERE email = 'alice@x.com'",
            "SELECT upper(email) FROM t",
            "SELECT count(email) FROM t",
            "SELECT id FROM t ORDER BY email",
            "WITH c AS (SELECT email FROM t) SELECT count(*) FROM c",
            "SELECT (SELECT email FROM t LIMIT 1)",
            "SELECT id FROM (SELECT * FROM t)",
            "SELECT json_object('e', email) FROM t",
            "SELECT email FROM v",
            "SELECT id FROM v",
            "UPDATE t SET name = email WHERE id = 1",
            "INSERT INTO sink SELECT email FROM t",
            "INSERT INTO ins VALUES (1)",
            "EXPLAIN QUERY PLAN SELECT email FROM t",
        ] {
            let err = c
                .prepare(sql)
                .err()
                .unwrap_or_else(|| panic!("allowed: {sql}"));
            assert!(err.to_string().contains("prohibited"), "{sql}: {err}");
        }
        for sql in [
            "SELECT count(*) FROM t",
            "SELECT id, name FROM t",
            "SELECT id FROM t WHERE id < 3",
            "SELECT id FROM v_id",
            "SELECT * FROM sqlite_stat1",
            "PRAGMA table_info(t)",
        ] {
            first_row(&c, sql);
        }
    }

    #[test]
    fn a_hidden_rowid_alias_is_refused_under_every_name() {
        let (_d, c) = guarded(&["r.id"]);
        for sql in [
            "SELECT id FROM r",
            "SELECT rowid FROM r",
            "SELECT _rowid_ FROM r",
            "SELECT oid FROM r",
            "SELECT x FROM r WHERE id = 42",
        ] {
            assert!(c.prepare(sql).is_err(), "{sql}");
        }
        first_row(&c, "SELECT x FROM r");
    }

    #[test]
    fn statistics_attach_and_altering_a_hidden_table_are_refused() {
        let (_d, c) = guarded(&["t.email"]);
        assert!(c.prepare("SELECT sample FROM sqlite_stat4").is_err());
        assert!(c.prepare("SELECT tbl FROM sqlite_stat4").is_err());
        assert!(c.execute_batch("ATTACH ':memory:' AS aux").is_err());
        for sql in [
            "ALTER TABLE t RENAME TO u",
            "ALTER TABLE t RENAME COLUMN email TO e",
            "ALTER TABLE T ADD COLUMN g TEXT GENERATED ALWAYS AS (email) VIRTUAL",
        ] {
            assert!(c.execute_batch(sql).is_err(), "{sql}");
        }
        c.execute_batch("ALTER TABLE other ADD COLUMN b INT")
            .unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 300);
    }

    #[test]
    fn the_check_refuses_missing_columns_views_and_unhidden_generated_columns() {
        let (_d, c) = guarded(&[]);
        assert_eq!(check(&c, &hidden(&["t.email"])).unwrap(), Ok(()));
        assert_eq!(check(&c, &hidden(&["T.Email"])).unwrap(), Ok(()));
        for name in ["t.nope", "nope.email"] {
            let got = check(&c, &hidden(&[name])).unwrap();
            assert!(
                matches!(&got, Err(AiAccessError::MissingColumn { column }) if column == name),
                "{got:?}"
            );
        }
        let got = check(&c, &hidden(&["v.email"])).unwrap();
        assert!(
            matches!(&got, Err(AiAccessError::NotATable { object, .. }) if object == "v"),
            "{got:?}"
        );
        let err = check(&c, &hidden(&["gt.email"])).unwrap().unwrap_err();
        assert!(
            matches!(&err, AiAccessError::GeneratedColumn { generated, .. } if generated == "gt.gv"),
            "{err}"
        );
        assert!(err.to_string().contains("gt.gv"), "{err}");
        let err = check(&c, &hidden(&["gt.email", "gt.gv"]))
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&err, AiAccessError::GeneratedColumn { generated, .. } if generated == "gt.gs"),
            "{err}"
        );
        assert_eq!(
            check(&c, &hidden(&["gt.email", "gt.gv", "gt.gs"])).unwrap(),
            Ok(())
        );
    }

    // A fresh in-memory database holding `schema`, for cases that must not mask each other.
    fn db(schema: &str) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(schema).unwrap();
        c
    }

    fn not_a_table(c: &Connection, name: &str, want: &str) {
        let got = check(c, &hidden(&[name])).unwrap();
        assert!(
            matches!(&got, Err(AiAccessError::NotATable { object, .. }) if object == want),
            "{name}: {got:?}"
        );
    }

    fn copied_into(c: &Connection, name: &str, vtable: &str) {
        let got = check(c, &hidden(&[name])).unwrap();
        let (copy, remedy) = (
            format!("virtual table {vtable}"),
            format!("DROP TABLE {vtable}"),
        );
        assert!(
            matches!(&got, Err(AiAccessError::CopiedColumn { copy: c, remedy: r, .. })
                if *c == copy && *r == remedy),
            "{name}: {got:?}"
        );
    }

    #[test]
    fn the_check_refuses_virtual_and_shadow_tables_as_targets() {
        let c = db("CREATE VIRTUAL TABLE docs USING fts5(title, body);
            CREATE VIRTUAL TABLE geo USING rtree(id, a, b);
            CREATE TABLE docs_mine(a);");
        not_a_table(&c, "docs.body", "docs");
        not_a_table(&c, "docs_content.c1", "docs_content");
        not_a_table(&c, "geo.a", "geo");
        not_a_table(&c, "geo_node.data", "geo_node");
        // An ordinary table named like a shadow table may be one of a module not loaded here.
        not_a_table(&c, "docs_mine.a", "docs_mine");
    }

    #[test]
    fn the_check_refuses_a_virtual_table_naming_the_hidden_table() {
        const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, email TEXT);";
        for content in ["t", "'t'", "\"T\"", "[t]"] {
            let c = db(&format!(
                "{T} CREATE VIRTUAL TABLE ix USING fts5(email, content={content}, content_rowid=id);"
            ));
            copied_into(&c, "t.email", "ix");
        }
        let c = db(&format!(
            "{T} CREATE VIEW v AS SELECT id, email FROM t; CREATE VIEW w AS SELECT * FROM v;
            CREATE VIRTUAL TABLE ix USING fts5(email, content=w, content_rowid=id);"
        ));
        copied_into(&c, "t.email", "ix");
        // Strict: any mention of the name counts, even as a column.
        let c = db(&format!("{T} CREATE VIRTUAL TABLE ix USING fts5(t, x);"));
        copied_into(&c, "t.email", "ix");
        let c = db(&format!(
            "{T} CREATE VIRTUAL TABLE notes USING fts5(x, tt, t_x);"
        ));
        assert_eq!(check(&c, &hidden(&["t.email"])).unwrap(), Ok(()));
    }

    #[test]
    fn the_check_matches_names_as_sqlite_folds_their_case() {
        // SQLite folds ASCII case only, so a non-ASCII name must match as written.
        let c = db("CREATE TABLE \"Ü\"(id INTEGER PRIMARY KEY, email TEXT);
            CREATE VIRTUAL TABLE ix USING fts5(email, content=\"Ü\", content_rowid=id);");
        copied_into(&c, "Ü.email", "ix");
    }

    #[test]
    fn the_check_matches_a_quote_doubled_in_a_definition() {
        let c = db(
            "CREATE TABLE \"a\"\"b\"(id INTEGER PRIMARY KEY, email TEXT);
            CREATE VIRTUAL TABLE ix USING fts5(email, content=\"a\"\"b\", content_rowid=id);",
        );
        copied_into(&c, "\"a\"\"b\".email", "ix");
        let c = db("CREATE TABLE \"a'b\"(id INTEGER PRIMARY KEY, email TEXT);
            CREATE VIRTUAL TABLE ix USING fts5(email, content='a''b', content_rowid=id);");
        copied_into(&c, "a'b.email", "ix");
    }
}
