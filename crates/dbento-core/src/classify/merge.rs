//! Finds a `MERGE` that nothing limits, from a parsed Postgres tree or from the tokens of DuckDB
//! or SQL Server.
//!
//! It is unguarded when a branch without an `AND` updates or deletes, and that branch is either
//! `WHEN MATCHED` under an `ON` that names no column of the target, or `WHEN NOT MATCHED BY
//! SOURCE`. Whatever cannot be read for sure names no column, so it asks.

use pg_query::{
    NodeEnum,
    protobuf::{CmdType, MergeMatchKind, MergeStmt, Node, RangeVar},
};

/// Whether a parsed `MERGE` may change every row of its target.
pub(super) fn pg_merge_unguarded(merge: &MergeStmt) -> bool {
    let keyed = merge
        .relation
        .as_ref()
        .zip(merge.join_condition.as_deref())
        .is_some_and(|(target, on)| pg_names_target(on, target));
    merge.merge_when_clauses.iter().any(|clause| {
        let Some(NodeEnum::MergeWhenClause(clause)) = &clause.node else {
            return false;
        };
        let changes = matches!(
            CmdType::try_from(clause.command_type),
            Ok(CmdType::CmdUpdate | CmdType::CmdDelete)
        );
        let reaches_all = match MergeMatchKind::try_from(clause.match_kind) {
            Ok(MergeMatchKind::MergeWhenNotMatchedByTarget) => false,
            Ok(MergeMatchKind::MergeWhenMatched) => !keyed,
            Ok(MergeMatchKind::MergeWhenNotMatchedBySource | MergeMatchKind::Undefined)
            | Err(_) => true,
        };
        changes && clause.condition.is_none() && reaches_all
    })
}

/// Whether `on` compares a column qualified by the target's name. Only plain expressions are
/// followed, on a list rather than by recursion: a subquery or a CASE proves nothing.
fn pg_names_target(on: &Node, target: &RangeVar) -> bool {
    let mut left: Vec<&Node> = vec![on];
    while let Some(node) = left.pop() {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "NodeEnum has too many variants to list; every other one proves nothing"
        )]
        match node.node.as_ref() {
            Some(NodeEnum::ColumnRef(column)) if pg_is_target_column(&column.fields, target) => {
                return true;
            }
            Some(NodeEnum::BoolExpr(e)) => left.extend(&e.args),
            Some(NodeEnum::AExpr(e)) => {
                left.extend(e.lexpr.as_deref());
                left.extend(e.rexpr.as_deref());
            }
            Some(NodeEnum::List(e)) => left.extend(&e.items),
            Some(NodeEnum::NullTest(e)) => left.extend(e.arg.as_deref()),
            Some(NodeEnum::BooleanTest(e)) => left.extend(e.arg.as_deref()),
            Some(NodeEnum::TypeCast(e)) => left.extend(e.arg.as_deref()),
            Some(NodeEnum::CollateClause(e)) => left.extend(e.arg.as_deref()),
            // Only what the field or element is taken from, never the index.
            Some(NodeEnum::AIndirection(e)) => left.extend(e.arg.as_deref()),
            Some(NodeEnum::FuncCall(e)) => left.extend(&e.args),
            Some(NodeEnum::CoalesceExpr(e)) => left.extend(&e.args),
            Some(NodeEnum::RowExpr(e)) => left.extend(&e.args),
            Some(NodeEnum::AArrayExpr(e)) => left.extend(&e.elements),
            _ => {}
        }
    }
    false
}

/// Whether a column reference is `<target>.<column>`, where an alias hides the table's own name
/// and a schema counts only as the MERGE writes it.
fn pg_is_target_column(fields: &[Node], target: &RangeVar) -> bool {
    let names: Option<Vec<&str>> = fields
        .iter()
        .map(|field| match &field.node {
            Some(NodeEnum::String(name)) => Some(name.sval.as_str()),
            _ => None,
        })
        .collect();
    let alias = target.alias.as_ref().map(|a| a.aliasname.as_str());
    match (names.as_deref(), alias) {
        (Some([table, _]), Some(alias)) => *table == alias,
        (Some([table, _]), None) => *table == target.relname,
        (Some([schema, table, _]), None) => {
            *schema == target.schemaname && *table == target.relname
        }
        _ => false,
    }
}

/// One token of either engine's text; a name comes without its quotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeToken<'a> {
    /// A keyword or a bare name.
    Word(&'a [u8]),
    /// A quoted name.
    Quoted(&'a [u8]),
    /// One byte of punctuation.
    Symbol(u8),
    /// A string, a number or anything else.
    Other,
}

impl MergeToken<'_> {
    fn is_word(self, words: &[&str]) -> bool {
        matches!(self, Self::Word(w) if words.iter().any(|x| x.as_bytes().eq_ignore_ascii_case(w)))
    }
}

/// Reads the `MERGE` statements of a text in one pass, nested ones on a stack.
#[derive(Default)]
pub(crate) struct Merges<'a> {
    open: Vec<Merge<'a>>,
}

impl<'a> Merges<'a> {
    /// A `MERGE` keyword that starts a statement was read.
    pub(crate) fn start(&mut self) {
        self.open.push(Merge::default());
    }

    /// Reads the next token; true when it is the UPDATE or DELETE of a branch that nothing limits.
    pub(crate) fn take(&mut self, token: MergeToken<'a>) -> bool {
        if token == MergeToken::Symbol(b';') {
            self.open.clear();
            return false;
        }
        // A bracket the innermost MERGE did not open ends it, and belongs to the one around it.
        if closes(token) && self.open.last().is_some_and(|m| m.brackets.is_empty()) {
            self.open.pop();
        }
        self.open.last_mut().is_some_and(|merge| merge.take(token))
    }
}

fn closes(token: MergeToken<'_>) -> bool {
    matches!(token, MergeToken::Symbol(b')' | b']' | b'}'))
}

/// Which part of a `MERGE` the next token belongs to.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Part {
    /// Before USING.
    #[default]
    Target,
    /// The source, up to its ON.
    Source,
    /// The condition, or a source join's own one until a later ON replaces it.
    On,
    /// Between WHEN and THEN.
    When(Branch),
    /// Right after THEN.
    Then(Branch),
    /// The rest of a branch.
    Action,
}

/// What a WHEN says about the rows it takes.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Branch {
    not_matched: bool,
    by_source: bool,
    condition: bool,
}

/// Words that open a subquery, or say that a bracket holds one.
const QUERY: &[&str] = &[
    "SELECT",
    "FROM",
    "VALUES",
    "TABLE",
    "WITH",
    "PIVOT",
    "UNPIVOT",
    "SHOW",
    "DESCRIBE",
    "SUMMARIZE",
    "CALL",
];

/// Stands before a dot that follows no name, as in `f(x).a`, and equals no name.
const NOT_A_NAME: &[u8] = b"(";

#[derive(Default)]
struct Merge<'a> {
    part: Part,
    /// The brackets open since the MERGE, each with whether it is inside a subquery.
    brackets: Vec<bool>,
    /// How many CASE expressions are open: their WHEN and THEN are no branches.
    cases: usize,
    /// The dotted name being read, and whether a dot waits for its next part.
    path: Vec<&'a [u8]>,
    dot: bool,
    /// The last name before USING: the alias, or the table's own name when it has none.
    target: Vec<&'a [u8]>,
    /// The source has the target's name in other letter case, which some servers tell apart.
    exact_case: bool,
    /// The condition names a column of the target.
    keyed: bool,
    /// The condition holds a lambda or a comprehension, whose variable may hide the target.
    rebinds: bool,
    /// The last token was a `-` after a bare name or a bracket, so a `>` makes it a lambda.
    arrow: bool,
}

impl<'a> Merge<'a> {
    fn take(&mut self, token: MergeToken<'a>) -> bool {
        // What follows a dot is part of a name, whatever word it spells.
        match token {
            MergeToken::Symbol(b'.') => {
                if self.dot {
                    self.path.push(b"");
                } else if self.path.is_empty() {
                    self.path.push(NOT_A_NAME);
                }
                self.dot = true;
                return false;
            }
            MergeToken::Word(name) | MergeToken::Quoted(name) if self.dot => {
                self.path.push(name);
                self.dot = false;
                return false;
            }
            MergeToken::Word(_)
            | MergeToken::Quoted(_)
            | MergeToken::Symbol(_)
            | MergeToken::Other => {}
        }
        let lambda = std::mem::take(&mut self.arrow) && token == MergeToken::Symbol(b'>');
        // Inside a subquery a new name hides nothing that counts.
        self.rebinds |= !self.in_query() && (lambda || token.is_word(&["LAMBDA", "FOR"]));
        self.arrow = token == MergeToken::Symbol(b'-') && self.path.len() < 2;
        self.end_path(token);
        match token {
            MergeToken::Symbol(b'(' | b'[' | b'{') => {
                let inside = self.in_query();
                self.brackets.push(inside);
            }
            MergeToken::Word(name) | MergeToken::Quoted(name) => self.path.push(name),
            MergeToken::Symbol(_) | MergeToken::Other => {
                if closes(token) {
                    self.brackets.pop();
                }
            }
        }
        if token.is_word(QUERY)
            && let Some(query) = self.brackets.last_mut()
        {
            *query = true;
        }
        if token.is_word(&["CASE"]) {
            self.cases += 1;
        } else if token.is_word(&["END"]) {
            self.cases = self.cases.saturating_sub(1);
        } else if self.cases == 0 && self.brackets.is_empty() {
            return self.step(token);
        }
        false
    }

    fn in_query(&self) -> bool {
        self.brackets.last().copied().unwrap_or(false)
    }

    /// The name read so far ends before `next`: it is the target's, a source's or a column's.
    fn end_path(&mut self, next: MergeToken<'a>) {
        let path = std::mem::take(&mut self.path);
        let whole = !std::mem::take(&mut self.dot);
        let Some(last) = path.last().copied() else {
            return;
        };
        match self.part {
            Part::Target if self.brackets.is_empty() => {
                let first = MergeToken::Word(path[0]);
                let noise = ["INTO", "TOP", "PERCENT", "AS", "WITH"];
                if path.len() > 1 || !first.is_word(&noise) {
                    self.target = path;
                }
            }
            Part::Source if self.brackets.is_empty() => {
                self.exact_case |= self
                    .target
                    .last()
                    .is_some_and(|t| *t != last && t.eq_ignore_ascii_case(last));
            }
            Part::On if whole && self.cases == 0 && !self.in_query() => {
                // Before a parenthesis it is a function, not a column.
                self.keyed |= next != MergeToken::Symbol(b'(') && self.is_target_column(&path);
            }
            Part::Target
            | Part::Source
            | Part::On
            | Part::When(_)
            | Part::Then(_)
            | Part::Action => {}
        }
    }

    /// Whether `path` is a column behind the target's name, as far as the text writes that name.
    fn is_target_column(&self, path: &[&[u8]]) -> bool {
        let Some((_, table)) = path.split_last() else {
            return false;
        };
        let same = |a: &[u8], b: &[u8]| {
            // A doubled quote reads differently in each kind of quotes, so it proves nothing.
            let doubled = |pair: &[u8]| matches!(pair, b"\"\"" | b"]]" | b"``");
            !a.windows(2).any(doubled)
                && if self.exact_case {
                    a == b
                } else {
                    a.eq_ignore_ascii_case(b)
                }
        };
        !table.is_empty()
            && table.len() <= self.target.len()
            && self
                .target
                .iter()
                .rev()
                .zip(table.iter().rev())
                .all(|(a, b)| same(a, b))
    }

    /// Moves through the statement on a token outside every bracket and CASE.
    fn step(&mut self, token: MergeToken<'a>) -> bool {
        match &mut self.part {
            Part::Target if token.is_word(&["USING"]) => self.part = Part::Source,
            Part::Target => {}
            // The last ON before the first WHEN is the MERGE's; those before it are of joins.
            Part::Source | Part::On if token.is_word(&["ON", "USING"]) => {
                self.keyed = token.is_word(&["USING"]);
                self.rebinds = false;
                self.part = Part::On;
            }
            Part::On if token.is_word(&["JOIN"]) => self.part = Part::Source,
            Part::Source | Part::On | Part::Action if token.is_word(&["WHEN"]) => {
                self.part = Part::When(Branch::default());
            }
            Part::Source | Part::On | Part::Action => {}
            Part::When(branch) => {
                if token.is_word(&["THEN"]) {
                    self.part = Part::Then(*branch);
                } else if token.is_word(&["AND"]) {
                    branch.condition = true;
                } else if !branch.condition {
                    branch.not_matched |= token.is_word(&["NOT"]);
                    branch.by_source |= token.is_word(&["SOURCE"]);
                }
            }
            Part::Then(branch) => {
                let branch = *branch;
                self.part = Part::Action;
                let keyed = self.keyed && !self.rebinds;
                return token.is_word(&["UPDATE", "DELETE"])
                    && !branch.condition
                    && (branch.by_source || (!branch.not_matched && !keyed));
            }
        }
        false
    }
}

#[cfg(test)]
mod tests;
