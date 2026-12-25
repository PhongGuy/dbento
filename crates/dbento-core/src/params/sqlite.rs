//! SQLite placeholder detection, lexed with sqlparser's SQLite dialect.
//!
//! Numbering follows SQLite: per statement, a new name or a bare `?` takes the next index
//! after the highest so far, and `?N` takes N. The text is lexed as `parser_text` makes it
//! readable, so only names leave this module, never positions.

use std::collections::{BTreeMap, BTreeSet};

use sqlparser::{
    dialect::SQLiteDialect,
    tokenizer::{Token, Tokenizer},
};

use super::{ParamError, ParamName, Placeholder, gaps};
use crate::classify::parser_text;

/// SQLite's default SQLITE_MAX_VARIABLE_NUMBER, which the bundled build keeps.
const MAX_VARIABLE: u32 = 32766;

/// The script's placeholders, unique by name in order of first appearance; `Gap` per statement.
pub(crate) fn placeholders(sql: &str) -> Result<Vec<Placeholder>, ParamError> {
    let Some(tokens) = tokenized(sql) else {
        return Ok(vec![]);
    };
    let mut out: Vec<Placeholder> = Vec::new();
    for statement in statements(&tokens) {
        if !takes(statement) {
            continue;
        }
        for p in numbered(statement)? {
            if !out.iter().any(|seen| seen.name == p.name) {
                out.push(p);
            }
        }
    }
    Ok(out)
}

/// Whether one statement's text is in the allowlist (after any WITH clause and EXPLAIN [QUERY PLAN]).
pub(crate) fn takes_params(statement: &str) -> bool {
    tokenized(statement).is_some_and(|tokens| takes(&tokens))
}

/// `sql`'s tokens, past the byte order marks and vertical tabs that SQLite takes for whitespace
/// and the lexer does not; `None` when the lexer refuses the text.
fn tokenized(sql: &str) -> Option<Vec<Token>> {
    Tokenizer::new(&SQLiteDialect {}, &parser_text(sql))
        .tokenize()
        .ok()
}

/// A placeholder as lexed: a `?`, `?N` or a name with its sigil.
enum Lexed {
    Bare,
    Index(u32),
    Name(String),
}

/// The placeholders in one statement's tokens, in order. A `:` or `@` counts only when a
/// word or number follows it with nothing between, as SQLite lexes `:name` and `:1`.
/// None for a `?N` outside 1 to SQLite's variable limit, which leaves the statement to the engine.
fn lexed(tokens: &[Token]) -> Option<Vec<Lexed>> {
    let mut out = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        if let Token::Placeholder(p) = token {
            out.push(match p.strip_prefix('?') {
                Some("") => Lexed::Bare,
                Some(n) => Lexed::Index(n.parse().ok().filter(|n| (1..=MAX_VARIABLE).contains(n))?),
                None => Lexed::Name(p.clone()),
            });
        } else if matches!(token, Token::Colon | Token::AtSign) {
            let tail = match tokens.get(i + 1) {
                Some(Token::Word(w)) if w.quote_style.is_none() => w.value.as_str(),
                Some(Token::Number(n, false))
                    if n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                {
                    n.as_str()
                }
                _ => continue,
            };
            out.push(Lexed::Name(format!("{token}{tail}")));
        }
    }
    Some(out)
}

/// Numbers one statement's placeholders as SQLite does. A `?N` whose index a name already
/// holds is that same parameter, so it adds nothing of its own.
fn numbered(tokens: &[Token]) -> Result<Vec<Placeholder>, ParamError> {
    let Some(lexed) = lexed(tokens) else {
        return Ok(vec![]);
    };
    let mut max = 0u32;
    let mut by_name: BTreeMap<String, u32> = BTreeMap::new();
    let mut named_index: BTreeSet<u32> = BTreeSet::new();
    let mut taken: Vec<u32> = Vec::new();
    let mut explicit_max = 0u32;
    let mut out: Vec<Placeholder> = Vec::new();
    for l in lexed {
        let (index, name) = match l {
            Lexed::Bare => (max + 1, None),
            Lexed::Index(n) => {
                explicit_max = explicit_max.max(n);
                (n, None)
            }
            Lexed::Name(n) => match by_name.get(&n) {
                Some(&k) => (k, Some(n)),
                None => {
                    by_name.insert(n.clone(), max + 1);
                    named_index.insert(max + 1);
                    (max + 1, Some(n))
                }
            },
        };
        max = max.max(index);
        taken.push(index);
        let placeholder = match name {
            Some(n) => Placeholder {
                name: ParamName::Named(n.clone()),
                label: n,
            },
            None if named_index.contains(&index) => continue,
            None => Placeholder {
                name: ParamName::Numbered(index),
                label: format!("?{index}"),
            },
        };
        if !out.iter().any(|seen| seen.name == placeholder.name) {
            out.push(placeholder);
        }
    }
    let missing = gaps(taken, max);
    if !missing.is_empty() {
        return Err(ParamError::Gap {
            by: format!("?{explicit_max}"),
            missing,
        });
    }
    Ok(out)
}

/// Whether `token` is the unquoted word `word`, case ignored.
fn is_word(token: &Token, word: &str) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
}

/// The tokens that carry meaning: no whitespace, no comments.
fn significant(tokens: &[Token]) -> impl Iterator<Item = &Token> {
    tokens.iter().filter(|t| !matches!(t, Token::Whitespace(_)))
}

/// Splits the script at top-level semicolons. A CREATE TRIGGER body holds statements of
/// its own, so a trigger ends only at an `END` (not one closing a CASE) followed by `;`.
fn statements(tokens: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut trigger: Option<bool> = None;
    let mut cases = 0u32;
    let mut after_end = false;
    for (i, token) in tokens.iter().enumerate() {
        if trigger.is_none() && !matches!(token, Token::Whitespace(_)) {
            trigger = Some(is_trigger(&tokens[start..]));
        }
        if matches!(token, Token::SemiColon) {
            if trigger != Some(true) || after_end {
                out.push(&tokens[start..i]);
                start = i + 1;
                trigger = None;
                cases = 0;
            }
            after_end = false;
            continue;
        }
        if matches!(token, Token::Whitespace(_)) {
            continue;
        }
        if is_word(token, "case") {
            cases += 1;
        }
        after_end = is_word(token, "end") && cases == 0;
        if is_word(token, "end") {
            cases = cases.saturating_sub(1);
        }
    }
    out.push(&tokens[start..]);
    out
}

/// Whether a statement opens `CREATE [TEMP|TEMPORARY] TRIGGER`.
fn is_trigger(tokens: &[Token]) -> bool {
    let mut words = significant(tokens);
    if !words.next().is_some_and(|t| is_word(t, "create")) {
        return false;
    }
    match words.next() {
        Some(t) if is_word(t, "temp") || is_word(t, "temporary") => {
            words.next().is_some_and(|t| is_word(t, "trigger"))
        }
        Some(t) => is_word(t, "trigger"),
        None => false,
    }
}

/// Whether a statement is a query or DML: its first word, past any EXPLAIN [QUERY PLAN]
/// and WITH clause, is SELECT, VALUES, INSERT, UPDATE, DELETE or REPLACE.
fn takes(tokens: &[Token]) -> bool {
    let words: Vec<&Token> = significant(tokens).collect();
    let mut i = 0;
    if words.first().is_some_and(|t| is_word(t, "explain")) {
        i = 1;
        if words.get(1).is_some_and(|t| is_word(t, "query"))
            && words.get(2).is_some_and(|t| is_word(t, "plan"))
        {
            i = 3;
        }
    }
    if words.get(i).is_some_and(|t| is_word(t, "with")) {
        // Walk the CTEs: past each parenthesised group at depth 0 comes `,`, `AS`, or the
        // statement's own first word.
        let mut depth = 0u32;
        let mut closed = false;
        i += 1;
        loop {
            let Some(t) = words.get(i) else { return false };
            if matches!(t, Token::LParen) {
                depth += 1;
            } else if matches!(t, Token::RParen) {
                depth = depth.saturating_sub(1);
                closed = depth == 0;
                i += 1;
                continue;
            } else if depth == 0 && closed && !matches!(t, Token::Comma) && !is_word(t, "as") {
                break;
            }
            closed = false;
            i += 1;
        }
    }
    words.get(i).is_some_and(|t| {
        ["select", "values", "insert", "update", "delete", "replace"]
            .iter()
            .any(|w| is_word(t, w))
    })
}
