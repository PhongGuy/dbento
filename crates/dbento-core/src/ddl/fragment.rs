//! Checks of the text a person types into a table form: a type, a default or a check.

use pg_query::protobuf::{KeywordKind, Token as PgToken};
use sqlite3_parser::ast::{Cmd, CreateTableBody, Stmt};
use sqlite3_parser::dialect::TokenType;
use sqlite3_parser::lexer::{
    Scanner,
    sql::{Parser, Tokenizer},
};
use sqlite3_parser::{Bump, FallibleIterator as _};

use super::DdlProblemKind;
use crate::Engine;
use crate::format::{lex, lex_escaped};
use crate::parse_stack::{NoTree, with_pg_tree};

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
    match place {
        Place::Type => check_type(engine, text, &tokens),
        Place::Default | Place::Check => Ok(Accepted::default()),
    }
}

/// Checks that `text` is a type and no more. The tokens alone rule out a clause, even a half one
/// that our own text would complete, so a type the parser cannot read is still safe to write.
fn check_type(
    engine: Engine,
    text: &str,
    tokens: &[Token<'_>],
) -> Result<Accepted, DdlProblemKind> {
    let starts = tokens.first().is_some_and(Token::starts_type);
    // After a dot, the first word of our own text would become the second part of the name.
    let ends = tokens.last().is_some_and(|t| t.text != ".");
    if !starts || !ends || has_clause_word(tokens) {
        return Err(DdlProblemKind::NotAType);
    }
    let reading = if engine == Engine::Postgres {
        read_postgres_type(text)
    } else if loses_its_end(text) {
        Reading::More
    } else {
        read_sqlite_type(text)
    };
    match reading {
        Reading::Type => Ok(Accepted::default()),
        Reading::More => Err(DdlProblemKind::NotAType),
        Reading::Unknown => Ok(Accepted {
            unreadable: true,
            ..Accepted::default()
        }),
    }
}

/// What a parser makes of a typed type.
enum Reading {
    Type,
    /// A type with a clause behind it.
    More,
    Unknown,
}

/// A cast takes only a type, where a column definition takes clauses too.
fn read_postgres_type(text: &str) -> Reading {
    match with_pg_tree(&format!("SELECT CAST(NULL AS {text})"), |_| ()) {
        Ok(()) => Reading::Type,
        Err(NoTree::Unread) => Reading::Unknown,
        Err(NoTree::Unparsable) => {
            match with_pg_tree(&format!("CREATE TABLE t (c {text})"), |_| ()) {
                Ok(()) => Reading::More,
                Err(NoTree::Unparsable | NoTree::Unread) => Reading::Unknown,
            }
        }
    }
}

fn read_sqlite_type(text: &str) -> Reading {
    let bump = Bump::new();
    let sql = format!("CREATE TABLE t (c {text})");
    match Parser::new(&bump, sql.as_bytes()).next() {
        Ok(Some(Cmd::Stmt(Stmt::CreateTable {
            body:
                CreateTableBody::ColumnsAndConstraints {
                    columns,
                    constraints: None,
                    ..
                },
            ..
        }))) if matches!(columns.as_slice(), [only] if only.constraints.is_empty()) => {
            Reading::Type
        }
        Ok(_) => Reading::More,
        Err(_) => Reading::Unknown,
    }
}

/// Whether SQLite drops the end of this type. Before 3.55 it looks at the letters and not at the
/// words, so `INTgenerated always` loses its end too.
fn loses_its_end(text: &str) -> bool {
    let text = text.trim_ascii_end().to_ascii_lowercase();
    text.strip_suffix("always")
        .is_some_and(|rest| rest.trim_ascii_end().ends_with("generated"))
}

/// Whether a word that starts a column clause stands outside brackets. After a dot it is a name.
fn has_clause_word(tokens: &[Token<'_>]) -> bool {
    let (mut depth, mut after_dot) = (0_usize, false);
    for token in tokens {
        match token.text {
            "(" | "[" => depth += 1,
            ")" | "]" => depth = depth.saturating_sub(1),
            _ if depth == 0 && !after_dot && token.is_clause_word() => return true,
            _ => {}
        }
        after_dot = token.text == ".";
    }
    false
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

    /// Whether a type can start here: at a word or a quoted name, and on SQLite at a string too.
    fn starts_type(&self) -> bool {
        match self.lexeme {
            Lexeme::Postgres { token, keyword } => {
                keyword != KeywordKind::NoKeyword
                    || matches!(token, PgToken::Ident | PgToken::Uident)
            }
            Lexeme::Sqlite(kind) => {
                kind != TokenType::TK_BLOB
                    && self.text.starts_with(|c: char| {
                        c.is_ascii_alphabetic()
                            || !c.is_ascii()
                            || matches!(c, '_' | '"' | '\'' | '`' | '[')
                    })
            }
        }
    }

    fn is_clause_word(&self) -> bool {
        match self.lexeme {
            // These three are reserved too, but stand in types such as `time with time zone`.
            Lexeme::Postgres { token, keyword } => {
                keyword == KeywordKind::ReservedKeyword
                    && !matches!(token, PgToken::Array | PgToken::With | PgToken::To)
            }
            Lexeme::Sqlite(kind) => matches!(
                kind,
                TokenType::TK_CONSTRAINT
                    | TokenType::TK_NOT
                    | TokenType::TK_NULL
                    | TokenType::TK_NOTNULL
                    | TokenType::TK_ISNULL
                    | TokenType::TK_DEFAULT
                    | TokenType::TK_PRIMARY
                    | TokenType::TK_UNIQUE
                    | TokenType::TK_CHECK
                    | TokenType::TK_REFERENCES
                    | TokenType::TK_COLLATE
                    | TokenType::TK_AS
                    | TokenType::TK_DEFERRABLE
            ),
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

    fn read(engine: Engine, place: Place, text: &str) -> Option<bool> {
        check(engine, place, text).ok().map(|a| a.unreadable)
    }

    #[test]
    fn ordinary_types_are_read() {
        for text in [
            "int",
            "int[]",
            "int ARRAY",
            "int array[3]",
            "varchar(10)",
            "numeric(10, 2)",
            "timestamp(3) with time zone",
            "double precision",
            "public.\"My t\"",
            "\"char\"",
            "interval day to second",
            "bit varying(3)",
            "serial",
            "vector(3)",
            "geometry(point, 4326)",
            "public.order",
        ] {
            assert_eq!(read(Postgres, Place::Type, text), Some(false), "{text}");
        }
        for text in [
            "",
            "INT",
            "VARCHAR(10)",
            "DECIMAL(10,2)",
            "UNSIGNED BIG INT",
            "'abc'",
            "\"my t\"",
            "[x y]",
            "TEXT",
        ] {
            assert_eq!(read(Sqlite, Place::Type, text), Some(false), "{text:?}");
        }
    }

    #[test]
    fn a_type_cannot_carry_a_clause() {
        for engine in [Postgres, Sqlite] {
            for text in [
                "int NOT NULL",
                "int null",
                "int DEFAULT 1",
                "int PRIMARY KEY",
                "int UNIQUE",
                "int CHECK (1 = 1)",
                "int REFERENCES x",
                "int COLLATE \"C\"",
                "int CONSTRAINT c",
                "int CONSTRAINT",
                "int CHECK (",
                "int default",
                "public.",
                "int public .",
                "int GENERATED ALWAYS AS (1)",
                "(1)",
                "(a WITH =)",
                "123",
                "+int",
            ] {
                let got = refused(engine, Place::Type, text);
                let open = text.ends_with('(').then_some(K::Brackets);
                assert_eq!(got, Some(open.unwrap_or(K::NotAType)), "{engine:?} {text}");
            }
        }
        for text in [
            "int GENERATED ALWAYS AS IDENTITY",
            "text STORAGE plain",
            "text COMPRESSION pglz",
            "int DEFERRABLE",
            "int USING",
            "'abc'",
        ] {
            assert_eq!(
                refused(Postgres, Place::Type, text),
                Some(K::NotAType),
                "{text}"
            );
        }
        // SQLite cuts a trailing GENERATED ALWAYS off the type without a word.
        for text in [
            "INT AS (1)",
            "INT GENERATED ALWAYS",
            "int generated\nalways",
            "INT NOTNULL",
        ] {
            assert_eq!(
                refused(Sqlite, Place::Type, text),
                Some(K::NotAType),
                "{text}"
            );
        }
    }

    #[test]
    fn a_type_the_parser_cannot_read_is_left_to_the_server() {
        assert_eq!(read(Postgres, Place::Type, "t.a%type"), Some(true));
        assert_eq!(read(Postgres, Place::Type, "int foo bar"), Some(true));
        assert_eq!(read(Sqlite, Place::Type, "VARCHAR(MAX)"), Some(true));
    }

    #[test]
    fn a_type_is_still_guarded_when_no_tree_can_be_read() {
        crate::parse_stack::fail_next_reads(4);
        assert_eq!(
            refused(Postgres, Place::Type, "int CONSTRAINT c"),
            Some(K::NotAType)
        );
        assert_eq!(read(Postgres, Place::Type, "int"), Some(true));
        crate::parse_stack::fail_next_reads(0);
    }

    #[test]
    fn sqlite_cuts_generated_always_by_its_letters_not_its_words() {
        for text in [
            "INTgeneratedalways",
            "INT xGENERATED  ALWAYS",
            "INT generatedALWAYS ",
        ] {
            assert_eq!(
                refused(Sqlite, Place::Type, text),
                Some(K::NotAType),
                "{text}"
            );
        }
        assert_eq!(
            read(Sqlite, Place::Type, "\"generated always\""),
            Some(false)
        );
        assert_eq!(read(Sqlite, Place::Type, "INT ALWAYS"), Some(false));
    }
}
