//! The editor's statement index: the statement around the caret, re-split only near an edit.
use dbento_app::completion::statement_base;
use dbento_app::statements::StatementIndex;
use dbento_core::{Engine, statement_ranges};
use gpui_kit::component::input::Rope;

/// The base a full split of `text` gives at `offset`.
fn full(engine: Engine, text: &str, offset: usize) -> std::ops::Range<usize> {
    statement_base(&statement_ranges(engine, text), offset, text.len())
}

const SQLITE: &str = "SELECT 1;\n-- a comment; still a comment\nSELECT 'a;b' FROM t;\n\n\
    CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET x = 1; END;\nSELECT x FROM ";
const PG: &str = "SELECT 1; SELECT $$ a ; b $$ FROM t; /* x; /* y; */ z; */ SELECT \"a;\" FROM u;\n\
    SELECT x FROM ";

const DUCK: &str = "SELECT 1a; PRAGMA threads=2;; SELECT 2 AS `;`; /* x; /* y; */ z; */ SELECT $$ ; $$;\n\
    SELECT x FROM ";
const DUCK_WIDE: &str = "\u{feff}SELECT 'æ;' AS ø; /* ' */;\u{a0}SELECT 1 AS a\u{a0}$$; SELECT 2$$; -- é;\r\n\
    SELECT $é$;$é$; SELECT x FROM ";

// Typing, deleting and jumping the caret around must find what a full split finds.
#[test]
fn the_index_agrees_with_a_full_split_through_edits() {
    for (engine, sql) in [
        (Engine::Sqlite, SQLITE),
        (Engine::Postgres, PG),
        (Engine::Duckdb, DUCK),
        (Engine::Duckdb, DUCK_WIDE),
    ] {
        let mut ix = StatementIndex::new(engine);
        let mut text = sql.to_owned();
        let mut check = |text: &str| {
            let rope = Rope::from(text);
            for offset in (0..=text.len()).filter(|&o| text.is_char_boundary(o)) {
                assert_eq!(
                    ix.around(&rope, offset),
                    full(engine, text, offset),
                    "{engine:?} at {offset} in {text:?}"
                );
            }
        };
        check(&text);
        for c in "orders; SELECT 2".chars() {
            text.push(c);
            check(&text);
        }
        text.insert_str(text.ceil_char_boundary(10), "UPDATE t SET y = 2;");
        check(&text);
        text.replace_range(0..3, "");
        check(&text);
    }
}

// Typing on at the end of an unfinished statement keeps it one statement.
#[test]
fn typing_at_the_end_extends_the_last_statement() {
    let mut ix = StatementIndex::new(Engine::Sqlite);
    let mut text = "SELECT 1; SELECT * FROM A".to_owned();
    ix.around(&Rope::from(text.as_str()), text.len());
    text.push('l');
    let at = text.len();
    assert_eq!(
        ix.around(&Rope::from(text.as_str()), at),
        full(Engine::Sqlite, &text, at)
    );
}

// A statement whose range stops at its last token, before trailing spaces, is still open:
// the word typed after the space belongs to it, not to a statement of its own.
#[test]
fn a_space_after_the_last_word_keeps_the_statement_open() {
    for engine in [
        Engine::Dynamodb,
        Engine::Surrealdb,
        Engine::Sqlite,
        Engine::Postgres,
        Engine::Duckdb,
    ] {
        let mut ix = StatementIndex::new(engine);
        let mut text = String::new();
        for c in "SELECT * FROM O".chars() {
            text.push(c);
            let at = text.len();
            assert_eq!(
                ix.around(&Rope::from(text.as_str()), at),
                full(engine, &text, at),
                "{engine:?} in {text:?}"
            );
        }
    }
}

// A keystroke in the middle of a big buffer splits the statements around it, not the buffer.
#[test]
fn a_keystroke_splits_only_near_the_caret() {
    let ascii = "INSERT INTO t VALUES (1, 'some text; with a semicolon');\n";
    let wide = "INSERT INTO t VALUES (1a,\u{a0}'blåbær; `grød`', 2 AS `;`);\n";
    for (engine, stmt) in [
        (Engine::Sqlite, ascii),
        (Engine::Duckdb, ascii),
        (Engine::Duckdb, wide),
    ] {
        let mut text = stmt.repeat(20_000);
        let caret = text.len() / 2 - text.len() / 2 % stmt.len() + 12;
        let mut ix = StatementIndex::new(engine);
        ix.around(&Rope::from(text.as_str()), caret);
        text.insert(caret, 'x');
        let rope = Rope::from(text.as_str());
        assert_eq!(
            ix.around(&rope, caret + 1),
            full(engine, &text, caret + 1),
            "{engine:?}"
        );
        assert!(
            ix.last_split_bytes() < 64 * 1024,
            "{engine:?} split {} of {} bytes",
            ix.last_split_bytes(),
            text.len()
        );
    }
}

/// Times a keystroke's completion in the middle of a 5 MB buffer: the old path copies the rope
/// and splits it whole, the index splits near the caret. Run with `--ignored --nocapture`.
#[test]
#[ignore]
fn time_a_keystroke_in_a_large_buffer() {
    use dbento_app::completion::{complete, complete_in};
    use dbento_app::schema_tree::CatalogTree;
    use std::time::Instant;
    let stmt = "INSERT INTO t VALUES (1, 'some text; with a semicolon', 42);\n";
    let mut text = stmt.repeat(5 * 1024 * 1024 / stmt.len());
    let mut caret = text.len() / 2 - text.len() / 2 % stmt.len();
    text.insert_str(caret, "SELECT  FROM t;\n");
    caret += 7;
    let tree = CatalogTree::new();
    let mut ix = StatementIndex::new(Engine::Sqlite);
    ix.around(&Rope::from(text.as_str()), caret);
    let (mut old, mut new, mut split) = (Vec::new(), Vec::new(), 0);
    for c in "abcdefghijklmnopqrstuvwxyz".chars().cycle().take(50) {
        text.insert(caret, c);
        caret += 1;
        let rope = Rope::from(text.as_str());
        let t = Instant::now();
        let whole = rope.to_string();
        let a = complete(Engine::Sqlite, &whole, caret, &tree, "c", Some("main"));
        old.push(t.elapsed());
        let t = Instant::now();
        let base = ix.around(&rope, caret);
        let piece = rope.slice(base.clone()).to_string();
        let b = complete_in(
            Engine::Sqlite,
            &piece,
            base.start,
            caret,
            &tree,
            "c",
            Some("main"),
        );
        new.push(t.elapsed());
        split = split.max(ix.last_split_bytes());
        assert_eq!(a, b);
    }
    let med = |v: &mut Vec<std::time::Duration>| {
        v.sort();
        v[v.len() / 2]
    };
    println!(
        "buffer {} bytes; median per keystroke: whole {:?}, index {:?}; index split at most {split} bytes",
        text.len(),
        med(&mut old),
        med(&mut new)
    );
}
