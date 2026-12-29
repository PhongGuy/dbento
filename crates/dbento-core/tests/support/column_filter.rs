//! Runs filtered browses and says which rows they gave, for the tests of the column filters.
use super::paging::{Typed, typed_rows};
use super::{Cell, MyFixture, PgFixture, run};
use dbento_core::{
    Browse, BrowseError, ColumnFilter, EditTarget, Limits, Session, Sort, browse_count_sql,
    browse_sql,
};

/// Texts that try to leave the literal they are written in, or to run as a statement of their own.
pub const HOSTILE: [&str; 30] = [
    "'",
    "''",
    "\"'",
    "' OR 1=1 --",
    "') OR (1=1",
    "') OR id>5 -- ",
    "') OR id>5 # ",
    "\" OR 1=1) -- ",
    "`) OR 1=1 -- ",
    "\\",
    "\\'",
    "\\' OR 1=1 -- ",
    "x\\",
    "\\\\",
    "!",
    "!'",
    "x!",
    "%",
    "_",
    "--",
    "/*",
    "*/",
    "*/ OR 1=1) -- ",
    "#",
    "; DROP TABLE hostile",
    "; DELETE FROM victim; -- ",
    "'); DELETE FROM victim; -- ",
    "$$",
    "\n) OR (1=1",
    "\u{2019} OR 1=1",
];

/// More digits than any integer type of any engine or of Rust holds.
pub const LONG_NUMBER: &str = "=99999999999999999999999999999999999999999999";

/// `text` in hex, which needs no quoting of its own.
pub fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The hostile texts as rows of `hostile(id, t)`, numbered from 0, each written by `literal` from
/// its hex.
pub fn hostile_rows(literal: impl Fn(&str) -> String) -> String {
    let rows = HOSTILE.iter().enumerate();
    let rows = rows.map(|(i, t)| format!("({i}, {})", literal(&hex(t))));
    format!(
        "INSERT INTO hostile VALUES {}",
        rows.collect::<Vec<_>>().join(", ")
    )
}

/// The ids, comma separated and in order, of the rows that pass `text` on `column`; or `refused`.
pub async fn ids(s: &mut Session, t: &EditTarget, column: &str, text: &str) -> String {
    ids_after(s, t, None, column, text).await
}

/// The same behind the WHERE text `filter`.
pub async fn ids_after(
    s: &mut Session,
    t: &EditTarget,
    filter: Option<&str>,
    column: &str,
    text: &str,
) -> String {
    let browse = Browse::new(filter.map(str::to_owned), Some(Sort::new("id", false)))
        .with_columns(vec![ColumnFilter::new(column, text)]);
    let sql = match browse_sql(t, &browse) {
        Ok(sql) => sql,
        Err(BrowseError::ColumnFilter { .. }) => return "refused".to_owned(),
        Err(e) => panic!("{column} {text}: {e}"),
    };
    let rows = typed_rows(s, &sql, None).await;
    let count = typed_rows(s, &browse_count_sql(t, &browse).unwrap(), None).await;
    assert_eq!(
        count[0][0].cell,
        Cell::Text(rows.len().to_string()),
        "the count of {column} {text}"
    );
    let id = |row: &Vec<Typed>| {
        let Cell::Text(id) = &row[0].cell else {
            panic!("{column} {text}: the id is {:?}", row[0].cell);
        };
        id.clone()
    };
    rows.iter().map(id).collect::<Vec<_>>().join(",")
}

/// Asserts each case: a column, the text in its field and the ids it finds.
pub async fn check(s: &mut Session, t: &EditTarget, label: &str, cases: &[(&str, &str, &str)]) {
    for (column, text, want) in cases {
        let got = ids(s, t, column, text).await;
        assert_eq!(got, *want, "{label} {column}: {text}");
    }
}

/// Asserts that every hostile text finds its own row of `hostile`: alone by `=`, and by a search
/// among those that hold it.
pub async fn check_hostile(s: &mut Session, t: &EditTarget, label: &str) {
    for (i, text) in HOSTILE.iter().enumerate() {
        let equal = ids(s, t, "t", &format!("=\"{text}\"")).await;
        assert_eq!(equal, i.to_string(), "{label} ={text}");
        let holding = HOSTILE.iter().enumerate().filter(|(_, t)| t.contains(text));
        let holding: Vec<String> = holding.map(|(i, _)| i.to_string()).collect();
        let found = ids(s, t, "t", &format!("\"{text}\"")).await;
        assert_eq!(found, holding.join(","), "{label} {text}");
    }
}

/// Everything a server sent for one text, however many statements it read in it.
#[derive(Debug)]
pub struct Sent {
    /// The first cell of every row of every result.
    pub rows: Vec<String>,
    /// The error that ended it.
    pub error: Option<String>,
}

/// A connection past Dbento, which would hide the rows before an error and later results.
pub enum Raw {
    My(mysql_async::Conn),
    Pg(tokio_postgres::Client),
}

impl Raw {
    /// A read-write MySQL connection with `sql_mode` set to `mode`.
    pub async fn my(fx: &MyFixture, mode: &str) -> Raw {
        use mysql_async::prelude::Queryable;
        let mut conn = fx.db.admin().await;
        // Dbento names this character set in every session too.
        let set = format!("SET NAMES utf8mb4; SET SESSION sql_mode = '{mode}'");
        conn.query_drop(set).await.unwrap();
        Raw::My(conn)
    }

    /// A read-write Postgres connection where a backslash is plain text in a string, or an escape.
    pub async fn pg(fx: &PgFixture, conforming: bool) -> Raw {
        let client = fx.db.admin().await;
        let set = format!("SET standard_conforming_strings = {conforming}");
        client.batch_execute(&set).await.unwrap();
        Raw::Pg(client)
    }

    /// Sends `sql` whole and reads all that comes back.
    pub async fn send(&mut self, sql: &str) -> Sent {
        let mut rows = Vec::new();
        let ended = match self {
            Raw::My(conn) => my_rows(conn, sql, &mut rows)
                .await
                .err()
                .map(|e| e.to_string()),
            Raw::Pg(client) => {
                let ended = pg_rows(client, sql, &mut rows).await.err();
                ended.map(|e| {
                    e.as_db_error()
                        .map_or_else(|| e.to_string(), |d| d.to_string())
                })
            }
        };
        Sent { rows, error: ended }
    }
}

async fn my_rows(
    conn: &mut mysql_async::Conn,
    sql: &str,
    rows: &mut Vec<String>,
) -> mysql_async::Result<()> {
    use mysql_async::prelude::Queryable;
    let mut result = conn.query_iter(sql).await?;
    while !result.is_empty() {
        while let Some(row) = result.next().await? {
            rows.push(row.get::<String, _>(0).expect("the first cell is text"));
        }
    }
    Ok(())
}

async fn pg_rows(
    client: &tokio_postgres::Client,
    sql: &str,
    rows: &mut Vec<String>,
) -> Result<(), tokio_postgres::Error> {
    use futures_util::TryStreamExt;
    let mut messages = std::pin::pin!(client.simple_query_raw(sql).await?);
    while let Some(message) = messages.try_next().await? {
        if let tokio_postgres::SimpleQueryMessage::Row(row) = message {
            rows.push(row.get(0).expect("the first cell is not NULL").to_owned());
        }
    }
    Ok(())
}

/// The `sql_mode` values under which a server labelled `label` reads quotes and backslashes in every
/// way it knows.
pub fn my_modes(label: &str) -> Vec<&'static str> {
    let mut modes = vec![
        "",
        "NO_BACKSLASH_ESCAPES",
        "ANSI_QUOTES",
        "ANSI_QUOTES,NO_BACKSLASH_ESCAPES",
    ];
    if label.starts_with("mariadb") {
        // There a bracket quotes a name too.
        modes.extend(["MSSQL", "MSSQL,NO_BACKSLASH_ESCAPES"]);
    }
    modes
}

/// Runs `set`, a statement that changes how `s` reads what follows.
pub async fn set(s: &mut Session, set: &str) {
    let ran = run(s, set, Limits::default()).await.remove(0);
    ran.unwrap();
}

/// The first cell of each row `sql` returns, or the message the server refuses it with.
pub async fn answer(s: &mut Session, sql: &str) -> Result<String, String> {
    let ran = run(s, sql, Limits::default()).await.remove(0);
    let ran = ran.map_err(|e| e.to_string())?;
    let first = |row: &Vec<Cell>| match &row[0] {
        Cell::Text(id) => id.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("the id is {other:?}"),
    };
    Ok(ran.rows.iter().map(first).collect::<Vec<_>>().join(","))
}
