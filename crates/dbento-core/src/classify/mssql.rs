//! SQL Server batch classification over sqlparser's MsSqlDialect.

use sqlparser::{
    ast::{Set, SetExpr, Statement},
    dialect::MsSqlDialect,
};

use super::merge::{MergeToken, Merges};
use super::{body_writes, mysql_unguarded, sqlparser_transaction_only};
use crate::{
    parse_stack::{on_parse_stack, parse_sql},
    session::{Classification, Unguarded, Writes},
    tsql::{TsqlKind, tsql_tokens},
};

/// Classifies one T-SQL batch (the text between GO lines) with sqlparser's MsSqlDialect.
pub(crate) fn mssql_classification(batch: &str) -> Classification {
    on_parse_stack(|| parsed_classification(batch)).unwrap_or_else(|| unparsed(batch))
}

/// `mssql_classification` on whatever stack runs it.
fn parsed_classification(batch: &str) -> Classification {
    let Ok(statements) = parse_sql(&MsSqlDialect {}, batch) else {
        return unparsed(batch);
    };
    let mut class = Classification {
        writes: if statements.iter().any(writes) {
            Writes::Yes
        } else {
            Writes::No
        },
        unguarded: Vec::new(),
        transaction_control: transaction_control(batch),
        categories: Vec::new(),
        implicit_commit: false,
        session_only: !statements.is_empty() && statements.iter().all(session_only),
    };
    for statement in &statements {
        find_unguarded(statement, &mut class);
    }
    class.unguarded.extend(merge_unguarded(batch));
    class
}

/// A batch the parser rejects keeps `Unknown`, and its findings come from a keyword scan.
fn unparsed(batch: &str) -> Classification {
    Classification {
        writes: Writes::Unknown,
        unguarded: keyword_unguarded(batch)
            .into_iter()
            .chain(merge_unguarded(batch))
            .collect(),
        transaction_control: transaction_control(batch),
        categories: Vec::new(),
        implicit_commit: false,
        session_only: false,
    }
}

/// Whether a parsed T-SQL statement only steers the transaction or sets a session option such
/// as NOCOUNT; assigning a variable runs its expression, so it does not count.
fn session_only(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Set(Set::SetSessionParam(_) | Set::SetTransaction { .. })
    ) || sqlparser_transaction_only(statement)
}

/// Whether MsSqlDialect parses `batch` as exactly one query, the shape whose trailing items
/// (such as a profile set) are drained rather than handed out as results.
pub(crate) fn mssql_single_query(batch: &str) -> bool {
    on_parse_stack(|| {
        matches!(
            parse_sql(&MsSqlDialect {}, batch).as_deref(),
            Ok([Statement::Query(_)])
        )
    })
    .unwrap_or(false)
}

/// Words that start a new statement, so an UPDATE or DELETE without `;` ends before them.
const STATEMENT_STARTS: &str = "SELECT INSERT UPDATE DELETE MERGE DECLARE IF ELSE WHILE BEGIN END \
    EXEC EXECUTE CREATE ALTER DROP TRUNCATE PRINT RAISERROR THROW RETURN COMMIT ROLLBACK SAVE USE \
    WAITFOR GRANT DENY REVOKE";

/// Words before which UPDATE or DELETE names an action or permission, not a statement.
const NOT_A_STATEMENT_AFTER: &str = "ON THEN AFTER FOR OF GRANT DENY REVOKE";

const DROPPABLE: &str = "TABLE VIEW PROCEDURE PROC FUNCTION TRIGGER DATABASE SCHEMA INDEX \
    SYNONYM SEQUENCE TYPE USER LOGIN ROLE";

/// A token of a batch with the paren depth it sits at.
type Code<'a> = (TsqlKind, &'a str, usize);

/// The significant tokens of `batch`; comments and spaces drop out.
pub(super) fn code_tokens(batch: &str) -> Vec<Code<'_>> {
    let mut depth = 0usize;
    tsql_tokens(batch)
        .into_iter()
        .filter(|t| {
            !matches!(
                t.kind,
                TsqlKind::Space | TsqlKind::LineComment | TsqlKind::BlockComment
            )
        })
        .map(|t| {
            let text = &batch[t.range];
            // A paren sits at the depth outside it.
            let at = match (t.kind, text) {
                (TsqlKind::Punct, "(") => {
                    depth += 1;
                    depth - 1
                }
                (TsqlKind::Punct, ")") => {
                    depth = depth.saturating_sub(1);
                    depth
                }
                _ => depth,
            };
            (t.kind, text, at)
        })
        .collect()
}

/// Whether token `i` is a word from the space-separated list `any`, in any case.
fn is_word(tokens: &[Code<'_>], i: usize, any: &str) -> bool {
    tokens.get(i).is_some_and(|&(kind, text, _)| {
        kind == TsqlKind::Word && any.split_whitespace().any(|w| w.eq_ignore_ascii_case(text))
    })
}

/// Whether the batch defines a routine, whose body it never runs.
fn defines_routine(tokens: &[Code<'_>]) -> bool {
    let word = |i: usize, any: &str| is_word(tokens, i, any);
    let routine = "PROC PROCEDURE FUNCTION TRIGGER";
    (word(0, "CREATE ALTER") && word(1, routine))
        || (word(0, "CREATE") && word(1, "OR") && word(2, "ALTER") && word(3, routine))
}

/// The finding for a `MERGE` anywhere in the batch that nothing limits, read from its tokens
/// because the parser does not take every form of it.
pub(super) fn merge_unguarded(batch: &str) -> Option<Unguarded> {
    let tokens = code_tokens(batch);
    if defines_routine(&tokens) {
        return None;
    }
    let punct = |i: usize, p: &str| {
        tokens
            .get(i)
            .is_some_and(|&(k, t, _)| k == TsqlKind::Punct && t == p)
    };
    let mut merges = Merges::default();
    let mut found = false;
    for (i, &(kind, text, _)) in tokens.iter().enumerate() {
        // MERGE JOIN and MERGE UNION are hints, and MERGE RANGE (..) joins two partitions.
        let hint = is_word(&tokens, i + 1, "JOIN UNION")
            || (is_word(&tokens, i + 1, "RANGE") && punct(i + 2, "("));
        if is_word(&tokens, i, "MERGE") && !(i > 0 && punct(i - 1, ".")) {
            if !hint {
                merges.start();
            }
            continue;
        }
        let bytes = text.as_bytes();
        found |= merges.take(match (kind, bytes) {
            (TsqlKind::Word, _) => MergeToken::Word(bytes),
            (TsqlKind::Ident, [_, name @ .., _]) => MergeToken::Quoted(name),
            (TsqlKind::Punct, &[b]) => MergeToken::Symbol(b),
            _ => MergeToken::Other,
        });
    }
    found.then_some(Unguarded::MergeWithoutCondition)
}

/// Statements that may follow another without a `;`, which the parser can take for a name.
const HIDEABLE: &str = "INSERT UPDATE DELETE MERGE TRUNCATE DROP EXEC EXECUTE";

/// The other words that start a statement. SELECT and WITH are left out: the parser never takes
/// them for a name.
const OTHER_STARTS: &str = "ALTER BACKUP BEGIN BREAK BULK CHECKPOINT CLOSE COMMIT CONTINUE COPY \
    CREATE DBCC DEALLOCATE DECLARE DENY DUMP FETCH GOTO GRANT IF KILL LINENO LOAD OPEN PRINT \
    RAISERROR READTEXT RECEIVE RECONFIGURE RENAME RESTORE RETURN REVERT REVOKE ROLLBACK SAVE \
    SETUSER SHUTDOWN THROW UPDATETEXT USE WAITFOR WHILE WRITETEXT";

/// Words that start a statement only before one of the words beside them.
const PAIRED_STARTS: &[(&str, &str)] = &[
    ("ADD", "SIGNATURE SENSITIVITY COUNTER"),
    ("ENABLE DISABLE", "TRIGGER"),
    ("END GET MOVE", "CONVERSATION"),
    ("SEND", "ON"),
];

/// Whether token `i`, not the first, may start a statement of its own or one nested in brackets.
fn may_start(tokens: &[Code<'_>], i: usize) -> bool {
    let at = |n: usize, any: &str| is_word(tokens, n, any);
    if tokens[i].2 > 0 {
        // MERGE JOIN and MERGE UNION in an OPTION list are hints.
        return tokens[i - 1].1 == "("
            && at(i, "INSERT UPDATE DELETE MERGE")
            && !at(i + 1, "JOIN UNION");
    }
    // ON ends a SET option, so there a statement can follow it.
    let ended = at(0, "SET") && at(i - 1, "ON");
    if at(i - 1, NOT_A_STATEMENT_AFTER) && !ended {
        return false;
    }
    if at(i, HIDEABLE) {
        return true;
    }
    // A routine's body runs to the end of the batch, and WITH opens options.
    if defines_routine(tokens) || at(i - 1, "WITH") {
        return false;
    }
    let exists = at(i + 1, "EXISTS") && tokens.get(i + 2).is_none_or(|t| t.1 != "(");
    let clause = (at(i, "ALTER") && at(i - 1, "OR"))
        || (at(i, "FETCH") && at(i - 1, "ROW ROWS"))
        || (at(i, "IF") && exists);
    (at(i, OTHER_STARTS) && !clause)
        || (at(i, "SET") && at(0, "INSERT DELETE"))
        || PAIRED_STARTS
            .iter()
            .any(|&(word, next)| at(i, word) && at(i + 1, next))
}

/// The first word of a batch that holds exactly one statement and no control flow; `None` when
/// the parser rejects it, or when a later word may start a statement it overlooked or nested.
pub(crate) fn mssql_lone_verb(batch: &str) -> Option<String> {
    let lone = on_parse_stack(|| {
        parse_sql(&MsSqlDialect {}, batch)
            .is_ok_and(|all| matches!(all.as_slice(), [only] if body(only).is_none()))
    })
    .unwrap_or(false);
    let tokens = code_tokens(batch);
    let hidden = (1..tokens.len()).any(|i| may_start(&tokens, i));
    match tokens.first() {
        Some((TsqlKind::Word, word, _)) if lone && !hidden => Some((*word).to_owned()),
        _ => None,
    }
}

/// The no-WHERE, DROP and TRUNCATE findings of a batch the parser rejects, read from its tokens
/// at paren depth 0; a batch that defines a routine reports nothing, since it never runs the body.
fn keyword_unguarded(batch: &str) -> Vec<Unguarded> {
    let tokens = code_tokens(batch);
    let word = |i: usize, any: &str| is_word(&tokens, i, any);
    let punct = |i: usize, p: &str| {
        tokens
            .get(i)
            .is_some_and(|&(k, t, _)| k == TsqlKind::Punct && t == p)
    };
    if defines_routine(&tokens) {
        return Vec::new();
    }

    // Whether each token sits inside a CASE expression, its closing END included, so that
    // CASE's ELSE and END are not read as statement boundaries.
    let mut case_depth = 0usize;
    let in_case: Vec<bool> = (0..tokens.len())
        .map(|i| {
            if word(i, "CASE") {
                case_depth += 1;
            } else if word(i, "END") && case_depth > 0 {
                case_depth -= 1;
                return true;
            }
            case_depth > 0
        })
        .collect();

    let mut found = Vec::new();
    for (i, &(_, _, d)) in tokens.iter().enumerate() {
        if d != 0 {
            continue;
        }
        if word(i, "DROP") && word(i + 1, DROPPABLE) {
            found.push(Unguarded::Drop);
        } else if word(i, "TRUNCATE") && word(i + 1, "TABLE") {
            found.push(Unguarded::Truncate);
        } else if word(i, "UPDATE DELETE") {
            let after_clause = i > 0 && (word(i - 1, NOT_A_STATEMENT_AFTER) || punct(i - 1, ","));
            if after_clause || (word(i, "UPDATE") && word(i + 1, "STATISTICS")) {
                continue;
            }
            // The statement runs to a depth-0 `;` or statement-starting word; WHERE must sit
            // at depth 0 inside it, so a subquery's WHERE does not count.
            let end = (i + 1..tokens.len())
                .find(|&j| {
                    let starts = word(j, STATEMENT_STARTS) && !(in_case[j] && word(j, "ELSE END"));
                    tokens[j].2 == 0 && (punct(j, ";") || starts)
                })
                .unwrap_or(tokens.len());
            if !(i + 1..end).any(|j| tokens[j].2 == 0 && word(j, "WHERE")) {
                found.push(if word(i, "UPDATE") {
                    Unguarded::UpdateWithoutWhere
                } else {
                    Unguarded::DeleteWithoutWhere
                });
            }
        }
    }
    found
}

/// The statements an IF, WHILE or bare `BEGIN ... END` runs, or None for any other statement.
fn body(statement: &Statement) -> Option<Vec<&Statement>> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Statement has too many variants to list; the rest share one arm"
    )]
    match statement {
        Statement::If(s) => {
            let blocks = std::iter::once(&s.if_block)
                .chain(&s.elseif_blocks)
                .chain(&s.else_block);
            Some(blocks.flat_map(|b| b.statements()).collect())
        }
        Statement::While(s) => Some(s.while_block.statements().iter().collect()),
        // sqlparser reads a bare `BEGIN ... END` block as a transaction start that has an END.
        Statement::StartTransaction {
            has_end_keyword: true,
            statements,
            ..
        } => Some(statements.iter().collect()),
        _ => None,
    }
}

/// Reads are queries without DML or `INTO`, and the session statements; control flow writes
/// when anything inside it does; everything else writes.
fn writes(statement: &Statement) -> bool {
    if let Some(inner) = body(statement) {
        return inner.into_iter().any(writes);
    }
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Statement has too many variants to list; the rest share one arm"
    )]
    match statement {
        Statement::Query(query) => body_writes(&query.body) || selects_into(&query.body),
        Statement::Declare { .. }
        | Statement::Set(_)
        | Statement::Use(_)
        | Statement::Print(_)
        | Statement::WaitFor(_) => false,
        _ => true,
    }
}

fn selects_into(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.into.is_some(),
        SetExpr::Query(query) => selects_into(&query.body),
        SetExpr::SetOperation { left, right, .. } => selects_into(left) || selects_into(right),
        SetExpr::Values(_)
        | SetExpr::Insert(_)
        | SetExpr::Update(_)
        | SetExpr::Delete(_)
        | SetExpr::Merge(_)
        | SetExpr::Table(_) => false,
    }
}

/// MySQL's leaf rules, applied through control-flow bodies but never into a CREATE body.
fn find_unguarded(statement: &Statement, class: &mut Classification) {
    match body(statement) {
        Some(inner) => inner.into_iter().for_each(|s| find_unguarded(s, class)),
        None => class.unguarded.extend(mysql_unguarded(statement)),
    }
}

/// SET options a read-only batch must not touch: each can end implicit transactions, which keep
/// a write after a hidden ROLLBACK inside the fence, or turn the close-out into a plan.
const FENCE_BREAKING_OPTIONS: &[&str] = &[
    "IMPLICIT_TRANSACTIONS",
    "ANSI_DEFAULTS",
    "SHOWPLAN_XML",
    "SHOWPLAN_TEXT",
    "SHOWPLAN_ALL",
];

/// Whether the batch's words begin, end or save a transaction, or set an option the read-only
/// fence depends on; comments, strings and quoted names between the words are skipped.
fn transaction_control(batch: &str) -> bool {
    // Punctuation stays in the list, so `BEGIN; TRAN` is not read as one pair and a SET's comma
    // list can be walked; only the comma is kept as itself.
    let words: Vec<&str> = tsql_tokens(batch)
        .into_iter()
        .filter_map(|t| match t.kind {
            TsqlKind::Word => Some(&batch[t.range]),
            TsqlKind::Punct => Some(if &batch[t.range] == "," { "," } else { "" }),
            TsqlKind::Str
            | TsqlKind::Ident
            | TsqlKind::LineComment
            | TsqlKind::BlockComment
            | TsqlKind::Space => None,
        })
        .collect();
    let is = |word: &str, any: &[&str]| any.iter().any(|w| w.eq_ignore_ascii_case(word));
    // SET names a comma list of options; SET STATISTICS names a list of its own, where only XML
    // counts.
    let sets_fence_option = |i: usize| {
        let statistics = words.get(i + 1).is_some_and(|w| is(w, &["STATISTICS"]));
        let (mut at, options) = if statistics {
            (i + 2, &["XML"][..])
        } else {
            (i + 1, FENCE_BREAKING_OPTIONS)
        };
        loop {
            if words.get(at).is_some_and(|w| is(w, options)) {
                return true;
            }
            if words.get(at + 1) != Some(&",") {
                return false;
            }
            at += 2;
        }
    };
    words.iter().enumerate().any(|(i, &word)| {
        let next = words.get(i + 1).copied().unwrap_or("");
        is(word, &["COMMIT", "ROLLBACK"])
            || (is(word, &["BEGIN"]) && is(next, &["TRAN", "TRANSACTION", "DISTRIBUTED"]))
            || (is(word, &["SAVE"]) && is(next, &["TRAN", "TRANSACTION"]))
            || (is(word, &["SET"]) && sets_fence_option(i))
    })
}

/// Whether the batch runs a procedure or dynamic SQL, whose text Dbento cannot see.
pub(crate) fn mssql_executes(batch: &str) -> bool {
    tsql_tokens(batch).into_iter().any(|t| {
        let word = &batch[t.range];
        t.kind == TsqlKind::Word
            && (word.eq_ignore_ascii_case("EXEC") || word.eq_ignore_ascii_case("EXECUTE"))
    })
}

/// Whether the batch switches database with USE or changes a session option with SET, at
/// paren depth 0; strings, quoted names, comments and `SET @variable` never count.
pub(crate) fn mssql_changes_settings(batch: &str) -> bool {
    let tokens: Vec<(TsqlKind, &str)> = tsql_tokens(batch)
        .into_iter()
        .filter(|t| {
            t.kind == TsqlKind::Word || t.kind == TsqlKind::Punct || t.kind == TsqlKind::Ident
        })
        .map(|t| (t.kind, &batch[t.range]))
        .collect();
    let mut depth = 0usize;
    (0..tokens.len()).any(|i| {
        match tokens[i] {
            (TsqlKind::Punct, "(") => depth += 1,
            (TsqlKind::Punct, ")") => depth = depth.saturating_sub(1),
            (TsqlKind::Word, w) if depth == 0 => {
                return w.eq_ignore_ascii_case("USE")
                    || (w.eq_ignore_ascii_case("SET") && sets_session_option(&tokens[i + 1..]));
            }
            _ => {}
        }
        false
    })
}

/// Whether the tokens after a SET name a session option. Every option counts, those Dbento
/// itself sets included; a clause SET (`UPDATE ... SET a = 1`, `ON DELETE SET NULL`) does not.
fn sets_session_option(after: &[(TsqlKind, &str)]) -> bool {
    let punct =
        |k: usize, p: &[&str]| matches!(after.get(k), Some((TsqlKind::Punct, t)) if p.contains(t));
    let Some((TsqlKind::Word, word)) = after.first() else {
        return false;
    };
    let assigns = punct(1, &["=", "."])
        || (punct(1, &["+", "-", "*", "/", "%", "&", "^", "|"]) && punct(2, &["="]));
    !word.starts_with('@')
        && !word.eq_ignore_ascii_case("NULL")
        && !word.eq_ignore_ascii_case("DEFAULT")
        && !assigns
}

#[cfg(test)]
mod tests;
