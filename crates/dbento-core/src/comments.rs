//! Where each engine ends a line comment, for every scan that has to skip one.

use crate::Engine;
use crate::classify::past_mysql_comments;
use crate::surreal::lex::past_blanks;

/// Every char that ends a line comment on some supported version of `engine`.
pub fn line_comment_ends(engine: Engine) -> &'static [char] {
    match engine {
        Engine::Postgres | Engine::Duckdb | Engine::Mssql => &['\n', '\r'],
        Engine::Surrealdb => &['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'],
        Engine::Sqlite
        | Engine::Libsql
        | Engine::Mysql
        | Engine::Dynamodb
        | Engine::Mongodb
        | Engine::Redis
        | Engine::S3 => &['\n'],
    }
}

/// Those of [`line_comment_ends`] that end one on every supported version of `engine`.
pub(crate) fn certain_line_comment_ends(engine: Engine) -> &'static [char] {
    match engine {
        // SurrealDB 4 ends them at a line feed only.
        Engine::Surrealdb => &['\n'],
        Engine::Postgres
        | Engine::Duckdb
        | Engine::Mssql
        | Engine::Sqlite
        | Engine::Libsql
        | Engine::Mysql
        | Engine::Dynamodb
        | Engine::Mongodb
        | Engine::Redis
        | Engine::S3 => line_comment_ends(engine),
    }
}

/// [`line_comment_ends`] for a scan of bytes; it finds the ASCII ends only, which is all of them
/// everywhere but on SurrealDB.
pub(crate) fn ends_line_comment(engine: Engine, byte: u8) -> bool {
    byte.is_ascii() && line_comment_ends(engine).contains(&char::from(byte))
}

/// `sql` past the blanks and comments that open it, by the comment rules of `engine`, with a line
/// comment ended at any of `ends`; MySQL's reader knows its own end and ignores them. Empty when a
/// comment never ends.
pub(crate) fn past_comments<'a>(engine: Engine, sql: &'a str, ends: &[char]) -> &'a str {
    match engine {
        Engine::Mysql => past_mysql_comments(sql),
        Engine::Surrealdb => &sql[past_blanks(sql, 0, ends)..],
        Engine::Postgres
        | Engine::Duckdb
        | Engine::Mssql
        | Engine::Sqlite
        | Engine::Libsql
        | Engine::Dynamodb
        | Engine::Mongodb
        | Engine::Redis
        | Engine::S3 => past_plain_comments(sql, ends),
    }
}

/// `sql` past the ASCII whitespace, `--` and `/* */` comments that open it.
fn past_plain_comments<'a>(sql: &'a str, ends: &[char]) -> &'a str {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        rest = if let Some(after) = rest.strip_prefix("--") {
            &after[after.find(ends).unwrap_or(after.len())..]
        } else if let Some(after) = rest.strip_prefix("/*") {
            &after[after.find("*/").map_or(after.len(), |i| i + 2)..]
        } else {
            return rest;
        };
    }
}

/// The ASCII letters that open `sql`, a slice of it.
pub(crate) fn opening_letters(sql: &str) -> &str {
    let end = sql
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(sql.len());
    &sql[..end]
}

/// The keyword `sql` opens with in each reading a warning has to consider, past any empty `;`
/// pieces if `past_empty`: by the engine's comment rules on some version and on every version, and
/// by a plain scan that ends `--` at a line feed only. Where they differ, the text was written to
/// be misread, or a nested comment hides the word that runs, so a warning takes the worst of them.
pub(crate) fn leading_words(engine: Engine, sql: &str, past_empty: bool) -> [&str; 3] {
    [
        word_past(sql, past_empty, |s| {
            past_comments(engine, s, line_comment_ends(engine))
        }),
        word_past(sql, past_empty, |s| {
            past_comments(engine, s, certain_line_comment_ends(engine))
        }),
        word_past(sql, past_empty, |s| past_plain_comments(s, &['\n'])),
    ]
}

/// The letters `sql` opens with once `past` has skipped its comments, and the empty `;` pieces
/// among them if `past_empty`.
fn word_past<'a>(sql: &'a str, past_empty: bool, past: impl Fn(&'a str) -> &'a str) -> &'a str {
    let mut rest = past(sql);
    while past_empty && let Some(after) = rest.strip_prefix(';') {
        rest = past(after);
    }
    opening_letters(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Engine; 11] = [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
        Engine::Libsql,
    ];

    #[test]
    fn a_certain_end_is_an_end_and_only_surrealdb_has_uncertain_ones() {
        for engine in ALL {
            let (some, every) = (line_comment_ends(engine), certain_line_comment_ends(engine));
            assert!(every.contains(&'\n'), "{engine:?}");
            assert!(every.iter().all(|c| some.contains(c)), "{engine:?}");
            assert_eq!(some != every, engine == Engine::Surrealdb, "{engine:?}");
        }
    }

    #[test]
    fn a_byte_ends_a_comment_only_where_its_char_does() {
        for engine in ALL {
            assert!(ends_line_comment(engine, b'\n'), "{engine:?}");
            let at_cr = line_comment_ends(engine).contains(&'\r');
            assert_eq!(ends_line_comment(engine, b'\r'), at_cr, "{engine:?}");
            // The last byte of many letters, never NEL on its own.
            assert!(!ends_line_comment(engine, 0x85), "{engine:?}");
        }
    }

    #[test]
    fn every_reading_of_a_text_gives_its_own_word() {
        let words = |engine, sql| leading_words(engine, sql, true);
        let split = "-- c\rBEGIN\nCOMMIT";
        assert_eq!(
            words(Engine::Surrealdb, split),
            ["BEGIN", "COMMIT", "COMMIT"]
        );
        assert_eq!(words(Engine::Postgres, split), ["BEGIN", "BEGIN", "COMMIT"]);
        assert_eq!(words(Engine::Sqlite, split), ["COMMIT"; 3]);
        assert_eq!(words(Engine::Mysql, "; # c\n; END"), ["END", "END", ""]);
        assert_eq!(leading_words(Engine::Sqlite, "; END", false), [""; 3]);
        assert_eq!(words(Engine::Postgres, "/* open"), [""; 3]);
    }
}
