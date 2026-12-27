//! What a set with workspace files offers: the order, which file hides which, and that no file
//! ever changes a row that was there without it.
use super::{SnippetBody, SnippetOrigin, SnippetSet};
use crate::Engine;

const SQL: [Engine; 6] = [
    Engine::Postgres,
    Engine::Sqlite,
    Engine::Libsql,
    Engine::Mysql,
    Engine::Mssql,
    Engine::Duckdb,
];
const OTHER: [Engine; 5] = [
    Engine::Mongodb,
    Engine::Surrealdb,
    Engine::Redis,
    Engine::Dynamodb,
    Engine::S3,
];

type File = (String, Option<Engine>, SnippetBody);

fn file(word: &str, engine: Option<Engine>, body: &str) -> File {
    (word.to_owned(), engine, SnippetBody::parse(body).unwrap())
}
fn set(files: Vec<File>) -> SnippetSet {
    SnippetSet::built_in().with_workspace(files)
}
/// A built-in as its word, a workspace snippet as `word: body`.
fn rows(set: &SnippetSet, engine: Engine, prefix: &str, start: bool) -> Vec<String> {
    let offers = set.offers(engine, prefix, start);
    let row = |s: &std::sync::Arc<super::Snippet>| match s.origin() {
        SnippetOrigin::BuiltIn => s.trigger().to_owned(),
        SnippetOrigin::Workspace => format!("{}: {}", s.trigger(), s.body().text()),
    };
    offers.iter().map(row).collect()
}

#[test]
fn a_file_with_a_built_ins_word_comes_second_and_only_at_a_statement_start() {
    let set = set(vec![file("delw", None, "mine")]);
    assert_eq!(
        rows(&set, Engine::Sqlite, "delw", true),
        ["delw", "delw: mine"]
    );
    assert_eq!(rows(&set, Engine::Sqlite, "delw", false), [""; 0]);
    assert_eq!(rows(&set, Engine::Sqlite, "", true), [""; 0]);
}

#[test]
fn every_built_in_comes_before_every_file_and_both_go_by_word() {
    let files = ["delz", "dela", "DELB", "delwx"].map(|w| file(w, None, "f"));
    let set = set(files.into());
    assert_eq!(
        rows(&set, Engine::Postgres, "DEL", true),
        ["delw", "dela: f", "DELB: f", "delwx: f", "delz: f"]
    );
}

#[test]
fn an_engines_file_hides_the_general_one_and_no_built_in() {
    let set = set(vec![
        file("Selw", None, "all"),
        file("selw", Some(Engine::Postgres), "pg"),
        file("exa", None, "plan"),
        file("only", Some(Engine::Mssql), "ms"),
    ]);
    assert_eq!(
        rows(&set, Engine::Postgres, "selw", true),
        ["selw", "selw: pg"]
    );
    assert_eq!(
        rows(&set, Engine::Sqlite, "selw", true),
        ["selw", "Selw: all"]
    );
    assert_eq!(rows(&set, Engine::Mssql, "exa", true), ["exa: plan"]);
    assert_eq!(rows(&set, Engine::Mssql, "only", true), ["only: ms"]);
    assert_eq!(rows(&set, Engine::Sqlite, "only", true), [""; 0]);
}

#[test]
fn a_general_file_reaches_the_sql_engines_with_built_ins_and_no_others() {
    let set = set(vec![file("rec", None, "r")]);
    for engine in SQL {
        assert_eq!(rows(&set, engine, "rec", true), ["rec: r"], "{engine:?}");
    }
    for engine in OTHER {
        assert_eq!(rows(&set, engine, "rec", true), [""; 0], "{engine:?}");
    }
}

#[test]
fn no_file_changes_a_row_that_was_there_without_it() {
    let words = [
        "de", "del", "dela", "delw", "DELW", "delwx", "se", "sel", "selw", "select", "up", "updw",
        "ct", "cte", "ex", "exa", "in", "insv", "aa", "zz",
    ];
    let mut files = Vec::new();
    for word in words {
        files.push(file(word, None, "hostile"));
        files.extend(SQL.map(|e| file(word, Some(e), "hostile")));
    }
    let (with, without) = (set(files), SnippetSet::built_in());
    let mut prefixes: Vec<String> = ('a'..='z').map(String::from).collect();
    prefixes.push(String::new());
    for word in words {
        prefixes.extend((1..=word.len()).map(|n| word[..n].to_owned()));
    }
    for engine in SQL.into_iter().chain(OTHER) {
        for prefix in &prefixes {
            for start in [true, false] {
                let before = without.offers(engine, prefix, start);
                let after = with.offers(engine, prefix, start);
                let at = format!("{engine:?} {prefix:?} {start}");
                assert_eq!(after.get(..before.len()), Some(&before[..]), "{at}");
                let rest = &after[before.len()..];
                assert!(
                    rest.iter().all(|s| s.origin() == SnippetOrigin::Workspace),
                    "{at}"
                );
                assert!(start || after.is_empty(), "{at}");
            }
        }
    }
}
