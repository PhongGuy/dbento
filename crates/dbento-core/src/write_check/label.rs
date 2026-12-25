//! The word that names a statement, read the way the engine that runs it reads the text.

use pg_query::{NodeEnum, NodeRef, protobuf::Token as PgToken};

use crate::Engine;
use crate::classify::{leading_keyword, mssql::mssql_lone_verb, mysql_leading_keyword};
use crate::duck_lex::{Token as DuckToken, Tokens, strip_unicode_spaces};
use crate::parse_stack::{NoTree, with_pg_tree};
use crate::ranges::statement_count;
use crate::session::{Unguarded, Writes};

/// The label when nothing names what runs.
const STATEMENT: &str = "statement";

/// What `sql` runs on `engine`: its verb in capitals, a MongoDB method as written, or "statement"
/// when that is not certain. A text of several statements, one that opens with `WITH`, one with a
/// write nested in it, and one that opens as a read although `writes` or `unguarded` says it
/// changes something are not.
pub fn statement_label(
    engine: Engine,
    sql: &str,
    writes: Writes,
    unguarded: &[Unguarded],
) -> String {
    let changes = writes == Writes::Yes || !unguarded.is_empty();
    let named = if statement_count(engine, sql) == 1 {
        label(engine, sql)
    } else {
        None
    };
    named
        .filter(|label| !(changes && opens_a_read(engine, label)))
        .unwrap_or_else(|| STATEMENT.to_owned())
}

/// Verbs that say nothing about a change behind them.
const READS: &[&str] = &[
    "SELECT",
    "SHOW",
    "VALUES",
    "TABLE",
    "FROM",
    "EXPLAIN",
    "DESCRIBE",
    "DESC",
    "SUMMARIZE",
    "PIVOT",
    "UNPIVOT",
];

/// SurrealQL's own: each can hold any statement in its value or its block.
const SURREAL_READS: &[&str] = &["RETURN", "LET", "IF", "FOR", "THROW", "INFO", "LIVE"];

fn opens_a_read(engine: Engine, label: &str) -> bool {
    READS.contains(&label) || (engine == Engine::Surrealdb && SURREAL_READS.contains(&label))
}

/// The word that names the one statement `sql` holds, if the engine surely reads it first.
fn label(engine: Engine, sql: &str) -> Option<String> {
    match engine {
        // The plain scan and the engine's own tokens must agree: where they differ, a comment
        // was written to be read in two ways.
        Engine::Postgres => keyword_label(sql, leading_keyword)
            .filter(|l| code_label(pg_code(sql)) == Some(l.clone()) && !pg_nests_write(sql)),
        Engine::Duckdb => {
            let text = strip_unicode_spaces(sql);
            keyword_label(sql, leading_keyword).filter(|l| {
                code_label(duck_code(&text)) == Some(l.clone())
                    && !code_nests_write(duck_code(&text))
            })
        }
        Engine::Mysql => mysql_label(sql),
        Engine::Mssql => mssql_lone_verb(sql).as_deref().and_then(upper),
        Engine::Sqlite | Engine::Libsql => keyword_label(sql, leading_keyword),
        Engine::Surrealdb => surreal_label(sql),
        Engine::Dynamodb => dynamo_label(sql),
        Engine::Mongodb => mongo_label(sql).map(str::to_owned),
        Engine::Redis => match crate::redis::lex::parse_script(sql).as_slice() {
            [Ok(only)] => command_name(only.args.first()?),
            _ => None,
        },
        Engine::S3 => match crate::s3::lex::parse_script(sql).as_slice() {
            [Ok(only)] => command_name(only.words.first()?.as_bytes()),
            _ => None,
        },
    }
}

/// `word` in capitals when it is a whole keyword; `WITH` hides what its body does.
fn upper(word: &str) -> Option<String> {
    let keyword = !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic());
    (keyword && !word.eq_ignore_ascii_case("WITH")).then(|| word.to_ascii_uppercase())
}

/// A Redis or S3 command name in capitals, when it holds no character that could hide another.
fn command_name(word: &[u8]) -> Option<String> {
    let plain = !word.is_empty() && word.iter().all(u8::is_ascii_graphic);
    plain.then(|| String::from_utf8_lossy(word).to_ascii_uppercase())
}

/// The keyword `lead` finds, or behind an EXPLAIN the statement it wraps, since it can run it.
fn keyword_label(sql: &str, lead: fn(&str) -> &str) -> Option<String> {
    let keyword = lead(sql);
    if keyword.eq_ignore_ascii_case("EXPLAIN") {
        upper(explained(lead, after(sql, keyword)).unwrap_or(keyword))
    } else {
        upper(keyword)
    }
}

/// MySQL's keyword, when the text as written and both readings of its versioned comments agree.
/// MariaDB's bare ANALYZE wraps a statement as EXPLAIN does, and its SET STATEMENT runs the one
/// after FOR.
fn mysql_label(sql: &str) -> Option<String> {
    let read = |text: &str| {
        let keyword = mysql_leading_keyword(text);
        if keyword.eq_ignore_ascii_case("ANALYZE") {
            // ANALYZE TABLE is the statistics command, not a wrapper around the TABLE statement.
            let wrapped = explained(mysql_leading_keyword, after(text, keyword))
                .filter(|word| !word.eq_ignore_ascii_case("TABLE"));
            return upper(wrapped.unwrap_or(keyword));
        }
        let wraps = keyword.eq_ignore_ascii_case("SET")
            && mysql_leading_keyword(after(text, keyword)).eq_ignore_ascii_case("STATEMENT");
        if wraps {
            return None;
        }
        keyword_label(text, mysql_leading_keyword)
    };
    let label = read(sql)?;
    crate::classify::mysql_versioned_readings(sql)
        .is_none_or(|readings| readings.iter().all(|r| read(r).as_ref() == Some(&label)))
        .then_some(label)
}

/// SurrealQL's first word, when no slash before or after it can be read in two ways and no write
/// stands inside the statement.
fn surreal_label(sql: &str) -> Option<String> {
    use crate::surreal::lex::{doubt, lex};
    let (toks, error) = lex(sql);
    let certain = error.is_none() && doubt(sql).is_none() && !surreal_nests_write(&toks);
    toks.first().filter(|_| certain)?.word().and_then(upper)
}

#[cfg(feature = "surrealdb")]
use crate::surreal::classify::nests_write as surreal_nests_write;

/// Without the driver nothing runs SurrealQL.
#[cfg(not(feature = "surrealdb"))]
fn surreal_nests_write(_toks: &[crate::surreal::lex::Tok]) -> bool {
    false
}

/// PartiQL's first word, when nothing but blanks precedes it: how DynamoDB ends a comment is not
/// known well enough to look past one.
fn dynamo_label(sql: &str) -> Option<String> {
    let pieces = crate::dynamo::lex::split(sql);
    let [Ok(only)] = pieces.as_slice() else {
        return None;
    };
    let first = only.toks.first()?;
    let alone = sql[..first.range.start].trim().is_empty();
    upper(&sql[first.range.clone()]).filter(|_| alone)
}

/// The method of the one statement the shell parser finds.
#[cfg(feature = "mongodb")]
fn mongo_label(src: &str) -> Option<&'static str> {
    use crate::mongo::parse::{MongoOp, method_name, parse_script};
    match parse_script(src).as_slice() {
        [Ok(only)] => match only.op {
            MongoOp::Method { method, .. } => Some(method_name(method)),
            MongoOp::RunCommand(_) => Some("runCommand"),
            MongoOp::Use(_) => None,
        },
        _ => None,
    }
}

/// Without the Mongo parser nothing names the method.
#[cfg(not(feature = "mongodb"))]
fn mongo_label(_src: &str) -> Option<&'static str> {
    None
}

/// One token of code, comments left out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Code<'a> {
    Word(&'a str),
    Symbol(u8),
    Other,
}

/// The tokens Postgres reads in `sql`; none when its scanner refuses the text.
fn pg_code(sql: &str) -> Vec<Code<'_>> {
    let scanned = pg_query::scan(sql).map(|s| s.tokens).unwrap_or_default();
    scanned
        .iter()
        .filter(|t| {
            !matches!(
                PgToken::try_from(t.token),
                Ok(PgToken::SqlComment | PgToken::CComment)
            )
        })
        .map(|t| {
            let range = usize::try_from(t.start)
                .ok()
                .zip(usize::try_from(t.end).ok());
            let text = range.and_then(|(start, end)| sql.get(start..end));
            match text.map(|text| (text, text.as_bytes())) {
                Some((_, &[b])) if b.is_ascii_punctuation() => Code::Symbol(b),
                Some((word, b)) if b.iter().all(u8::is_ascii_alphabetic) => Code::Word(word),
                _ => Code::Other,
            }
        })
        .collect()
}

/// Whether a write stands inside the one statement of `sql`: in a CTE, a COPY or a PREPARE. The
/// tokens answer for a text the parser rejects.
fn pg_nests_write(sql: &str) -> bool {
    let nested = with_pg_tree(sql, |parsed| {
        parsed.protobuf.stmts.iter().any(|s| {
            let Some(mut top) = s.stmt.as_ref().and_then(|n| n.node.as_ref()) else {
                return false;
            };
            // The label of an EXPLAIN is the verb of what it wraps.
            if let NodeEnum::ExplainStmt(e) = top
                && let Some(wrapped) = e.query.as_ref().and_then(|q| q.node.as_ref())
            {
                top = wrapped;
            }
            // The tree walk does not enter a PREPARE. Its first node is the statement itself.
            if let NodeEnum::PrepareStmt(p) = top {
                let body = p.query.as_ref().and_then(|q| q.node.as_ref());
                return body.is_some_and(|b| b.nodes().iter().any(|n| pg_is_write(&n.0)));
            }
            top.nodes().iter().skip(1).any(|n| pg_is_write(&n.0))
        })
    });
    nested.unwrap_or_else(|why| match why {
        NoTree::Unparsable => code_nests_write(pg_code(sql)),
        NoTree::Unread => true,
    })
}

fn pg_is_write(node: &NodeRef<'_>) -> bool {
    matches!(
        node,
        NodeRef::InsertStmt(_)
            | NodeRef::UpdateStmt(_)
            | NodeRef::DeleteStmt(_)
            | NodeRef::MergeStmt(_)
    )
}

/// The writes that can stand inside another statement.
const NESTED_WRITES: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE"];

/// Whether a write stands at the start of a bracket, after the CTEs of one, or in a PREPARE. A
/// name in a column list is followed by a comma or the closing bracket.
fn code_nests_write<'a>(code: impl IntoIterator<Item = Code<'a>>) -> bool {
    let mut code = code.into_iter().peekable();
    let is = |token: Code<'_>, words: &[&str]| matches!(token, Code::Word(w) if is_any(w, words));
    let prepared = code.peek().is_some_and(|&first| is(first, &["PREPARE"]));
    let (mut depth, mut prev) = (0usize, Code::Other);
    while let Some(token) = code.next() {
        match token {
            Code::Symbol(b'(') => depth += 1,
            Code::Symbol(b')') => depth = depth.saturating_sub(1),
            Code::Word(_) | Code::Symbol(_) | Code::Other => {}
        }
        let starts = (depth > 0 && matches!(prev, Code::Symbol(b'(' | b')')))
            || (prepared && is(prev, &["AS"]));
        let listed = matches!(code.peek(), Some(Code::Symbol(b',' | b')')));
        if starts && is(token, NESTED_WRITES) && !listed {
            return true;
        }
        prev = token;
    }
    false
}

/// The tokens DuckDB reads in `text`, whose Unicode spaces are already stripped.
fn duck_code(text: &[u8]) -> impl Iterator<Item = Code<'_>> {
    Tokens::new(text).map(|t| match t {
        DuckToken::Word(word) => std::str::from_utf8(word).map_or(Code::Other, Code::Word),
        DuckToken::Symbol(b) => Code::Symbol(b),
        DuckToken::Quoted(_) | DuckToken::Literal => Code::Other,
    })
}

/// [`keyword_label`] over an engine's own tokens.
fn code_label<'a>(code: impl IntoIterator<Item = Code<'a>>) -> Option<String> {
    let mut code = code.into_iter();
    let Some(Code::Word(first)) = code.next() else {
        return None;
    };
    if !first.eq_ignore_ascii_case("EXPLAIN") {
        return upper(first);
    }
    let mut depth = 0usize;
    let wrapped = loop {
        match code.next() {
            Some(Code::Symbol(b'(')) => depth += 1,
            Some(Code::Symbol(b')')) if depth > 0 => depth -= 1,
            Some(_) if depth > 0 => {}
            Some(Code::Symbol(b'=')) => {}
            Some(Code::Word(word)) if is_any(word, EXPLAIN_OPTIONS) => {}
            Some(Code::Word(word)) if is_any(word, EXPLAINED) => break Some(word),
            _ => break None,
        }
    };
    upper(wrapped.unwrap_or(first))
}

fn is_any(word: &str, words: &[&str]) -> bool {
    words.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// Words an EXPLAIN takes before its statement on Postgres, MySQL, SQLite and DuckDB.
const EXPLAIN_OPTIONS: &[&str] = &[
    "ANALYZE",
    "ANALYSE",
    "VERBOSE",
    "QUERY",
    "PLAN",
    "EXTENDED",
    "PARTITIONS",
    "FORMAT",
    "TREE",
    "JSON",
    "TRADITIONAL",
];

/// The statements an EXPLAIN can wrap.
const EXPLAINED: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "TABLE", "VALUES", "CREATE",
    "EXECUTE", "DECLARE", "WITH",
];

/// The statement keyword after an EXPLAIN's options in `rest`: a parenthesised option list,
/// `=` and the words of [`EXPLAIN_OPTIONS`] are skipped. None unless one of [`EXPLAINED`] follows.
fn explained(lead: fn(&str) -> &str, mut rest: &str) -> Option<&str> {
    loop {
        let word = lead(rest);
        let tail = after(rest, word);
        if word.is_empty() {
            rest = match tail.as_bytes().first() {
                Some(b'(') => tail.split_once(')')?.1,
                Some(b'=') => &tail[1..],
                _ => return None,
            };
        } else if EXPLAIN_OPTIONS.iter().any(|o| word.eq_ignore_ascii_case(o)) {
            rest = tail;
        } else {
            return EXPLAINED
                .iter()
                .any(|v| word.eq_ignore_ascii_case(v))
                .then_some(word);
        }
    }
}

/// The text of `sql` after `word`, a slice of it.
fn after<'a>(sql: &'a str, word: &str) -> &'a str {
    &sql[word.as_ptr() as usize - sql.as_ptr() as usize + word.len()..]
}
