//! The libsql catalog and explain, also under a read-only token (P13).
#![cfg(feature = "libsql")]
use crate::support::{lq, one, text};
use dbento_core::{
    Engine, ExplainMode, Limits, RelationKind, RelationRef, SessionOptions, explain_request,
};
use serde_json::json;

/// A column as (name, type, nullable, primary key position, default).
type Shape<'a> = (&'a str, &'a str, bool, Option<u16>, Option<&'a str>);

const SETUP: &str = "CREATE TABLE lq_cat_t(id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'x', note); \
                     CREATE VIEW lq_cat_v AS SELECT name FROM lq_cat_t";

#[tokio::test]
async fn schemas_relations_and_columns_read_as_sqlite_does_for_either_token() {
    let fx = lq("").await;
    fx.exec(SETUP).await;
    for claims in [json!({}), json!({"a": "ro"})] {
        let mut s = fx
            .session("rw", claims.clone(), SessionOptions::default())
            .await;
        let names: Vec<String> = s
            .schemas()
            .await
            .unwrap()
            .iter()
            .map(|x| x.name().to_owned())
            .collect();
        assert_eq!(names, ["main"], "{claims}");
        let list = s.relations("main").await.unwrap();
        let ours: Vec<(String, RelationKind)> = list
            .items()
            .iter()
            // The server is shared with the other catalog tests, whose tables share the prefix.
            .filter(|r| matches!(r.name(), "lq_cat_t" | "lq_cat_v"))
            .map(|r| (r.name().to_owned(), r.kind()))
            .collect();
        assert_eq!(
            ours,
            [
                ("lq_cat_t".to_owned(), RelationKind::Table),
                ("lq_cat_v".to_owned(), RelationKind::View)
            ]
        );
        assert!(
            s.relations("nope").await.unwrap().items().is_empty(),
            "an unknown schema is empty"
        );
        let cols = s
            .columns(&RelationRef::new("main", "lq_cat_t"))
            .await
            .unwrap();
        let shape: Vec<Shape<'_>> = cols
            .iter()
            .map(|c| {
                (
                    c.name(),
                    c.type_name(),
                    c.nullable(),
                    c.primary_key(),
                    c.default(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("id", "INTEGER", false, Some(1), None),
                ("name", "TEXT", false, None, Some("'x'")),
                ("note", "", true, None, None),
            ]
        );
        assert!(
            s.columns(&RelationRef::new("main", "lq_cat_nope"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            s.columns(&RelationRef::new("nope", "lq_cat_t"))
                .await
                .unwrap()
                .is_empty()
        );
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn introspection_leaves_an_open_transaction_alone() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_cat_txn(x)").await;
    let mut s = fx.session("rw", json!({}), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    one(
        &mut s,
        "INSERT INTO lq_cat_txn VALUES (1)",
        Limits::default(),
    )
    .await;
    assert!(
        s.relations("main")
            .await
            .unwrap()
            .items()
            .iter()
            .any(|r| r.name() == "lq_cat_txn")
    );
    one(&mut s, "COMMIT", Limits::default()).await;
    assert_eq!(fx.text("SELECT count(*) FROM lq_cat_txn").await, "1");
}

#[tokio::test]
async fn explain_plans_without_running_and_sees_an_open_transaction() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_cat_ex(a); INSERT INTO lq_cat_ex VALUES (1)")
        .await;
    for claims in [json!({}), json!({"a": "ro"})] {
        let mut s = fx.session("rw", claims, SessionOptions::default()).await;
        let r = explain_request(
            Engine::Libsql,
            "DELETE FROM lq_cat_ex WHERE a > 0",
            ExplainMode::Plan,
        )
        .unwrap();
        let out = s.explain(&r).await.unwrap();
        assert!(out.raw.contains("lq_cat_ex"), "{:?}", out.raw);
        s.close().await.unwrap();
    }
    assert_eq!(
        fx.text("SELECT count(*) FROM lq_cat_ex").await,
        "1",
        "a plan deletes nothing"
    );
    let mut s = fx.session("rw", json!({}), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    one(&mut s, "CREATE TABLE lq_cat_new(b)", Limits::default()).await;
    let r = explain_request(
        Engine::Libsql,
        "SELECT * FROM lq_cat_new",
        ExplainMode::Plan,
    )
    .unwrap();
    assert!(
        s.explain(&r).await.unwrap().raw.contains("SCAN lq_cat_new"),
        "on the held baton"
    );
    one(&mut s, "ROLLBACK", Limits::default()).await;
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}
