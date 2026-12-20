//! A statement whose parse tree was never read is refused before the server sees it.
use crate::parse_stack::{UNCHECKED, fail_next_reads};
use crate::session::{ExecuteError, SessionOptions, connect};
use crate::{ParamName, ParamValue, ParamValues, Secret, Workspace};

#[tokio::test]
async fn a_statement_that_could_not_be_checked_never_runs_and_ends_the_script() {
    let db = dbento_testkit::pg_db().await;
    let admin = db.admin().await;
    admin.batch_execute("CREATE TABLE t(a int)").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", ""));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let conn = ws.declared("pg").unwrap();
    let secret = Some(Secret::new(db.password()));
    let mut s = connect(&ws, conn, secret, SessionOptions::default())
        .await
        .unwrap();

    let mut one = ParamValues::default();
    one.set(ParamName::Numbered(1), ParamValue::Text("1".to_owned()));
    // With a value, the only failed read is the one that looks for placeholders: the parser
    // is back for the classification, which must not let the text through unbound.
    for (sql, values) in [
        ("INSERT INTO t VALUES (1); SELECT 1", ParamValues::default()),
        ("INSERT INTO t VALUES ($1); SELECT 1", one),
    ] {
        let mut script = s.script_with(sql, &values).unwrap();
        fail_next_reads(1);
        let refused = script.next().await.map(|r| r.map(|p| p.skip()));
        fail_next_reads(0);
        assert!(
            matches!(&refused, Some(Err(ExecuteError::Unsupported { reason })) if reason == UNCHECKED),
            "{sql}: {refused:?}"
        );
        assert!(script.next().await.is_none(), "{sql}");
    }
    let rows = admin.query_one("SELECT count(*) FROM t", &[]).await;
    assert_eq!(rows.unwrap().get::<_, i64>(0), 0);
}
