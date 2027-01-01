//! Which ORDER BY is repeated around a wrapped query, and which is only mentioned.
use rusqlite::Connection;

use super::add_to_query;
use super::tests::ORDER_LOST;
use crate::{ColumnInfo, Engine, Writes};

/// What follows the conditions of `sql`, over the columns `id`, `name` and `Total`; None when the
/// text only says that the order may be lost.
fn order(engine: Engine, sql: &str) -> Option<String> {
    order_over(engine, &["id", "name", "Total"], sql)
}

fn order_over(engine: Engine, columns: &[&str], sql: &str) -> Option<String> {
    let columns: Vec<_> = columns
        .iter()
        .map(|&n| {
            if engine == Engine::Postgres {
                ColumnInfo::new(n, "int4", Some(23))
            } else {
                ColumnInfo::new(n, "INT", None)
            }
        })
        .collect();
    let text = add_to_query(engine, sql, Writes::No, &columns, &[(0, "null")]).unwrap();
    let after = text.rsplit_once(" IS NULL").unwrap().1.to_owned();
    if text.contains(ORDER_LOST) {
        assert_eq!(after, ";", "{sql}");
        return None;
    }
    Some(after)
}

fn check(engine: Engine, cases: &[(&str, Option<&str>)]) {
    for (by, want) in cases {
        let got = order(engine, &format!("SELECT id, name, \"Total\" FROM t {by}"));
        assert_eq!(got.as_deref(), *want, "{engine:?}: {by}");
    }
}

#[test]
fn an_order_by_result_columns_is_repeated() {
    check(
        Engine::Postgres,
        &[
            ("", Some(";")),
            ("ORDER BY id", Some("\nORDER BY q.id;")),
            ("order /* x */ by ID desc", Some("\nORDER BY q.id DESC;")),
            (
                "ORDER BY name ASC, 1 DESC NULLS LAST",
                Some("\nORDER BY q.name ASC, q.id DESC NULLS LAST;"),
            ),
            (
                "ORDER BY \"Total\" NULLS FIRST LIMIT 5 OFFSET 2",
                Some("\nORDER BY q.\"Total\" NULLS FIRST;"),
            ),
            (
                "ORDER BY id FETCH FIRST 3 ROWS ONLY",
                Some("\nORDER BY q.id;"),
            ),
            ("ORDER BY id -- newest", Some("\nORDER BY q.id;")),
        ],
    );
    check(
        Engine::Sqlite,
        &[
            ("ORDER BY total", Some("\nORDER BY q.Total;")),
            ("ORDER BY 3 DESC LIMIT 5", Some("\nORDER BY q.Total DESC;")),
            ("ORDER BY [TOTAL], `id`", Some("\nORDER BY q.Total, q.id;")),
        ],
    );
}

#[test]
fn any_other_order_is_only_mentioned() {
    check(
        Engine::Postgres,
        &[
            ("ORDER BY Total", None), // folds to total, which is no column
            ("ORDER BY t.id", None),
            ("ORDER BY id, lower(name)", None),
            ("ORDER BY id + 1", None),
            ("ORDER BY -1", None),
            ("ORDER BY 4", None),
            ("ORDER BY 0", None),
            ("ORDER BY id USING >", None),
            ("ORDER BY name COLLATE \"C\"", None),
            ("ORDER BY created", None),
            ("ORDER BY U&\"id\"", None),
            ("ORDER BY id, (SELECT 1 LIMIT 1)", None),
        ],
    );
}

#[test]
fn mysql_reads_double_quotes_as_text() {
    let of = |by: &str| {
        order(
            Engine::Mysql,
            &format!("SELECT id, name, Total FROM t {by}"),
        )
    };
    assert_eq!(
        of("ORDER BY `total` DESC").as_deref(),
        Some("\nORDER BY q.`Total` DESC;")
    );
    assert_eq!(of("ORDER BY \"id\""), None);
    assert_eq!(of("ORDER BY 'id'"), None);
    // One word to MySQL, and no position.
    assert_eq!(of("ORDER BY 1DESC"), None);
}

#[test]
fn only_the_outermost_order_counts() {
    let pg = |sql: &str| order(Engine::Postgres, sql);
    assert_eq!(
        pg("SELECT id, row_number() OVER (ORDER BY name) FROM t").as_deref(),
        Some(";")
    );
    assert_eq!(
        pg("SELECT * FROM (SELECT * FROM t ORDER BY id) x").as_deref(),
        Some(";")
    );
    assert_eq!(
        pg("SELECT id FROM t UNION SELECT id FROM u ORDER BY id").as_deref(),
        Some("\nORDER BY q.id;")
    );
    assert_eq!(pg("(SELECT id FROM t ORDER BY id)"), None);
    assert_eq!(
        pg("(SELECT id FROM t) UNION (SELECT id FROM u) ORDER BY id"),
        None
    );
}

#[test]
fn an_order_by_a_name_two_columns_share_is_only_mentioned() {
    let columns = ["id", "a", "a"].map(|n| ColumnInfo::new(n, "int4", Some(23)));
    for by in ["a", "2"] {
        let sql = format!("SELECT id, a, a FROM t ORDER BY {by}");
        let text =
            add_to_query(Engine::Postgres, &sql, Writes::No, &columns, &[(0, "null")]).unwrap();
        assert!(
            text.contains(ORDER_LOST) && text.ends_with("IS NULL;"),
            "{by}: {text}"
        );
    }
}

#[test]
fn an_index_hint_for_the_order_is_no_order() {
    let hint = "SELECT id FROM t USE INDEX FOR ORDER BY (i)";
    let my = |sql: &str| order(Engine::Mysql, sql);
    assert_eq!(my(hint).as_deref(), Some(";"));
    assert_eq!(
        my(&format!("{hint} ORDER BY id DESC LIMIT 3")).as_deref(),
        Some("\nORDER BY q.`id` DESC;")
    );
    assert_eq!(
        my("SELECT id FROM t FORCE KEY FOR ORDER BY (i) ORDER BY id").as_deref(),
        Some("\nORDER BY q.`id`;")
    );
    // Here `for` is a column and the order is the query's own.
    assert_eq!(
        my("SELECT id FROM t GROUP BY t.for ORDER BY id").as_deref(),
        Some("\nORDER BY q.`id`;")
    );
}

#[test]
fn a_word_that_is_a_value_orders_by_no_column() {
    for (engine, word) in [
        (Engine::Postgres, "user"),
        (Engine::Postgres, "CURRENT_DATE"),
        (Engine::Mysql, "NULL"),
        (Engine::Sqlite, "current_time"),
    ] {
        let name = word.to_ascii_lowercase();
        let of = |by: &str| {
            let sql = format!("SELECT 1 FROM t ORDER BY {by}, id");
            order_over(engine, &["id", &name], &sql)
        };
        assert_eq!(of(word), None, "{engine:?}: {word}");
        assert!(of("2").is_some(), "{engine:?}: {word}");
    }
    // A name everywhere but on Postgres.
    let sql = "SELECT user FROM t ORDER BY user";
    let got = order_over(Engine::Mysql, &["user"], sql);
    assert_eq!(got.as_deref(), Some("\nORDER BY q.`user`;"));
}

/// The names and the rows, as text, that `sql` gives on `db`.
fn run(db: &Connection, sql: &str) -> (Vec<ColumnInfo>, Vec<String>) {
    let mut stmt = db.prepare(sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    let columns: Vec<_> = stmt
        .columns()
        .map(|c| ColumnInfo::new(c.name(), c.decl_type().unwrap_or(""), None))
        .collect();
    let rows = stmt
        .query_map([], |row| {
            let cells = (0..columns.len()).map(|i| Ok(format!("{:?}", row.get_ref(i)?)));
            Ok(cells.collect::<rusqlite::Result<Vec<_>>>()?.join(" "))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (columns, rows)
}

#[test]
fn a_repeated_order_gives_sqlites_rows_as_the_query_did() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT COLLATE NOCASE, b TEXT);
         INSERT INTO t VALUES (1, 'b', 'C'), (2, 'C', 'a'), (3, 'A', 'B'), (4, NULL, 'd');
         CREATE TABLE r (a TEXT);
         INSERT INTO r VALUES ('y'), ('z'), ('x');
         CREATE TABLE q (a INT);
         INSERT INTO q VALUES (2), (10), (1);
         CREATE TABLE u (id INT);
         INSERT INTO u VALUES (3), (1);",
    )
    .unwrap();
    for (sql, by) in [
        (
            "SELECT rowid, a AS rowid FROM t ORDER BY rowid",
            Some("q.rowid"),
        ),
        (
            "SELECT rowid, a AS rowid FROM t ORDER BY 1 DESC",
            Some("q.id DESC"),
        ),
        (
            "SELECT rowid, a AS rowid FROM t ORDER BY 2 DESC",
            Some("q.rowid DESC"),
        ),
        ("SELECT a, rowid, a AS rowid FROM r ORDER BY rowid", None),
        (
            "SELECT a, b FROM t ORDER BY a DESC NULLS FIRST",
            Some("q.a DESC NULLS FIRST"),
        ),
        (
            "SELECT b COLLATE NOCASE AS b FROM t ORDER BY b",
            Some("q.b"),
        ),
        (
            "SELECT b AS a, a AS b FROM t ORDER BY a, b",
            Some("q.a, q.b"),
        ),
        ("SELECT a FROM q ORDER BY a DESC", Some("q1.a DESC")),
        // The bare name is the column of `t` here, and the result shows the one of `u`.
        (
            "SELECT u.id, t.b FROM t LEFT JOIN u USING (id) ORDER BY id DESC",
            None,
        ),
        (
            "SELECT u.id, t.b FROM t NATURAL LEFT JOIN u ORDER BY id DESC",
            None,
        ),
        (
            "SELECT u.id, t.b FROM t LEFT JOIN u USING (id) ORDER BY 1, 2",
            Some("q.id, q.b"),
        ),
    ] {
        let (columns, rows) = run(&db, sql);
        // Only the rows without a value go, so beside them the order is all that can differ.
        let text = add_to_query(Engine::Sqlite, sql, Writes::No, &columns, &[(0, "!null")])
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let Some(by) = by else {
            assert!(text.contains(ORDER_LOST), "{text}");
            continue;
        };
        assert!(text.ends_with(&format!("\nORDER BY {by};")), "{text}");
        let kept: Vec<_> = rows
            .iter()
            .filter(|r| !r.starts_with("Null"))
            .cloned()
            .collect();
        assert_eq!(run(&db, &text).1, kept, "{text}");
    }
}

#[test]
fn a_name_sqlite_numbered_is_only_mentioned() {
    let over = |columns: &[&str]| {
        let sql = "SELECT 1 FROM t ORDER BY \"a:1\"";
        order_over(Engine::Sqlite, columns, sql)
    };
    assert_eq!(over(&["id", "a", "a", "a:1"]), None);
    assert_eq!(
        over(&["id", "a", "a:1"]).as_deref(),
        Some("\nORDER BY q.\"a:1\";")
    );
}
