//! The explain request: one checked statement and the exact text each engine is sent.
use dbento_core::{
    Engine, ExplainError, ExplainMode, Unguarded, Writes, explain_request, explain_text,
    explainable_statements,
};

#[test]
fn postgres_wraps_the_trimmed_statement_in_json_explain() {
    let plan =
        explain_request(Engine::Postgres, "  SELECT * FROM t;\n", ExplainMode::Plan).unwrap();
    assert_eq!(plan.sql, "EXPLAIN (FORMAT JSON) SELECT * FROM t;");
    assert_eq!(plan.statement, "  SELECT * FROM t;\n");
    assert_eq!(plan.mode, ExplainMode::Plan);
    assert!(!plan.analyze_unavailable);
    assert!(plan.classification.is_none());
    let analyze = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Analyze).unwrap();
    assert_eq!(
        analyze.sql,
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) SELECT 1"
    );
    assert_eq!(analyze.mode, ExplainMode::Analyze);
}

#[test]
fn postgres_analyze_classifies_the_inner_statement() {
    let class = |sql| {
        explain_request(Engine::Postgres, sql, ExplainMode::Analyze)
            .unwrap()
            .classification
            .expect("Postgres ANALYZE carries a classification")
    };
    assert_eq!(class("SELECT 1").writes, Writes::No);
    let delete = class("DELETE FROM t");
    assert_eq!(delete.writes, Writes::Yes);
    assert_eq!(delete.unguarded, [Unguarded::DeleteWithoutWhere]);
    assert_eq!(
        class("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d").writes,
        Writes::Yes
    );
    assert_eq!(class("SELECT ((").writes, Writes::Unknown);
}

#[test]
fn sqlite_uses_query_plan_for_both_modes() {
    let plan = explain_request(Engine::Sqlite, "SELECT 1", ExplainMode::Plan).unwrap();
    assert_eq!(plan.sql, "EXPLAIN QUERY PLAN SELECT 1");
    assert!(!plan.analyze_unavailable);
    let a = explain_request(Engine::Sqlite, "SELECT 1", ExplainMode::Analyze).unwrap();
    assert_eq!(a.sql, "EXPLAIN QUERY PLAN SELECT 1");
    assert_eq!(a.mode, ExplainMode::Plan);
    assert!(a.analyze_unavailable);
    assert!(a.classification.is_none());
}

#[test]
fn refusals_come_in_check_order() {
    for engine in [Engine::Postgres, Engine::Sqlite] {
        let e = |sql| explain_request(engine, sql, ExplainMode::Plan).unwrap_err();
        assert_eq!(e("SELECT 1; SELECT 2"), ExplainError::NotOneStatement);
        assert_eq!(e("   "), ExplainError::NotOneStatement);
        assert_eq!(e("EXPLAIN SELECT 1"), ExplainError::AlreadyExplain);
        assert_eq!(
            e("-- c\n/* x */ explain analyze delete from t"),
            ExplainError::AlreadyExplain
        );
        assert_eq!(
            e("CREATE TABLE x(a int)"),
            ExplainError::NotExplainable { engine }
        );
        assert_eq!(
            e("/* lead */ SELECT 1"),
            ExplainError::NotExplainable { engine }
        );
    }
    assert_eq!(
        ExplainError::AlreadyExplain.to_string(),
        "already an EXPLAIN; run it normally"
    );
    assert_eq!(
        ExplainError::NotOneStatement.to_string(),
        "select one statement to explain"
    );
}

#[test]
fn the_moved_allowlist_keeps_its_cases() {
    for ok in [
        "SELECT 1",
        "  -- a\n--b\n with x as (select 1) select * from x",
        "delete from t",
    ] {
        assert!(explain_text(Engine::Postgres, ok).is_ok(), "{ok:?}");
    }
    for no in [
        "/* */ SELECT 1",
        "ANALYZE DELETE",
        "(ANALYZE) DELETE",
        "SELECT_x",
        "-- only",
        "",
        "-- x\rANALYZE DELETE FROM t\nSELECT 1",
        "\u{a0}SELECT 1",
    ] {
        assert!(explain_text(Engine::Postgres, no).is_err(), "{no:?}");
    }
}

#[test]
fn explain_text_is_the_mcp_plain_form() {
    assert_eq!(
        explain_text(Engine::Postgres, " SELECT * FROM t ").unwrap(),
        "EXPLAIN SELECT * FROM t"
    );
    assert_eq!(
        explain_text(Engine::Sqlite, "-- by id\nSELECT 1").unwrap(),
        "EXPLAIN QUERY PLAN -- by id\nSELECT 1"
    );
}

#[test]
fn mysql_plans_as_json_and_analyzes_only_confirmed_reads() {
    let plan = explain_request(Engine::Mysql, "  SELECT * FROM t;\n", ExplainMode::Plan).unwrap();
    assert_eq!(plan.sql, "EXPLAIN FORMAT=JSON SELECT * FROM t;");
    assert_eq!(
        (plan.mode, plan.analyze_unavailable),
        (ExplainMode::Plan, false)
    );
    let read = explain_request(Engine::Mysql, "SELECT * FROM t", ExplainMode::Analyze).unwrap();
    assert_eq!(read.sql, "EXPLAIN ANALYZE FORMAT=TREE SELECT * FROM t");
    assert_eq!(
        (read.mode, read.analyze_unavailable),
        (ExplainMode::Analyze, false)
    );
    assert_eq!(read.classification.unwrap().writes, Writes::No);
    for sql in [
        "UPDATE t SET a = 1 WHERE id = 2",
        "DELETE FROM t",
        "INSERT INTO t VALUES (1)",
        "REPLACE INTO t VALUES (1)",
        "TABLE t",
        "SELECT ((",
    ] {
        let r = explain_request(Engine::Mysql, sql, ExplainMode::Analyze).unwrap();
        assert_eq!(r.sql, format!("EXPLAIN FORMAT=JSON {sql}"), "{sql}");
        assert_eq!(
            (r.mode, r.analyze_unavailable),
            (ExplainMode::Plan, true),
            "{sql}"
        );
        assert_ne!(r.classification.unwrap().writes, Writes::No, "{sql}");
    }
    assert_eq!(
        explain_text(Engine::Mysql, " SELECT 1 ").unwrap(),
        "EXPLAIN SELECT 1"
    );
}

const MERGE: &str = "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE";

#[test]
fn mysql_refuses_merge_before_any_round_trip() {
    let refused = ExplainError::NotExplainable {
        engine: Engine::Mysql,
    };
    assert_eq!(
        explain_request(Engine::Mysql, MERGE, ExplainMode::Plan),
        Err(refused.clone())
    );
    assert_eq!(explain_text(Engine::Mysql, MERGE), Err(refused));
}

#[test]
fn each_engine_refuses_the_statements_its_server_cannot_explain() {
    for (engine, sql) in [
        (Engine::Postgres, "REPLACE INTO t VALUES (1)"),
        (Engine::Sqlite, "TABLE t"),
        (Engine::Sqlite, MERGE),
    ] {
        assert_eq!(
            explain_request(engine, sql, ExplainMode::Plan),
            Err(ExplainError::NotExplainable { engine }),
            "{engine:?} {sql}"
        );
    }
}

#[test]
fn every_listed_keyword_is_accepted_on_its_engine() {
    let example = |keyword: &str| match keyword {
        "SELECT" => "SELECT 1",
        "WITH" => "WITH x AS (SELECT 1) SELECT * FROM x",
        "VALUES" => "VALUES (1)",
        "TABLE" => "TABLE t",
        "INSERT" => "INSERT INTO t VALUES (1)",
        "UPDATE" => "UPDATE t SET a = 1",
        "DELETE" => "DELETE FROM t",
        "MERGE" => MERGE,
        "REPLACE" => "REPLACE INTO t VALUES (1)",
        other => panic!("no example for {other}"),
    };
    let expected: [(Engine, &[&str]); 3] = [
        (
            Engine::Postgres,
            &[
                "SELECT", "WITH", "VALUES", "TABLE", "INSERT", "UPDATE", "DELETE", "MERGE",
            ],
        ),
        (
            Engine::Sqlite,
            &[
                "SELECT", "WITH", "VALUES", "INSERT", "UPDATE", "DELETE", "REPLACE",
            ],
        ),
        (
            Engine::Mysql,
            &[
                "SELECT", "WITH", "VALUES", "TABLE", "INSERT", "UPDATE", "DELETE", "REPLACE",
            ],
        ),
    ];
    for (engine, list) in expected {
        assert_eq!(explainable_statements(engine), list, "{engine:?}");
        for keyword in list {
            let sql = example(keyword);
            assert!(
                explain_request(engine, sql, ExplainMode::Plan).is_ok(),
                "{engine:?} {sql}"
            );
        }
    }
}

#[test]
fn the_refusal_names_the_engine_list() {
    let text = |engine| ExplainError::NotExplainable { engine }.to_string();
    let mysql = text(Engine::Mysql);
    assert!(
        mysql.contains("REPLACE") && !mysql.contains("MERGE"),
        "{mysql}"
    );
    let postgres = text(Engine::Postgres);
    assert!(
        postgres.contains("MERGE") && !postgres.contains("REPLACE"),
        "{postgres}"
    );
}

#[test]
fn a_statement_behind_a_carriage_return_is_explained_only_where_that_ends_the_comment() {
    let sql = "-- c\rSELECT 1";
    assert_eq!(
        explain_text(Engine::Postgres, sql).unwrap(),
        format!("EXPLAIN {sql}")
    );
    for engine in [Engine::Sqlite, Engine::Libsql, Engine::Mysql] {
        assert!(explain_text(engine, sql).is_err(), "{engine:?}");
        // The database reads the last line only.
        let sql = "-- c\rSELECT 1\nDROP TABLE t";
        assert_eq!(
            explain_text(engine, sql),
            Err(ExplainError::NotExplainable { engine }),
            "{engine:?}"
        );
    }
}
