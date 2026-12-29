//! Statements that make only a temporary object, which is gone when their session ends.
//!
//! A query may run any function, whatever its text shows, so only definitions that the engine
//! stores without running anything are named, each by a shape that leaves no room for more.

use pg_query::{
    NodeEnum,
    protobuf::{ConstrType, CreateStmt, RangeVar},
};
use sqlite3_parser::{
    Bump, FallibleIterator as _,
    ast::{Cmd, CreateTableBody, QualifiedName, Stmt},
    lexer::sql::Parser,
};

use super::mssql::code_tokens;
use super::unparsed::name_char;
use super::{Lexeme, mysql_lexemes, parser_text};
use crate::{
    Engine,
    duck_lex::{Token, Tokens, strip_unicode_spaces},
    parse_stack::with_pg_tree,
    statement_count,
    tsql::TsqlKind,
};

const TABLE: &str = "CREATE TEMP TABLE";
const VIEW: &str = "CREATE TEMP VIEW";
const SEQUENCE: &str = "CREATE TEMP SEQUENCE";

/// What `sql`, one statement for `engine`, makes when that is only a temporary object that ends
/// with its session, such as "CREATE TEMP TABLE". None when it may do more or cannot be told. It
/// is for refusals only: never a reason to skip an approval and run the statement.
pub fn makes_only_temporary(engine: Engine, sql: &str) -> Option<&'static str> {
    if statement_count(engine, sql) != 1 {
        return None;
    }
    match engine {
        // A setting of the server decides what a backslash in a plain string does.
        Engine::Postgres if sql.contains('\\') => None,
        Engine::Postgres => with_pg_tree(sql, postgres).ok().flatten(),
        Engine::Sqlite | Engine::Libsql => sqlite(sql),
        Engine::Duckdb => duckdb(sql),
        Engine::Mysql => mysql(sql),
        Engine::Mssql => sql_server(sql),
        Engine::Mongodb | Engine::Surrealdb | Engine::Redis | Engine::Dynamodb | Engine::S3 => None,
    }
}

fn postgres(parsed: &pg_query::ParseResult) -> Option<&'static str> {
    let [only] = parsed.protobuf.stmts.as_slice() else {
        return None;
    };
    let node = only.stmt.as_ref()?.node.as_ref()?;
    // The parser has folded the case of a plain name, so "PG_TEMP" is another schema.
    let temporary = |made: Option<&RangeVar>| {
        made.is_some_and(|r| r.relpersistence == "t" || r.schemaname == "pg_temp")
    };
    if let NodeEnum::CreateStmt(table) = node {
        (temporary(table.relation.as_ref()) && plans_nothing(table)).then_some(TABLE)
    } else if let NodeEnum::ViewStmt(view) = node {
        temporary(view.view.as_ref()).then_some(VIEW)
    } else if let NodeEnum::CreateSeqStmt(sequence) = node {
        temporary(sequence.sequence.as_ref()).then_some(SEQUENCE)
    } else {
        None
    }
}

/// Whether making `table` touches no other table and only stores its expressions. A generated
/// column, a partition key and an index on an expression are planned at once, and planning calls
/// a function marked immutable, whatever it does.
fn plans_nothing(table: &CreateStmt) -> bool {
    let is = |contype: i32, kind: ConstrType| contype == kind as i32;
    let stored = |element: &pg_query::protobuf::Node| match element.node.as_ref() {
        Some(NodeEnum::ColumnDef(column)) => column.constraints.iter().all(|c| {
            matches!(&c.node, Some(NodeEnum::Constraint(c))
                if !is(c.contype, ConstrType::ConstrGenerated))
        }),
        Some(NodeEnum::Constraint(c)) => !is(c.contype, ConstrType::ConstrExclusion),
        // INCLUDING copies generated columns and indexes.
        Some(NodeEnum::TableLikeClause(like)) => like.options == 0,
        _ => false,
    };
    table.inh_relations.is_empty()
        && table.partbound.is_none()
        && table.partspec.is_none()
        && table.table_elts.iter().all(stored)
}

fn sqlite(sql: &str) -> Option<&'static str> {
    let bump = Bump::new();
    let text = parser_text(sql);
    let mut parser = Parser::new(&bump, text.as_bytes());
    let Ok(Some(Cmd::Stmt(statement))) = parser.next() else {
        return None;
    };
    if !matches!(parser.next(), Ok(None)) {
        return None;
    }
    let in_temp = |temporary: bool, name: &QualifiedName<'_>| match &name.db_name {
        Some(schema) => schema.0.eq_ignore_ascii_case("temp"),
        None => temporary,
    };
    if let Stmt::CreateTable {
        temporary,
        tbl_name,
        body: CreateTableBody::ColumnsAndConstraints { .. },
        ..
    } = &statement
    {
        in_temp(*temporary, tbl_name).then_some(TABLE)
    } else if let Stmt::CreateView {
        temporary,
        view_name,
        ..
    } = &statement
    {
        in_temp(*temporary, view_name).then_some(VIEW)
    } else if let Stmt::CreateTrigger {
        temporary,
        trigger_name,
        ..
    } = &statement
    {
        in_temp(*temporary, trigger_name).then_some("CREATE TEMP TRIGGER")
    } else {
        None
    }
}

/// A token of a statement read by its shape, comments left out.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Piece<'a> {
    Word(&'a [u8]),
    /// A quoted name.
    Quoted,
    /// A string or a number.
    Literal,
    /// One byte of punctuation.
    Symbol(u8),
}

pub(super) fn is_any(word: &[u8], any: &[&str]) -> bool {
    any.iter().any(|w| w.as_bytes().eq_ignore_ascii_case(word))
}

/// `pieces` without the `;` around them; None when another one stands between them.
fn lone<'p, 'a>(mut pieces: &'p [Piece<'a>]) -> Option<&'p [Piece<'a>]> {
    let end = Piece::Symbol(b';');
    while let [first, rest @ ..] = pieces
        && *first == end
    {
        pieces = rest;
    }
    while let [rest @ .., last] = pieces
        && *last == end
    {
        pieces = rest;
    }
    (!pieces.contains(&end)).then_some(pieces)
}

/// What follows `words`, the plain words `pieces` must start with.
fn after<'p, 'a>(pieces: &'p [Piece<'a>], words: &[&str]) -> Option<&'p [Piece<'a>]> {
    let (head, rest) = pieces.split_at_checked(words.len())?;
    head.iter()
        .zip(words)
        .all(|(piece, word)| matches!(piece, Piece::Word(w) if is_any(w, &[*word])))
        .then_some(rest)
}

/// `after`, or all of `pieces` when they start otherwise.
pub(super) fn skip<'p, 'a>(pieces: &'p [Piece<'a>], words: &[&str]) -> &'p [Piece<'a>] {
    after(pieces, words).unwrap_or(pieces)
}

/// What stands inside the brackets when `pieces` are one bracketed list and nothing after it.
fn one_list<'p, 'a>(pieces: &'p [Piece<'a>]) -> Option<&'p [Piece<'a>]> {
    let [Piece::Symbol(b'('), inside @ .., Piece::Symbol(b')')] = pieces else {
        return None;
    };
    let mut depth = 0usize;
    for piece in inside {
        match piece {
            Piece::Symbol(b'(') => depth += 1,
            Piece::Symbol(b')') => depth = depth.checked_sub(1)?,
            Piece::Word(_) | Piece::Quoted | Piece::Literal | Piece::Symbol(_) => {}
        }
    }
    (depth == 0).then_some(inside)
}

/// The pieces of `text`, DuckDB text past `strip_unicode_spaces`.
pub(super) fn duckdb_pieces(text: &[u8]) -> Vec<Piece<'_>> {
    Tokens::new(text)
        .map(|token| match token {
            Token::Word(word) => Piece::Word(word),
            Token::Quoted(_) => Piece::Quoted,
            Token::Literal => Piece::Literal,
            Token::Symbol(symbol) => Piece::Symbol(symbol),
        })
        .collect()
}

fn duckdb(sql: &str) -> Option<&'static str> {
    // Words that can open a query inside a column's type or default.
    const QUERY: [&str; 13] = [
        "SELECT",
        "FROM",
        "VALUES",
        "TABLE",
        "WITH",
        "PIVOT",
        "PIVOT_WIDER",
        "PIVOT_LONGER",
        "UNPIVOT",
        "SUMMARIZE",
        "DESCRIBE",
        "DESC",
        "SHOW",
    ];
    let text = strip_unicode_spaces(sql);
    let pieces = duckdb_pieces(&text);
    let rest = skip(after(lone(&pieces)?, &["CREATE"])?, &["OR", "REPLACE"]);
    let rest = after(rest, &["TEMP"]).or_else(|| after(rest, &["TEMPORARY"]))?;
    // A view or a macro is not named: making one binds its query, which runs the arguments of
    // its table functions.
    let table = after(rest, &["TABLE"]);
    let rest = table.or_else(|| after(rest, &["SEQUENCE"]))?;
    // A name with a schema or a database could stand for one that lasts.
    let [Piece::Word(_) | Piece::Quoted, body @ ..] = skip(rest, &["IF", "NOT", "EXISTS"]) else {
        return None;
    };
    if table.is_none() {
        return (body.first() != Some(&Piece::Symbol(b'.'))).then_some(SEQUENCE);
    }
    let queries = |p: &Piece<'_>| matches!(p, Piece::Word(w) if is_any(w, &QUERY));
    (!one_list(body)?.iter().any(queries)).then_some(TABLE)
}

/// The pieces of `sql`, MySQL text; None when the server's version decides what is code.
pub(super) fn mysql_pieces(sql: &str) -> Option<Vec<Piece<'_>>> {
    let mut pieces = Vec::new();
    for lexeme in mysql_lexemes(sql, true) {
        match lexeme {
            Lexeme::Code(code) => push_code(&mut pieces, code),
            Lexeme::Quoted(text) if text.starts_with('`') => pieces.push(Piece::Quoted),
            Lexeme::Quoted(_) => pieces.push(Piece::Literal),
            Lexeme::Comment(_) => {}
            Lexeme::Versioned(_) => return None,
        }
    }
    Some(pieces)
}

fn mysql(sql: &str) -> Option<&'static str> {
    // Words that can open a query, or name a place outside the session that keeps the rows. LIKE
    // is one of the last, since the copy takes the engine of its original.
    const MORE: [&str; 10] = [
        "SELECT",
        "VALUES",
        "VALUE",
        "TABLE",
        "WITH",
        "UNION",
        "ENGINE",
        "DIRECTORY",
        "CONNECTION",
        "LIKE",
    ];
    // The server's settings decide what a backslash does.
    if sql.contains('\\') {
        return None;
    }
    let pieces = mysql_pieces(sql)?;
    let rest = skip(after(lone(&pieces)?, &["CREATE"])?, &["OR", "REPLACE"]);
    let rest = after(rest, &["TEMPORARY", "TABLE"])?;
    // A number can end inside what reads as one word here, as in `1.0SELECT` and `1.e5SELECT`, so
    // where one may stand the end of the word counts as well.
    let does_more = |(i, piece): (usize, &Piece<'_>)| {
        let Piece::Word(word) = piece else {
            return false;
        };
        let after_dot = i > 0 && rest[i - 1] == Piece::Symbol(b'.');
        let number = after_dot || word.first().is_some_and(u8::is_ascii_digit);
        let ends_in = |m: &&str| {
            let at = word.len().checked_sub(m.len());
            at.is_some_and(|at| (at == 0 || number) && is_any(&word[at..], &[*m]))
        };
        MORE.iter().any(ends_in)
    };
    (!rest.iter().enumerate().any(does_more)).then_some("CREATE TEMPORARY TABLE")
}

/// Adds the words and symbols of `code`, MySQL text without quotes and comments, to `pieces`.
fn push_code<'a>(pieces: &mut Vec<Piece<'a>>, code: &'a str) {
    let mut rest = code;
    while let Some(first) = rest.chars().next() {
        let len = rest.find(|c| !name_char(c)).unwrap_or(rest.len());
        if len > 0 {
            pieces.push(Piece::Word(&rest.as_bytes()[..len]));
        } else if !first.is_ascii_whitespace() && first != '\x0b' {
            pieces.push(Piece::Symbol(rest.as_bytes()[0]));
        }
        // What is no part of a name is one ASCII byte.
        rest = &rest[len.max(1)..];
    }
}

/// The pieces of `sql`, one T-SQL batch.
pub(super) fn sql_server_pieces(sql: &str) -> Vec<Piece<'_>> {
    code_tokens(sql)
        .into_iter()
        .filter_map(|(kind, text, _)| match kind {
            TsqlKind::Word => Some(Piece::Word(text.as_bytes())),
            TsqlKind::Ident => Some(Piece::Quoted),
            TsqlKind::Str => Some(Piece::Literal),
            TsqlKind::Punct => text.bytes().next().map(Piece::Symbol),
            TsqlKind::Space | TsqlKind::LineComment | TsqlKind::BlockComment => None,
        })
        .collect()
}

fn sql_server(sql: &str) -> Option<&'static str> {
    let pieces = sql_server_pieces(sql);
    let [Piece::Word(name), body @ ..] = after(lone(&pieces)?, &["CREATE", "TABLE"])? else {
        return None;
    };
    // A batch needs no `;` between statements, so the proof is that nothing follows the list.
    let local = name.starts_with(b"#") && !name.starts_with(b"##");
    (local && one_list(body).is_some()).then_some("CREATE TABLE with a # name")
}

#[cfg(test)]
mod tests;
