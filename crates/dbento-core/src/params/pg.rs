//! Postgres placeholders: `$n` as the server reads it, and `:name` swapped to `$k` in the
//! text sent, at the lexer's byte range for that token and nowhere else.

use std::ops::Range;

use pg_query::NodeEnum;
use pg_query::protobuf::{KeywordKind, ScanToken, Token};

use super::{ParamError, ParamName, Placeholder, gaps};
use crate::parse_stack::{NoTree, with_pg_tree};

/// The most parameters one Bind message can carry; a larger `$n` is left to the server.
const MAX_PARAMS: u32 = u16::MAX as u32;

/// One `:name` swapped for `$k`: its byte range in the sent text and in the user's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Subst {
    pub(crate) sent: Range<usize>,
    pub(crate) user: Range<usize>,
}

/// One statement with placeholders, ready to prepare.
#[derive(Debug, Clone)]
pub(crate) struct PgPiece {
    sent: String,
    order: Vec<ParamName>,
    substitutions: Vec<Subst>,
    placeholders: Vec<Placeholder>,
}

impl PgPiece {
    /// The text the server receives.
    pub(crate) fn sent(&self) -> &str {
        &self.sent
    }

    /// The value for `$(i+1)` is the one named at index `i`.
    pub(crate) fn order(&self) -> &[ParamName] {
        &self.order
    }

    /// The swaps, ascending by position.
    #[cfg(test)]
    pub(crate) fn substitutions(&self) -> &[Subst] {
        &self.substitutions
    }

    /// The user's byte offset for a byte offset into the sent text; inside a swapped `$k`
    /// it is the placeholder's start.
    pub(crate) fn user_offset(&self, sent: usize) -> usize {
        let mut shift = 0isize;
        for s in &self.substitutions {
            if sent < s.sent.start {
                break;
            }
            if sent < s.sent.end {
                return s.user.start;
            }
            shift = s.user.end as isize - s.sent.end as isize;
        }
        sent.saturating_add_signed(shift)
    }
}

impl PgPiece {
    /// Every placeholder, unique by name, in order of first appearance.
    pub(crate) fn placeholders(&self) -> &[Placeholder] {
        &self.placeholders
    }
}

/// Where a `[` opened: an `ARRAY[...]` constructor, or a subscript where `:` is a slice.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Constructor,
    Subscript,
}

/// One trimmed piece: `Ok(None)` without placeholders, out of the allowlist, or on a lex or
/// parse error; `Gap` when its explicit `$n` skip an index, `Unchecked` when its tree was never read.
pub(crate) fn piece(text: &str) -> Result<Option<PgPiece>, ParamError> {
    let Ok(scanned) = pg_query::scan(text) else {
        return Ok(None);
    };
    let tokens: Vec<&ScanToken> = scanned
        .tokens
        .iter()
        .filter(|t| {
            !matches!(
                Token::try_from(t.token),
                Ok(Token::SqlComment | Token::CComment)
            )
        })
        .collect();

    // Walk the code tokens once, collecting explicit `$n` and `:name` candidates in text order.
    enum Found {
        Numbered(u32),
        Named(String, Range<usize>),
    }
    let mut found = Vec::new();
    let mut stack: Vec<Bracket> = Vec::new();
    let span = |t: &ScanToken| t.start as usize..t.end as usize;
    for (i, t) in tokens.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| tokens[p]);
        let prev_kind = prev.and_then(|p| Token::try_from(p.token).ok());
        let after_open = matches!(prev_kind, Some(Token::Ascii91 | Token::Ascii44));
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "Token has too many variants to list; the rest share one arm"
        )]
        match Token::try_from(t.token) {
            Ok(Token::Ascii91) => {
                let constructor = prev_kind == Some(Token::Array)
                    || (after_open && stack.last() == Some(&Bracket::Constructor));
                stack.push(if constructor {
                    Bracket::Constructor
                } else {
                    Bracket::Subscript
                });
            }
            Ok(Token::Ascii93) => {
                stack.pop();
            }
            Ok(Token::Param) => {
                let Some(n) = text[span(t)]
                    .strip_prefix('$')
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|n| (1..=MAX_PARAMS).contains(n))
                else {
                    return Ok(None);
                };
                found.push(Found::Numbered(n));
            }
            Ok(Token::Ascii58) => {
                let Some(next) = tokens.get(i + 1) else {
                    continue;
                };
                let names = next.end > next.start
                    && next.start == t.end
                    && (next.token == Token::Ident as i32
                        || next.keyword_kind != KeywordKind::NoKeyword as i32);
                // `x:a` would become `x$1`, one identifier, so a glued `:` is never swapped.
                let glued = prev.is_some_and(|p| p.end == t.start && joins_dollar(p));
                let placed = match stack.last() {
                    None => true,
                    Some(Bracket::Constructor) => after_open,
                    Some(Bracket::Subscript) => false,
                };
                if names && placed && !glued {
                    let user = t.start as usize..next.end as usize;
                    found.push(Found::Named(text[user.clone()].to_owned(), user));
                }
            }
            _ => {}
        }
    }
    if found.is_empty() {
        return Ok(None);
    }

    // Names count up from the largest explicit `$n`, one number per distinct name.
    let explicit: Vec<u32> = found
        .iter()
        .filter_map(|f| match f {
            Found::Numbered(n) => Some(*n),
            Found::Named(..) => None,
        })
        .collect();
    let max = explicit.iter().copied().max().unwrap_or(0);
    let mut order: Vec<ParamName> = (1..=max).map(ParamName::Numbered).collect();
    let (mut sent, mut substitutions, mut placeholders) = (String::new(), Vec::new(), Vec::new());
    let mut copied = 0;
    for f in &found {
        let name = match f {
            Found::Numbered(n) => ParamName::Numbered(*n),
            Found::Named(n, _) => ParamName::Named(n.clone()),
        };
        if !placeholders.iter().any(|p: &Placeholder| p.name == name) {
            let label = match f {
                Found::Numbered(n) => format!("${n}"),
                Found::Named(n, _) => n.clone(),
            };
            placeholders.push(Placeholder {
                name: name.clone(),
                label,
            });
        }
        let Found::Named(_, user) = f else { continue };
        let k = match order.iter().position(|o| *o == name) {
            Some(i) => i + 1,
            None => {
                order.push(name);
                order.len()
            }
        };
        sent.push_str(&text[copied..user.start]);
        let start = sent.len();
        sent.push_str(&format!("${k}"));
        substitutions.push(Subst {
            sent: start..sent.len(),
            user: user.clone(),
        });
        copied = user.end;
    }
    sent.push_str(&text[copied..]);

    if !takes_params(&sent)? {
        return Ok(None);
    }
    let missing = gaps(explicit, max);
    if !missing.is_empty() {
        return Err(ParamError::Gap {
            by: format!("${max}"),
            missing,
        });
    }
    Ok(Some(PgPiece {
        sent,
        order,
        substitutions,
        placeholders,
    }))
}

/// Whether a token directly before `$` would lex as one token with it.
fn joins_dollar(t: &ScanToken) -> bool {
    t.token == Token::Ident as i32
        || t.token == Token::Param as i32
        || t.token == Token::Iconst as i32
        || t.token == Token::Fconst as i32
        || t.keyword_kind != KeywordKind::NoKeyword as i32
}

/// Only queries and DML take parameters: one statement that is a SELECT (VALUES, TABLE and
/// WITH included), INSERT, UPDATE, DELETE or MERGE, or an EXPLAIN of one.
fn takes_params(sent: &str) -> Result<bool, ParamError> {
    match with_pg_tree(sent, tree_takes_params) {
        Ok(takes) => Ok(takes),
        Err(NoTree::Unparsable) => Ok(false),
        Err(NoTree::Unread) => Err(ParamError::Unchecked),
    }
}

/// `takes_params` of a parsed script.
fn tree_takes_params(parsed: &pg_query::ParseResult) -> bool {
    let [stmt] = parsed.protobuf.stmts.as_slice() else {
        return false;
    };
    let node = stmt.stmt.as_ref().and_then(|n| n.node.as_ref());
    let dml = |n: Option<&NodeEnum>| {
        matches!(
            n,
            Some(
                NodeEnum::SelectStmt(_)
                    | NodeEnum::InsertStmt(_)
                    | NodeEnum::UpdateStmt(_)
                    | NodeEnum::DeleteStmt(_)
                    | NodeEnum::MergeStmt(_)
            )
        )
    };
    match node {
        Some(NodeEnum::ExplainStmt(e)) => dml(e.query.as_ref().and_then(|q| q.node.as_ref())),
        other => dml(other),
    }
}
