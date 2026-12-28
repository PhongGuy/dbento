//! The core's table of comment endings against what each server does.

use crate::support::{Cell, my_fixtures, pg_fixture, run, sqlite_fixture, text};
use dbento_core::{Limits, Session, SessionOptions, line_comment_ends};

/// Line feed, carriage return, vertical tab, form feed, NEL and the two Unicode separators.
const CANDIDATES: [char; 7] = [
    '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
];

/// Asks the server behind `s` which of [`CANDIDATES`] end a `--` comment: the `+1` after one
/// counts only when it does.
async fn ends_match(label: &str, s: &mut Session) {
    let engine = s.engine();
    for end in CANDIDATES {
        let sql = format!("SELECT 1 -- c{end}+1");
        let ran = run(s, &sql, Limits::default()).await.remove(0).unwrap();
        let ended = match ran.rows.as_slice() {
            [row] if *row == [text("2")] => true,
            [row] if *row == [text("1")] => false,
            other => panic!("{label} {end:?}: {:?}", other.first().map(Vec::<Cell>::len)),
        };
        assert_eq!(
            ended,
            line_comment_ends(engine).contains(&end),
            "{label} {end:?}"
        );
    }
}

#[tokio::test]
async fn postgres_ends_a_comment_where_the_table_says() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    ends_match("Postgres", &mut s).await;
}

#[tokio::test]
async fn mysql_and_mariadb_end_a_comment_where_the_table_says() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        ends_match(&label, &mut s).await;
    }
}

#[tokio::test]
async fn sqlite_ends_a_comment_where_the_table_says() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    ends_match("SQLite", &mut s).await;
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn libsql_ends_a_comment_where_the_table_says() {
    let fx = crate::support::lq("").await;
    let mut s = fx
        .session("rw", serde_json::json!({}), SessionOptions::default())
        .await;
    ends_match("libSQL", &mut s).await;
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn duckdb_ends_a_comment_where_the_table_says() {
    let fx = crate::support::duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    ends_match("DuckDB", &mut s).await;
}

#[tokio::test]
async fn sql_server_ends_a_comment_where_the_table_says() {
    dbento_testkit::skip_without_mssql!();
    let fx = crate::support::ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    ends_match("SQL Server", &mut s).await;
}
