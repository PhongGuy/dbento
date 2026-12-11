//! The vendored tokio-postgres's `Client::query_text`: extended protocol, text results.
use dbento_testkit::pg_db;
use futures_util::StreamExt as _;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, SimpleQueryMessage, Statement};

/// Each message as one line; if-let, since the suite denies wildcard arms over enums.
fn shape(msgs: &[Result<SimpleQueryMessage, tokio_postgres::Error>]) -> Vec<String> {
    msgs.iter()
        .map(|m| {
            let m = match m {
                Ok(m) => m,
                Err(e) => return format!("error {}", e.code().map_or("", |c| c.code())),
            };
            if let SimpleQueryMessage::RowDescription(cols) = m {
                let names: Vec<_> = cols.iter().map(|c| c.name()).collect();
                format!("cols {}", names.join(","))
            } else if let SimpleQueryMessage::Row(r) = m {
                let cells: Vec<_> = (0..r.len()).map(|i| r.get(i).unwrap_or("NULL")).collect();
                format!("row {}", cells.join(","))
            } else if let SimpleQueryMessage::CommandComplete(n) = m {
                format!("done {n}")
            } else {
                "other".to_owned()
            }
        })
        .collect()
}

async fn text_stmt(c: &Client, sql: &str, n: usize) -> Statement {
    c.prepare_typed(sql, &vec![Type::TEXT; n]).await.unwrap()
}

#[tokio::test]
async fn rows_come_back_as_server_text_with_their_names() {
    let db = pg_db().await;
    let c = db.admin().await;
    let st = text_stmt(
        &c,
        "SELECT $1::int + 1 AS n, '\\x0102'::bytea AS b, NULL::text AS z",
        1,
    )
    .await;
    let msgs: Vec<_> = c
        .query_text(&st, [&"41" as &(dyn ToSql + Sync)])
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(
        shape(&msgs),
        ["cols n,b,z", "row 42,\\x0102,NULL", "done 1"]
    );
}

#[tokio::test]
async fn a_statement_without_rows_skips_no_data() {
    let db = pg_db().await;
    let c = db.admin().await;
    c.batch_execute("CREATE TABLE t(x int)").await.unwrap();
    let st = text_stmt(&c, "INSERT INTO t VALUES ($1::int)", 1).await;
    let msgs: Vec<_> = c
        .query_text(&st, [&"7" as &(dyn ToSql + Sync)])
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(shape(&msgs), ["done 1"]);
    assert_eq!(
        db.scalar("SELECT x::text FROM t").await.as_deref(),
        Some("7")
    );
}

#[tokio::test]
async fn a_stream_dropped_mid_result_leaves_the_client_usable() {
    let db = pg_db().await;
    let c = db.admin().await;
    let st = text_stmt(&c, "SELECT g FROM generate_series(1, $1::int) g", 1).await;
    {
        let mut rows = Box::pin(
            c.query_text(&st, [&"200000" as &(dyn ToSql + Sync)])
                .await
                .unwrap(),
        );
        let mut seen = 0;
        while seen < 2 {
            let Some(m) = rows.next().await else {
                panic!("the result ended early")
            };
            if let Ok(SimpleQueryMessage::Row(_)) = m {
                seen += 1;
            }
        }
    }
    let after = c.simple_query("SELECT 'next'").await.unwrap();
    let msgs: Vec<_> = after.into_iter().map(Ok).collect();
    assert_eq!(shape(&msgs), ["cols ?column?", "row next", "done 1"]);
    let again: Vec<_> = c
        .query_text(&st, [&"2" as &(dyn ToSql + Sync)])
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(shape(&again), ["cols g", "row 1", "row 2", "done 2"]);
}

#[tokio::test]
async fn an_error_mid_result_ends_the_stream_and_the_client_continues() {
    let db = pg_db().await;
    let c = db.admin().await;
    let st = text_stmt(
        &c,
        "SELECT 1 / (g - $1::int) FROM generate_series(1, 5) g",
        1,
    )
    .await;
    let msgs: Vec<_> = c
        .query_text(&st, [&"3" as &(dyn ToSql + Sync)])
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(shape(&msgs).last().map(String::as_str), Some("error 22012"));
    assert_eq!(db.scalar("SELECT 'ok'").await.as_deref(), Some("ok"));
}
