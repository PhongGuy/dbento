//! Checks of the text a person types into a table form: a type, a default or a check.

use pg_query::protobuf::{KeywordKind, Token as PgToken};
use sqlite3_parser::dialect::TokenType;
use sqlite3_parser::lexer::{Scanner, sql::Tokenizer};

use super::DdlProblemKind;
use crate::Engine;
use crate::format::{lex, lex_escaped};

/// The longest text a field takes.
const MAX_BYTES: usize = 16 * 1024;

/// Where a typed text goes in the statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Type,
    Default,
    Check,
}

/// What an accepted text needs when it is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Accepted {
    /// The parser cannot read it, so only the server can say.
    pub(super) unreadable: bool,
    /// A SQLite default that is written without brackets.
    pub(super) bare: bool,
}

/// Checks that `text` stays in its `place` of the statement on `engine`: one item, with its quotes
/// and brackets closed, and nothing in it that ends or hides what follows.
pub(super) fn check(engine: Engine, place: Place, text: &str) -> Result<Accepted, DdlProblemKind> {
    if text.contains('\0') {
        return Err(DdlProblemKind::Nul);
    }
    if text.len() > MAX_BYTES {
        return Err(DdlProblemKind::TooLarge);
    }
    if text.chars().all(|c| is_space(engine, c)) {
        // A SQLite column needs no type.
        return match (engine, place) {
            (Engine::Sqlite, Place::Type) => Ok(Accepted::default()),
            _ => Err(DdlProblemKind::Empty),
        };
    }
    let tokens = match engine {
        Engine::Postgres => postgres_tokens(text)?,
        Engine::Sqlite => sqlite_tokens(text)?,
        Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => return Err(DdlProblemKind::NotOffered),
    };
    stays_inside(&tokens)?;
    if engine == Engine::Postgres && !reads_alike_everywhere(text) {
        return Err(DdlProblemKind::BackslashQuote);
    }
    Ok(Accepted::default())
}

/// One token that is no comment, as the engine's own lexer reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token<'a> {
    text: &'a str,
    lexeme: Lexeme,
}

/// What the lexer calls a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lexeme {
    Postgres {
        token: PgToken,
        keyword: KeywordKind,
    },
    Sqlite(TokenType),
}

/// Whether the lexer of `engine` skips `c` between tokens.
fn is_space(engine: Engine, c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}') || (engine == Engine::Postgres && c == '\u{b}')
}

/// The tokens of `text`, which must not be blank: the scanner reads a null pointer without a token.
fn postgres_tokens(text: &str) -> Result<Vec<Token<'_>>, DdlProblemKind> {
    let scanned = pg_query::scan_tokens(text).map_err(|_| DdlProblemKind::Unlexable)?;
    scanned
        .iter()
        .map(|t| {
            let token = PgToken::try_from(t.token).map_err(|_| DdlProblemKind::Unlexable)?;
            if matches!(token, PgToken::SqlComment | PgToken::CComment) {
                return Err(DdlProblemKind::Comment);
            }
            let range = usize::try_from(t.start)
                .ok()
                .zip(usize::try_from(t.end).ok());
            Ok(Token {
                text: range
                    .and_then(|(start, end)| text.get(start..end))
                    .ok_or(DdlProblemKind::Unlexable)?,
                lexeme: Lexeme::Postgres {
                    token,
                    keyword: t.keyword_kind(),
                },
            })
        })
        .collect()
}

/// The tokens of `text`. The lexer skips comments without a word, so they show only as a gap that
/// holds more than space.
fn sqlite_tokens(text: &str) -> Result<Vec<Token<'_>>, DdlProblemKind> {
    let mut scanner = Scanner::new(Tokenizer::new());
    let (mut tokens, mut commented, mut last) = (Vec::new(), false, 0);
    loop {
        let (start, found, end) = scanner
            .scan(text.as_bytes())
            .map_err(|_| DdlProblemKind::Unlexable)?;
        let gap = text.get(last..start).ok_or(DdlProblemKind::Unlexable)?;
        commented |= !gap.chars().all(|c| is_space(Engine::Sqlite, c));
        let Some((_, kind)) = found else { break };
        let token = text.get(start..end).ok_or(DdlProblemKind::Unlexable)?;
        // SQLite reads a byte order mark as a space, where this lexer sees part of a word.
        if token.contains('\u{feff}') && !token.starts_with(['\'', '"', '`', '[']) {
            return Err(DdlProblemKind::Unlexable);
        }
        tokens.push(Token {
            text: token,
            lexeme: Lexeme::Sqlite(kind),
        });
        last = end;
    }
    if commented {
        return Err(DdlProblemKind::Comment);
    }
    Ok(tokens)
}

/// Walks the tokens and returns the first one that would end the item or the statement, or that
/// the statement cannot hold.
fn stays_inside(tokens: &[Token<'_>]) -> Result<(), DdlProblemKind> {
    let mut open = Vec::new();
    for token in tokens {
        if token.is_parameter() {
            return Err(DdlProblemKind::Parameter);
        }
        // Quoted tokens keep their quotes, so none of them equals a lone mark.
        match token.text {
            ";" => return Err(DdlProblemKind::Semicolon),
            "," if open.is_empty() => return Err(DdlProblemKind::Comma),
            "(" => open.push(")"),
            "[" => open.push("]"),
            close @ (")" | "]") if open.pop() != Some(close) => {
                return Err(DdlProblemKind::Brackets);
            }
            _ => {}
        }
    }
    if open.is_empty() {
        Ok(())
    } else {
        Err(DdlProblemKind::Brackets)
    }
}

impl Token<'_> {
    fn is_parameter(&self) -> bool {
        match self.lexeme {
            Lexeme::Postgres { token, .. } => token == PgToken::Param,
            Lexeme::Sqlite(kind) => kind == TokenType::TK_VARIABLE,
        }
    }
}

/// Whether a Postgres session with `standard_conforming_strings` off, where a backslash escapes in
/// plain strings too, finds the same tokens in `text`.
fn reads_alike_everywhere(text: &str) -> bool {
    if !text.contains('\\') {
        return true;
    }
    let plain = lex(Engine::Postgres, text);
    plain.is_some() && plain == lex_escaped(text, text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine::{Postgres, Sqlite};
    use crate::ddl::DdlProblemKind as K;

    const PLACES: [Place; 3] = [Place::Type, Place::Default, Place::Check];

    fn refused(engine: Engine, place: Place, text: &str) -> Option<K> {
        check(engine, place, text).err()
    }

    #[test]
    fn text_that_could_leave_its_place_is_refused_everywhere() {
        for engine in [Postgres, Sqlite] {
            for place in PLACES {
                for (text, want) in [
                    ("int; DROP TABLE x", K::Semicolon),
                    ("(1;2)", K::Semicolon),
                    (";", K::Semicolon),
                    ("int) ; DROP TABLE x; --", K::Comment),
                    ("int -- x", K::Comment),
                    ("int --", K::Comment),
                    ("int /* x */", K::Comment),
                    ("int /* x", K::Unlexable),
                    ("'abc", K::Unlexable),
                    ("\"abc", K::Unlexable),
                    ("int)", K::Brackets),
                    ("f(1", K::Brackets),
                    (")(", K::Brackets),
                    ("int, evil int", K::Comma),
                    ("f(1), 2", K::Comma),
                    ("a\0b", K::Nul),
                ] {
                    assert_eq!(
                        refused(engine, place, text),
                        Some(want),
                        "{engine:?} {place:?} {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn what_quotes_hold_is_only_text() {
        for engine in [Postgres, Sqlite] {
            for place in [Place::Default, Place::Check] {
                for text in [
                    "f('; -- )', ',')",
                    "'a' || ';'",
                    "f(\"a;b\", '(')",
                    "f(1, 2)",
                ] {
                    assert_eq!(refused(engine, place, text), None, "{engine:?} {text:?}");
                }
            }
        }
        assert_eq!(refused(Postgres, Place::Check, "f($$ ; ) $$)"), None);
        assert_eq!(refused(Sqlite, Place::Check, "f([a;)b], `c,`)"), None);
    }

    #[test]
    fn square_brackets_count_on_postgres_and_quote_on_sqlite() {
        assert_eq!(
            refused(Postgres, Place::Check, "a = ANY(ARRAY[1, 2])"),
            None
        );
        assert_eq!(refused(Postgres, Place::Check, "a[1"), Some(K::Brackets));
        assert_eq!(
            refused(Postgres, Place::Check, "f(a[1)]"),
            Some(K::Brackets)
        );
        assert_eq!(refused(Sqlite, Place::Check, "a[1"), Some(K::Unlexable));
    }

    #[test]
    fn blank_text_is_a_problem_except_as_a_sqlite_type() {
        for engine in [Postgres, Sqlite] {
            for place in PLACES {
                for text in ["", " ", "\n\t "] {
                    let want = (engine, place) != (Sqlite, Place::Type);
                    let got = refused(engine, place, text);
                    assert_eq!(
                        got,
                        want.then_some(K::Empty),
                        "{engine:?} {place:?} {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sixteen_kib_is_the_most() {
        for engine in [Postgres, Sqlite] {
            let fits = format!("'{}'", "x".repeat(16 * 1024 - 2));
            assert_eq!(refused(engine, Place::Default, &fits), None);
            let over = format!("'{}'", "x".repeat(16 * 1024 - 1));
            assert_eq!(refused(engine, Place::Default, &over), Some(K::TooLarge));
        }
    }

    #[test]
    fn parameters_are_refused() {
        assert_eq!(
            refused(Postgres, Place::Check, "a > $1"),
            Some(K::Parameter)
        );
        for text in [
            "a > ?", "a > ?1", "a > :low", "a > @low", "a > $low", "$a(')')",
        ] {
            assert_eq!(
                refused(Sqlite, Place::Check, text),
                Some(K::Parameter),
                "{text}"
            );
        }
        // Postgres has `?` operators and casts with `::`.
        assert_eq!(
            refused(Postgres, Place::Check, "a ? 'k' AND b::int > 0"),
            None
        );
    }

    #[test]
    fn a_backslash_passes_only_where_every_session_reads_it_alike() {
        for text in [r"'\'", r"'a\' || 'b'", r"'\'', '"] {
            assert_eq!(
                refused(Postgres, Place::Default, text),
                Some(K::BackslashQuote),
                "{text}"
            );
        }
        for text in [r"a ~ '^\d+$'", r"E'\\'", r"E'it\'s' || 'x'", r"'a\\'"] {
            assert_eq!(refused(Postgres, Place::Check, text), None, "{text}");
        }
        assert_eq!(
            refused(Sqlite, Place::Default, r"'\'"),
            None,
            "SQLite has no escapes"
        );
    }

    #[test]
    fn a_byte_order_mark_hides_nothing_from_sqlite() {
        let hidden = "INT \u{feff}CONSTRAINT c";
        assert_eq!(refused(Sqlite, Place::Type, hidden), Some(K::Unlexable));
        assert_eq!(
            refused(Sqlite, Place::Default, "'\u{feff}'"),
            None,
            "quoted"
        );
    }

    #[test]
    fn a_string_that_goes_on_after_a_line_break_is_one_string() {
        // The second part keeps the escapes of the first, so its quote is not the end.
        for text in ["E'a'\n'\\' ; '", "'a'\n'\\' || '; '"] {
            assert_eq!(
                refused(Postgres, Place::Default, text),
                Some(K::BackslashQuote),
                "{text}"
            );
        }
        assert_eq!(refused(Postgres, Place::Default, "'a;'\n'b)'"), None);
    }

    #[test]
    fn only_what_the_engine_skips_counts_as_blank() {
        // A no-break space is a name to both engines, and a vertical tab is a space to Postgres alone.
        for engine in [Postgres, Sqlite] {
            assert_eq!(refused(engine, Place::Check, "\u{a0}"), None, "{engine:?}");
        }
        assert_eq!(refused(Postgres, Place::Type, "\u{b}"), Some(K::Empty));
        assert_eq!(refused(Sqlite, Place::Type, "\u{b}"), Some(K::Unlexable));
    }
}
