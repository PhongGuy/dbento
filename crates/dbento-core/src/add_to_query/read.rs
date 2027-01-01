//! Whether a query can stand inside another one, and what of it goes there.

use std::borrow::Cow;
use std::collections::HashSet;

use super::AddToQueryError;
use crate::format::{LexKind, Tok, closes_unopened, lex, open_somewhere, stops_short};
use crate::{Engine, Writes};

/// A query that can stand in parentheses.
pub(super) struct Query<'a> {
    /// The text as written, without the `;` that ends it and the space around it.
    pub(super) body: Cow<'a, str>,
    /// Whether the query itself, not only one inside it, has an ORDER BY.
    pub(super) ordered: bool,
    /// `q`, or the first of `q1`, `q2` and so on that the query does not mention.
    pub(super) free_name: String,
}

/// Reads `sql`, which ran and was classified as `writes`. Refuses what is no single query, what
/// may write or lock, and what another session or server may read otherwise.
pub(super) fn read(
    engine: Engine,
    sql: &str,
    writes: Writes,
) -> Result<Query<'_>, AddToQueryError> {
    if writes != Writes::No {
        return Err(AddToQueryError::MayWrite);
    }
    let toks = settled(engine, sql).ok_or(AddToQueryError::Unreadable)?;
    let code: Vec<Code<'_>> = toks
        .iter()
        .filter(|t| !matches!(t.kind, LexKind::Space) && !is_comment(t.kind))
        .map(|t| Code {
            kind: t.kind,
            text: &sql[t.range.clone()],
        })
        .collect();
    // Only the `;` that end the statement may go; one with code after it parts two statements.
    let ends = code.iter().rev().take_while(|c| c.text == ";").count();
    let code = &code[..code.len() - ends];
    if code.iter().any(|c| c.text == ";") || !opens_a_query(engine, code) {
        return Err(AddToQueryError::NotAQuery);
    }
    if engine == Engine::Mysql {
        mysql_refusal(sql, &toks, code)?;
    }
    if engine != Engine::Sqlite && calls_sequence(code) {
        return Err(AddToQueryError::MayWrite);
    }
    Ok(Query {
        body: without_last(sql, &toks, ends),
        ordered: ordered(code),
        free_name: free_name(code),
    })
}

/// The tokens of `sql` when every session reads it alike and whole, and what stands around it
/// stays outside of it.
pub(super) fn settled(engine: Engine, sql: &str) -> Option<Vec<Tok>> {
    let toks = lex(engine, sql)?;
    let astray = closes_unopened(engine, sql)
        || open_somewhere(engine, sql)
        || stops_short(engine, sql)
        || toks
            .iter()
            .any(|t| read_apart(engine, t.kind, &sql[t.range.clone()]));
    (!astray).then_some(toks)
}

/// Whether servers may see other tokens than this one. Some take a control character for a space
/// and others do not, and MySQL drops an exponent without digits together with the sign after it,
/// so that `1.e-- 3` holds no comment. In one MariaDB mode brackets quote a name, and a `#` in it
/// opens no comment.
fn read_apart(engine: Engine, kind: LexKind, text: &str) -> bool {
    let quoted = is_comment(kind) || matches!(kind, LexKind::String | LexKind::QuotedIdent);
    let control = |b: u8| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r');
    // MySQL may split a token with more than one exponent or dot, so only its last part counts.
    let unfinished = |number: &str| {
        number
            .rsplit_once('.')
            .is_some_and(|(_, digits)| digits.bytes().all(|b| b.is_ascii_digit()))
    };
    (!quoted && text.bytes().any(control))
        || (engine == Engine::Mysql
            && ((kind == LexKind::Punct && matches!(text, "[" | "]"))
                || (kind == LexKind::Number
                    && text.strip_suffix(['e', 'E']).is_some_and(unfinished))))
}

/// A token that is neither space nor comment.
struct Code<'a> {
    kind: LexKind,
    text: &'a str,
}

impl<'a> Code<'a> {
    /// The word this token holds, else "". MySQL reads `1.INTO` as a number and a word where the
    /// lexer sees one number, so the letters that end a number count as a word.
    fn word(&self) -> &'a str {
        match self.kind {
            LexKind::Word => self.text,
            LexKind::Number => {
                let digits = self
                    .text
                    .trim_end_matches(|c: char| c.is_ascii_alphabetic());
                &self.text[digits.len()..]
            }
            LexKind::Space
            | LexKind::LineComment
            | LexKind::BlockComment
            | LexKind::QuotedIdent
            | LexKind::String
            | LexKind::Param
            | LexKind::Punct
            | LexKind::Op => "",
        }
    }
}

fn is_comment(kind: LexKind) -> bool {
    matches!(kind, LexKind::LineComment | LexKind::BlockComment)
}

/// Whether `code` holds these words one after another.
fn has_words(code: &[Code<'_>], words: &[&str]) -> bool {
    code.windows(words.len()).any(|at| are_words(at, words))
}

fn are_words(code: &[Code<'_>], words: &[&str]) -> bool {
    code.iter()
        .zip(words)
        .all(|(c, word)| c.word().eq_ignore_ascii_case(word))
}

/// Whether the first word past any `(` opens a query that `engine` takes in a FROM.
fn opens_a_query(engine: Engine, code: &[Code<'_>]) -> bool {
    let words: &[&str] = match engine {
        Engine::Postgres => &["SELECT", "WITH", "VALUES", "TABLE"],
        Engine::Sqlite => &["SELECT", "WITH", "VALUES"],
        Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => &["SELECT", "WITH"],
    };
    code.iter()
        .find(|c| c.text != "(")
        .is_some_and(|first| words.iter().any(|w| first.word().eq_ignore_ascii_case(w)))
}

/// What the classification does not look at on MySQL and MariaDB: a comment only one of them runs,
/// variables of the session, and the words that write a file, lock rows or advance a sequence.
fn mysql_refusal(sql: &str, toks: &[Tok], code: &[Code<'_>]) -> Result<(), AddToQueryError> {
    let runs = |t: &Tok| {
        let text = &sql[t.range.clone()];
        t.kind == LexKind::BlockComment
            && ["/*!", "/*M!", "/*m!"].iter().any(|o| text.starts_with(o))
    };
    if toks.iter().any(runs) {
        return Err(AddToQueryError::Unreadable);
    }
    let variable =
        |c: &Code<'_>| matches!(c.kind, LexKind::Param | LexKind::Op) && c.text.contains('@');
    if code.iter().any(variable) {
        return Err(AddToQueryError::SessionVariable);
    }
    let writing: [&[&str]; 5] = [
        &["INTO"],
        &["FOR", "UPDATE"],
        &["FOR", "SHARE"],
        &["LOCK", "IN", "SHARE", "MODE"],
        &["NEXT", "VALUE", "FOR"],
    ];
    if writing.iter().any(|words| has_words(code, words)) || advances_sequence(code) {
        return Err(AddToQueryError::MayWrite);
    }
    Ok(())
}

/// Whether a name ends in the part `nextval`, quoted or not. A name that opens with a digit lexes
/// as a number together with its dots.
fn advances_sequence(code: &[Code<'_>]) -> bool {
    code.windows(2)
        .any(|at| at[0].text.ends_with('.') && is_name(&at[1], "nextval"))
        || code
            .iter()
            .any(|c| c.kind == LexKind::Number && c.text.to_ascii_lowercase().ends_with(".nextval"))
}

/// Whether a function that moves a sequence is called, which Postgres and MariaDB have.
fn calls_sequence(code: &[Code<'_>]) -> bool {
    code.windows(2)
        .any(|at| at[1].text == "(" && (is_name(&at[0], "nextval") || is_name(&at[0], "setval")))
}

/// Whether the token is `name`, bare or quoted.
fn is_name(code: &Code<'_>, name: &str) -> bool {
    code.text
        .trim_matches(['`', '"'])
        .eq_ignore_ascii_case(name)
}

/// A name for a level around the query that hides no table of it. Strings count too, since SQLite
/// takes one for a name where only a name can stand.
fn free_name(code: &[Code<'_>]) -> String {
    let taken: HashSet<String> = code
        .iter()
        .map(|c| c.text.trim_matches(['"', '`', '\'', '[', ']']))
        .filter(|name| name.starts_with(['q', 'Q']))
        .map(str::to_ascii_lowercase)
        .collect();
    let mut name = "q".to_owned();
    let mut n = 0usize;
    while taken.contains(&name) {
        n += 1;
        name = format!("q{n}");
    }
    name
}

/// Whether the query has an ORDER BY of its own. In one that starts with `(` any ORDER BY counts,
/// since the parentheses may be around all of it.
fn ordered(code: &[Code<'_>]) -> bool {
    let any_depth = code.first().is_some_and(|c| c.text == "(");
    let mut depth = 0usize;
    code.iter().enumerate().any(|(i, c)| {
        match c.text {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
        (any_depth || depth == 0)
            && code
                .get(i..i + 2)
                .is_some_and(|at| are_words(at, &["ORDER", "BY"]))
    })
}

/// `sql` without its last `ends` semicolon tokens and the space around it; a comment after them
/// stays.
fn without_last<'a>(sql: &'a str, toks: &[Tok], ends: usize) -> Cow<'a, str> {
    if ends == 0 {
        return Cow::Borrowed(sql.trim_ascii());
    }
    let semicolon = |t: &&Tok| t.kind == LexKind::Punct && &sql[t.range.clone()] == ";";
    let mut body = sql.to_owned();
    for t in toks.iter().rev().filter(semicolon).take(ends) {
        body.replace_range(t.range.clone(), "");
    }
    Cow::Owned(body.trim_ascii().to_owned())
}
