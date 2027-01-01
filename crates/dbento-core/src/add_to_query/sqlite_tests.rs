//! Wrapped queries run on a real SQLite, which may name a derived column otherwise than the result.
use rusqlite::Connection;
use rusqlite::types::Value;

use super::{AddToQueryError as Refused, add_to_query};
use crate::{ColumnInfo, Engine, Writes};

fn open(setup: &str) -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(setup).unwrap();
    db
}

/// A query's columns as SQLite reports them, and its rows.
fn run(db: &Connection, sql: &str) -> rusqlite::Result<(Vec<ColumnInfo>, Vec<Vec<Value>>)> {
    let mut stmt = db.prepare(sql)?;
    let columns: Vec<_> = stmt
        .columns()
        .map(|c| ColumnInfo::new(c.name(), c.decl_type().unwrap_or(""), None))
        .collect();
    let rows = stmt
        .query_map([], |row| (0..columns.len()).map(|i| row.get(i)).collect())?
        .collect::<Result<_, _>>()?;
    Ok((columns, rows))
}

fn names(columns: &[ColumnInfo]) -> Vec<&str> {
    columns.iter().map(ColumnInfo::name).collect()
}

/// `sql`, whose columns are asked of `db`, wrapped with `text` on the column at `index`.
fn wrap(db: &Connection, sql: &str, index: usize, text: &str) -> Result<String, Refused> {
    let (columns, _) = run(db, sql).unwrap();
    add_to_query(Engine::Sqlite, sql, Writes::No, &columns, &[(index, text)])
}

fn shown(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Integer(n) => n.to_string(),
        Value::Real(n) => n.to_string(),
        Value::Text(s) => s.clone(),
        Value::Blob(_) => panic!("no bytes here"),
    }
}

/// Filters each column of `sql` by each value it holds: every time the rows with that value in
/// that column must come back, under the same names.
fn every_column_filters_itself(db: &Connection, sql: &str) {
    let (columns, rows) = run(db, sql).unwrap();
    assert!(!rows.is_empty(), "{sql}");
    for index in 0..columns.len() {
        for row in &rows {
            let text = wrap(db, sql, index, &format!("={}", shown(&row[index])))
                .unwrap_or_else(|e| panic!("{sql}, column {index}: {e}"));
            let (got_columns, got) = run(db, &text).unwrap_or_else(|e| panic!("{e}: {text}"));
            let want: Vec<_> = rows
                .iter()
                .filter(|r| r[index] == row[index])
                .cloned()
                .collect();
            assert_eq!(got, want, "{text}");
            assert_eq!(names(&got_columns), names(&columns), "{text}");
        }
    }
}

const TABLES: &str = "
    CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, n);
    INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 2), (3, 'z', 3);
    CREATE TABLE u (a TEXT);
    INSERT INTO u VALUES ('y'), ('x');
    CREATE TABLE q (a TEXT, b TEXT);
    INSERT INTO q VALUES ('x', 'y'), ('y', 'x');
    CREATE TABLE q1 (a TEXT);
    INSERT INTO q1 VALUES ('y');
    CREATE VIEW over_q AS SELECT a, b FROM q;";

#[test]
fn a_filter_tests_the_column_of_the_result() {
    let db = open(TABLES);
    for sql in [
        "SELECT t.a COLLATE NOCASE, u.a FROM t, u",
        "SELECT rowid, a AS rowid FROM t",
        "SELECT \"zz\", a AS zz FROM t",
        "SELECT n, n + 1 FROM t",
        "SELECT n + 1, n FROM t",
        "SELECT a, count(*) FROM u GROUP BY a",
        "SELECT a AS \"a\"\"b\", n AS \"[c]\" FROM t",
        "VALUES (1, 2), (2, 1)",
    ] {
        every_column_filters_itself(&db, sql);
    }
}

#[test]
fn the_name_of_the_new_level_hides_nothing_of_the_query() {
    let db = open(TABLES);
    for (sql, level) in [
        ("SELECT a, b FROM q", "q1"),
        ("SELECT a, b FROM Q", "q1"),
        ("SELECT a, b FROM [Q]", "q1"),
        ("SELECT a, b FROM `q`", "q1"),
        ("SELECT a, b FROM 'q'", "q1"),
        ("SELECT x.a, x.b FROM \"q\" AS x, q1", "q2"),
        ("WITH q AS (SELECT a, n FROM t) SELECT a, n FROM q", "q1"),
        ("SELECT a AS q, n FROM t -- q1", "q1"),
        ("SELECT a, n FROM t", "q"),
        // The view reads the table, whatever the query around it calls its own levels.
        ("SELECT a, b FROM over_q", "q"),
    ] {
        every_column_filters_itself(&db, sql);
        let text = wrap(&db, sql, 0, "=x").unwrap();
        assert!(text.contains(&format!("\nWITH {level}(")), "{text}");
        assert!(
            text.contains(&format!("\nSELECT * FROM {level}\nWHERE CAST({level}.")),
            "{text}"
        );
    }
}

#[test]
fn a_wrapped_query_wraps_again() {
    let db = open(TABLES);
    let mut sql = "SELECT rowid, a AS rowid, n FROM t".to_owned();
    for (index, text) in [(2, "!=10"), (1, "!=z"), (0, "=2")] {
        sql = wrap(&db, &sql, index, text).unwrap();
        every_column_filters_itself(&db, &sql);
    }
    let (columns, rows) = run(&db, &sql).unwrap();
    assert_eq!(names(&columns), ["id", "rowid", "n"]);
    let row = [
        Value::Integer(2),
        Value::Text("y".to_owned()),
        Value::Integer(2),
    ];
    assert_eq!(rows, [row]);
}

#[test]
fn names_that_are_not_filtered_may_be_empty_or_many() {
    let db = open(TABLES);
    let text = wrap(&db, "SELECT 7 AS \"\", a FROM t", 1, "=y").unwrap();
    let row = [Value::Integer(7), Value::Text("y".to_owned())];
    assert_eq!(run(&db, &text).unwrap().1, [row]);
    assert_eq!(
        wrap(&db, "SELECT 7 AS \"\", a FROM t", 0, "=7"),
        Err(Refused::NoName)
    );

    let many: Vec<_> = (0..2000).map(|i| format!("{i} AS c{i}")).collect();
    let sql = format!("SELECT {}", many.join(", "));
    for (text, rows) in [("=1999", 1), ("=1998", 0)] {
        let text = wrap(&db, &sql, 1999, text).unwrap();
        assert_eq!(run(&db, &text).unwrap().1.len(), rows);
    }
}

#[test]
fn a_name_sqlite_changes_is_refused() {
    let db = open(TABLES);
    let renamed = |column: &str| {
        Err(Refused::Renamed {
            column: column.to_owned(),
        })
    };
    assert_eq!(
        wrap(&db, "SELECT true, 1 AS column1", 1, "=1"),
        renamed("true")
    );
    assert_eq!(
        wrap(&db, "SELECT a, FALSE FROM t", 0, "=x"),
        renamed("FALSE")
    );
    assert_eq!(
        wrap(&db, "SELECT a AS \"True\" FROM t", 0, "=x"),
        renamed("True")
    );
    let twice = "SELECT 1 AS a, 2 AS a, 3 AS \"a:1\"";
    let refused = Err(Refused::Duplicate {
        column: "a:1".to_owned(),
    });
    assert_eq!(wrap(&db, twice, 2, "=3"), refused);
}

#[test]
fn a_table_changed_since_the_run_is_an_error_or_keeps_the_old_names() {
    let db = open("CREATE TABLE t (a, b); INSERT INTO t VALUES ('x', 'y');");
    let text = wrap(&db, "SELECT * FROM t", 0, "=x").unwrap();
    assert_eq!(run(&db, &text).unwrap().1.len(), 1);
    db.execute_batch("ALTER TABLE t DROP COLUMN a").unwrap();
    assert!(run(&db, &text).is_err());
    // As many columns as before: the names stand over what is there now, which cannot be seen.
    db.execute_batch("ALTER TABLE t ADD COLUMN c DEFAULT 'x'")
        .unwrap();
    assert!(run(&db, &text).unwrap().1.is_empty());
    let text = text.replace("'x'", "'y'");
    let (columns, rows) = run(&db, &text).unwrap();
    assert_eq!(names(&columns), ["a", "b"]);
    let row = [Value::Text("y".to_owned()), Value::Text("x".to_owned())];
    assert_eq!(rows, [row]);
}

#[test]
fn random_names_never_filter_another_column() {
    // A plain linear generator, so every run asks the same lists.
    let mut state = 0x2545_f491u64;
    let mut pick = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(state >> 33).unwrap() % n
    };
    const NAMES: [&str; 8] = ["a", "A", "a:1", "rowid", "q", "column1", "", "a\"b'c"];
    let db = open("");
    for i in 0..6 {
        db.execute_batch(&format!(
            "CREATE TABLE t{i} (id INTEGER PRIMARY KEY, a, q);
             INSERT INTO t{i} VALUES (1{i}, 2{i}, 3{i});"
        ))
        .unwrap();
    }
    let (mut accepted, mut refused) = (0, 0);
    for _ in 0..1500 {
        let count = 1 + pick(6);
        // No two terms have the same value, so a test of the wrong column finds no row.
        let terms: Vec<_> = (0..count)
            .map(|i| match pick(8) {
                0 => format!("t{i}.a COLLATE NOCASE"),
                1 => format!("t{i}.rowid"),
                2 => format!("t{i}.q"),
                3 => format!("\"s{i}\""),
                _ => format!("4{i} AS \"{}\"", NAMES[pick(8)].replace('"', "\"\"")),
            })
            .collect();
        let tables: Vec<_> = (0..count).map(|i| format!("t{i}")).collect();
        let sql = format!("SELECT {} FROM {}", terms.join(", "), tables.join(", "));
        let (_, rows) = run(&db, &sql).unwrap();
        for (index, value) in rows[0].iter().enumerate() {
            match wrap(&db, &sql, index, &format!("={}", shown(value))) {
                Ok(text) => {
                    accepted += 1;
                    let got = run(&db, &text).unwrap_or_else(|e| panic!("{e}: {text}"));
                    assert_eq!(got.1, rows, "{text}");
                }
                Err(Refused::Duplicate { .. } | Refused::NoName) => refused += 1,
                Err(e) => panic!("{sql}: {e}"),
            }
        }
    }
    assert!(accepted > 1000 && refused > 500, "{accepted} {refused}");
}
