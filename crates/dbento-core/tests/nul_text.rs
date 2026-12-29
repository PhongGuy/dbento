//! Text holding a NUL, which no engine reads raw, is spelled out so a filter, a page cursor and
//! an INSERT still name exactly the stored value.
use crate::support::paging::assert_pages_match;
use crate::support::{Cell, Fixture, sqlite_fixture, text};
use dbento_core::export::sql_literal;
use dbento_core::{
    Browse, CellRef, Engine, ReferencingPart, SessionOptions, Sort, SortValue, browse_sql,
    check_filter, key_filter, quote_literal, referencing_filter,
};

fn nul(s: &str) -> SortValue {
    SortValue::Text(s.into())
}

#[test]
fn a_nul_is_spelled_out_where_the_engine_has_a_function_for_it() {
    for (engine, want) in [
        (Engine::Sqlite, "('it''s' || char(0) || '')"),
        (Engine::Libsql, "('it''s' || char(0) || '')"),
        (Engine::Duckdb, "('it''s' || chr(0) || '')"),
        (Engine::Mssql, "(N'it''s' + NCHAR(0) + N'')"),
    ] {
        assert_eq!(quote_literal(engine, "it's\0"), want, "{engine:?}");
        let filter = format!("id = {want}");
        assert_eq!(check_filter(engine, &filter), Ok(()), "{engine:?}");
    }
    assert_eq!(quote_literal(Engine::Sqlite, "it's"), "'it''s'");
    // SQL Server cuts a joined NVARCHAR at 4000 characters unless one side is NVARCHAR(MAX).
    let long = format!("{}\0b", "a".repeat(4000));
    let written = quote_literal(Engine::Mssql, &long);
    assert!(
        written.starts_with("(CAST(N'aaa")
            && written.ends_with("' AS NVARCHAR(MAX)) + NCHAR(0) + N'b')"),
        "{written}"
    );
}

/// The stored values a text with a NUL could be confused with, tagged.
const VALUES: &str = "('a' || char(0) || 'b', 'nul'), ('a', 'cut'), ('ab', 'joined'), \
    ('A' || char(0) || 'B', 'upper'), (X'610062', 'blob'), ('a' || char(0) || 'c', 'other')";

async fn tags(fx: &Fixture, table: &str, filter: Option<String>) -> Vec<Cell> {
    let filter = Some(filter.expect("a filter"));
    let sql = browse_sql(&fx.target(table).await, &Browse::new(filter, None)).unwrap();
    let rows = fx.rows(&sql).await;
    let mut tags: Vec<Cell> = rows.into_iter().filter_map(|mut r| r.pop()).collect();
    tags.sort_by_key(|t| format!("{t:?}"));
    tags
}

#[tokio::test]
async fn a_sqlite_key_with_a_nul_finds_exactly_its_row() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let fx = sqlite_fixture(
            &format!(
                "PRAGMA encoding = '{encoding}'; \
                 CREATE TABLE typed(k TEXT, tag TEXT); INSERT INTO typed VALUES {VALUES}; \
                 CREATE TABLE untyped(k, tag TEXT); INSERT INTO untyped VALUES {VALUES}; \
                 CREATE TABLE number(k NUMERIC, tag TEXT); INSERT INTO number VALUES {VALUES}; \
                 CREATE TABLE folded(k TEXT COLLATE NOCASE, tag TEXT); \
                 INSERT INTO folded VALUES {VALUES};"
            ),
            "",
        );
        let filter = || key_filter(Engine::Sqlite, &[("k".to_owned(), nul("a\0b"))]);
        for table in ["typed", "untyped", "number"] {
            let got = tags(&fx, table, filter()).await;
            assert_eq!(got, [text("nul")], "{encoding} {table}");
        }
        // The column's own collation still applies, as it does to a plain literal.
        let got = tags(&fx, "folded", filter()).await;
        let folded = fx.count("SELECT count(*) FROM folded WHERE k = 'a' || char(0) || 'b'");
        assert_eq!(got.len() as i64, folded, "{encoding}");
        assert!(got.contains(&text("nul")), "{encoding}: {got:?}");
        // A child column under a BINARY parent compares by bytes whatever its own collation.
        for (table, parent) in [("typed", "TEXT"), ("folded", "TEXT"), ("untyped", "")] {
            let part = ReferencingPart::new("k", nul("a\0b"), parent);
            let got = tags(&fx, table, referencing_filter(Engine::Sqlite, &[part])).await;
            assert_eq!(got, [text("nul")], "{encoding} {table} by reference");
        }
    }
}

#[tokio::test]
async fn sqlite_pages_past_text_with_a_nul_under_every_sort() {
    let fx = sqlite_fixture(
        &format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT, f TEXT COLLATE NOCASE, u); \
             CREATE TEMP TABLE v(k, tag); INSERT INTO v VALUES {VALUES}; \
             INSERT INTO t(k, f, u) SELECT a.k, b.k, a.k FROM v a, v b;"
        ),
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("t").await;
    for column in ["k", "f", "u"] {
        for descending in [false, true] {
            let sort = Browse::new(None, Some(Sort::new(column, descending)));
            assert_pages_match(&mut s, &t, &sort, 3).await;
        }
    }
}

// SQLite allows an expression 1000 deep, and each NUL joins twice.
#[tokio::test]
async fn text_with_too_many_nuls_to_spell_out_gives_no_filter() {
    let fx = sqlite_fixture("CREATE TABLE t(k, tag TEXT)", "");
    let filter = |n: usize| {
        let value = nul(&"\0".repeat(n));
        key_filter(Engine::Sqlite, &[("k".to_owned(), value)])
    };
    assert_eq!(
        tags(&fx, "t", filter(200)).await,
        [] as [Cell; 0],
        "it runs"
    );
    assert_eq!(filter(201), None);
}

#[test]
fn an_exported_sqlite_text_with_a_nul_reads_back_whole() {
    let literal = sql_literal(Engine::Sqlite, CellRef::Text("a\0b"), "TEXT", None, false).unwrap();
    let fx = sqlite_fixture(
        &format!("CREATE TABLE t(k); INSERT INTO t VALUES ({literal});"),
        "",
    );
    assert_eq!(
        fx.count("SELECT hex(k) = '610062' AND typeof(k) = 'text' FROM t"),
        1
    );
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_key_with_a_nul_finds_exactly_its_row() {
    let fx = crate::support::duckdb_fixture(
        "CREATE TABLE t(k VARCHAR, tag VARCHAR); INSERT INTO t VALUES \
         ('a' || chr(0) || 'b', 'nul'), ('a', 'cut'), ('ab', 'joined'), ('a' || chr(0) || 'c', 'other')",
        "",
    );
    let filter = key_filter(Engine::Duckdb, &[("k".to_owned(), nul("a\0b"))]).unwrap();
    assert_eq!(check_filter(Engine::Duckdb, &filter), Ok(()));
    let tag = fx
        .scalar(&format!(
            "SELECT string_agg(tag, ',') FROM t WHERE {filter}"
        ))
        .await;
    assert_eq!(tag, text("nul"));
    // The most NULs a filter spells out still parse.
    let many = [("k".to_owned(), nul(&"\0".repeat(200)))];
    let filter = key_filter(Engine::Duckdb, &many).unwrap();
    let none = fx
        .scalar(&format!("SELECT count(*) FROM t WHERE {filter}"))
        .await;
    assert_eq!(none, text("0"));
}
