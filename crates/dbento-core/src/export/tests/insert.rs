use super::{batch, copy_fixture, copy_text, untyped};
use crate::export::{ExportFormat, InsertTarget};
use crate::{CellRef, ColumnInfo, Engine, RelationRef};

/// Every result column written under its own name into `schema.table`.
fn insert(engine: Engine, schema: &str, table: &str, cols: &[ColumnInfo]) -> ExportFormat {
    let names = cols.iter().map(|c| Some(c.name().to_owned())).collect();
    ExportFormat::Insert(InsertTarget::new(engine, RelationRef::new(schema, table), names).unwrap())
}

#[test]
fn each_engine_writes_its_own_literals_and_quoting() {
    let (cols, b) = copy_fixture();
    let cases = [
        (
            Engine::Sqlite,
            "main",
            "t",
            "INSERT INTO main.t (a, b, c, d) VALUES (1, 'x\ty', NULL, X'00ff');\nINSERT INTO main.t (a, b, c, d) VALUES (2, 'say \"hi\"', 'l1\nl2', X'');",
        ),
        (
            Engine::Postgres,
            "shop",
            "Order",
            "INSERT INTO shop.\"Order\" (a, b, c, d) VALUES (1, 'x\ty', NULL, E'\\\\x00ff'::bytea);\nINSERT INTO shop.\"Order\" (a, b, c, d) VALUES (2, 'say \"hi\"', 'l1\nl2', E'\\\\x'::bytea);",
        ),
        (
            Engine::Mysql,
            "shop",
            "Order",
            "INSERT INTO `shop`.`Order` (`a`, `b`, `c`, `d`) VALUES (1, 'x\ty', NULL, X'00ff');\nINSERT INTO `shop`.`Order` (`a`, `b`, `c`, `d`) VALUES (2, 'say \"hi\"', 'l1\nl2', X'');",
        ),
        (
            Engine::Duckdb,
            "main",
            "t",
            "INSERT INTO main.t (a, b, c, d) VALUES (1, 'x\ty', NULL, '\\x00\\xff'::BLOB);\nINSERT INTO main.t (a, b, c, d) VALUES (2, 'say \"hi\"', 'l1\nl2', ''::BLOB);",
        ),
        (
            Engine::Mssql,
            "dbo",
            "t",
            "INSERT INTO [dbo].[t] ([a], [b], [c], [d]) VALUES (1, N'x\ty', NULL, 0x00ff);\nINSERT INTO [dbo].[t] ([a], [b], [c], [d]) VALUES (2, N'say \"hi\"', N'l1\nl2', 0x);",
        ),
    ];
    for (engine, schema, table, want) in cases {
        assert_eq!(
            copy_text(&insert(engine, schema, table, &cols), &cols, false, &b),
            want,
            "{engine:?}"
        );
    }
}

#[test]
fn quotes_double_and_a_postgres_backslash_makes_an_escape_literal() {
    let cols = untyped(&["v", "w"]);
    let b = batch(
        2,
        &[&[
            (CellRef::Text("a\\b'c"), false),
            (CellRef::Text("it's"), false),
        ]],
    );
    assert_eq!(
        copy_text(
            &insert(Engine::Postgres, "public", "t", &cols),
            &cols,
            false,
            &b
        ),
        "INSERT INTO public.t (v, w) VALUES (E'a\\\\b''c', 'it''s');"
    );
    assert_eq!(
        copy_text(
            &insert(Engine::Sqlite, "main", "t", &cols),
            &cols,
            false,
            &b
        ),
        "INSERT INTO main.t (v, w) VALUES ('a\\b''c', 'it''s');"
    );
    assert_eq!(
        copy_text(&insert(Engine::Mssql, "dbo", "t", &cols), &cols, false, &b),
        "INSERT INTO [dbo].[t] ([v], [w]) VALUES (N'a\\b''c', N'it''s');"
    );
}

#[test]
fn an_untyped_sqlite_value_quotes_by_its_stored_type_and_infinity_reads_back() {
    let cols = untyped(&["v"]);
    let b = batch(
        1,
        &[
            &[(CellRef::Text("12"), false)],
            &[(CellRef::Text("12"), true)],
            &[(CellRef::Text("1.5"), true)],
        ],
    );
    assert_eq!(
        copy_text(
            &insert(Engine::Sqlite, "main", "t", &cols),
            &cols,
            false,
            &b
        ),
        "INSERT INTO main.t (v) VALUES ('12');\nINSERT INTO main.t (v) VALUES (12);\nINSERT INTO main.t (v) VALUES (1.5);"
    );
    let cols = untyped(&["v", "w", "t"]);
    let b = batch(
        3,
        &[&[
            (CellRef::Text("inf"), true),
            (CellRef::Text("-inf"), true),
            (CellRef::Text("inf"), false),
        ]],
    );
    let stmt = copy_text(
        &insert(Engine::Sqlite, "main", "t", &cols),
        &cols,
        false,
        &b,
    );
    assert_eq!(
        stmt,
        "INSERT INTO main.t (v, w, t) VALUES (9e999, -9e999, 'inf');"
    );
    assert_eq!(
        copy_text(
            &insert(Engine::Duckdb, "main", "t", &cols),
            &cols,
            false,
            &b
        ),
        "INSERT INTO main.t (v, w, t) VALUES ('inf', '-inf', 'inf');"
    );
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(&format!("CREATE TABLE t (v, w, t); {stmt}"))
        .unwrap();
    let back: (f64, f64, String) = db
        .query_row("SELECT v, w, t FROM t", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(back, (f64::INFINITY, f64::NEG_INFINITY, "inf".to_owned()));
}

#[test]
fn columns_outside_the_table_are_named_on_one_comment_line() {
    let cols = untyped(&["n", "total", "b", "more"]);
    let b = batch(
        4,
        &[&[
            (CellRef::Text("1"), true),
            (CellRef::Text("2"), true),
            (CellRef::Text("x"), false),
            (CellRef::Text("3"), true),
        ]],
    );
    let target = |columns: Vec<Option<String>>| {
        ExportFormat::Insert(
            InsertTarget::new(Engine::Sqlite, RelationRef::new("main", "t"), columns).unwrap(),
        )
    };
    let a = || Some("a".to_owned());
    assert_eq!(
        copy_text(
            &target(vec![a(), None, Some("b".into()), None]),
            &cols,
            false,
            &b
        ),
        "-- Skipped columns not in main.t: total, more\nINSERT INTO main.t (a, b) VALUES (1, 'x');"
    );
    assert_eq!(
        copy_text(&target(vec![a(), None, a(), None]), &cols, false, &b),
        "-- Skipped columns not in main.t: total, b, more\nINSERT INTO main.t (a) VALUES (1);"
    );
    assert_eq!(
        copy_text(&target(vec![a()]), &cols, false, &b),
        "-- Skipped columns not in main.t: total, b, more\nINSERT INTO main.t (a) VALUES (1);",
        "a target shorter than the result leaves the rest out"
    );
    let broken = untyped(&["a", "x\ny"]);
    let b2 = batch(
        2,
        &[&[(CellRef::Text("1"), true), (CellRef::Text("2"), true)]],
    );
    assert_eq!(
        copy_text(&target(vec![a(), None]), &broken, false, &b2),
        "-- Skipped columns not in main.t: x y\nINSERT INTO main.t (a) VALUES (1);"
    );
}

#[test]
fn null_and_empty_text_stay_apart() {
    let cols = untyped(&["a", "b", "c"]);
    let b = batch(
        3,
        &[&[
            (CellRef::Text("1"), true),
            (CellRef::Text(""), false),
            (CellRef::Null, false),
        ]],
    );
    for engine in [Engine::Sqlite, Engine::Postgres] {
        assert_eq!(
            copy_text(&insert(engine, "main", "t", &cols), &cols, false, &b),
            "INSERT INTO main.t (a, b, c) VALUES (1, '', NULL);",
            "{engine:?}"
        );
    }
}

#[test]
fn only_sql_engines_take_an_insert_target() {
    let t = || RelationRef::new("s", "t");
    let one = || vec![Some("a".to_owned())];
    for engine in [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Libsql,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
    ] {
        assert!(InsertTarget::supports(engine), "{engine:?}");
        assert!(
            InsertTarget::new(engine, t(), one()).is_some(),
            "{engine:?}"
        );
    }
    for engine in [
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
    ] {
        assert!(!InsertTarget::supports(engine), "{engine:?}");
        assert!(
            InsertTarget::new(engine, t(), one()).is_none(),
            "{engine:?}"
        );
    }
}

#[test]
fn a_target_that_maps_no_column_is_refused() {
    let t = || RelationRef::new("main", "t");
    assert!(
        InsertTarget::new(Engine::Sqlite, t(), vec![]).is_none(),
        "no column at all"
    );
    assert!(
        InsertTarget::new(Engine::Sqlite, t(), vec![None, None]).is_none(),
        "every column computed"
    );
    assert!(
        InsertTarget::new(Engine::Sqlite, t(), vec![None, Some("b".into())]).is_some(),
        "one column is enough"
    );
}

#[test]
fn a_line_break_in_the_table_name_cannot_end_a_comment() {
    let cols = untyped(&["a", "extra"]);
    let b = batch(
        2,
        &[&[(CellRef::Text("1"), true), (CellRef::Text("2"), true)]],
    );
    let table = "t\nDROP TABLE users; --";
    let target = InsertTarget::new(
        Engine::Sqlite,
        RelationRef::new("main", table),
        vec![Some("a".into()), None],
    );
    let out = copy_text(&ExportFormat::Insert(target.unwrap()), &cols, false, &b);
    let comment = out.lines().next().unwrap();
    assert!(
        comment.starts_with("-- Skipped columns not in ") && comment.ends_with(": extra"),
        "{out}"
    );
    // Run as a script, the file only inserts: the name stays inside its quoted identifier.
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE users (id); CREATE TABLE \"{table}\" (a); {out}"
    ))
    .unwrap();
    let users: i64 = db
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'users'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(users, 1, "users survives: {out}");
    let a: i64 = db
        .query_row(&format!("SELECT a FROM \"{table}\""), [], |r| r.get(0))
        .unwrap();
    assert_eq!(a, 1, "the row went in");
}
