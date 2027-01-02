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
        Place::Default | Place::Check => check_expression(engine, place, text, &tokens),
    }
}

/// The double-quoted words of an accepted SQLite `text`, without their quotes. One before a dot
/// names a table, so it is left out.
pub(super) fn quoted_words(text: &str) -> Vec<String> {
    let tokens = sqlite_tokens(text).unwrap_or_default();
    let quoted = tokens.iter().enumerate().filter_map(|(i, token)| {
        let word = token.text.strip_prefix('"')?.strip_suffix('"')?;
        let qualifies = tokens.get(i + 1).is_some_and(|next| next.text == ".");
        (!qualifies).then(|| word.replace("\"\"", "\""))
    });
    quoted.collect()
}

/// Checks that `text` is a type and no more. The tokens alone rule out every clause that starts
/// with a reserved word, even a half one that our own text would complete. STORAGE, COMPRESSION
/// and OPTIONS are ordinary names too, so only the parser can tell those clauses from a type.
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

/// Checks that `text` says what it seems to say as a default or a check. Brackets go around it, so
/// one the parser cannot read is still safe to write.
fn check_expression(
    engine: Engine,
    place: Place,
    text: &str,
    tokens: &[Token<'_>],
) -> Result<Accepted, DdlProblemKind> {
    let default = place == Place::Default;
    if has_postfix_not_null(tokens) {
        return Err(if default {
            DdlProblemKind::DefaultNotNull
        } else {
            DdlProblemKind::CheckNotNull
        });
    }
    let bare_word = matches!(tokens, [only] if only.is_bare_word());
    if default && (bare_word || is_unquoted_date(engine, text)) {
        return Err(DdlProblemKind::BareWord);
    }
    Ok(Accepted {
        unreadable: !reads_as_expression(engine, text),
        bare: default && is_sqlite_literal(tokens),
    })
}

/// Whether NOT NULL or NOTNULL stands anywhere without IS. At the start it is refused too: there
/// it is the expression NULL, a default of NULL or a check that lets every row in.
fn has_postfix_not_null(tokens: &[Token<'_>]) -> bool {
    let mut before = None;
    for (i, token) in tokens.iter().enumerate() {
        match token.null_word() {
            Some(NullWord::NotNull) => return true,
            Some(NullWord::Not)
                if before != Some(NullWord::Is)
                    && tokens.get(i + 1).and_then(Token::null_word) == Some(NullWord::Null) =>
            {
                return true;
            }
            _ => {}
        }
        before = token.null_word();
    }
    false
}

/// Whether `text` is a date such as `2024-01-01`, which SQL subtracts to the number 2022.
fn is_unquoted_date(engine: Engine, text: &str) -> bool {
    let date = text.trim_matches(|c| is_space(engine, c)).as_bytes();
    date.len() == 10
        && date.iter().enumerate().all(|(i, byte)| match i {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// Whether SQLite takes these tokens as a default without brackets: one literal, or a sign and a
/// number.
fn is_sqlite_literal(tokens: &[Token<'_>]) -> bool {
    match tokens {
        [only] => only.is_sqlite_literal(),
        [sign, number] => matches!(
            (sign.lexeme, number.lexeme),
            (
                Lexeme::Sqlite(TokenType::TK_PLUS | TokenType::TK_MINUS),
                Lexeme::Sqlite(TokenType::TK_INTEGER | TokenType::TK_FLOAT)
            )
        ),
        _ => false,
    }
}

fn reads_as_expression(engine: Engine, text: &str) -> bool {
    if engine == Engine::Postgres {
        return with_pg_tree(&format!("SELECT ({text})"), |_| ()).is_ok();
    }
    let bump = Bump::new();
    let sql = format!("CREATE TABLE t (c, CHECK ({text}))");
    matches!(Parser::new(&bump, sql.as_bytes()).next(), Ok(Some(_)))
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

/// The words that IS NOT NULL and its look-alikes are made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NullWord {
    Is,
    Not,
    Null,
    NotNull,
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

    fn null_word(&self) -> Option<NullWord> {
        let words = [
            (PgToken::Is, TokenType::TK_IS, NullWord::Is),
            (PgToken::Not, TokenType::TK_NOT, NullWord::Not),
            (PgToken::NullP, TokenType::TK_NULL, NullWord::Null),
            (PgToken::Notnull, TokenType::TK_NOTNULL, NullWord::NotNull),
        ];
        let found = words
            .into_iter()
            .find(|(postgres, sqlite, _)| match self.lexeme {
                Lexeme::Postgres { token, .. } => token == *postgres,
                Lexeme::Sqlite(kind) => kind == *sqlite,
            });
        found.map(|(.., word)| word)
    }

    /// Whether this token alone names a column and not a value.
    fn is_bare_word(&self) -> bool {
        match self.lexeme {
            // The other keywords are values such as `true` and `current_user`, or no expression.
            Lexeme::Postgres { token, keyword } => {
                matches!(token, PgToken::Ident | PgToken::Uident)
                    || matches!(
                        keyword,
                        KeywordKind::UnreservedKeyword | KeywordKind::ColNameKeyword
                    )
            }
            Lexeme::Sqlite(_) => {
                let truth = ["true", "false"];
                self.starts_type()
                    && !self.is_sqlite_literal()
                    && !truth.iter().any(|t| self.text.eq_ignore_ascii_case(t))
            }
        }
    }

    fn is_sqlite_literal(&self) -> bool {
        matches!(
            self.lexeme,
            Lexeme::Sqlite(
                TokenType::TK_INTEGER
                    | TokenType::TK_FLOAT
                    | TokenType::TK_STRING
                    | TokenType::TK_BLOB
                    | TokenType::TK_NULL
                    | TokenType::TK_CTIME_KW
            )
        )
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
    fn a_clause_word_inside_brackets_is_part_of_the_type() {
        assert_eq!(read(Postgres, Place::Type, "s.t(null)"), Some(false));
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

    #[test]
    fn a_postfix_not_null_is_refused() {
        for engine in [Postgres, Sqlite] {
            for text in [
                "a > 0 NOT NULL",
                "(a > 0 not\nnull)",
                "a NOTNULL",
                "f((a notnull))",
            ] {
                assert_eq!(
                    refused(engine, Place::Check, text),
                    Some(K::CheckNotNull),
                    "{text}"
                );
            }
            for text in ["0 NOT NULL", "(0 NOT NULL)", "0 NOTNULL"] {
                assert_eq!(
                    refused(engine, Place::Default, text),
                    Some(K::DefaultNotNull),
                    "{text}"
                );
            }
            for text in [
                "a IS NOT NULL",
                "a is not\nnull",
                "NOT a",
                "a = 'NOT NULL'",
                "NOT (a IS NULL)",
            ] {
                assert_eq!(
                    read(engine, Place::Check, text),
                    Some(false),
                    "{engine:?} {text}"
                );
            }
        }
    }

    #[test]
    fn a_default_of_one_bare_word_needs_quotes() {
        for engine in [Postgres, Sqlite] {
            for text in ["abc", "active", "\"abc\"", "today", "key"] {
                assert_eq!(
                    refused(engine, Place::Default, text),
                    Some(K::BareWord),
                    "{engine:?} {text}"
                );
            }
            for text in [
                "true",
                "FALSE",
                "null",
                "current_date",
                "CURRENT_TIMESTAMP",
                "'abc'",
                "1",
            ] {
                assert_eq!(
                    read(engine, Place::Default, text),
                    Some(false),
                    "{engine:?} {text}"
                );
            }
            // A lone column is a fair check.
            assert_eq!(
                read(engine, Place::Check, "active"),
                Some(false),
                "{engine:?}"
            );
        }
        for text in [
            "current_user",
            "localtimestamp",
            "session_user",
            "user",
            "now()",
            "'{}'::jsonb",
        ] {
            assert_eq!(read(Postgres, Place::Default, text), Some(false), "{text}");
        }
    }

    #[test]
    fn an_unquoted_date_as_a_default_needs_quotes() {
        for engine in [Postgres, Sqlite] {
            for text in ["2024-01-01", " 2024-12-31\n"] {
                assert_eq!(
                    refused(engine, Place::Default, text),
                    Some(K::BareWord),
                    "{engine:?} {text:?}"
                );
            }
            for text in [
                "'2024-01-01'",
                "10 - 2 - 3",
                "2024 - 1",
                "2024 - 01 - 01",
                "2024-01",
                "2024-01-01-01",
                "12024-01-01",
            ] {
                assert_eq!(
                    read(engine, Place::Default, text),
                    Some(false),
                    "{engine:?} {text}"
                );
            }
            assert_eq!(
                read(engine, Place::Check, "2024-01-01"),
                Some(false),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn only_a_sqlite_literal_is_written_bare() {
        let bare = |engine, text: &str| check(engine, Place::Default, text).map(|a| a.bare);
        for text in [
            "1",
            "-1",
            "+ 1.5",
            "- 0x10",
            "1e3",
            "'it''s'",
            "x'ab'",
            "NULL",
            "null",
            "CURRENT_TIMESTAMP",
            "current_date",
            " 1 ",
        ] {
            assert_eq!(bare(Sqlite, text), Ok(true), "{text}");
            assert_eq!(
                check(Sqlite, Place::Check, text).map(|a| a.bare),
                Ok(false),
                "{text}"
            );
        }
        for text in [
            "1 + 1",
            "(1)",
            "true",
            "'a' || 'b'",
            "datetime('now')",
            "--1",
            "- - 1",
        ] {
            assert_ne!(bare(Sqlite, text), Ok(true), "{text}");
        }
        assert_eq!(bare(Postgres, "1"), Ok(false));
    }

    #[test]
    fn an_expression_the_parser_cannot_read_is_left_to_the_server() {
        for engine in [Postgres, Sqlite] {
            for place in [Place::Default, Place::Check] {
                assert_eq!(
                    read(engine, place, "1 2 3"),
                    Some(true),
                    "{engine:?} {place:?}"
                );
            }
        }
        crate::parse_stack::fail_next_reads(1);
        assert_eq!(
            read(Postgres, Place::Check, "a > 0"),
            Some(true),
            "no parse worker"
        );
        crate::parse_stack::fail_next_reads(0);
    }

    #[test]
    fn a_comment_that_comes_first_or_stands_alone_is_refused() {
        for engine in [Postgres, Sqlite] {
            for place in PLACES {
                for text in ["/* x */ int", "-- x\nint", "-- x", "/* x */"] {
                    assert_eq!(
                        refused(engine, place, text),
                        Some(K::Comment),
                        "{engine:?} {place:?} {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn not_null_alone_is_the_nullable_box_and_not_an_expression() {
        // As an expression it is NULL, so the default would be NULL and the check would let all in.
        for engine in [Postgres, Sqlite] {
            for text in ["NOT NULL", "not\nnull"] {
                assert_eq!(
                    refused(engine, Place::Default, text),
                    Some(K::DefaultNotNull),
                    "{text}"
                );
                assert_eq!(
                    refused(engine, Place::Check, text),
                    Some(K::CheckNotNull),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn everyday_defaults_and_checks_are_read() {
        for (place, text) in [
            (Place::Default, "gen_random_uuid()"),
            (Place::Default, "now() + interval '1 day'"),
            (Place::Default, "nextval('public.s'::regclass)"),
            (Place::Default, "ARRAY[]::text[]"),
            (Place::Default, "CURRENT_TIMESTAMP(3)"),
            (Place::Default, "timezone('utc', now())"),
            (Place::Default, "DATE '2024-01-01'"),
            (Place::Check, "a ~ '^[a-z]+$'"),
            (Place::Check, "a = ANY (ARRAY['x', 'y'])"),
            (Place::Check, "num_nonnulls(a, b) = 1"),
            (Place::Check, "a IS NOT DISTINCT FROM b"),
        ] {
            assert_eq!(read(Postgres, place, text), Some(false), "{text}");
        }
        for (place, text) in [
            (Place::Default, "strftime('%s', 'now')"),
            (Place::Default, "lower(hex(randomblob(16)))"),
            (Place::Default, "(datetime('now', 'localtime'))"),
            (Place::Check, "json_valid(a)"),
            (Place::Check, "a GLOB '[a-z]*'"),
            (Place::Check, "typeof(a) = 'integer'"),
        ] {
            assert_eq!(read(Sqlite, place, text), Some(false), "{text}");
        }
        for engine in [Postgres, Sqlite] {
            for text in [
                "a BETWEEN 1 AND 10",
                "a IN ('x', 'y')",
                "a NOT IN (1, 2)",
                "length(a) <= 10",
                "a IS NULL OR b IS NOT NULL",
                "(a IS NULL) <> (b IS NULL)",
                "a NOT LIKE '%x%'",
                "CASE WHEN a THEN b > 0 ELSE true END",
            ] {
                assert_eq!(
                    read(engine, Place::Check, text),
                    Some(false),
                    "{engine:?} {text}"
                );
            }
        }
    }
}
