//! SQLite binds by name or number on its worker and never runs an unbound parameter as NULL.
use crate::support::{collect, named, num, run, run_with, sqlite_fixture, text, values};
use dbento_core::{
    Engine, ExecuteError, ExplainMode, Limits, ParamError, SessionOptions, Unguarded,
    explain_request,
};

fn limits() -> Limits {
    Limits::default()
}

#[tokio::test]
async fn every_placeholder_form_binds() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[
        (named(":a"), Some("x")),
        (named("@b"), Some("y")),
        (named("$c"), Some("z")),
        (num(4), Some("four")),
        (num(5), Some("five")),
    ]);
    let r = run_with(&mut s, "SELECT :a, @b, $c, ?4, ?", &v, limits()).await;
    assert_eq!(
        r[0].as_ref().unwrap().rows,
        vec![vec![
            text("x"),
            text("y"),
            text("z"),
            text("four"),
            text("five")
        ]]
    );
}

#[tokio::test]
async fn canonical_integers_bind_as_integers_and_the_rest_as_text() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3),(4)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[
        (named(":a"), Some("007")),
        (named(":b"), Some("10")),
        (named(":c"), Some("-3")),
        (named(":d"), Some("9223372036854775808")),
        (named(":e"), Some("-0")),
        (named(":f"), Some("")),
    ]);
    let r = run_with(
        &mut s,
        "SELECT typeof(:a), typeof(:b), typeof(:c), typeof(:d), typeof(:e), typeof(:f)",
        &v,
        limits(),
    )
    .await;
    assert_eq!(
        r[0].as_ref().unwrap().rows,
        vec![vec![
            text("text"),
            text("integer"),
            text("integer"),
            text("text"),
            text("text"),
            text("text")
        ]]
    );
    let r = run_with(
        &mut s,
        "SELECT x FROM t ORDER BY x LIMIT ?",
        &values(&[(num(1), Some("2"))]),
        limits(),
    )
    .await;
    assert_eq!(r[0].as_ref().unwrap().rows.len(), 2);
}

#[tokio::test]
async fn null_is_bound_only_when_asked_for() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(owner); INSERT INTO t VALUES ('a'),('b')",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT count(*) FROM t WHERE owner = :me OR :all IS NULL";
    let all = run_with(
        &mut s,
        sql,
        &values(&[(named(":me"), Some("a")), (named(":all"), None)]),
        limits(),
    )
    .await;
    assert_eq!(all[0].as_ref().unwrap().rows, vec![vec![text("2")]]);
    let mine = run_with(
        &mut s,
        sql,
        &values(&[(named(":me"), Some("a")), (named(":all"), Some("x"))]),
        limits(),
    )
    .await;
    assert_eq!(mine[0].as_ref().unwrap().rows, vec![vec![text("1")]]);
    let unbound = run(&mut s, sql, limits()).await;
    assert!(
        matches!(&unbound[0], Err(ExecuteError::UnboundParameters { names }) if names == &[":me", ":all"]),
        "Session::script (the MCP path) refuses: {:?}",
        unbound[0].as_ref().err()
    );
}

#[tokio::test]
async fn a_name_the_detector_misses_is_refused() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    // SQLite lexes `:a::b` as one parameter; the detector sees `:a`.
    let r = run_with(
        &mut s,
        "SELECT :a::b",
        &values(&[(named(":a"), Some("1"))]),
        limits(),
    )
    .await;
    assert!(
        matches!(&r[0], Err(ExecuteError::UnboundParameters { names }) if names == &[":a::b"]),
        "{:?}",
        r[0].as_ref().err()
    );
}

#[tokio::test]
async fn a_statement_outside_the_allowlist_never_runs_with_parameters() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let r = run_with(
        &mut s,
        "SELECT :a; CREATE TABLE t2 AS SELECT :a",
        &values(&[(named(":a"), Some("1"))]),
        limits(),
    )
    .await;
    assert_eq!(r[0].as_ref().unwrap().rows, vec![vec![text("1")]]);
    assert!(
        matches!(&r[1], Err(ExecuteError::UnboundParameters { names }) if names == &[":a"]),
        "{:?}",
        r[1].as_ref().err()
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM sqlite_master WHERE name = 't2'"),
        0
    );
}

#[tokio::test]
async fn explain_with_a_placeholder_says_why() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let req = explain_request(Engine::Sqlite, "SELECT :a", ExplainMode::Plan).unwrap();
    match s.explain(&req).await {
        Err(ExecuteError::Unsupported { reason }) => assert_eq!(
            reason,
            "Explain does not take parameters yet; run the statement instead"
        ),
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn a_value_never_reaches_the_statement_text_or_debug_output() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":pw"), Some("hunter2-secret"))]);
    assert!(!format!("{v:?}").contains("hunter2"));
    let r = run_with(&mut s, "SELECT :pw AS v", &v, limits()).await;
    let ran = r[0].as_ref().unwrap();
    assert_eq!(
        ran.sql, "SELECT :pw AS v",
        "Pending::sql is the text as written"
    );
    assert!(!ran.sql.contains("hunter2"));
    assert_eq!(ran.rows, vec![vec![text("hunter2-secret")]]);
}

/// The text each statement of `sql` reports before it runs, skipping each one.
async fn texts(sql: &str, v: &dbento_core::ParamValues) -> Vec<String> {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let mut script = s.script_with(sql, v).expect("the values fit the script");
    let mut out = Vec::new();
    while let Some(next) = script.next().await {
        let p = next.expect("the statement prepares and binds");
        out.push(p.sql().to_owned());
        collect(p, limits()).await.expect("the statement runs");
    }
    out
}

#[tokio::test]
async fn placeholders_keep_the_form_they_were_written_in() {
    let v = values(&[
        (num(1), Some("1")),
        (num(2), Some("2")),
        (named("@a"), Some("3")),
        (named("$a"), Some("4")),
    ]);
    let sql = "SELECT ?, ?2, @a, $a";
    assert_eq!(texts(sql, &v).await, vec![sql]);
}

#[tokio::test]
async fn a_literal_null_beside_a_placeholder_stays_as_written() {
    let v = values(&[(named(":a"), Some("1"))]);
    assert_eq!(texts("SELECT NULL, :a", &v).await, vec!["SELECT NULL, :a"]);
}

#[tokio::test]
async fn a_repeated_name_stays_as_written() {
    let v = values(&[(named(":id"), Some("1"))]);
    assert_eq!(texts("SELECT :id, :id", &v).await, vec!["SELECT :id, :id"]);
}

#[tokio::test]
async fn each_statement_of_a_script_reports_its_own_text() {
    let v = values(&[(named(":id"), Some("1"))]);
    assert_eq!(
        texts(
            "CREATE TABLE t(id); INSERT INTO t VALUES(:id); SELECT * FROM t WHERE id = :id",
            &v
        )
        .await,
        vec![
            "CREATE TABLE t(id);",
            "INSERT INTO t VALUES(:id);",
            "SELECT * FROM t WHERE id = :id"
        ]
    );
}

#[tokio::test]
async fn empty_pieces_and_comments_before_a_statement_are_passed_over() {
    let v = values(&[(named(":a"), Some("1"))]);
    let got = texts(";; -- note\nSELECT :a; ; /* c */ SELECT 2 + :a", &v).await;
    assert_eq!(
        got,
        vec![";; -- note\nSELECT :a;", "; /* c */ SELECT 2 + :a"]
    );
}

#[tokio::test]
async fn a_trigger_body_with_semicolons_does_not_shift_the_next_statement() {
    let v = values(&[(named(":a"), Some("1"))]);
    let got = texts(
        "CREATE TABLE t(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET x = CASE WHEN 1 THEN 2 END; END; SELECT :a",
        &v,
    )
    .await;
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[2], "SELECT :a");
}

#[tokio::test]
async fn an_update_with_a_placeholder_and_no_where_still_asks_first() {
    let fx = sqlite_fixture("CREATE TABLE t(x)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":v"), Some("1"))]);
    let mut script = s.script_with("UPDATE t SET x = :v", &v).unwrap();
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(p.sql(), "UPDATE t SET x = :v");
    assert_eq!(
        p.classification().unguarded.as_slice(),
        &[Unguarded::UpdateWithoutWhere]
    );
    p.skip();
}

#[tokio::test]
async fn a_bound_statement_truncates_at_the_row_cap() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3),(4)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let mut l = limits();
    l.max_rows = Some(1);
    let r = run_with(
        &mut s,
        "SELECT x FROM t WHERE x > :min ORDER BY x",
        &values(&[(named(":min"), Some("1"))]),
        l,
    )
    .await;
    let ran = r[0].as_ref().unwrap();
    assert_eq!(
        (ran.rows.clone(), ran.outcome.truncated),
        (vec![vec![text("2")]], true)
    );
}

#[tokio::test]
async fn values_that_do_not_fit_are_refused_before_anything_runs() {
    let fx = sqlite_fixture("CREATE TABLE t(x)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let missing = s
        .script_with(
            "INSERT INTO t VALUES (:a), (:b)",
            &values(&[(named(":a"), Some("1"))]),
        )
        .err();
    assert_eq!(
        missing,
        Some(ParamError::Missing {
            names: vec![":b".to_owned()]
        }),
        "a placeholder without a value"
    );
    let unused = s
        .script_with(
            "INSERT INTO t VALUES (:a)",
            &values(&[(named(":a"), Some("1")), (named(":z"), Some("2"))]),
        )
        .err();
    assert_eq!(
        unused,
        Some(ParamError::Unused {
            names: vec![":z".to_owned()]
        }),
        "a value without a placeholder"
    );
    let gap = s
        .script_with("INSERT INTO t VALUES (?3)", &values(&[(num(3), Some("1"))]))
        .err();
    assert!(
        matches!(&gap, Some(ParamError::Gap { by, missing }) if by == "?3" && missing == &[1, 2]),
        "{gap:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0, "nothing ran");
}

#[tokio::test]
async fn a_delete_after_an_empty_piece_still_asks_first() {
    let fx = sqlite_fixture("CREATE TABLE t(x)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let mut script = s.script("SELECT 1;; DELETE FROM t");
    script.next().await.unwrap().unwrap().skip();
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(
        p.classification().unguarded.as_slice(),
        &[Unguarded::DeleteWithoutWhere]
    );
    p.skip();
}

#[tokio::test]
async fn a_parameter_binds_after_an_empty_piece() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":a"), Some("7"))]);
    let r = run_with(&mut s, "SELECT 1;; SELECT :a AS v", &v, limits()).await;
    assert_eq!(r[1].as_ref().unwrap().rows, vec![vec![text("7")]]);
}

#[tokio::test]
async fn literals_that_look_like_placeholders_stay_as_written() {
    let v = values(&[(named(":a"), Some("1"))]);
    let first = "SELECT ':x', 'NULL', \"é\", :a FROM (SELECT 1 AS \"é\");";
    let sql = format!("{first} SELECT :a");
    assert_eq!(texts(&sql, &v).await, vec![first, "SELECT :a"]);
}

/// Editors on Windows may open a file with a byte order mark, which SQLite reads as a space.
#[tokio::test]
async fn a_parameter_binds_beside_a_byte_order_mark() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":a"), Some("7"))]);
    for (sql, want) in [
        ("\u{feff}SELECT :a", "7"),
        ("SELECT 1;\u{feff}SELECT :a", "7"),
        ("\u{feff};\u{feff}SELECT :a", "7"),
        ("SELECT '\u{feff}:b' || :a", "\u{feff}:b7"),
        ("SELECT x\u{feff}y FROM (SELECT :a AS x\u{feff}y)", "7"),
    ] {
        let last = run_with(&mut s, sql, &v, limits()).await.pop().unwrap();
        let ran = last.unwrap_or_else(|e| panic!("{sql:?}: {e}"));
        assert_eq!(ran.rows, vec![vec![text(want)]], "{sql:?}");
        assert!(sql.ends_with(&ran.sql), "the text stays as written");
    }
}
