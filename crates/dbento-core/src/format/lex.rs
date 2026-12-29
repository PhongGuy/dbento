//! Lossless, engine-aware SQL lexer for the formatter.

use crate::Engine;
use crate::comments::ends_line_comment;
use crate::ranges::mysql_dashes_comment;
use crate::tsql::{TsqlKind, tsql_tokens};

/// What a token is, as far as layout and keyword case need to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Space,
    LineComment,
    BlockComment,
    Word,
    QuotedIdent,
    String,
    Number,
    Param,
    Punct,
    Op,
}

/// One token: its kind and its byte range in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tok {
    pub(crate) kind: Kind,
    pub(crate) range: std::ops::Range<usize>,
}

/// Which quotes of a MySQL text hide what they hold, as the session's `sql_mode` decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MysqlQuotes {
    /// Whether a backslash escapes in a `'` string.
    single_escapes: bool,
    /// Whether a backslash escapes between `"`, which it never does where they quote a name.
    double_escapes: bool,
    /// Whether `[` opens a quoted name, as in MariaDB's `MSSQL` mode.
    brackets: bool,
}

impl MysqlQuotes {
    /// Every reading a session can have: the default, `ANSI_QUOTES` and `NO_BACKSLASH_ESCAPES`,
    /// then the last two with brackets, whose mode always sets `ANSI_QUOTES`.
    pub(crate) const ALL: [Self; 5] = [
        Self::new(true, true, false),
        Self::new(true, false, false),
        Self::new(false, false, false),
        Self::new(true, false, true),
        Self::new(false, false, true),
    ];

    const fn new(single_escapes: bool, double_escapes: bool, brackets: bool) -> Self {
        Self {
            single_escapes,
            double_escapes,
            brackets,
        }
    }
}

/// What the lexer is told of the session or server that will read the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// What every session reads alike: MySQL text that they read apart does not lex.
    Any,
    /// Postgres with a backslash escaping in plain strings too.
    PostgresEscapes,
    /// MySQL as the server reads it in a session with these quotes, `DELIMITER` a plain word.
    Mysql(MysqlQuotes),
    /// SQLite with the parentheses after a named parameter read as part of its name.
    SqliteSuffixes,
}

/// Contiguous tokens covering all of `sql`; None on an unterminated string, quoted
/// identifier, dollar quote or block comment, and on MySQL text whose token boundaries
/// depend on the session (a backslash in a string, a `DELIMITER` line).
pub(crate) fn lex(engine: Engine, sql: &str) -> Option<Vec<Tok>> {
    lex_to(engine, sql, sql.len())
}

/// The tokens of `sql` that start before byte `upto`, so text past them need not lex;
/// None when one of those tokens is unterminated, or on MongoDB, SurrealDB, Redis and DynamoDB,
/// whose languages the formatter does not know, so it leaves their text alone.
pub(crate) fn lex_to(engine: Engine, sql: &str, upto: usize) -> Option<Vec<Tok>> {
    match engine {
        Engine::Mongodb | Engine::Surrealdb | Engine::Redis | Engine::Dynamodb | Engine::S3 => {
            return None;
        }
        Engine::Mssql => return mssql_toks(sql, upto),
        // libSQL speaks SQLite's dialect, `[ident]` included, so it lexes as SQLite.
        Engine::Libsql => return lex_to(Engine::Sqlite, sql, upto),
        Engine::Postgres | Engine::Sqlite | Engine::Mysql | Engine::Duckdb => {}
    }
    tokens(engine, sql, upto, Reading::Any)
}

/// [`lex_to`] for Postgres in a session with `standard_conforming_strings` off, where a backslash
/// escapes in plain strings too.
pub(crate) fn lex_escaped(sql: &str, upto: usize) -> Option<Vec<Tok>> {
    tokens(Engine::Postgres, sql, upto, Reading::PostgresEscapes)
}

/// The tokens of MySQL text in a session with these `quotes`, and whether they cover all of it.
/// They stop short only at a quote or comment that is unterminated there.
pub(crate) fn lex_mysql(sql: &str, quotes: MysqlQuotes) -> (Vec<Tok>, bool) {
    scan(Engine::Mysql, sql, sql.len(), Reading::Mysql(quotes))
}

/// [`lex`] for SQLite and libSQL with `$name(suffix)` as the one parameter it is to them; None also
/// where the suffix does not end.
pub(crate) fn lex_sqlite(sql: &str) -> Option<Vec<Tok>> {
    tokens(Engine::Sqlite, sql, sql.len(), Reading::SqliteSuffixes)
}

fn tokens(engine: Engine, sql: &str, upto: usize, reading: Reading) -> Option<Vec<Tok>> {
    let (toks, complete) = scan(engine, sql, upto, reading);
    complete.then_some(toks)
}

/// The tokens up to the first one that does not lex, and whether there was none.
fn scan(engine: Engine, sql: &str, upto: usize, reading: Reading) -> (Vec<Tok>, bool) {
    let mut toks = Vec::new();
    let mut i = 0;
    while i < upto.min(sql.len()) {
        let Some((kind, end)) = next(engine, sql, i, reading) else {
            return (toks, false);
        };
        if engine == Engine::Mysql
            && reading == Reading::Any
            && kind == Kind::Word
            && delimiter_line(sql, i, end)
        {
            return (toks, false);
        }
        toks.push(Tok {
            kind,
            range: i..end,
        });
        i = end;
    }
    (toks, true)
}

// `tsql_tokens` reads T-SQL as the server does and runs an unterminated token to the end, so
// each quote and comment is checked here, against the same rules, to tell that case apart.
fn mssql_toks(sql: &str, upto: usize) -> Option<Vec<Tok>> {
    let b = sql.as_bytes();
    tsql_tokens(sql)
        .into_iter()
        .take_while(|t| t.range.start < upto)
        .map(|t| {
            let start = t.range.start;
            let text = &sql[t.range.clone()];
            let kind = match t.kind {
                TsqlKind::Space => Kind::Space,
                TsqlKind::LineComment => Kind::LineComment,
                TsqlKind::BlockComment => {
                    block_comment(b, start, true)?;
                    Kind::BlockComment
                }
                TsqlKind::Str => {
                    // A leading `N` is part of the token, and the quote opens after it.
                    quoted(b, start + usize::from(b[start] != b'\''), b'\'', false)?;
                    Kind::String
                }
                TsqlKind::Ident => {
                    let close = if b[start] == b'[' { b']' } else { b[start] };
                    quoted(b, start, close, false)?;
                    Kind::QuotedIdent
                }
                TsqlKind::Word if b[start].is_ascii_digit() => Kind::Number,
                TsqlKind::Word if b[start] == b'@' => Kind::Param,
                TsqlKind::Word => Kind::Word,
                TsqlKind::Punct if matches!(text, "(" | ")" | "," | ";" | ".") => Kind::Punct,
                TsqlKind::Punct => Kind::Op,
            };
            Some(Tok {
                kind,
                range: t.range,
            })
        })
        .collect()
}

// The mysql client reads a line opening with `DELIMITER` as a client command that moves
// statement boundaries, so text holding one is not SQL the formatter can lay out.
fn delimiter_line(sql: &str, i: usize, end: usize) -> bool {
    let b = sql.as_bytes();
    // The word is asked first, so a long line is not searched again for each of its words.
    sql[i..end].eq_ignore_ascii_case("delimiter")
        && b.get(end).is_none_or(u8::is_ascii_whitespace)
        && b[..i]
            .iter()
            .rev()
            .take_while(|&&c| c != b'\n')
            .all(u8::is_ascii_whitespace)
}

// DuckDB text is read by the Postgres rules, but for its backtick names. Its own tokenizer
// differs in a few more places, which `format_sql` checks for.
fn pg_like(engine: Engine) -> bool {
    matches!(engine, Engine::Postgres | Engine::Duckdb)
}

// Every token ends on an ASCII byte or at the end of input, and non-ASCII bytes are
// always inside a word, number, quote or comment, so byte offsets stay on char boundaries.
fn next(engine: Engine, sql: &str, i: usize, reading: Reading) -> Option<(Kind, usize)> {
    let b = sql.as_bytes();
    let pg = pg_like(engine);
    let my = engine == Engine::Mysql;
    let suffixes = reading == Reading::SqliteSuffixes;
    let brackets = matches!(reading, Reading::Mysql(quotes) if quotes.brackets);
    let at = |j: usize| b.get(j).copied().unwrap_or(0);
    // The `\r` of a CRLF stays with the comment, so the layout keeps the line ending as it is.
    let line_end = || {
        let ends =
            |j: usize| ends_line_comment(engine, b[j]) && (b[j], at(j + 1)) != (b'\r', b'\n');
        (i..b.len()).find(|&j| ends(j)).unwrap_or(b.len())
    };
    let c = b[i];
    Some(match c {
        _ if c.is_ascii_whitespace() => (Kind::Space, run(b, i, |c| c.is_ascii_whitespace())),
        b'-' if at(i + 1) == b'-' && (!my || mysql_dashes_comment(b.get(i + 2))) => {
            (Kind::LineComment, line_end())
        }
        b'#' if my => (Kind::LineComment, line_end()),
        b'/' if at(i + 1) == b'*' => (Kind::BlockComment, block_comment(b, i, pg)?),
        b'\'' | b'"' if my => (Kind::String, mysql_string(b, i, reading)?),
        b'\'' => {
            let escapes = reading == Reading::PostgresEscapes;
            (Kind::String, quoted(b, i, b'\'', escapes)?)
        }
        b'"' => (Kind::QuotedIdent, quoted(b, i, b'"', false)?),
        b'`' if engine != Engine::Postgres => (Kind::QuotedIdent, quoted(b, i, b'`', false)?),
        b'[' if engine == Engine::Sqlite => {
            let end = b[i..].iter().position(|&c| c == b']')?;
            (Kind::QuotedIdent, i + end + 1)
        }
        b'[' if brackets => (Kind::QuotedIdent, quoted(b, i, b']', false)?),
        b'(' | b')' | b',' | b';' => (Kind::Punct, i + 1),
        b'[' | b']' if engine != Engine::Sqlite => (Kind::Punct, i + 1),
        b'.' if !at(i + 1).is_ascii_digit() => (Kind::Punct, i + 1),
        _ if c.is_ascii_digit() || c == b'.' => (Kind::Number, number(b, i, engine)),
        b'$' if pg && at(i + 1).is_ascii_digit() => {
            (Kind::Param, run(b, i + 1, |c| c.is_ascii_digit()))
        }
        b'$' if pg => match dollar_quote(sql, i) {
            Some(end) => (Kind::String, end?),
            None => (Kind::Op, i + 1),
        },
        // MySQL lets a name open with a dollar sign.
        b'$' if my => (Kind::Word, run(b, i, is_word_char)),
        b'?' if !pg => (Kind::Param, run(b, i + 1, |c| c.is_ascii_digit())),
        b'@' if my && at(i + 1) == b'@' => (Kind::Param, run(b, i + 2, is_word_char)),
        b'@' if my && matches!(at(i + 1), b'\'' | b'"') => {
            (Kind::Param, mysql_string(b, i + 1, reading)?)
        }
        b'@' if my && at(i + 1) == b'`' => (Kind::Param, quoted(b, i + 1, b'`', false)?),
        b':' | b'@' | b'$' | b'#' if suffixes && is_word_char(at(i + 1)) => {
            (Kind::Param, sqlite_param(b, i)?)
        }
        b':' | b'@' | b'$' if !pg && (!my || c == b'@') && is_word_char(at(i + 1)) => {
            (Kind::Param, run(b, i + 1, is_word_char))
        }
        _ if is_word_start(c) => word_or_prefixed(b, i, engine, reading)?,
        _ if is_op_byte(c, engine) => (Kind::Op, op_run(b, i, engine, suffixes)),
        _ => (Kind::Op, i + 1),
    })
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_word_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// End of the run starting at `i` whose bytes all satisfy `keep`.
fn run(b: &[u8], i: usize, keep: impl Fn(u8) -> bool) -> usize {
    i + b[i..].iter().take_while(|&&c| keep(c)).count()
}

/// End of the quoted run opened at `i`; a doubled `close` is an escape, and with
/// `backslash` a backslash escapes the next byte.
fn quoted(b: &[u8], i: usize, close: u8, backslash: bool) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' if backslash => j += 2,
            c if c == close && b.get(j + 1) == Some(&close) => j += 2,
            c if c == close => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

/// End of what a MySQL `'` or `"` opens at `i`. Unless the `reading` knows the session, None when
/// it holds a backslash, since whether that escapes the quote depends on the `sql_mode`.
fn mysql_string(b: &[u8], i: usize, reading: Reading) -> Option<usize> {
    if let Reading::Mysql(quotes) = reading {
        let escapes = match b[i] {
            b'"' => quotes.double_escapes,
            _ => quotes.single_escapes,
        };
        return quoted(b, i, b[i], escapes);
    }
    let end = quoted(b, i, b[i], false)?;
    (!b[i..end].contains(&b'\\')).then_some(end)
}

/// End of the SQLite parameter opened at `i`, whose name goes on over `::` and ends after one
/// `(suffix)`; None when a space or the end of the text comes before the `)`.
fn sqlite_param(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    loop {
        match b.get(j) {
            Some(&c) if is_word_char(c) => j += 1,
            Some(b':') if b.get(j + 1) == Some(&b':') => j += 2,
            Some(b'(') => {
                let ends = |c: &u8| matches!(c, b')' | b' ' | b'\t'..=b'\r' | 0);
                let end = j + b[j..].iter().position(ends)?;
                return (b[end] == b')').then_some(end + 1);
            }
            _ => return Some(j),
        }
    }
}

fn block_comment(b: &[u8], i: usize, nest: bool) -> Option<usize> {
    let (mut j, mut depth) = (i + 2, 1);
    while j + 1 < b.len() {
        match (b[j], b[j + 1]) {
            (b'*', b'/') => {
                depth -= 1;
                j += 2;
                if depth == 0 {
                    return Some(j);
                }
            }
            (b'/', b'*') if nest => {
                depth += 1;
                j += 2;
            }
            _ => j += 1,
        }
    }
    None
}

// Alphanumerics, `_` and `.` continue a number, and on MySQL whatever a name may hold, since a name
// can open with a digit there. A sign continues it only between an exponent `e` and a digit, or
// `1e--` would hide a comment; DuckDB's own rules differ, and `format_sql` checks for those.
fn number(b: &[u8], i: usize, engine: Engine) -> usize {
    let mut j = i + 1;
    while let Some(&c) = b.get(j) {
        let sign = matches!(c, b'+' | b'-')
            && matches!(b[j - 1], b'e' | b'E')
            && (engine == Engine::Duckdb || b.get(j + 1).is_some_and(u8::is_ascii_digit));
        let name =
            c.is_ascii_alphanumeric() || c == b'_' || (engine == Engine::Mysql && is_word_char(c));
        if !(name || c == b'.' || sign) {
            break;
        }
        j += 1;
    }
    j
}

/// None when `$` at `i` opens no dollar quote; Some(None) when the quote is unterminated.
fn dollar_quote(sql: &str, i: usize) -> Option<Option<usize>> {
    let b = sql.as_bytes();
    let tag_end = match b.get(i + 1) {
        Some(&c) if is_word_start(c) => run(b, i + 1, |c| c != b'$' && is_word_char(c)),
        _ => i + 1,
    };
    if b.get(tag_end) != Some(&b'$') {
        return None;
    }
    let delim = &sql[i..=tag_end];
    let body = tag_end + 1;
    Some(sql[body..].find(delim).map(|n| body + n + delim.len()))
}

// A Postgres `e`, `b`, `x`, `n` or `U&` prefix (MySQL: `b`, `x`, `n`; SQLite: `x`) touching
// a quote is part of that literal; splitting them would let the layout insert a space. A
// backslash escapes in an `n` string where it does in a plain one.
fn word_or_prefixed(b: &[u8], i: usize, engine: Engine, reading: Reading) -> Option<(Kind, usize)> {
    let pg = pg_like(engine);
    let end = run(b, i, is_word_char);
    let word = b[i..end].to_ascii_lowercase();
    let next = b.get(end).copied();
    let prefix = match engine {
        Engine::Postgres | Engine::Duckdb => &[&b"e"[..], b"b", b"x", b"n"][..],
        Engine::Mysql => &[&b"b"[..], b"x", b"n"][..],
        Engine::Sqlite
        | Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => &[&b"x"[..]][..],
    };
    if next == Some(b'\'') && prefix.contains(&&word[..]) {
        if engine == Engine::Mysql {
            return Some((Kind::String, mysql_string(b, end, reading)?));
        }
        let backslash =
            pg && (word == b"e" || (reading == Reading::PostgresEscapes && word == b"n"));
        return Some((Kind::String, quoted(b, end, b'\'', backslash)?));
    }
    if pg && word == b"u" && next == Some(b'&') {
        match b.get(end + 1) {
            Some(b'\'') => return Some((Kind::String, quoted(b, end + 1, b'\'', false)?)),
            Some(b'"') => return Some((Kind::QuotedIdent, quoted(b, end + 1, b'"', false)?)),
            _ => {}
        }
    }
    Some((Kind::Word, end))
}

// Operator bytes are the ASCII punctuation not claimed by quotes, punct, comments or `$`.
fn is_op_byte(c: u8, engine: Engine) -> bool {
    let claimed: &[u8] = match engine {
        Engine::Postgres => b"'\"(),;._$[]",
        Engine::Duckdb => b"'\"(),;._$`[]",
        Engine::Mysql => b"'\"(),;._$`[]#",
        Engine::Sqlite
        | Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => b"'\"(),;._$`[",
    };
    c.is_ascii_punctuation() && !claimed.contains(&c)
}

// An operator run stops where a comment starts, and off Postgres where a parameter starts, a `#`
// one only when parameters are read with their `suffixes`.
fn op_run(b: &[u8], i: usize, engine: Engine, suffixes: bool) -> usize {
    let my = engine == Engine::Mysql;
    let mut j = i + 1;
    while let Some(&c) = b.get(j) {
        let next = b.get(j + 1).copied().unwrap_or(0);
        let dashes = c == b'-' && next == b'-' && (!my || mysql_dashes_comment(b.get(j + 2)));
        let comment = dashes || (c == b'/' && next == b'*');
        let param = match engine {
            Engine::Postgres | Engine::Duckdb => false,
            Engine::Mysql => {
                c == b'?' || (c == b'@' && (is_word_char(next) || b"@'\"`".contains(&next)))
            }
            Engine::Sqlite
            | Engine::Mssql
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => {
                let named = matches!(c, b':' | b'@') || (suffixes && c == b'#');
                c == b'?' || (named && is_word_char(next))
            }
        };
        if !is_op_byte(c, engine) || comment || param {
            break;
        }
        j += 1;
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine::{Duckdb, Mysql, Postgres, Sqlite};

    fn toks(engine: Engine, sql: &str) -> Vec<(Kind, &str)> {
        let t = lex(engine, sql).expect("lexes");
        assert_eq!(
            t.iter().map(|t| &sql[t.range.clone()]).collect::<String>(),
            sql,
            "lossless"
        );
        t.iter()
            .filter(|t| t.kind != Kind::Space)
            .map(|t| (t.kind, &sql[t.range.clone()]))
            .collect()
    }

    #[test]
    fn every_byte_is_covered_in_order() {
        for sql in [
            "select a, b from t -- c\n where x = 'y''z';",
            "  ",
            "",
            "SELECT\t\"a\"\"b\"\r\n",
        ] {
            for e in [Postgres, Sqlite, Mysql] {
                toks(e, sql);
            }
        }
    }

    #[test]
    fn dollar_quotes_are_one_string_and_dollar_digits_a_param() {
        use Kind::*;
        assert_eq!(
            toks(Postgres, "select $$it's$$, $tag$ x $$ y $tag$, $1"),
            [
                (Word, "select"),
                (String, "$$it's$$"),
                (Punct, ","),
                (String, "$tag$ x $$ y $tag$"),
                (Punct, ","),
                (Param, "$1")
            ]
        );
    }

    #[test]
    fn prefix_strings_are_one_token() {
        use Kind::*;
        assert_eq!(
            toks(Postgres, r"e'it\'s' B'101' x'ff' U&'d\0061' n'x'"),
            [
                (String, r"e'it\'s'"),
                (String, "B'101'"),
                (String, "x'ff'"),
                (String, r"U&'d\0061'"),
                (String, "n'x'")
            ]
        );
        assert_eq!(toks(Sqlite, "x'ff'"), [(String, "x'ff'")]);
        assert_eq!(
            toks(Postgres, "date '2024-01-01'"),
            [(Word, "date"), (String, "'2024-01-01'")]
        );
    }

    #[test]
    fn casts_and_operators() {
        use Kind::*;
        assert_eq!(
            toks(Postgres, "a::int, b->>'k', arr[1]"),
            [
                (Word, "a"),
                (Op, "::"),
                (Word, "int"),
                (Punct, ","),
                (Word, "b"),
                (Op, "->>"),
                (String, "'k'"),
                (Punct, ","),
                (Word, "arr"),
                (Punct, "["),
                (Number, "1"),
                (Punct, "]")
            ]
        );
        assert_eq!(
            toks(Postgres, "a-- c"),
            [(Word, "a"), (LineComment, "-- c")]
        );
        assert_eq!(
            toks(Postgres, "1.5e-3 .5"),
            [(Number, "1.5e-3"), (Number, ".5")]
        );
    }

    #[test]
    fn comments_nest_only_on_postgres() {
        use Kind::*;
        assert_eq!(
            toks(Postgres, "/* a /* b */ c */ x"),
            [(BlockComment, "/* a /* b */ c */"), (Word, "x")]
        );
        assert_eq!(
            toks(Sqlite, "/* a /* b */ x"),
            [(BlockComment, "/* a /* b */"), (Word, "x")]
        );
        assert_eq!(
            toks(Sqlite, "-- c\nx"),
            [(LineComment, "-- c"), (Word, "x")]
        );
    }

    #[test]
    fn sqlite_quotes_and_params() {
        use Kind::*;
        assert_eq!(
            toks(Sqlite, "`a b` [c d] \"e\" ? ?1 :n @v $p"),
            [
                (QuotedIdent, "`a b`"),
                (QuotedIdent, "[c d]"),
                (QuotedIdent, "\"e\""),
                (Param, "?"),
                (Param, "?1"),
                (Param, ":n"),
                (Param, "@v"),
                (Param, "$p")
            ]
        );
    }

    #[test]
    fn unterminated_input_does_not_lex() {
        for (e, sql) in [
            (Postgres, "select 'abc"),
            (Postgres, "select $$ abc"),
            (Postgres, "/* a /* b */"),
            (Sqlite, "select [a"),
            (Sqlite, "select `a"),
            (Sqlite, "select \"a"),
            (Duckdb, "select `a``"),
        ] {
            assert_eq!(lex(e, sql), None, "{sql}");
        }
    }

    #[test]
    fn mysql_comments_quotes_and_prefixes() {
        use Kind::*;
        assert_eq!(
            toks(
                Mysql,
                "select `a``b`, \"s\", 'it''s', x'ff', b'01', N'x' # c\n-- d\n--e"
            ),
            [
                (Word, "select"),
                (QuotedIdent, "`a``b`"),
                (Punct, ","),
                (String, "\"s\""),
                (Punct, ","),
                (String, "'it''s'"),
                (Punct, ","),
                (String, "x'ff'"),
                (Punct, ","),
                (String, "b'01'"),
                (Punct, ","),
                (String, "N'x'"),
                (LineComment, "# c"),
                (LineComment, "-- d"),
                (Op, "--"),
                (Word, "e")
            ]
        );
    }

    #[test]
    fn mysql_versioned_comments_variables_and_brackets() {
        use Kind::*;
        assert_eq!(
            toks(
                Mysql,
                "/*!40101 SET NAMES utf8 */; /*+ BKA(t) */ select @@sql_mode, @v, @'q', ?, a[1]"
            ),
            [
                (BlockComment, "/*!40101 SET NAMES utf8 */"),
                (Punct, ";"),
                (BlockComment, "/*+ BKA(t) */"),
                (Word, "select"),
                (Param, "@@sql_mode"),
                (Punct, ","),
                (Param, "@v"),
                (Punct, ","),
                (Param, "@'q'"),
                (Punct, ","),
                (Param, "?"),
                (Punct, ","),
                (Word, "a"),
                (Punct, "["),
                (Number, "1"),
                (Punct, "]")
            ]
        );
        assert_eq!(
            toks(Mysql, "/* a /* b */ x"),
            [(BlockComment, "/* a /* b */"), (Word, "x")]
        );
    }

    #[test]
    fn mysql_text_whose_boundaries_depend_on_the_session_does_not_lex() {
        for sql in [
            "select 'a\\'b'",
            "select \"a\\\\\"",
            "DELIMITER //\nselect 1 //",
            "select 1;\n  delimiter ;",
            "select `a",
            "select 'a",
            "/* open",
        ] {
            assert_eq!(lex(Mysql, sql), None, "{sql}");
        }
        assert!(lex(Mysql, "select delimiter_x, `delimiter` from t").is_some());
    }

    #[test]
    fn a_line_comment_ends_where_the_engine_ends_it() {
        use Kind::*;
        for (engine, sql, want) in [
            (
                Postgres,
                "-- a\r'x'",
                vec![(LineComment, "-- a"), (String, "'x'")],
            ),
            (
                Duckdb,
                "-- a\r'x'",
                vec![(LineComment, "-- a"), (String, "'x'")],
            ),
            (Sqlite, "-- a\r'x'", vec![(LineComment, "-- a\r'x'")]),
            (Mysql, "# a\r'x'", vec![(LineComment, "# a\r'x'")]),
            // A CRLF is one line ending, and its first half stays with the comment.
            (
                Postgres,
                "-- a\r\nx",
                vec![(LineComment, "-- a\r"), (Word, "x")],
            ),
            (
                Postgres,
                "-- a\r\r\nx",
                vec![(LineComment, "-- a"), (Word, "x")],
            ),
        ] {
            assert_eq!(toks(engine, sql), want, "{engine:?} {sql:?}");
        }
    }

    #[test]
    fn a_number_never_swallows_the_dashes_of_a_comment() {
        use Kind::*;
        for engine in [Postgres, Sqlite, Mysql] {
            assert_eq!(
                toks(engine, "1e-- a"),
                [(Number, "1e"), (LineComment, "-- a")]
            );
            assert_eq!(toks(engine, "1e-3"), [(Number, "1e-3")]);
        }
    }

    #[test]
    fn a_mysql_name_may_open_with_a_digit_or_a_dollar_sign() {
        use Kind::*;
        assert_eq!(
            toks(Mysql, "$from,1$from,1\u{e9}from"),
            [
                (Word, "$from"),
                (Punct, ","),
                (Number, "1$from"),
                (Punct, ","),
                (Number, "1\u{e9}from")
            ]
        );
    }

    #[test]
    fn a_backslash_escapes_in_plain_strings_only_when_asked() {
        let sql = r"'a\'b' n'c\'d' b'1\' $$\$$";
        assert_ne!(lex(Postgres, sql), lex_escaped(sql, sql.len()));
        let read: Vec<&str> = lex_escaped(sql, sql.len())
            .expect("lexes")
            .into_iter()
            .filter(|t| t.kind == Kind::String)
            .map(|t| &sql[t.range])
            .collect();
        assert_eq!(read, [r"'a\'b'", r"n'c\'d'", r"b'1\'", r"$$\$$"]);
    }

    #[test]
    fn duckdb_lexes_with_the_postgres_arms() {
        for sql in [
            "select $$it's$$, $tag$ x $$ y $tag$, $1",
            r"e'it\'s' B'101' x'ff' U&'d\0061' n'x'",
            "/* a /* b */ c */ select 1",
            "select a::int[] from t where b ? 'k' and c[1] = 2",
            "select \"Q\"\"x\", b from t -- c",
        ] {
            assert_eq!(lex(Duckdb, sql), lex(Postgres, sql), "{sql}");
        }
    }

    #[test]
    fn a_backtick_quotes_a_name_on_duckdb_alone() {
        use Kind::*;
        assert_eq!(
            toks(Duckdb, "+`a  ``b`,`c`"),
            [
                (Op, "+"),
                (QuotedIdent, "`a  ``b`"),
                (Punct, ","),
                (QuotedIdent, "`c`")
            ]
        );
        assert_eq!(toks(Postgres, "`a`"), [(Op, "`"), (Word, "a"), (Op, "`")]);
    }
}
