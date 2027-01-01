//! Whether a text stays inside parentheses put around it, however its engine reads it.

use pg_query::scan_tokens;

use super::lex::{Kind, MysqlQuotes, Tok, lex, lex_escaped, lex_mysql, lex_sqlite};
use crate::Engine;
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};

/// Whether some session of `engine` may read a `)` in `sql` that closes no `(` of it, quoted text
/// and comments aside. On MySQL also when a comment that a server may run or skip does not leave
/// the parentheses around it alone. A reading that MySQL leaves open counts only when the statement
/// can end inside it.
pub(crate) fn closes_unopened(engine: Engine, sql: &str) -> bool {
    match engine {
        // Postgres's own scanner knows a string that goes on after a line break; it reads plain
        // strings without escapes, so the session where a backslash escapes is asked beside it.
        Engine::Postgres => {
            postgres_closes(sql) || toks_close(sql, lex_escaped(sql, sql.len()).as_deref())
        }
        Engine::Mysql => MysqlQuotes::ALL
            .iter()
            .any(|&quotes| mysql_closes(sql, quotes)),
        Engine::Sqlite | Engine::Libsql => toks_close(sql, lex_sqlite(sql).as_deref()),
        // DuckDB's own tokenizer splits the text before its parser reads it, so both are asked. The
        // Postgres scanner is not: a string on the next line does not keep the escapes on DuckDB.
        Engine::Duckdb => toks_close(sql, lex(engine, sql).as_deref()) || duckdb_closes(sql),
        // Past SQL Server these are languages that do not lex here, and none of them is browsed
        // with a WHERE text.
        Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => toks_close(sql, lex(engine, sql).as_deref()),
    }
}

/// Whether the server may stop reading inside `sql`, so that whatever follows it is dropped or read
/// apart: at a NUL, or on SQLite and libSQL at a token that never ends.
pub(crate) fn stops_short(engine: Engine, sql: &str) -> bool {
    sql.contains('\0')
        || (matches!(engine, Engine::Sqlite | Engine::Libsql) && lex_sqlite(sql).is_none())
}

/// Whether some session of `engine` reads `sql` to its end with a quote or comment still open. The
/// engines not named read a text one way in every session.
pub(crate) fn open_somewhere(engine: Engine, sql: &str) -> bool {
    match engine {
        Engine::Mysql => MysqlQuotes::ALL
            .iter()
            .any(|&quotes| !lex_mysql(sql, quotes).1),
        Engine::Postgres => lex_escaped(sql, sql.len()).is_none(),
        Engine::Sqlite
        | Engine::Libsql
        | Engine::Duckdb
        | Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => false,
    }
}

/// Whether nothing in `sql` but the quotes around its strings and names could open or close a quote
/// or comment in some session, hide such a quote or end the statement. False for a text that does not lex.
pub(crate) fn tokens_hold_no_marks(engine: Engine, sql: &str) -> bool {
    const PAIRS: [&str; 3] = ["--", "/*", "*/"];
    let marks = ['\'', '"', '`', '\\', '[', ']', '#', '$', ';'];
    let bare = |text: &str| !text.contains(marks) && !PAIRS.iter().any(|p| text.contains(p));
    lex(engine, sql).is_some_and(|toks| {
        toks.iter().all(|t| {
            let text = &sql[t.range.clone()];
            // A string's prefix, as in `E'…'`, stands before the quote that opens it.
            let inside = match t.kind {
                Kind::String | Kind::QuotedIdent => text
                    .find(['\'', '"', '`'])
                    .and_then(|open| text.get(open + 1..text.len() - 1)),
                Kind::Space
                | Kind::LineComment
                | Kind::BlockComment
                | Kind::Word
                | Kind::Number
                | Kind::Param
                | Kind::Punct
                | Kind::Op => Some(text),
            };
            inside.is_some_and(bare)
        })
    })
}

/// How many parentheses `tokens` leave open; None when one closes that they did not open.
fn left_open<'a>(tokens: impl IntoIterator<Item = &'a str>) -> Option<usize> {
    tokens
        .into_iter()
        .try_fold(0usize, |open, token| match token {
            "(" => Some(open + 1),
            ")" => open.checked_sub(1),
            _ => Some(open),
        })
}

fn toks_left_open(sql: &str, toks: &[Tok]) -> Option<usize> {
    left_open(toks.iter().map(|t| &sql[t.range.clone()]))
}

fn toks_close(sql: &str, toks: Option<&[Tok]>) -> bool {
    toks.is_some_and(|toks| toks_left_open(sql, toks).is_none())
}

fn postgres_closes(sql: &str) -> bool {
    // `scan_tokens` reads through a null pointer when the text holds no token.
    if sql.trim().is_empty() {
        return false;
    }
    scan_tokens(sql).is_ok_and(|tokens| {
        let text = |start: i32, end: i32| {
            let (start, end) = (usize::try_from(start).ok()?, usize::try_from(end).ok()?);
            sql.get(start..end)
        };
        left_open(tokens.iter().filter_map(|t| text(t.start, t.end))).is_none()
    })
}

fn duckdb_closes(sql: &str) -> bool {
    let text = strip_unicode_spaces(sql);
    left_open(Tokens::new(&text).map(|token| match token {
        Token::Symbol(b'(') => "(",
        Token::Symbol(b')') => ")",
        Token::Symbol(_) | Token::Word(_) | Token::Quoted(_) | Token::Literal => "",
    }))
    .is_none()
}

// A comment that does not stand alone is judged even when the text after it does not lex: a server
// that runs it may see it end later, and read that text another way.
fn mysql_closes(sql: &str, quotes: MysqlQuotes) -> bool {
    let (toks, complete) = lex_mysql(sql, quotes);
    // What a text leaves open makes the server refuse the whole statement, one of a comment it may
    // run included, unless a `;` in plain code ends the statement before that.
    let closes = if complete {
        toks_left_open(sql, &toks).is_none()
    } else {
        ends_early(sql, &toks)
    };
    closes
        || toks
            .iter()
            .filter(|t| t.kind == Kind::BlockComment)
            .any(|t| !stands_alone(&sql[t.range.clone()], quotes))
}

/// Whether a `;` follows a `)` that closes no `(` before it, so that the statement around `sql` can
/// end there whole.
fn ends_early(sql: &str, toks: &[Tok]) -> bool {
    let (mut open, mut closed) = (0usize, false);
    toks.iter().any(|t| {
        match &sql[t.range.clone()] {
            "(" => open += 1,
            ")" if open == 0 => closed = true,
            ")" => open -= 1,
            ";" => return closed,
            _ => {}
        }
        false
    })
}

/// Whether `comment` ends at the same place and changes no parenthesis around it, both on a server
/// that runs what is in it and on one that skips it. Only a comment opening with `!`, `M!` or the
/// `+` of a hint is ever more than skipped.
fn stands_alone(comment: &str, quotes: MysqlQuotes) -> bool {
    let inside = &comment[2..comment.len() - 2];
    let Some(code) = ["!", "M!", "m!", "+"]
        .iter()
        .find_map(|mark| inside.strip_prefix(mark))
    else {
        return true;
    };
    let code = code.trim_start_matches(|c: char| c.is_ascii_digit());
    // A server that skips the comment counts one nested in it, even in quotes, and a last `/`
    // opens one together with the `*` of the end. A line comment or a quote left open hides the
    // end from a server that runs it.
    let (toks, complete) = lex_mysql(code, quotes);
    complete
        && !code.contains("/*")
        && !code.ends_with('/')
        && toks_left_open(code, &toks) == Some(0)
        && toks.last().is_none_or(|t| t.kind != Kind::LineComment)
}

#[cfg(test)]
mod tests {
    use super::closes_unopened;
    use crate::Engine;

    #[test]
    fn a_postgres_text_without_code_closes_nothing() {
        for sql in ["", " \n", "-- )", "/* ) */"] {
            assert!(!closes_unopened(Engine::Postgres, sql), "{sql:?}");
        }
    }
}
