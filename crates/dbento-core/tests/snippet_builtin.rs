//! The built-in snippets: what each engine is offered, and every body expanded, filled in stop
//! by stop and run on the engine it is offered for.
use crate::support::{Cell, Ran, ms_off, my_fixtures, pg_fixture, run, sqlite_fixture, text};
use dbento_core::snippet::{SnippetOrigin, SnippetSession, SnippetSet, Step};
use dbento_core::{Engine, Limits, Session, SessionOptions};

const SQL: [Engine; 6] = [
    Engine::Postgres,
    Engine::Sqlite,
    Engine::Libsql,
    Engine::Mysql,
    Engine::Mssql,
    Engine::Duckdb,
];
const TRIGGERS: [&str; 6] = ["cte", "delw", "exa", "insv", "selw", "updw"];

fn offered(engine: Engine, prefix: &str) -> Vec<String> {
    let offers = SnippetSet::built_in().offers(engine, prefix, true);
    offers.iter().map(|s| s.trigger().to_owned()).collect()
}
/// `trigger`'s text for `engine` as inserted.
fn inserted(engine: Engine, trigger: &str) -> String {
    let offers = SnippetSet::built_in().offers(engine, trigger, true);
    offers[0].body().text().to_owned()
}
/// `trigger` expanded for `engine` with `values` typed into its stops in visiting order.
fn filled(engine: Engine, trigger: &str, values: &[&str]) -> String {
    let offers = SnippetSet::built_in().offers(engine, trigger, true);
    let body = offers[0].body();
    let mut out = body.text().to_owned();
    let Some(mut session) = SnippetSession::start(0, body) else {
        out.replace_range(body.stops()[0].clone(), values[0]);
        return out;
    };
    let mut at = session.current();
    for (i, value) in values.iter().enumerate() {
        out.replace_range(at.clone(), value);
        assert!(
            session.edited(at.start, at.end, at.start + value.len()),
            "{trigger}: stop {i} lost its text"
        );
        match session.advance() {
            Step::Stop(next) => at = next,
            Step::Final(_) => {
                assert_eq!(i + 1, values.len(), "{trigger}: a value has no stop");
                return out;
            }
            other => panic!("{trigger}: unexpected {other:?}"),
        }
    }
    panic!("{trigger}: a stop has no value");
}

#[test]
fn every_sql_engine_is_offered_every_trigger_it_can_run() {
    for engine in SQL {
        for trigger in TRIGGERS {
            let absent = engine == Engine::Mssql && trigger == "exa";
            let want = if absent { vec![] } else { vec![trigger] };
            assert_eq!(offered(engine, trigger), want, "{engine:?} {trigger}");
        }
    }
}

#[test]
fn offers_match_the_prefix_ignoring_case_at_a_statement_start() {
    assert_eq!(offered(Engine::Sqlite, "SEL"), ["selw"]);
    assert_eq!(offered(Engine::Sqlite, ""), [""; 0]);
    assert_eq!(offered(Engine::Sqlite, "selwx"), [""; 0]);
    let set = SnippetSet::built_in();
    assert!(set.offers(Engine::Sqlite, "selw", false).is_empty());
    let selw = &set.offers(Engine::Sqlite, "selw", true)[0];
    assert_eq!(selw.origin(), SnippetOrigin::BuiltIn);
}

#[test]
fn engines_without_their_own_set_get_nothing() {
    for engine in [
        Engine::Mongodb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
        Engine::Surrealdb,
    ] {
        for trigger in TRIGGERS {
            assert_eq!(offered(engine, trigger), [""; 0], "{engine:?} {trigger}");
        }
    }
}

#[test]
fn the_dialects_differ_where_the_engines_do() {
    for engine in SQL {
        let selw = inserted(engine, "selw");
        assert_eq!(
            selw.contains("TOP (100)"),
            engine == Engine::Mssql,
            "{selw}"
        );
        assert_eq!(
            selw.contains("LIMIT 100"),
            engine != Engine::Mssql,
            "{selw}"
        );
        for trigger in ["updw", "delw"] {
            let t = inserted(engine, trigger);
            assert!(t.ends_with("WHERE "), "{engine:?}: {t}");
        }
    }
    assert_eq!(inserted(Engine::Postgres, "exa"), "EXPLAIN ANALYZE ");
    let set = SnippetSet::built_in();
    assert_eq!(
        set.offers(Engine::Postgres, "exa", true)[0].engine(),
        Some(Engine::Postgres)
    );
    assert_eq!(set.offers(Engine::Postgres, "cte", true)[0].engine(), None);
    assert_eq!(inserted(Engine::Duckdb, "exa"), "EXPLAIN ANALYZE ");
    assert_eq!(inserted(Engine::Sqlite, "exa"), "EXPLAIN QUERY PLAN ");
    assert_eq!(inserted(Engine::Libsql, "exa"), "EXPLAIN QUERY PLAN ");
    assert_eq!(inserted(Engine::Mysql, "exa"), "EXPLAIN ");
}

const TABLE: &str = "snip_builtin";

/// The last result of `sql`, every statement of which must succeed.
async fn ran(label: &str, s: &mut Session, sql: &str) -> Ran {
    let results = run(s, sql, Limits::default()).await;
    let results: Result<Vec<Ran>, _> = results.into_iter().collect();
    results
        .unwrap_or_else(|e| panic!("{label}: {sql}: {e}"))
        .pop()
        .unwrap_or_else(|| panic!("{label}: {sql}: no result"))
}
async fn notes(label: &str, s: &mut Session) -> Vec<Vec<Cell>> {
    ran(label, s, &format!("SELECT note FROM {TABLE}"))
        .await
        .rows
}

/// Runs every built-in of `engine` on `s`, and checks that a write without its condition is
/// refused and changes nothing.
async fn proves(label: &str, engine: Engine, s: &mut Session) {
    let f = |trigger: &str, values: &[&str]| filled(engine, trigger, values);
    ran(label, s, &format!("DROP TABLE IF EXISTS {TABLE}")).await;
    let create = format!("CREATE TABLE {TABLE} (id INT PRIMARY KEY, note VARCHAR(20))");
    ran(label, s, &create).await;

    ran(label, s, &f("insv", &[TABLE, "id, note", "1, 'a'"])).await;
    let picked = ran(label, s, &f("selw", &["*", TABLE, "id = 1", "5"])).await;
    assert_eq!(picked.rows, [vec![text("1"), text("a")]], "{label}: selw");
    let query = format!("SELECT id FROM {TABLE}");
    let picked = ran(label, s, &f("cte", &["picked", &query, "*", "picked"])).await;
    assert_eq!(picked.rows, [vec![text("1")]], "{label}: cte");
    if engine != Engine::Mssql {
        let plan = ran(label, s, &f("exa", &[&query])).await;
        assert!(!plan.rows.is_empty(), "{label}: exa shows a plan");
    }

    for sql in [
        f("updw", &[TABLE, "note", "'b'", ""]),
        f("delw", &[TABLE, ""]),
    ] {
        let results = run(s, &sql, Limits::default()).await;
        assert!(
            results.last().is_some_and(|r| r.is_err()),
            "{label}: ran without a condition: {sql}"
        );
    }
    assert_eq!(
        notes(label, s).await,
        [vec![text("a")]],
        "{label}: untouched"
    );

    ran(label, s, &f("updw", &[TABLE, "note", "'b'", "id = 1"])).await;
    assert_eq!(notes(label, s).await, [vec![text("b")]], "{label}: updw");
    ran(label, s, &f("delw", &[TABLE, "id = 1"])).await;
    assert!(notes(label, s).await.is_empty(), "{label}: delw");
}

#[tokio::test]
async fn the_built_ins_run_on_sqlite() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    proves("sqlite", Engine::Sqlite, &mut s).await;
    s.close().await.unwrap();
}

#[tokio::test]
async fn the_built_ins_run_on_postgres() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    proves("postgres", Engine::Postgres, &mut s).await;
    s.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_built_ins_run_on_mysql_and_mariadb() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        proves(&label, Engine::Mysql, &mut s).await;
        s.close().await.unwrap();
    }
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn the_built_ins_run_on_duckdb() {
    let fx = crate::support::duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    proves("duckdb", Engine::Duckdb, &mut s).await;
    s.close().await.unwrap();
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn the_built_ins_run_on_libsql() {
    let fx = crate::support::lq("").await;
    let claims = serde_json::json!({});
    let mut s = fx.session("rw", claims, SessionOptions::default()).await;
    proves("libsql", Engine::Libsql, &mut s).await;
    s.close().await.unwrap();
}

#[tokio::test]
async fn the_built_ins_run_on_sql_server() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    proves("mssql", Engine::Mssql, &mut s).await;
    s.close().await.unwrap();
}
