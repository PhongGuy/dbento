//! The order of a query, and whether the query around it can ask for the same.

use super::Names;
use super::read::{Code, are_words, has_words};
use crate::format::LexKind;
use crate::introspect::quote_ident;
use crate::{ColumnInfo, Engine};

/// Words that stand for a value without parentheses, so that no column is meant by them.
const VALUES: [&str; 17] = [
    "null",
    "true",
    "false",
    "default",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "localtime",
    "localtimestamp",
    "session_user",
    "utc_date",
    "utc_time",
    "utc_timestamp",
];

/// What the outermost ORDER BY of a query asks for.
pub(super) enum Order {
    /// There is none.
    Absent,
    /// It is more than a list of columns, or may not be the order of the whole.
    Unclear,
    /// Columns of the result, as far as the text tells.
    By(Vec<Term>),
}

/// One term of an ORDER BY.
pub(super) struct Term {
    column: Column,
    /// `ASC`, `NULLS LAST` and the like in upper case, each after a space.
    direction: String,
}

enum Column {
    /// Counted from 1, as written.
    Position(usize),
    Name(String),
}

impl Order {
    /// Reads the order of the query that `code` holds.
    pub(super) fn read(engine: Engine, code: &[Code<'_>]) -> Self {
        let parens = opening_parens(code);
        let in_parens = |i: usize| parens.is_some_and(|from| i >= from);
        let mut depth = 0usize;
        let mut compound = false;
        let found = code.iter().enumerate().position(|(i, c)| {
            match c.text {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
            compound |= depth == 0 && is_one_of(c.word(), &["UNION", "EXCEPT", "INTERSECT"]);
            (depth == 0 || in_parens(i)) && opens_order(engine, code, i)
        });
        let Some(at) = found else {
            return Self::Absent;
        };
        // SQLite may sort a compound by the collation of a later arm, which its result does not have.
        if in_parens(at) || (compound && engine == Engine::Sqlite) {
            return Self::Unclear;
        }
        let list = &code[at + 2..];
        let end = list
            .iter()
            .position(|c| is_one_of(c.word(), &["LIMIT", "OFFSET", "FETCH", "FOR"]))
            .unwrap_or(list.len());
        // A comma or an end inside parentheses cuts a term short, and then it is no column either.
        let terms: Option<Vec<_>> = list[..end]
            .split(|c| c.text == ",")
            .map(|term| Term::read(engine, term))
            .collect();
        // SQLite looks for a bare name in the joined tables before it asks what the result calls
        // so, and after a join that merges columns the two may differ.
        let merges = engine == Engine::Sqlite
            && (has_words(code, &["USING"]) || has_words(code, &["NATURAL"]));
        match terms {
            Some(terms)
                if !(merges && terms.iter().any(|t| matches!(t.column, Column::Name(_)))) =>
            {
                Self::By(terms)
            }
            _ => Self::Unclear,
        }
    }

    /// The clause that repeats this order over `level`, empty without an order; None when a term is
    /// not exactly one of `columns`.
    pub(super) fn repeated(
        &self,
        engine: Engine,
        level: &str,
        columns: &[ColumnInfo],
        names: &Names<'_>,
    ) -> Option<String> {
        let terms = match self {
            Self::Absent => return Some(String::new()),
            Self::Unclear => return None,
            Self::By(terms) => terms,
        };
        let terms = terms
            .iter()
            .map(|term| {
                let column = match &term.column {
                    Column::Position(n) => columns.get(n.checked_sub(1)?)?,
                    Column::Name(name) => columns.iter().find(|c| names.same(c.name(), name))?,
                };
                let name = column.name();
                (!name.is_empty() && !names.unclear(name))
                    .then(|| format!("{level}.{}{}", quote_ident(engine, name), term.direction))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(format!("\nORDER BY {}", terms.join(", ")))
    }
}

impl Term {
    /// The term `code` holds when that is a name or a position and at most a direction.
    fn read(engine: Engine, code: &[Code<'_>]) -> Option<Self> {
        let (first, mut rest) = code.split_first()?;
        let column = match first.kind {
            LexKind::Number if first.text.bytes().all(|b| b.is_ascii_digit()) => {
                Column::Position(first.text.parse().ok()?)
            }
            LexKind::Word => Column::Name(bare_name(engine, first.text)?),
            LexKind::QuotedIdent => {
                let name = unquoted(first.text)?;
                if engine == Engine::Sqlite && first.text.starts_with('"') && !sure_name(&name) {
                    return None;
                }
                Column::Name(name)
            }
            LexKind::Number
            | LexKind::Space
            | LexKind::LineComment
            | LexKind::BlockComment
            | LexKind::String
            | LexKind::Param
            | LexKind::Punct
            | LexKind::Op => return None,
        };
        let mut direction = String::new();
        let choices: [&[&[&str]]; 2] = [
            &[&["ASC"], &["DESC"]],
            &[&["NULLS", "FIRST"], &["NULLS", "LAST"]],
        ];
        for choice in choices {
            let taken = choice.iter().find(|words| {
                rest.get(..words.len())
                    .is_some_and(|at| are_words(at, words))
            });
            if let Some(words) = taken {
                direction = format!("{direction} {}", words.join(" "));
                rest = &rest[words.len()..];
            }
        }
        rest.is_empty().then_some(Self { column, direction })
    }
}

/// Where the query of `code` opens with a parenthesis, at the start or after its WITH list. That one
/// may be around all of the query, or around its first part only.
fn opening_parens(code: &[Code<'_>]) -> Option<usize> {
    let first = code.first()?;
    if first.text == "(" {
        return Some(0);
    }
    if !is_one_of(first.word(), &["WITH"]) {
        return None;
    }
    let mut depth = 0usize;
    for (i, c) in code.iter().enumerate() {
        match c.text {
            "(" => {
                // The list has queries in parentheses too, each after AS or [NOT] MATERIALIZED.
                let listed = is_one_of(code[i - 1].word(), &["AS", "MATERIALIZED"]);
                let query = code[i..]
                    .iter()
                    .find(|c| c.text != "(")
                    .is_some_and(|c| is_one_of(c.word(), &["SELECT", "WITH", "VALUES", "TABLE"]));
                if depth == 0 && query && !listed {
                    return Some(i);
                }
                depth += 1;
            }
            ")" => depth = depth.saturating_sub(1),
            _ if depth == 0 && is_one_of(c.word(), &["SELECT", "TABLE"]) => return None,
            _ => {}
        }
    }
    None
}

/// Whether an ORDER BY starts at `i`. MySQL's index hints hold the same words, as in
/// `USE INDEX FOR ORDER BY (i)`.
fn opens_order(engine: Engine, code: &[Code<'_>], i: usize) -> bool {
    let words = |at: usize, words: &[&str]| {
        code.get(at..at + words.len())
            .is_some_and(|code| are_words(code, words))
    };
    let hint = engine == Engine::Mysql
        && i.checked_sub(2)
            .is_some_and(|at| words(at, &["INDEX", "FOR"]) || words(at, &["KEY", "FOR"]));
    words(i, &["ORDER", "BY"]) && !hint
}

/// The column an unquoted word names, as the engine compares it; None for a word that is a value.
fn bare_name(engine: Engine, word: &str) -> Option<String> {
    let value = is_one_of(word, &VALUES)
        || (engine == Engine::Postgres && is_one_of(word, &["user", "system_user"]))
        // Without parentheses only in MariaDB's ORACLE mode.
        || (engine == Engine::Mysql && is_one_of(word, &["sysdate"]));
    (!value).then(|| {
        if engine == Engine::Postgres {
            word.to_ascii_lowercase()
        } else {
            word.to_owned()
        }
    })
}

/// Whether a double-quoted `name` on SQLite is the column of the result that is called so. SQLite
/// reads one that names nothing as a string, and calls a column without an alias by the text of its
/// expression, which is a plain word only when it is a value.
fn sure_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !is_one_of(name, &VALUES)
}

/// The name between the quotes of `text`; None for the Postgres form with escapes, `U&"…"`.
fn unquoted(text: &str) -> Option<String> {
    if let Some(name) = text.strip_prefix('[') {
        return name.strip_suffix(']').map(str::to_owned);
    }
    ["\"", "`"].iter().find_map(|quote| {
        let name = text.strip_prefix(quote)?.strip_suffix(quote)?;
        Some(name.replace(&quote.repeat(2), quote))
    })
}

fn is_one_of(word: &str, words: &[&str]) -> bool {
    words.iter().any(|w| word.eq_ignore_ascii_case(w))
}
