//! Postgres runs bound statements: text in, server text out, inside the usual wrapper and drain.
use crate::support::{collect, named, pg_fixture, run, run_with, text, values};
use dbento_core::{Engine, ExecuteError, Limits, OnTruncate, SessionOptions, placeholders};

fn limits() -> Limits {
    Limits::default()
}

#[tokio::test]
async fn typed_values_bind_and_render_as_server_text() {
    let fx = pg_fixture("").await;
    fx.db.admin().await
        .batch_execute("CREATE EXTENSION citext; CREATE TYPE mood AS ENUM ('ok'); CREATE DOMAIN pos AS int CHECK (VALUE > 0)")
        .await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT :i::int + 1 AS i, :u::uuid AS u, :m::mood AS m, :d::pos AS d, :b::bytea AS b, 'Hi'::citext AS c, :n::text IS NULL AS n";
    let v = values(&[
        (named(":i"), Some("41")),
        (named(":u"), Some("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")),
        (named(":m"), Some("ok")),
        (named(":d"), Some("3")),
        (named(":b"), Some("\\x0102")),
        (named(":n"), None),
    ]);
    let ran = run_with(&mut s, sql, &v, limits()).await.remove(0).unwrap();
    assert_eq!(
        ran.rows,
        vec![vec![
            text("42"),
            text("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            text("ok"),
            text("3"),
            text("\\x0102"),
            text("Hi"),
            text("t"),
        ]]
    );
    assert_eq!(ran.sql, sql, "Pending::sql is the user's text");
}

#[tokio::test]
async fn a_parameterised_run_matches_the_same_query_with_literals() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute("CREATE EXTENSION citext")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let tail = "'Hi'::citext AS c, ARRAY[1,NULL]::int4[] AS a, 1.10::numeric AS n, '{\"a\":1}'::jsonb ? 'a' AS has";
    let bound = run_with(
        &mut s,
        &format!("SELECT :i::int AS i, {tail}"),
        &values(&[(named(":i"), Some("7"))]),
        limits(),
    )
    .await
    .remove(0)
    .unwrap();
    let literal = run(&mut s, &format!("SELECT 7::int AS i, {tail}"), limits())
        .await
        .remove(0)
        .unwrap();
    assert_eq!((bound.columns, bound.rows), (literal.columns, literal.rows));
}

#[tokio::test]
async fn a_read_only_connection_refuses_a_bound_insert() {
    let fx = pg_fixture("read_only = true").await;
    fx.db
        .admin()
        .await
        .batch_execute("CREATE TABLE t(x int)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let r = run_with(
        &mut s,
        "INSERT INTO t VALUES (:x::int)",
        &values(&[(named(":x"), Some("1"))]),
        limits(),
    )
    .await;
    assert!(
        matches!(r[0], Err(ExecuteError::ReadOnlyViolation { .. })),
        "{:?}",
        r[0].as_ref().err()
    );
    assert_eq!(
        fx.db
            .scalar("SELECT count(*)::text FROM t")
            .await
            .as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn a_bound_result_parks_and_extends() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":n"), Some("2500"))]);
    let mut script = s
        .script_with("SELECT g FROM generate_series(1, :n::int) g", &v)
        .unwrap();
    let p = script.next().await.unwrap().unwrap();
    let mut l = limits();
    l.max_rows = Some(1000);
    l.on_truncate = OnTruncate::Park;
    let mut stream = p.execute(l).await.unwrap();
    let mut rows = 0;
    while let Some(b) = stream.next_batch().await.unwrap() {
        rows += b.len();
    }
    assert_eq!((rows, stream.outcome().unwrap().truncated), (1000, true));
    stream.extend(None).await.unwrap();
    while let Some(b) = stream.next_batch().await.unwrap() {
        rows += b.len();
    }
    assert_eq!(rows, 2500);
}

#[tokio::test]
async fn a_dropped_parameterised_stream_settles_before_the_next_statement() {
    for toml in ["", "read_only = true"] {
        let fx = pg_fixture(toml).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let v = values(&[(named(":n"), Some("200000")), (named(":tag"), Some("next"))]);
        {
            let mut script = s
                .script_with(
                    "SELECT g FROM generate_series(1, :n::int) g; SELECT :tag::text",
                    &v,
                )
                .unwrap();
            let p = script.next().await.unwrap().unwrap();
            let mut stream = p.execute(limits()).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some());
            drop(stream);
            let p = script.next().await.unwrap().unwrap();
            assert_eq!(
                collect(p, limits()).await.unwrap().rows,
                vec![vec![text("next")]],
                "{toml}"
            );
        }
        let mut capped = limits();
        capped.max_rows = Some(10);
        let r = run_with(
            &mut s,
            "SELECT g FROM generate_series(1, :n::int) g; SELECT :tag::text",
            &v,
            capped,
        )
        .await;
        assert_eq!(r[0].as_ref().unwrap().outcome.rows, 10, "{toml}");
        assert_eq!(
            r[1].as_ref().unwrap().rows,
            vec![vec![text("next")]],
            "{toml}"
        );
        let r = run(&mut s, "SELECT 'still'", limits()).await;
        assert_eq!(
            r[0].as_ref().unwrap().rows,
            vec![vec![text("still")]],
            "{toml}"
        );
    }
}

#[tokio::test]
async fn a_rejected_value_is_the_servers_error_and_the_session_continues() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT :i::int";
    let r = run_with(
        &mut s,
        sql,
        &values(&[(named(":i"), Some("abc"))]),
        limits(),
    )
    .await;
    match &r[0] {
        Err(ExecuteError::Database { code, position, .. }) => {
            assert_eq!(code, "22P02");
            assert!(
                position.is_none_or(|p| p <= sql.len()),
                "a position lands in the user's text: {position:?}"
            );
        }
        other => panic!("{:?}", other.as_ref().err()),
    }
    let r = run_with(&mut s, sql, &values(&[(named(":i"), Some("5"))]), limits()).await;
    assert_eq!(r[0].as_ref().unwrap().rows, vec![vec![text("5")]]);
}

#[tokio::test]
async fn one_value_serves_every_statement() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let r = run_with(
        &mut s,
        "SELECT :v::int AS a; SELECT :v::int + 1 AS b",
        &values(&[(named(":v"), Some("41"))]),
        limits(),
    )
    .await;
    assert_eq!(r[0].as_ref().unwrap().rows, vec![vec![text("41")]]);
    assert_eq!(r[1].as_ref().unwrap().rows, vec![vec![text("42")]]);
}

#[tokio::test]
async fn server_side_dollar_parameters_run_unchanged() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "PREPARE p(int) AS SELECT $1 + 1; SELECT :id::int AS id; EXECUTE p(1); \
               CREATE FUNCTION f(int) RETURNS int LANGUAGE sql RETURN $1 + 1; \
               CREATE FUNCTION g(int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT $1 * 2; END; \
               SELECT f(:id::int), g(:id::int)";
    assert_eq!(
        placeholders(Engine::Postgres, sql)
            .unwrap()
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>(),
        [":id"]
    );
    let r = run_with(&mut s, sql, &values(&[(named(":id"), Some("5"))]), limits()).await;
    assert_eq!(
        r.len(),
        6,
        "{:?}",
        r.iter().map(|x| x.as_ref().err()).collect::<Vec<_>>()
    );
    assert_eq!(r[1].as_ref().unwrap().rows, vec![vec![text("5")]]);
    assert_eq!(r[2].as_ref().unwrap().rows, vec![vec![text("2")]]);
    assert_eq!(
        r[5].as_ref().unwrap().rows,
        vec![vec![text("6"), text("10")]]
    );
}

#[tokio::test]
async fn each_statement_of_a_bound_script_keeps_its_placeholders_as_written() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":a"), Some("1"))]);
    let r = run_with(
        &mut s,
        "SELECT :a::int AS x; SELECT :a::int + 1 AS y",
        &v,
        limits(),
    )
    .await;
    assert_eq!(r[1].as_ref().unwrap().sql, "SELECT :a::int + 1 AS y");
}
