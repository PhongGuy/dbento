//! A wrapped query finds the rows the field finds over the whole result, on every engine that
//! offers it, and each server finishes the query before it filters.
use crate::support::column_filter::{HOSTILE, hostile_rows, my_modes, set};
use crate::support::paging::{Typed, typed_rows};
use crate::support::{Cell, my_fixtures, pg_fixture, sqlite_fixture};
use dbento_core::{
    AddToQueryError, CellRef, CellTest, ColumnInfo, Engine, Limits, Session, SessionOptions,
    Writes, add_to_query, parse_column_filter, quote_ident,
};

mod names;
mod order;
mod shown;
mod types;

struct Whole {
    columns: Vec<ColumnInfo>,
    writes: Writes,
    rows: Vec<Vec<Typed>>,
}
async fn whole(s: &mut Session, sql: &str) -> Whole {
    let (columns, writes) = {
        let mut script = s.script(sql);
        let pending = script
            .next()
            .await
            .expect("a statement")
            .expect("it prepares");
        let writes = pending.classification().writes;
        let mut stream = pending.execute(Limits::default()).await.expect("it runs");
        while stream.next_batch().await.expect("a batch").is_some() {}
        (stream.columns().to_vec(), writes)
    };
    let rows = typed_rows(s, sql, None).await;
    Whole {
        columns,
        writes,
        rows,
    }
}
fn text(cell: &Cell) -> CellRef<'_> {
    match cell {
        Cell::Null => CellRef::Null,
        Cell::Text(t) => CellRef::Text(t),
        Cell::Bytes(b) => CellRef::Bytes(b),
    }
}
fn cells(rows: Vec<Vec<Typed>>) -> Vec<Vec<Cell>> {
    let mut rows: Vec<Vec<Cell>> = rows
        .into_iter()
        .map(|r| r.into_iter().map(|t| t.cell).collect())
        .collect();
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}
fn at(w: &Whole, name: &str) -> usize {
    w.columns
        .iter()
        .position(|c| c.name() == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}
/// The rows the field finds over all of `w`, sorted.
fn field(engine: Engine, w: &Whole, col: usize, filter: &str) -> Vec<Vec<Cell>> {
    let test = parse_column_filter(filter).unwrap().unwrap();
    let test = CellTest::new(&test, &w.columns[col], Some(engine)).unwrap();
    let rows = w
        .rows
        .iter()
        .filter(|r| test.passes(text(&r[col].cell), r[col].number));
    cells(rows.cloned().collect())
}
fn wrapped_text(engine: Engine, sql: &str, w: &Whole, col: usize, filter: &str) -> String {
    add_to_query(engine, sql, w.writes, &w.columns, &[(col, filter)])
        .unwrap_or_else(|e| panic!("{sql} [{filter}]: {e}"))
}
async fn wrapped(
    s: &mut Session,
    engine: Engine,
    sql: &str,
    name: &str,
    filter: &str,
) -> Vec<Vec<Cell>> {
    let w = whole(s, sql).await;
    let text = wrapped_text(engine, sql, &w, at(&w, name), filter);
    cells(typed_rows(s, &text, None).await)
}
/// Asserts that each case finds the field's rows, and that the filter leaves some rows and drops
/// some, so that no case passes by finding all or nothing.
async fn agree(s: &mut Session, engine: Engine, label: &str, cases: &[(&str, &str, &str)]) {
    for (sql, name, filter) in cases {
        let w = whole(s, sql).await;
        let col = at(&w, name);
        let want = field(engine, &w, col, filter);
        let wrapped = wrapped_text(engine, sql, &w, col, filter);
        let got = cells(typed_rows(s, &wrapped, None).await);
        assert_eq!(got, want, "{label} {name} [{filter}]: {wrapped}");
        assert!(
            !got.is_empty() && got.len() < w.rows.len(),
            "{label} {name} [{filter}] tells nothing"
        );
    }
}
/// A query, a column, its filter, then the first cells the database and the field find.
type Differs<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);
/// Asserts the first cells the wrap finds where it differs from the field by design.
async fn differ(s: &mut Session, engine: Engine, label: &str, cases: &[Differs<'_>]) {
    let firsts = |rows: Vec<Vec<Cell>>| -> Vec<String> {
        rows.into_iter()
            .map(|mut r| match r.remove(0) {
                Cell::Text(t) => t,
                other @ (Cell::Null | Cell::Bytes(_)) => panic!("the first cell is {other:?}"),
            })
            .collect()
    };
    for (sql, name, filter, database, loaded) in cases {
        let w = whole(s, sql).await;
        let found = field(engine, &w, at(&w, name), filter);
        assert_eq!(firsts(found), *loaded, "{label} field {name} [{filter}]");
        let got = wrapped(s, engine, sql, name, filter).await;
        assert_eq!(firsts(got), *database, "{label} wrap {name} [{filter}]");
    }
}
/// Asserts that the wrap and the field both find the rows with these first cells.
async fn finds(
    s: &mut Session,
    engine: Engine,
    label: &str,
    cases: &[(&str, &str, &str, &[&str])],
) {
    let cases: Vec<Differs<'_>> = cases
        .iter()
        .map(|(sql, name, filter, ids)| (*sql, *name, *filter, *ids, *ids))
        .collect();
    differ(s, engine, label, &cases).await;
}
/// Asserts that about a tenth of 6,000 rows come back and that each shows the value asked for.
async fn random_is_settled(s: &mut Session, engine: Engine, label: &str, sql: &str) {
    let w = whole(s, sql).await;
    assert_eq!(w.rows.len(), 6_000, "{label}");
    let col = at(&w, "r");
    let got = typed_rows(s, &wrapped_text(engine, sql, &w, col, "=5"), None).await;
    assert!(
        (400..=800).contains(&got.len()),
        "{label}: {} rows for {sql}",
        got.len()
    );
    assert!(
        got.iter().all(|r| r[col].cell == Cell::Text("5".into())),
        "{label}: {sql}"
    );
}

const PG: &str = "CREATE TABLE t(id int, name text, a numeric, b numeric, ok bool, d date, ts timestamp, \
      tm time, span interval, u uuid); \
    INSERT INTO t VALUES \
      (1, 'ann', 1, 3, true, '2026-12-28', '2026-12-28 00:00', '14:30', '24:00:00', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'), \
      (2, 'Bob', 5, 2, false, '2025-01-01', '2026-12-28 14:30:05', '09:00', '1 day', '00000000-0000-0000-0000-000000000000'), \
      (3, 'joanna', 7, 2, NULL, NULL, NULL, NULL, NULL, NULL), \
      (12, NULL, 9, 4, true, '2027-01-01', '2027-01-01 00:00', '14:31', '2 days', NULL); \
    CREATE VIEW v_rand AS SELECT g AS id, floor(random() * 10)::int AS r FROM generate_series(1, 6000) g; \
    CREATE VIEW v_group AS SELECT span, count(*) AS n FROM t WHERE id < 3 GROUP BY span; \
    CREATE VIEW v_part AS SELECT id, a / b AS r FROM t; \
    CREATE TABLE hostile(id int PRIMARY KEY, t text);";

#[tokio::test]
async fn postgres_finds_what_the_field_finds() {
    let fx = pg_fixture("").await;
    let c = fx.db.admin().await;
    c.batch_execute(PG).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let e = Engine::Postgres;
    let all = "SELECT * FROM t";
    agree(
        &mut s,
        e,
        "pg",
        &[
            (all, "id", "1"),
            (all, "id", ">=3"),
            (all, "id", "!=2"),
            (all, "name", "ANN"),
            (all, "name", "null"),
            (all, "name", "!null"),
            (all, "name", "=ann"),
            (all, "a", "5"),
            (all, "ok", "yes"),
            (all, "ok", "!=true"),
            (all, "d", ">2026-01-01"),
            (all, "ts", "=2026-12-28"),
            (all, "ts", "2026-12-28"),
            (all, "u", "a0ee"),
            ("SELECT id FROM t ORDER BY id DESC LIMIT 2;", "id", "3"),
            (
                "SELECT id FROM t UNION ALL SELECT id + 1 FROM t -- twice",
                "id",
                "2",
            ),
            ("SELECT ok, count(*) AS n FROM t GROUP BY ok", "n", ">1"),
            (
                "WITH x AS (SELECT id, name FROM t) SELECT name, id FROM x",
                "id",
                "<3",
            ),
            (
                "SELECT DISTINCT ON (ok) ok, id FROM t ORDER BY ok, id",
                "id",
                ">1",
            ),
            ("SELECT id, a / b AS r FROM t", "r", "=2.5000000000000000"),
            ("VALUES (1, 'x'), (2, 'y')", "column1", "2"),
            ("TABLE t", "id", "2"),
            ("SELECT id AS \"a \"\"b\" FROM t", "a \"b", "2"),
        ],
    )
    .await;
    differ(
        &mut s,
        e,
        "pg",
        &[
            (all, "tm", "=14:30", &["1"], &[]),
            // These match by value, however it is written.
            (all, "u", "=a0eebc999c0b4ef8bb6d6bb9bd380a11", &["1"], &[]),
            (
                "SELECT 1 AS id, inet '10.0.0.1' AS ip",
                "ip",
                "=10.0.0.1/32",
                &["1"],
                &[],
            ),
            (
                "SELECT 1 AS id, float4 '0.1' AS f",
                "f",
                "=0.10000000149",
                &["1"],
                &[],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn postgres_finishes_the_query_before_it_filters() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(PG).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let e = Engine::Postgres;
    for sql in [
        "SELECT * FROM v_rand",
        "SELECT g AS id, floor(random() * 10)::int AS r FROM generate_series(1, 6000) g",
    ] {
        random_is_settled(&mut s, e, "pg", sql).await;
    }
    for sql in [
        "SELECT * FROM v_group",
        "SELECT span, count(*) AS n FROM t WHERE id < 3 GROUP BY span",
        "SELECT DISTINCT ON (span) span, id FROM t WHERE id < 3 ORDER BY span, id",
    ] {
        // `24:00:00` and `1 day` are one group, shown as the first.
        assert_eq!(whole(&mut s, sql).await.rows.len(), 1, "{sql}");
        assert_eq!(
            wrapped(&mut s, e, sql, "span", "day").await,
            Vec::<Vec<Cell>>::new(),
            "{sql}"
        );
    }
    let quotient = &[("SELECT * FROM v_part", "r", "=0.33333333333333333333")];
    agree(&mut s, e, "pg", quotient).await;
}

const LITE: &str = "CREATE TABLE t(id INTEGER, name TEXT, code TEXT, a INTEGER, b REAL, ok BOOLEAN, d DATE, ts DATETIME, x BLOB); \
    INSERT INTO t VALUES \
      (1, 'ann', '3', 1, 3.0, 1, '2026-12-28', '2026-12-28 00:00:00', x'01'), \
      (2, 'Bob', '10', 5, 2.0, 0, '2025-01-01', '2026-12-28T14:30:05', NULL), \
      (3, 'joanna', '05', 7, 2.0, NULL, NULL, NULL, NULL), \
      (12, NULL, '9', 9, 4.0, 1, '2027-01-01', '2027-01-01 00:00:00', NULL); \
    CREATE TABLE nc(name TEXT COLLATE NOCASE, id INTEGER); \
    INSERT INTO nc VALUES ('ab', 1), ('AB', 2), ('c', 3); \
    CREATE TABLE rt(name TEXT COLLATE RTRIM); INSERT INTO rt VALUES ('ab'), ('ab  '), ('abc'); \
    CREATE VIEW v_rand AS WITH RECURSIVE g(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM g WHERE id < 6000) \
      SELECT id, abs(random()) % 10 AS r FROM g; \
    CREATE VIEW v_group AS SELECT name, count(*) AS n FROM nc GROUP BY name; \
    CREATE VIEW v_part AS SELECT id, a / b AS r FROM t; \
    CREATE VIEW v_union(n) AS SELECT code FROM t UNION ALL SELECT id FROM t; \
    CREATE TABLE mixed(id INTEGER, v); INSERT INTO mixed VALUES (1, x'6162'), (2, 'ab'), (3, 5); \
    CREATE TABLE hostile(id INTEGER PRIMARY KEY, t TEXT);";

#[tokio::test]
async fn sqlite_finds_what_the_field_finds() {
    let fx = sqlite_fixture(LITE, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let e = Engine::Sqlite;
    let all = "SELECT * FROM t";
    agree(
        &mut s,
        e,
        "sqlite",
        &[
            (all, "id", "1"),
            (all, "id", ">=3"),
            (all, "name", "ANN"),
            (all, "name", "null"),
            (all, "code", "=10"),
            (all, "ok", "=1"),
            (all, "d", "=2026-12-28"),
            (all, "d", ">2026-01-01"),
            (all, "x", "null"),
            ("SELECT id FROM t ORDER BY id DESC LIMIT 2;", "id", "3"),
            (
                "SELECT id FROM t UNION ALL SELECT abs(id) FROM t",
                "id",
                "2",
            ),
            ("SELECT id FROM t UNION SELECT a FROM t", "id", ">5"),
            ("SELECT ok FROM t UNION ALL SELECT 1", "ok", "=1"),
            ("SELECT ok, count(*) AS n FROM t GROUP BY ok", "n", ">1"),
            ("SELECT a / b AS r, id FROM t", "r", "=2.5"),
            ("SELECT * FROM v_part", "r", "=2.5"),
            ("SELECT id, id, name FROM t", "name", "Bob"),
            ("SELECT id AS \"a \"\"b\" FROM t", "a \"b", "2"),
            ("SELECT name AS c FROM t UNION ALL SELECT 5", "c", "=5"),
        ],
    )
    .await;
    differ(
        &mut s,
        e,
        "sqlite",
        &[
            // Every text comes after every number, where the field reads '10' and '9' as numbers.
            (
                "SELECT CAST(id AS TEXT) AS c FROM t",
                "c",
                ">2",
                &["1", "12", "2", "3"],
                &["12", "3"],
            ),
            (
                "SELECT n FROM v_union",
                "n",
                ">5",
                &["05", "10", "12", "3", "9"],
                &["10", "12", "9"],
            ),
            ("SELECT code || '' AS c FROM t", "c", "=5", &[], &["05"]),
            (
                "SELECT id, ts FROM t",
                "ts",
                ">2026-12-28",
                &["12", "2"],
                &["1", "12", "2"],
            ),
            ("SELECT * FROM nc", "name", "=ab", &["AB", "ab"], &["ab"]),
            ("SELECT * FROM rt", "name", "=ab", &["ab  ", "ab"], &["ab"]),
            (
                "SELECT 'É' AS c UNION ALL SELECT 'x'",
                "c",
                "é",
                &[],
                &["É"],
            ),
            // Stored bytes take part in the database, and the field passes them over.
            ("SELECT * FROM mixed", "v", "ab", &["1", "2"], &["2"]),
            (
                "SELECT * FROM mixed",
                "v",
                "!=zz",
                &["1", "2", "3"],
                &["2", "3"],
            ),
            ("SELECT * FROM mixed", "v", "!=5", &["1", "2"], &["2"]),
        ],
    )
    .await;
}

#[tokio::test]
async fn sqlite_refuses_an_infinity() {
    let fx = sqlite_fixture(
        "CREATE TABLE r(id INTEGER, r REAL); INSERT INTO r VALUES (1, 9e999), (2, 5);",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let w = whole(&mut s, "SELECT * FROM r").await;
    for filter in ["=inf", ">-inf"] {
        let got = add_to_query(
            Engine::Sqlite,
            "SELECT * FROM r",
            w.writes,
            &w.columns,
            &[(1, filter)],
        );
        assert!(
            matches!(got, Err(AddToQueryError::Column { .. })),
            "{filter}: {got:?}"
        );
    }
}

#[tokio::test]
async fn sqlite_finishes_the_query_before_it_filters() {
    let fx = sqlite_fixture(LITE, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let e = Engine::Sqlite;
    for sql in [
        "SELECT * FROM v_rand",
        "WITH RECURSIVE g(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM g WHERE id < 6000) \
         SELECT id, abs(random()) % 10 AS r FROM g",
    ] {
        random_is_settled(&mut s, e, "sqlite", sql).await;
    }
    for sql in [
        "SELECT * FROM v_group",
        "SELECT name, count(*) AS n FROM nc GROUP BY name",
    ] {
        let got = wrapped(&mut s, e, sql, "n", "2").await;
        assert_eq!(got.len(), 1, "{sql}: the group keeps both its rows");
    }
}

const MY: &str = "CREATE TABLE t (id INT, name VARCHAR(20) COLLATE utf8mb4_unicode_ci, tag VARCHAR(20) COLLATE utf8mb4_bin, \
      a INT, b INT, u BIGINT UNSIGNED, d DATE, ts DATETIME, tm TIME, y YEAR, dbl DOUBLE) ENGINE=InnoDB; \
    INSERT INTO t VALUES \
      (1, 'Strasse', 'ann', 1, 3, 18446744073709551615, '2026-12-28', '2026-12-28 00:00:00', '14:30:00', 2026, 0.1), \
      (2, 'Straße', 'Bob', 5, 2, 5, '2025-01-01', '2026-12-28 14:30:05', '09:00:00', 2025, 1e300), \
      (3, 'x', 'joanna', 7, 2, 1, NULL, NULL, NULL, NULL, NULL), \
      (12, NULL, NULL, 9, 4, 0, '2027-01-01', '2027-01-01 00:00:00', '14:31:00', 1999, 3); \
    CREATE TABLE d10 (a INT) ENGINE=InnoDB; INSERT INTO d10 VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9); \
    CREATE TABLE big (id INT PRIMARY KEY) ENGINE=InnoDB; \
    INSERT INTO big SELECT w.a*1000 + x.a*100 + y.a*10 + z.a FROM d10 w, d10 x, d10 y, d10 z WHERE w.a < 6; \
    CREATE VIEW v_rand AS SELECT id, floor(rand() * 10) AS r FROM big; \
    CREATE VIEW v_group AS SELECT name, count(*) AS n FROM t WHERE id < 3 GROUP BY name; \
    CREATE VIEW v_part AS SELECT id, a / b AS r FROM t; \
    CREATE TABLE hostile (id INT PRIMARY KEY, t VARCHAR(40) COLLATE utf8mb4_bin NOT NULL) ENGINE=InnoDB;";

#[tokio::test(flavor = "multi_thread")]
async fn mysql_and_mariadb_find_what_the_field_finds() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let e = Engine::Mysql;
        let all = "SELECT * FROM t";
        agree(
            &mut s,
            e,
            &label,
            &[
                (all, "id", "1"),
                (all, "id", ">=3"),
                (all, "u", "18446744073709551615"),
                (all, "tag", "=ann"),
                (all, "tag", "null"),
                (all, "d", ">2026-01-01"),
                (all, "ts", "=2026-12-28"),
                (all, "y", "2026"),
                (all, "dbl", "0.1"),
                ("SELECT id FROM t ORDER BY id DESC LIMIT 2;", "id", "3"),
                (
                    "(SELECT id FROM t) UNION ALL (SELECT id + 1 FROM t) # twice",
                    "id",
                    "2",
                ),
                (
                    "SELECT y > 2000 AS late, count(*) AS n FROM t GROUP BY late",
                    "n",
                    ">1",
                ),
                (
                    "WITH x AS (SELECT id, tag FROM t) SELECT tag, id FROM x",
                    "id",
                    "<3",
                ),
                // Shown as 0.3333 and stored nowhere.
                ("SELECT id, a / b AS r FROM t", "r", "=0.3333"),
                ("SELECT id, a / b AS r FROM t", "r", "<=0.3333"),
                (
                    "SELECT * FROM (SELECT id, a / b AS r FROM t) d",
                    "r",
                    "=0.3333",
                ),
                ("SELECT * FROM v_part", "r", "=0.3333"),
                ("SELECT id AS `a ``b` FROM t", "a `b", "2"),
            ],
        )
        .await;
        differ(
            &mut s,
            e,
            &label,
            &[
                (
                    "SELECT id, name FROM t",
                    "name",
                    "=STRASSE",
                    &["1", "2"],
                    &[],
                ),
                // By collation `ß` is `ss` and case does not count; by bytes small letters are last.
                (
                    "SELECT id, name FROM t",
                    "name",
                    ">STRASSE",
                    &["3"],
                    &["1", "2", "3"],
                ),
                ("SELECT id, tag FROM t", "tag", "ANN", &[], &["1", "3"]),
                ("SELECT id, tm FROM t", "tm", "=14:30", &["1"], &[]),
            ],
        )
        .await;
        if label.starts_with("mariadb") {
            fx.exec(
                "CREATE TABLE addresses (id INT, u UUID, four INET4, six INET6) ENGINE=InnoDB; \
                INSERT INTO addresses VALUES \
                  (1, '00000000-0000-1000-8000-000000000001', '10.0.0.10', '::2'), \
                  (2, '10000000-0000-1000-8000-000000000000', '9.0.0.1', '::10')",
            )
            .await;
            // The result calls all three CHAR, so both sides order their letters.
            let all = "SELECT * FROM addresses";
            let w = whole(&mut s, all).await;
            assert!(
                w.columns[1..].iter().all(|c| c.type_name() == "CHAR"),
                "{:?}",
                w.columns
            );
            finds(
                &mut s,
                e,
                &label,
                &[
                    (all, "four", ">10.0.0.9", &["2"]),
                    (all, "six", ">::2", &[]),
                    (all, "u", ">00000000-0000-1000-8000-000000000001", &["2"]),
                ],
            )
            .await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_and_mariadb_finish_the_query_before_they_filter() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let e = Engine::Mysql;
        for sql in [
            "SELECT * FROM v_rand",
            "SELECT id, floor(rand() * 10) AS r FROM big",
        ] {
            random_is_settled(&mut s, e, &label, sql).await;
        }
        for sql in [
            "SELECT * FROM v_group",
            "SELECT name, count(*) AS n FROM t WHERE id < 3 GROUP BY name",
            "SELECT DISTINCT name FROM t WHERE id < 3",
        ] {
            let w = whole(&mut s, sql).await;
            assert_eq!(
                w.rows.len(),
                1,
                "{label} {sql}: both spellings are one group"
            );
            // The search for the spelling the group does not show finds nothing.
            let shown = match &w.rows[0][0].cell {
                Cell::Text(t) => t.clone(),
                other @ (Cell::Null | Cell::Bytes(_)) => panic!("{other:?}"),
            };
            let hidden = if shown.contains('ß') { "ss" } else { "ß" };
            assert_eq!(
                wrapped(&mut s, e, sql, "name", hidden).await,
                Vec::<Vec<Cell>>::new(),
                "{label} {sql}"
            );
        }
        let counted = "SELECT id, name, count(*) OVER (PARTITION BY name) AS n FROM t WHERE id < 3";
        let got = wrapped(&mut s, e, counted, "name", "ß").await;
        assert_eq!(got.len(), 1, "{label}");
        assert_eq!(
            got[0][2],
            Cell::Text("2".into()),
            "{label}: the count is of the whole group"
        );
    }
}

/// Asserts that a column named by each hostile text is filtered as itself, or refused.
async fn hostile_names(s: &mut Session, engine: Engine, label: &str) {
    for name in HOSTILE {
        let sql = format!(
            "SELECT id AS {} FROM hostile WHERE id < 2",
            quote_ident(engine, name)
        );
        let w = whole(s, &sql).await;
        match add_to_query(engine, &sql, w.writes, &w.columns, &[(0, "=1")]) {
            Ok(q) => {
                let got = cells(typed_rows(s, &q, None).await);
                assert_eq!(got, [[Cell::Text("1".into())]], "{label} {name:?}: {q}");
            }
            Err(e) => assert!(
                matches!(e, AddToQueryError::Unreadable),
                "{label} {name:?}: {e}"
            ),
        }
    }
}

/// Asserts that every hostile text finds its own row through a wrap.
async fn hostile(s: &mut Session, engine: Engine, label: &str) {
    let sql = "SELECT id, t FROM hostile";
    let w = whole(s, sql).await;
    assert_eq!(w.rows.len(), HOSTILE.len(), "{label}: every text is a row");
    for (i, text) in HOSTILE.iter().enumerate() {
        let wrapped = wrapped_text(engine, sql, &w, 1, &format!("=\"{text}\""));
        let got = cells(typed_rows(s, &wrapped, None).await);
        let ids: Vec<_> = got.iter().map(|r| r[0].clone()).collect();
        assert_eq!(
            ids,
            [Cell::Text(i.to_string())],
            "{label} {text}: {wrapped}"
        );
    }
}

#[tokio::test]
async fn hostile_texts_stay_values() {
    let fx = pg_fixture("").await;
    let c = fx.db.admin().await;
    c.batch_execute(PG).await.unwrap();
    c.batch_execute(&hostile_rows(|h| format!("convert_from('\\x{h}', 'UTF8')")))
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    hostile(&mut s, Engine::Postgres, "pg").await;
    hostile_names(&mut s, Engine::Postgres, "pg").await;
    set(&mut s, "SET standard_conforming_strings = off").await;
    hostile(&mut s, Engine::Postgres, "pg, backslash escapes").await;
    let setup = format!(
        "{LITE} {}",
        hostile_rows(|h| format!("CAST(x'{h}' AS TEXT)"))
    );
    let fx = sqlite_fixture(&setup, "");
    let mut s = fx.session(SessionOptions::default()).await;
    hostile(&mut s, Engine::Sqlite, "sqlite").await;
    hostile_names(&mut s, Engine::Sqlite, "sqlite").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_texts_stay_values_in_every_sql_mode() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        fx.exec(&hostile_rows(|h| format!("CONVERT(X'{h}' USING utf8mb4)")))
            .await;
        for mode in my_modes(&label) {
            let mut s = fx.session(SessionOptions::default()).await;
            set(&mut s, &format!("SET SESSION sql_mode = '{mode}'")).await;
            let label = format!("{label} [{mode}]");
            hostile(&mut s, Engine::Mysql, &label).await;
            hostile_names(&mut s, Engine::Mysql, &label).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrap_of_a_wrap_of_a_wrap_still_runs() {
    async fn thrice(s: &mut Session, engine: Engine, label: &str) {
        let mut sql = "SELECT id, a FROM t ORDER BY id".to_owned();
        for filter in [">1", "<12", "!=2"] {
            let w = whole(s, &sql).await;
            sql = wrapped_text(engine, &sql, &w, 0, filter);
        }
        let rows = typed_rows(s, &sql, None).await;
        assert_eq!(rows.len(), 1, "{label}: {sql}");
        assert_eq!(rows[0][0].cell, Cell::Text("3".into()), "{label}");
    }
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(PG).await.unwrap();
    thrice(
        &mut fx.session(SessionOptions::default()).await,
        Engine::Postgres,
        "pg",
    )
    .await;
    let fx = sqlite_fixture(LITE, "");
    thrice(
        &mut fx.session(SessionOptions::default()).await,
        Engine::Sqlite,
        "sqlite",
    )
    .await;
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        thrice(
            &mut fx.session(SessionOptions::default()).await,
            Engine::Mysql,
            &label,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_order_holds_over_many_rows() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        fx.exec("CREATE TABLE many (id INT PRIMARY KEY, k INT) ENGINE=InnoDB; \
            INSERT INTO many SELECT b.id * 4 + d.a, (b.id * 7919) % 10007 FROM big b, d10 d WHERE d.a < 4").await;
        let mut s = fx.session(SessionOptions::default()).await;
        let sql = "SELECT id, k FROM many ORDER BY k DESC, id";
        let w = whole(&mut s, sql).await;
        assert_eq!(w.rows.len(), 24_000);
        let text = wrapped_text(Engine::Mysql, sql, &w, 1, ">10");
        let got = typed_rows(&mut s, &text, None).await;
        let want: Vec<_> = w
            .rows
            .iter()
            .filter(|r| matches!(&r[1].cell, Cell::Text(k) if k.parse::<i64>().unwrap() > 10))
            .cloned()
            .collect();
        assert!(got == want, "{label}: the rows or their order differ");
    }
}
