//! The reserved lists, held against the engines that run in process.

use super::{KEYWORDS, names};

fn words() -> impl Iterator<Item = &'static str> {
    KEYWORDS
        .split_ascii_whitespace()
        .chain(["key", "first", "last"])
}

#[test]
fn sqlite_takes_no_reserved_word_for_a_name_and_every_other_word_for_one() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch("create table base (a int)").unwrap();
    let places = [
        "create table @ (a int)",
        "create table t (@ int)",
        "select 1 as @",
        "select 1 @",
        "select * from base @",
        "with @ as (select 1) select 1",
    ];
    for word in words() {
        let named = places
            .iter()
            .any(|place| db.prepare(&place.replace('@', word)).is_ok());
        let reserved = super::listed(names::SQLITE_RESERVED, word);
        assert_eq!(named, !reserved, "{word}");
    }
}

#[cfg(feature = "duckdb")]
#[test]
fn duckdb_reserves_the_words_of_its_list_and_no_other() {
    let db = duckdb::Connection::open_in_memory().unwrap();
    let mut statement = db
        .prepare("select keyword_name from duckdb_keywords() where keyword_category = 'reserved'")
        .unwrap();
    let reserved: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for word in words() {
        let listed = super::listed(names::DUCKDB_RESERVED, word);
        assert_eq!(listed, reserved.iter().any(|r| r == word), "{word}");
    }
}
