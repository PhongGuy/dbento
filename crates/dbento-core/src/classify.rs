//! Statement classification: writes, unguarded statements and transaction control per engine.

use sqlite3_parser::{
    Bump, FallibleIterator as _,
    ast::{Cmd, Stmt},
    lexer::sql::Parser,
};

use std::{borrow::Cow, collections::VecDeque};

use pg_query::{
    NodeEnum, NodeRef,
    protobuf::{AlterTableType, VariableSetKind},
};
use sqlparser::{
    ast::{ContextModifier, Expr, Set, SetExpr, Statement},
    dialect::MySqlDialect,
};

use crate::{
    Engine,
    comments::{line_comment_ends, opening_letters, past_comments},
    parse_stack::{NoTree, UNCHECKED, on_parse_stack, parse_sql, with_pg_tree},
    ranges::is_id_byte,
    session::{Classification, Unguarded, Writes},
};

mod ends;
pub(crate) mod merge;
pub(crate) mod mssql;
mod reach;
mod settings;
mod steady;
mod temporary;
mod unparsed;

pub use ends::ends_with_session;
pub(crate) use reach::{PgReach, pg_reach};
pub use settings::changes_session;
pub(crate) use steady::mysql_steady;
pub use temporary::makes_only_temporary;
pub(crate) use unparsed::{
    MissingTarget, mysql_broke_before_the_tail, mysql_missing_target, mysql_refusal_ran_nothing,
    mysql_unparsable_text,
};

/// Writes from SQLite's own `sqlite3_stmt_readonly`; unguarded statements from sqlite3-parser.
pub(crate) fn sqlite_classification(sql: &str, readonly: bool) -> Classification {
    Classification {
        writes: if readonly { Writes::No } else { Writes::Yes },
        unguarded: unguarded(sql),
        transaction_control: keyword_in(
            Engine::Sqlite,
            sql,
            &["BEGIN", "COMMIT", "END", "ROLLBACK", "SAVEPOINT", "RELEASE"],
        ),
        categories: Vec::new(),
        implicit_commit: false,
        session_only: false,
    }
}

/// Whether `sql`'s leading keyword on `engine` is one of `words`, compared without allocating.
fn keyword_in(engine: Engine, sql: &str, words: &[&str]) -> bool {
    let keyword = leading_keyword(engine, sql);
    words.iter().any(|w| w.eq_ignore_ascii_case(keyword))
}

/// Whether a statement on `engine` without columns reports a row count: DML, possibly under
/// WITH, and the Postgres commands whose tag counts rows. DDL, SET and transaction control count
/// none.
pub(crate) fn counts_rows(engine: Engine, sql: &str) -> bool {
    keyword_in(engine, sql, COUNTING)
}

const COUNTING: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "WITH", "SELECT", "VALUES", "TABLE", "COPY",
    "FETCH", "MOVE", "EXECUTE",
];

/// `counts_rows` for MySQL, reading the keyword through `mysql_leading_keyword`, past any
/// SET STATEMENT.
pub(crate) fn mysql_counts_rows(sql: &str) -> bool {
    let keyword = mysql_leading_keyword(mysql_set_statement(sql).unwrap_or(sql));
    COUNTING.iter().any(|w| w.eq_ignore_ascii_case(keyword))
}

/// `Some(true)` for a statement that takes table locks (LOCK TABLES, or FLUSH TABLES ... WITH
/// READ LOCK or FOR EXPORT), `Some(false)` for UNLOCK TABLES, read as written or with every
/// versioned comment's body as code; `None` for any other statement.
pub(crate) fn mysql_table_locks(sql: &str) -> Option<bool> {
    mysql_read_words(sql, |words| {
        let tables = words.get(1).is_some_and(|w| w == "TABLE" || w == "TABLES");
        match words.first().map(String::as_str) {
            Some("LOCK") if tables => Some(true),
            Some("UNLOCK") if tables => Some(false),
            Some("FLUSH")
                if tables
                    && words
                        .windows(2)
                        .any(|w| w == ["READ", "LOCK"] || w == ["FOR", "EXPORT"]) =>
            {
                Some(true)
            }
            _ => None,
        }
    })
}

/// Whether `sql` is a scope-less SET TRANSACTION, which holds for the next transaction only,
/// read as written or with every versioned comment's body as code.
pub(crate) fn mysql_sets_next_transaction(sql: &str) -> bool {
    mysql_read_words(sql, |words| {
        let set = words.first().is_some_and(|w| w == "SET");
        (set && words.get(1).is_some_and(|w| w == "TRANSACTION")).then_some(())
    })
    .is_some()
}

/// Whether `sql` leads with COMMIT, or with a CALL whose procedure may commit, read as written
/// or with every versioned comment's body as code.
pub(crate) fn mysql_may_commit(sql: &str) -> bool {
    mysql_read_words(sql, |words| {
        let first = words.first()?;
        (first == "COMMIT" || first == "CALL").then_some(())
    })
    .is_some()
}

/// Whether `sql` is one INSERT, REPLACE, UPDATE or DELETE, also under WITH or a SET STATEMENT, on
/// every reading. None of them can commit, nor can a trigger or function they run. LOAD DATA is
/// left out: it commits on NDB tables.
pub(crate) fn mysql_only_dml(sql: &str) -> bool {
    let other = mysql_read_texts(sql, |text| {
        if mysql_set_statement(text).is_some() {
            // The statement inside is read next.
            return None;
        }
        let code: Vec<&str> = mysql_lexemes(text, true)
            .iter()
            .filter_map(|l| match l {
                Lexeme::Code(code) => Some(*code),
                Lexeme::Quoted(_) | Lexeme::Comment(_) | Lexeme::Versioned(_) => None,
            })
            .collect();
        let code = code.join(" ");
        let mut statements = code.split(';').filter(|s| !s.trim().is_empty());
        let first = mysql_whole_keyword(statements.next()?);
        let dml = ["INSERT", "REPLACE", "UPDATE", "DELETE", "WITH"];
        let plain = dml.iter().any(|w| w.eq_ignore_ascii_case(first));
        (!plain || statements.next().is_some()).then_some(())
    });
    other.is_none()
}

/// Whether `sql` is nothing but a BEGIN, START TRANSACTION or COMMIT with its own options, read
/// one way by every server. It runs no other code, and its success proves that the transaction
/// open before it was committed.
pub(crate) fn mysql_only_commits(sql: &str) -> bool {
    let mut words = Vec::new();
    for lexeme in mysql_lexemes(sql, true) {
        match lexeme {
            Lexeme::Code(code) => words.extend(
                code.split(|c: char| !set_word_char(c))
                    .filter(|w| !w.is_empty())
                    .map(str::to_ascii_uppercase),
            ),
            Lexeme::Comment(_) => {}
            Lexeme::Quoted(_) | Lexeme::Versioned(_) => return false,
        }
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (rest, options): (_, &[&str]) = match words.as_slice() {
        ["BEGIN", rest @ ..] => (rest, &["WORK"]),
        ["START", "TRANSACTION", rest @ ..] => (
            rest,
            &["WITH", "CONSISTENT", "SNAPSHOT", "READ", "ONLY", "WRITE"],
        ),
        ["COMMIT", rest @ ..] => (rest, &["WORK", "AND", "NO", "CHAIN", "RELEASE"]),
        _ => return false,
    };
    rest.iter().all(|w| options.contains(w))
}

/// `read`'s answer on `sql`'s upper-cased code words, quotes and comments left out, or else on
/// the readings with every versioned comment's body as code; on each, also on the statement a
/// SET STATEMENT wraps.
fn mysql_read_words<T>(sql: &str, read: impl Fn(&[String]) -> Option<T>) -> Option<T> {
    let words = |text: &str| -> Vec<String> {
        mysql_lexemes(text, true)
            .iter()
            .filter_map(|l| match l {
                Lexeme::Code(code) => Some(*code),
                Lexeme::Quoted(_) | Lexeme::Comment(_) | Lexeme::Versioned(_) => None,
            })
            .flat_map(|code| code.split(NULL_TOKEN))
            .flat_map(|code| code.split(|c: char| !c.is_ascii_alphanumeric() && c != '_'))
            .filter(|w| !w.is_empty())
            .map(str::to_ascii_uppercase)
            .collect()
    };
    mysql_read_texts(sql, |text| read(&words(text)))
}

/// `read`'s first answer on `sql` as written, or else on the readings with every versioned
/// comment's body as code; on each, also on the statement a SET STATEMENT wraps.
fn mysql_read_texts<T>(sql: &str, read: impl Fn(&str) -> Option<T>) -> Option<T> {
    let read = |text: &str| read(text).or_else(|| mysql_set_statement(text).and_then(&read));
    read(sql).or_else(|| {
        let lexemes = mysql_lexemes(sql, true);
        mysql_readings(&lexemes, false)
            .and_then(|[code, _]| read(&code))
            .or_else(|| {
                mysql_nested_readings(sql, &lexemes)
                    .iter()
                    .find_map(|r| read(r))
            })
    })
}

/// `leading_keyword` with MySQL's comments: `#` lines, `--` only when whitespace, a control
/// character or the end follows, and `/* */` except `/*!` and `/*+`, which are code.
/// The keyword is always a slice of `sql`, empty at its end when a comment runs to the end.
pub(crate) fn mysql_leading_keyword(sql: &str) -> &str {
    opening_letters(past_mysql_comments(sql))
}

/// `sql` past the whitespace and comments [`mysql_leading_keyword`] skips.
pub(crate) fn past_mysql_comments(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let b = rest.as_bytes();
        let line = b.first() == Some(&b'#')
            || (rest.starts_with("--") && crate::ranges::mysql_dashes_comment(b.get(2)));
        if line {
            let ends = line_comment_ends(Engine::Mysql);
            rest = rest.find(ends).map_or(&rest[rest.len()..], |i| &rest[i..]);
        } else if rest.starts_with("/*") && !matches!(b.get(2), Some(b'!' | b'+')) {
            rest = rest[2..]
                .find("*/")
                .map_or(&rest[rest.len()..], |i| &rest[i + 4..]);
        } else {
            return rest;
        }
    }
}

/// Whether `sql`'s leading MySQL keyword is SET or USE, read as written or with every
/// versioned comment's body as code, since the server may run either reading.
pub(crate) fn mysql_changes_settings(sql: &str) -> bool {
    let set = |text: &str| {
        let keyword = mysql_leading_keyword(text);
        keyword.eq_ignore_ascii_case("SET") || keyword.eq_ignore_ascii_case("USE")
    };
    set(sql) || mysql_readings(&mysql_lexemes(sql, true), false).is_some_and(|[code, _]| set(&code))
}

/// The ASCII letters that open `sql` past the whitespace and comments `engine` skips, parsable or
/// not. Always a slice of `sql` in its own case; empty when no letter opens the text, or when a
/// block comment never ends.
pub fn leading_keyword(engine: Engine, sql: &str) -> &str {
    if engine == Engine::Mysql {
        return mysql_leading_keyword(sql);
    }
    opening_letters(past_comments(engine, sql, line_comment_ends(engine)))
}

/// Classifies one MySQL statement (or a mis-split text of several) with sqlparser's MySqlDialect.
/// Every parsed statement counts; when the parser fails, `writes` is `Unknown` and only the
/// leading keywords still find DROP, TRUNCATE, transaction control and DML without WHERE.
/// Text with versioned comments counts both with their bodies as code and with them skipped.
/// Text with a backslash in a string also counts as NO_BACKSLASH_ESCAPES would read it.
/// When the parse thread cannot run, only the keyword scan of the raw text counts, without
/// those readings, which stays safe as `Unknown`.
pub(crate) fn mysql_classification(sql: &str) -> Classification {
    // Deep nesting needs more stack than the caller may have; the keyword scan needs none.
    on_parse_stack(|| mysql_parsed_classification(sql))
        .unwrap_or_else(|| with_set_statement(sql, mysql_keyword_classification))
}

/// `mysql_classification` on whatever stack runs it.
fn mysql_parsed_classification(sql: &str) -> Classification {
    let lexemes = mysql_lexemes(sql, true);
    // The server runs a `/*!` or `/*M!` body only from the version it names, so either may run.
    let mut class = match mysql_readings(&lexemes, false) {
        None => mysql_text_classification(sql),
        Some(readings) => {
            let [a, b] = readings.map(|r| mysql_text_classification(&r));
            let writes = match (a.writes, b.writes) {
                (Writes::Yes, _) | (_, Writes::Yes) => Writes::Yes,
                (Writes::Unknown, _) | (_, Writes::Unknown) => Writes::Unknown,
                _ => Writes::No,
            };
            let mut class = Classification { writes, ..a };
            add_findings(&mut class, b);
            class
        }
    };
    for reading in mysql_nested_readings(sql, &lexemes) {
        let other = mysql_text_classification(&reading);
        if other.writes == Writes::Yes {
            class.writes = Writes::Yes;
        }
        add_findings(&mut class, other);
    }
    // The session's sql_mode is unknown here, so a backslash may end its string instead; that
    // reading can only add findings, since its strings are guesses the server may never see.
    let escaped =
        |l: &Lexeme<'_>| matches!(l, Lexeme::Quoted(q) if !q.starts_with('`') && q.contains('\\'));
    if lexemes.iter().any(escaped) {
        let plain = mysql_lexemes(sql, false);
        let readings =
            mysql_readings(&plain, true).map_or_else(|| vec![blanked(&plain)], Vec::from);
        for reading in readings {
            let other = mysql_text_classification(&reading);
            if other.writes == Writes::Yes {
                class.writes = Writes::Yes;
            }
            add_findings(&mut class, other);
        }
    }
    class
}

/// Adds `other`'s unguarded kinds not already in `class`, its transaction control and its
/// implicit commit.
fn add_findings(class: &mut Classification, other: Classification) {
    for u in other.unguarded {
        if !class.unguarded.contains(&u) {
            class.unguarded.push(u);
        }
    }
    class.transaction_control |= other.transaction_control;
    class.implicit_commit |= other.implicit_commit;
    class.session_only &= other.session_only;
}

/// `mysql_classification` of text without versioned comments, a SET STATEMENT seen through.
fn mysql_text_classification(sql: &str) -> Classification {
    with_set_statement(sql, mysql_unwrapped_classification)
}

/// `mysql_text_classification` with a SET STATEMENT read as a SET.
fn mysql_unwrapped_classification(sql: &str) -> Classification {
    let Ok(statements) = parse_sql(&MySqlDialect {}, sql) else {
        return mysql_keyword_classification(sql);
    };
    let mut class = Classification {
        writes: Writes::No,
        unguarded: Vec::new(),
        transaction_control: false,
        categories: Vec::new(),
        implicit_commit: mysql_commits_implicitly(sql),
        session_only: false,
    };
    for mut statement in &statements {
        // EXPLAIN ANALYZE runs the statement it explains, so that statement is what counts.
        while let Statement::Explain {
            analyze: true,
            statement: inner,
            ..
        } = statement
        {
            statement = inner;
        }
        if mysql_writes(statement) {
            class.writes = Writes::Yes;
        }
        class.unguarded.extend(mysql_unguarded(statement));
        class.transaction_control |= matches!(
            statement,
            Statement::StartTransaction { .. }
                | Statement::Commit { .. }
                | Statement::Rollback { .. }
                | Statement::Savepoint { .. }
                | Statement::ReleaseSavepoint { .. }
                | Statement::Set(Set::SetTransaction { .. })
                | Statement::LockTables { .. }
                | Statement::UnlockTables
        );
    }
    class.session_only = !statements.is_empty()
        && statements.iter().all(mysql_session_only)
        && !names_server_change(sql);
    class
}

/// NULL in MySQL text, a token that ends by itself: the FOR of `\NFOR` is a keyword.
const NULL_TOKEN: &str = "\\N";

/// How a text stands to MariaDB's `SET STATEMENT <list> FOR <statement>`.
#[derive(Debug, PartialEq)]
enum SetStatement<'a> {
    Absent,
    /// The list has no FOR that ends it.
    Unended,
    /// The innermost wrapped statement, up to the end of the text.
    Around(&'a str),
}

/// The innermost statement of a `SET STATEMENT ... FOR` text without versioned comments.
fn mysql_set_statement(sql: &str) -> Option<&str> {
    match read_set_statement(sql) {
        SetStatement::Around(inner) => Some(inner),
        SetStatement::Absent | SetStatement::Unended => None,
    }
}

/// Reads the wrapper by its words. FOR is reserved, so the first one outside parentheses, quotes
/// and comments ends the list; one pass over the lexemes follows any nesting.
fn read_set_statement(sql: &str) -> SetStatement<'_> {
    enum Expect {
        Set,
        Statement,
        For,
    }
    let (mut expect, mut depth, mut found) = (Expect::Set, 0usize, SetStatement::Absent);
    for lexeme in mysql_lexemes(sql, true) {
        let code = match lexeme {
            Lexeme::Code(code) => code,
            Lexeme::Quoted(_) if !matches!(expect, Expect::For) => return found,
            Lexeme::Quoted(_) | Lexeme::Comment(_) | Lexeme::Versioned(_) => continue,
        };
        let base = code.as_ptr() as usize - sql.as_ptr() as usize;
        let mut at = 0;
        while let Some(c) = code[at..].chars().next() {
            if code[at..].starts_with(NULL_TOKEN) {
                at += NULL_TOKEN.len();
                continue;
            }
            if !set_word_char(c) {
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    ';' if depth == 0 => return found,
                    _ => {}
                }
                at += c.len_utf8();
                continue;
            }
            let end = code[at..]
                .find(|c| !set_word_char(c))
                .map_or(code.len(), |k| at + k);
            let word = &code[at..end];
            match expect {
                Expect::Set if word.eq_ignore_ascii_case("SET") => expect = Expect::Statement,
                Expect::Statement if word.eq_ignore_ascii_case("STATEMENT") => {
                    // Without its FOR a nested wrapper is itself the innermost statement.
                    if found == SetStatement::Absent {
                        found = SetStatement::Unended;
                    }
                    (expect, depth) = (Expect::For, 0);
                }
                Expect::Set | Expect::Statement => return found,
                Expect::For if depth == 0 && ends_set_list(&code[..at], word) => {
                    found = SetStatement::Around(&sql[base + end..]);
                    expect = Expect::Set;
                }
                Expect::For => {}
            }
            at = end;
        }
    }
    found
}

/// Whether a read-only session must refuse `sql`: a SET STATEMENT may lift the session's setting
/// for the statement inside it, so that one has to be a plain read. A backslash or a versioned
/// comment can hide where the list ends, so a wrapper with either is refused unread.
pub(crate) fn mysql_wraps_more_than_a_read(sql: &str) -> bool {
    let lexemes = mysql_lexemes(sql, true);
    if lexemes.iter().any(|l| matches!(l, Lexeme::Versioned(_))) {
        // Which parts run is unknown, so the two words in order anywhere in code count.
        let code = code_whichever_parts_run(sql, &lexemes).unwrap_or_else(|| vec![sql]);
        let mut words = code
            .into_iter()
            .flat_map(|t| t.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')))
            .map(|w| w.trim_start_matches(|c: char| c.is_ascii_digit()));
        return words.any(|w| w.eq_ignore_ascii_case("SET"))
            && words.any(|w| w.eq_ignore_ascii_case("STATEMENT"));
    }
    match read_set_statement(sql) {
        SetStatement::Absent => false,
        SetStatement::Unended => true,
        SetStatement::Around(inner) => {
            let class = mysql_classification(inner);
            sql.contains('\\')
                || class.writes != Writes::No
                || !class.unguarded.is_empty()
                || class.transaction_control
                || class.implicit_commit
        }
    }
}

/// The code of `sql` and of its versioned comments, in order, when each versioned comment ends at
/// the same place whether the server runs or skips it. None when one may not, or when a backslash
/// leaves a string's end to the session's sql_mode.
fn code_whichever_parts_run<'a>(sql: &str, lexemes: &[Lexeme<'a>]) -> Option<Vec<&'a str>> {
    if sql.contains('\\') {
        return None;
    }
    let mut out = Vec::new();
    for lexeme in lexemes {
        match lexeme {
            Lexeme::Code(code) => out.push(*code),
            Lexeme::Quoted(_) | Lexeme::Comment(_) => {}
            Lexeme::Versioned(body) => {
                let inner = mysql_lexemes(body, true);
                if may_end_elsewhere(body, &inner) {
                    return None;
                }
                out.extend(inner.iter().filter_map(|l| match l {
                    Lexeme::Code(code) => Some(*code),
                    Lexeme::Quoted(_) | Lexeme::Comment(_) | Lexeme::Versioned(_) => None,
                }));
            }
        }
    }
    Some(out)
}

/// A character of a name, a variable or a number in MySQL text; every non-ASCII one is.
fn set_word_char(c: char) -> bool {
    mysql_word_char(c) || !c.is_ascii()
}

/// Whether `word` is FOR, alone or glued to a decimal literal: `5.FOR` and `1e1FOR` hold the
/// keyword, `5FOR` is a name. `before` is the code up to the word, for the `1e` of `1e+1FOR`.
fn ends_set_list(before: &str, word: &str) -> bool {
    let Some(cut) = word
        .len()
        .checked_sub(3)
        .filter(|&k| word.is_char_boundary(k))
    else {
        return false;
    };
    let (number, keyword) = word.split_at(cut);
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    // Digits with at most one point, before, inside or after them.
    let mantissa = |t: &str| digits(&t.replacen('.', "", 1));
    let signed_exponent = || {
        let front = before.strip_suffix(['+', '-'])?.strip_suffix(['e', 'E'])?;
        let start = front.rfind(|c| !set_word_char(c)).map_or(0, |k| {
            k + front[k..].chars().next().map_or(0, char::len_utf8)
        });
        Some(&front[start..])
    };
    keyword.eq_ignore_ascii_case("FOR")
        && (number.is_empty()
            || match number.split_once(['e', 'E']) {
                Some((front, exponent)) => mantissa(front) && digits(exponent),
                None if number.contains('.') => mantissa(number),
                None => digits(number) && signed_exponent().is_some_and(mantissa),
            })
}

/// `read`'s classification of `sql`, plus what it finds in the statement a SET STATEMENT wraps.
/// The wrapper only adds: around a read it keeps the class it has alone.
fn with_set_statement(sql: &str, read: fn(&str) -> Classification) -> Classification {
    let mut class = read(sql);
    if let Some(inner) = mysql_set_statement(sql) {
        let inner = read(inner);
        if inner.writes == Writes::Yes {
            class.writes = Writes::Yes;
        }
        add_findings(&mut class, inner);
        class.session_only = false;
    }
    class
}

/// Whether a parsed MySQL statement only steers the transaction or sets a session setting to a
/// plain value; a value that is an expression may call a function that writes.
fn mysql_session_only(statement: &Statement) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Statement has too many variants to list; the rest share one arm"
    )]
    match statement {
        Statement::Set(set) => match set {
            Set::SingleAssignment { scope, values, .. } => {
                *scope != Some(ContextModifier::Global) && values.iter().all(plain_value)
            }
            Set::MultipleAssignments { assignments } => assignments
                .iter()
                .all(|a| a.scope != Some(ContextModifier::Global) && plain_value(&a.value)),
            Set::SetTimeZone { value, .. } => plain_value(value),
            Set::SetNames { .. }
            | Set::SetNamesDefault {}
            | Set::SetTransaction { .. }
            | Set::SetRole { .. } => true,
            Set::ParenthesizedAssignments { .. }
            | Set::SetSessionAuthorization(_)
            | Set::SetSessionParam(_) => false,
        },
        other => sqlparser_transaction_only(other),
    }
}

/// Whether a sqlparser statement begins, ends or marks a transaction and runs nothing else: a
/// BEGIN that opens a block of statements does not count.
pub(crate) fn sqlparser_transaction_only(statement: &Statement) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Statement has too many variants to list; the rest share one arm"
    )]
    match statement {
        Statement::StartTransaction {
            statements,
            exception,
            ..
        } => statements.is_empty() && exception.is_none(),
        Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. } => true,
        _ => false,
    }
}

/// A literal, a bare word such as ON or DEFAULT, or a signed literal.
fn plain_value(value: &Expr) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Expr has too many variants to list; every other one is an expression"
    )]
    match value {
        Expr::Value(_) | Expr::Identifier(_) => true,
        Expr::UnaryOp { expr, .. } => matches!(**expr, Expr::Value(_)),
        _ => false,
    }
}

/// Whether the code of `sql`, outside quotes and comments, names a change beyond the session:
/// GLOBAL, PERSIST or PERSIST_ONLY (bare or as `@@global.` and `@@persist.`), or PASSWORD. The
/// parser drops the scope of some forms, such as SET GLOBAL TRANSACTION, so the words decide.
fn names_server_change(sql: &str) -> bool {
    mysql_lexemes(sql, true).iter().any(|l| {
        let Lexeme::Code(code) = l else {
            return false;
        };
        code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .any(|w| {
                ["GLOBAL", "PERSIST", "PERSIST_ONLY", "PASSWORD"]
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(w))
            })
    })
}

/// Reads are queries without DML in their body, SHOW, DESCRIBE, plain EXPLAIN and USE; the rest
/// writes.
fn mysql_writes(statement: &Statement) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Statement has too many variants to list; the rest share one arm"
    )]
    match statement {
        Statement::Query(query) => body_writes(&query.body),
        Statement::Explain { .. }
        | Statement::ExplainTable { .. }
        | Statement::Use(_)
        | Statement::ShowCatalogs { .. }
        | Statement::ShowCharset { .. }
        | Statement::ShowCollation { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowObjects { .. }
        | Statement::ShowProcessList { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowViews { .. } => false,
        _ => true,
    }
}

fn body_writes(body: &SetExpr) -> bool {
    match body {
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => true,
        SetExpr::Query(query) => body_writes(&query.body),
        SetExpr::SetOperation { left, right, .. } => body_writes(left) || body_writes(right),
        SetExpr::Select(_) | SetExpr::Values(_) | SetExpr::Table(_) => false,
    }
}

/// The confirmation a parsed statement needs, if any; a DML body under WITH counts as top level.
fn mysql_unguarded(statement: &Statement) -> Option<Unguarded> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Statement has too many variants to list; the rest share one arm"
    )]
    match statement {
        Statement::Query(query) => match &*query.body {
            SetExpr::Update(inner) | SetExpr::Delete(inner) => mysql_unguarded(inner),
            SetExpr::Select(_)
            | SetExpr::Query(_)
            | SetExpr::SetOperation { .. }
            | SetExpr::Values(_)
            | SetExpr::Insert(_)
            | SetExpr::Merge(_)
            | SetExpr::Table(_) => None,
        },
        Statement::Update(update) if update.selection.is_none() => {
            Some(Unguarded::UpdateWithoutWhere)
        }
        Statement::Delete(delete) if delete.selection.is_none() => {
            Some(Unguarded::DeleteWithoutWhere)
        }
        Statement::Drop { .. }
        | Statement::DropConnector { .. }
        | Statement::DropDomain { .. }
        | Statement::DropExtension { .. }
        | Statement::DropFunction { .. }
        | Statement::DropOperator { .. }
        | Statement::DropOperatorClass { .. }
        | Statement::DropOperatorFamily { .. }
        | Statement::DropPolicy { .. }
        | Statement::DropProcedure { .. }
        | Statement::DropRule(_)
        | Statement::DropSecret { .. }
        | Statement::DropTrigger { .. } => Some(Unguarded::Drop),
        Statement::Truncate(_) => Some(Unguarded::Truncate),
        _ => None,
    }
}

/// The classification of text sqlparser rejects, from its leading keywords alone.
fn mysql_keyword_classification(sql: &str) -> Classification {
    let keyword = mysql_leading_keyword(sql);
    let is = |word: &str| word.eq_ignore_ascii_case(keyword);
    let unguarded = if is("DROP") {
        vec![Unguarded::Drop]
    } else if is("TRUNCATE") {
        vec![Unguarded::Truncate]
    } else {
        Vec::new()
    };
    const TX: &[&str] = &[
        "START",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT",
        "RELEASE",
        "XA",
        "LOCK",
        "UNLOCK",
    ];
    let transaction_control =
        TX.iter().any(|w| is(w)) || (is("SET") && sets_transaction(sql, keyword));
    let dml = mysql_dml_without_where(sql);
    Classification {
        writes: if dml.is_some() {
            Writes::Yes
        } else {
            Writes::Unknown
        },
        unguarded: unguarded.into_iter().chain(dml).collect(),
        transaction_control,
        categories: Vec::new(),
        implicit_commit: mysql_commits_implicitly(sql),
        // The parser does not know every option, such as WITH CONSISTENT SNAPSHOT.
        session_only: mysql_only_commits(sql),
    }
}

/// Whether MySQL commits an open transaction before running `sql`: a statement that does so
/// itself, or a MariaDB compound statement (`BEGIN NOT ATOMIC`, IF, CASE, LOOP, WHILE, REPEAT,
/// FOR, the loops and BEGIN optionally labelled) whose body holds one.
fn mysql_commits_implicitly(sql: &str) -> bool {
    let first = mysql_whole_keyword(sql);
    let is = |word: &str, wanted: &str| word.eq_ignore_ascii_case(wanted);
    let compound = ["IF", "CASE", "LOOP", "WHILE", "REPEAT", "FOR"];
    if compound.iter().any(|w| is(first, w)) {
        return compound_body_commits(after_word(sql, first));
    }
    // A labelled BEGIN can only open a block, so its body is scanned with or without NOT ATOMIC.
    if let Some(word) = mysql_labelled_keyword(sql, first) {
        let block = ["LOOP", "WHILE", "REPEAT", "FOR", "BEGIN"];
        return block.iter().any(|w| is(word, w)) && compound_body_commits(after_word(sql, word));
    }
    let not = mysql_leading_keyword(after_word(sql, first));
    let atomic = mysql_leading_keyword(after_word(sql, not));
    if is(first, "BEGIN") && is(not, "NOT") && is(atomic, "ATOMIC") {
        return compound_body_commits(after_word(sql, atomic));
    }
    mysql_statement_commits(sql)
}

/// The keyword after a leading statement label, a plain or backquoted name and a `:`, given
/// `first`, the leading keyword of `sql`. None when `sql` has no label.
fn mysql_labelled_keyword<'a>(sql: &'a str, first: &'a str) -> Option<&'a str> {
    let start = &sql[first.as_ptr() as usize - sql.as_ptr() as usize..];
    let name_len = if start.starts_with('`') {
        mysql_backquoted_len(start)?
    } else {
        start
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$')))
            .unwrap_or(start.len())
    };
    let rest = start[name_len..].trim_start_matches(|c: char| c.is_ascii_whitespace());
    let after = rest.strip_prefix(':')?;
    (name_len > 0).then(|| mysql_whole_keyword(after))
}

/// The length of the backquoted name `sql` starts with, its quotes included; `None` when it does
/// not start with one or the name never ends.
fn mysql_backquoted_len(sql: &str) -> Option<usize> {
    // A doubled backquote is one inside the name, so the name ends at a lone one.
    let mut chars = sql.strip_prefix('`')?.char_indices().peekable();
    loop {
        let (k, c) = chars.next()?;
        if c == '`' && chars.next_if(|&(_, c)| c == '`').is_none() {
            return Some(k + 2);
        }
    }
}

/// `mysql_leading_keyword`, but empty at the same place when the letters are only the front of
/// a longer identifier such as `create_time`. `@` and `.` may follow, as in `SET@@autocommit`.
fn mysql_whole_keyword(sql: &str) -> &str {
    let word = mysql_leading_keyword(sql);
    let identifier = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '$');
    if after_word(sql, word).starts_with(identifier) {
        &word[..0]
    } else {
        word
    }
}

/// Whether a single statement commits an open transaction, read from its leading words: DDL
/// except on temporary tables, BEGIN, START TRANSACTION, LOCK TABLES and SET turning autocommit
/// on. A compound keyword is not one of these, which keeps the body scan from recursing.
fn mysql_statement_commits(sql: &str) -> bool {
    let first = mysql_whole_keyword(sql);
    let next = |word: &str| mysql_leading_keyword(after_word(sql, word));
    let is = |word: &str, wanted: &str| word.eq_ignore_ascii_case(wanted);
    match first.to_ascii_uppercase().as_str() {
        "BEGIN" => true,
        "ALTER" | "RENAME" | "TRUNCATE" | "GRANT" | "REVOKE" => true,
        "CREATE" => {
            let word = next(first);
            let word = if is(word, "OR") {
                next(next(word))
            } else {
                word
            };
            !is(word, "TEMPORARY")
        }
        "DROP" => !is(next(first), "TEMPORARY"),
        "START" => is(next(first), "TRANSACTION"),
        "LOCK" => is(next(first), "TABLE") || is(next(first), "TABLES"),
        "SET" => sets_autocommit_on(after_word(sql, first)),
        _ => false,
    }
}

/// The rest of `sql` after `word`, a slice of it.
fn after_word<'a>(sql: &'a str, word: &str) -> &'a str {
    &sql[word.as_ptr() as usize - sql.as_ptr() as usize + word.len()..]
}

/// Whether a word character of MySQL text, `@` and `.` included so `@v` and `t.drop` stay
/// one word.
fn mysql_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '@' | '.')
}

/// Whether the body of a MariaDB compound statement holds a committing statement. Every code
/// word outside parentheses is read as a statement start up to the next `;`, so it errs toward
/// flagging and nested compounds need no recursion; a nested BEGIN only opens a block and
/// `TRUNCATE(` is the function.
fn compound_body_commits(body: &str) -> bool {
    let (mut starts, mut ends, mut depth) = (Vec::new(), Vec::new(), 0usize);
    let base = body.as_ptr() as usize;
    for lexeme in mysql_lexemes(body, true) {
        let Lexeme::Code(code) = lexeme else {
            continue;
        };
        let offset = code.as_ptr() as usize - base;
        let mut previous = None;
        for (k, c) in code.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ';' if depth == 0 => ends.push(offset + k),
                _ if depth == 0 && mysql_word_char(c) && !previous.is_some_and(mysql_word_char) => {
                    starts.push(offset + k);
                }
                _ => {}
            }
            previous = Some(c);
        }
    }
    // Each statement end is passed once, so the scan stays linear in the number of words apart
    // from the SET reading, which lexes up to its statement's end.
    let mut end = ends.iter().copied().peekable();
    starts.into_iter().any(|start| {
        while end.next_if(|&e| e < start).is_some() {}
        let text = &body[start..end.peek().copied().unwrap_or(body.len())];
        let word = mysql_leading_keyword(text);
        let function = || after_word(text, word).trim_start().starts_with('(');
        !(word.eq_ignore_ascii_case("BEGIN")
            || (word.eq_ignore_ascii_case("TRUNCATE") && function()))
            && mysql_statement_commits(text)
    })
}

/// Whether the text after SET has a session-scope assignment to `autocommit` whose value is not
/// provably off. A scope keyword carries over to later assignments without one, a `@@scope.`
/// prefix sets only its own, and a user variable `@autocommit` never counts.
fn sets_autocommit_on(rest: &str) -> bool {
    // Atoms are code words, single punctuation characters and whole quoted lexemes, cut into
    // assignments at top-level commas and ending at a top-level `;`.
    let (mut assignments, mut current, mut depth) = (Vec::new(), Vec::new(), 0usize);
    'lexing: for lexeme in mysql_lexemes(rest, true) {
        let code = match lexeme {
            Lexeme::Code(code) => code,
            Lexeme::Quoted(quoted) => {
                current.push(quoted);
                continue;
            }
            Lexeme::Comment(_) | Lexeme::Versioned(_) => continue,
        };
        let mut word = None;
        for (k, c) in code.char_indices() {
            if mysql_word_char(c) {
                word.get_or_insert(k);
                continue;
            }
            if let Some(start) = word.take() {
                current.push(&code[start..k]);
            }
            match c {
                ',' | ';' if depth == 0 => {
                    assignments.push(std::mem::take(&mut current));
                    if c == ';' {
                        break 'lexing;
                    }
                }
                _ if c.is_whitespace() => {}
                _ => {
                    match c {
                        '(' => depth += 1,
                        ')' => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    current.push(&code[k..k + c.len_utf8()]);
                }
            }
        }
        if let Some(start) = word {
            current.push(&code[start..]);
        }
    }
    assignments.push(current);
    if assignments
        .first()
        .and_then(|a| a.first())
        .is_some_and(|w| w.eq_ignore_ascii_case("STATEMENT"))
    {
        return false;
    }
    let mut session = true;
    assignments.iter().any(|atoms| {
        let mut atoms = atoms.as_slice();
        if let Some((&keyword, tail)) = atoms.split_first() {
            if is_any(keyword, &["GLOBAL", "PERSIST", "PERSIST_ONLY"]) {
                (session, atoms) = (false, tail);
            } else if is_any(keyword, &["SESSION", "LOCAL"]) {
                (session, atoms) = (true, tail);
            }
        }
        let Some((&name, mut tail)) = atoms.split_first() else {
            return false;
        };
        // A backquoted name after `@@` or `@@scope.` is its own quoted atom, so join it on.
        let mut quoted_name = || match tail.split_first() {
            Some((&quoted, rest)) if quoted.starts_with('`') => {
                tail = rest;
                quoted.trim_matches('`')
            }
            _ => "",
        };
        let (name, this_session) = match name.strip_prefix("@@") {
            Some(system) => match system.split_once('.') {
                Some((scope, "")) => (quoted_name(), is_any(scope, &["SESSION", "LOCAL"])),
                Some((scope, name)) => (name, is_any(scope, &["SESSION", "LOCAL"])),
                None if system.is_empty() => (quoted_name(), true),
                None => (system, true),
            },
            None if name.starts_with('@') => return false,
            None => (name.trim_matches('`'), session),
        };
        let value = match tail {
            [":", "=", value @ ..] | ["=", value @ ..] => value,
            _ => return false,
        };
        let off = |atom: &str| {
            let bare = atom
                .strip_prefix(['\'', '"'])
                .map_or(atom, |q| q.strip_suffix(['\'', '"']).unwrap_or(q));
            is_any(bare, &["0", "OFF", "FALSE"])
        };
        this_session
            && name.eq_ignore_ascii_case("autocommit")
            && !value.is_empty()
            && !matches!(value, [only] if off(only))
    })
}

/// Whether `word` is one of `words`, ignoring ASCII case.
fn is_any(word: &str, words: &[&str]) -> bool {
    words.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// UPDATE or DELETE, also under MariaDB's executing `ANALYZE [FORMAT=x]`, with no top-level
/// WHERE word in code outside quotes and comments.
fn mysql_dml_without_where(sql: &str) -> Option<Unguarded> {
    // Each code word with the paren depth it sits at, so a subquery's WHERE guards nothing.
    let (mut words, mut depth) = (Vec::<(&str, usize)>::new(), 0usize);
    for lexeme in mysql_lexemes(sql, true) {
        let Lexeme::Code(code) = lexeme else {
            continue;
        };
        let mut start = None;
        for (k, c) in code.char_indices() {
            if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                start.get_or_insert(k);
                continue;
            }
            if let Some(st) = start.take() {
                words.push((&code[st..k], depth));
            }
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if let Some(st) = start {
            words.push((&code[st..], depth));
        }
    }
    let is = |i: usize, word: &str| words.get(i).is_some_and(|w| w.0.eq_ignore_ascii_case(word));
    let verb = match (is(0, "ANALYZE"), is(1, "FORMAT")) {
        (false, _) => 0,
        (true, false) => 1,
        (true, true) => 3,
    };
    if words
        .iter()
        .any(|&(w, d)| d == 0 && w.eq_ignore_ascii_case("WHERE"))
    {
        None
    } else if is(verb, "UPDATE") {
        Some(Unguarded::UpdateWithoutWhere)
    } else if is(verb, "DELETE") {
        Some(Unguarded::DeleteWithoutWhere)
    } else {
        None
    }
}

/// One run of MySQL text: code, a quoted string or identifier, a comment (`/*+` hints
/// included), or the body of a versioned `/*!` or `/*M!` comment without its version number.
enum Lexeme<'a> {
    Code(&'a str),
    Quoted(&'a str),
    Comment(&'a str),
    Versioned(&'a str),
}

/// How `mysql_lexemes_with` reads a versioned comment.
#[derive(Clone, Copy, PartialEq)]
enum Versioned {
    /// One lexeme, up to the first `*/`.
    Cut,
    /// The body is code and its two marks are comments, as when the server runs it.
    Runs,
    /// A comment in which one level of comments nests, as when the server skips it.
    Skipped,
}

/// Cuts `sql` into lexemes the way the server reads quotes and comments, a backslash escaping
/// the next character in `'...'` and `"..."` when `backslash_escapes`; an unterminated quote or
/// comment runs to the end.
fn mysql_lexemes(sql: &str, backslash_escapes: bool) -> Vec<Lexeme<'_>> {
    mysql_lexemes_with(sql, backslash_escapes, Versioned::Cut)
}

/// The end of the skipped versioned comment whose text starts at `from`: the first `*/` that
/// closes no comment inside it.
fn skipped_end(sql: &str, mut from: usize) -> usize {
    let close = |from: usize| sql[from..].find("*/").map_or(sql.len(), |k| from + k + 2);
    loop {
        let end = close(from);
        match sql[from..end].find("/*") {
            Some(k) => from = close(from + k + 2),
            None => return end,
        }
    }
}

/// `mysql_lexemes` with a choice of how versioned comments are read.
fn mysql_lexemes_with(sql: &str, backslash_escapes: bool, mode: Versioned) -> Vec<Lexeme<'_>> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut code, mut running) = (0, 0, false);
    while i < b.len() {
        let (end, lexeme) = match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                let mut j = i + 1;
                while j < b.len() && b[j] != q {
                    j += if backslash_escapes && q != b'`' && b[j] == b'\\' {
                        2
                    } else {
                        1
                    };
                }
                let end = (j + 1).min(b.len());
                (end, Lexeme::Quoted(&sql[i..end]))
            }
            b'#' | b'-'
                if b[i] == b'#'
                    || (sql[i..].starts_with("--")
                        && crate::ranges::mysql_dashes_comment(b.get(i + 2))) =>
            {
                let ends = line_comment_ends(Engine::Mysql);
                let end = sql[i..].find(ends).map_or(b.len(), |k| i + k);
                (end, Lexeme::Comment(&sql[i..end]))
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                // The end is looked for only where the scan goes on from it, which keeps a text
                // of many openers linear.
                let close = || sql[i + 2..].find("*/").map(|k| i + 2 + k);
                let after = |close: Option<usize>| close.map_or(b.len(), |k| k + 2);
                let inner = &sql[i + 2..];
                match inner.strip_prefix('!').or_else(|| inner.strip_prefix("M!")) {
                    Some(_) if mode == Versioned::Skipped => {
                        let end = skipped_end(sql, i + 2);
                        (end, Lexeme::Comment(&sql[i..end]))
                    }
                    Some(versioned) => {
                        let digits = versioned
                            .bytes()
                            .take(6)
                            .take_while(u8::is_ascii_digit)
                            .count();
                        let start = b.len() - versioned.len() + digits;
                        if mode == Versioned::Runs {
                            running = true;
                            (start, Lexeme::Comment(&sql[i..start]))
                        } else {
                            let close = close();
                            let body = &sql[start..close.unwrap_or(b.len())];
                            (after(close), Lexeme::Versioned(body))
                        }
                    }
                    None => {
                        let end = after(close());
                        (end, Lexeme::Comment(&sql[i..end]))
                    }
                }
            }
            // Outside a versioned comment `2*/* c */3` multiplies by what follows a comment.
            b'*' if running && b.get(i + 1) == Some(&b'/') => {
                running = false;
                (i + 2, Lexeme::Comment(&sql[i..i + 2]))
            }
            _ => {
                i += 1;
                continue;
            }
        };
        if code < i {
            out.push(Lexeme::Code(&sql[code..i]));
        }
        out.push(lexeme);
        (i, code) = (end, end);
    }
    if code < b.len() {
        out.push(Lexeme::Code(&sql[code..]));
    }
    out
}

/// The text with every versioned comment's body as code, and with each skipped, `'...'` and
/// `"..."` strings written as `''` when `blank`; `None` when the text has no versioned comment.
fn mysql_readings(lexemes: &[Lexeme<'_>], blank: bool) -> Option<[String; 2]> {
    if !lexemes.iter().any(|l| matches!(l, Lexeme::Versioned(_))) {
        return None;
    }
    let (mut expanded, mut removed) = (String::new(), String::new());
    for lexeme in lexemes {
        match lexeme {
            Lexeme::Versioned(body) => {
                expanded.extend([" ", body, " "]);
                removed.push(' ');
            }
            Lexeme::Quoted(text) if blank && !text.starts_with('`') => {
                expanded.push_str("''");
                removed.push_str("''");
            }
            Lexeme::Code(text) | Lexeme::Quoted(text) | Lexeme::Comment(text) => {
                expanded.push_str(text);
                removed.push_str(text);
            }
        }
    }
    Some([expanded, removed])
}

/// Whether the versioned comment with this body, cut at the first `*/` into `inner`, may end past
/// that mark: when it holds a comment of its own, or when a quote or a line comment is still open
/// there. A body that ends in `/` holds one too, opened with the star of the mark.
fn may_end_elsewhere(body: &str, inner: &[Lexeme<'_>]) -> bool {
    let open = match inner.last() {
        Some(Lexeme::Quoted(q)) => q.len() < 2 || !q.ends_with(&q[..1]),
        Some(Lexeme::Comment(_)) => true,
        Some(Lexeme::Code(_) | Lexeme::Versioned(_)) | None => false,
    };
    open || body.contains("/*") || body.ends_with('/')
}

/// The run and skipped readings of a text with a versioned comment that may end past its first
/// `*/`, where `mysql_lexemes` does not look; empty for any other text.
fn mysql_nested_readings(sql: &str, lexemes: &[Lexeme<'_>]) -> Vec<String> {
    let elsewhere = |l: &Lexeme<'_>| match l {
        Lexeme::Versioned(body) => may_end_elsewhere(body, &mysql_lexemes(body, true)),
        Lexeme::Code(_) | Lexeme::Quoted(_) | Lexeme::Comment(_) => false,
    };
    if !lexemes.iter().any(elsewhere) {
        return Vec::new();
    }
    [Versioned::Runs, Versioned::Skipped]
        .into_iter()
        .map(|mode| {
            let mut text = String::new();
            for lexeme in mysql_lexemes_with(sql, true, mode) {
                match lexeme {
                    Lexeme::Code(t) | Lexeme::Quoted(t) => text.push_str(t),
                    Lexeme::Comment(_) | Lexeme::Versioned(_) => text.push(' '),
                }
            }
            text
        })
        .collect()
}

/// `sql` with every versioned comment's body as code, and with each skipped; `None` when it has
/// no versioned comment.
pub(crate) fn mysql_versioned_readings(sql: &str) -> Option<[String; 2]> {
    mysql_readings(&mysql_lexemes(sql, true), false)
}

/// The text of lexemes without versioned comments, its `'...'` and `"..."` strings as `''`.
fn blanked(lexemes: &[Lexeme<'_>]) -> String {
    lexemes
        .iter()
        .map(|l| match l {
            Lexeme::Quoted(q) if !q.starts_with('`') => "''",
            Lexeme::Code(t) | Lexeme::Quoted(t) | Lexeme::Comment(t) | Lexeme::Versioned(t) => t,
        })
        .collect()
}

/// Whether the words after `set`, a slice of `sql`, are TRANSACTION, or SESSION or GLOBAL
/// and then TRANSACTION; each word is read from where the slice before it ends.
fn sets_transaction(sql: &str, set: &str) -> bool {
    let after = |word: &str| {
        let end = word.as_ptr() as usize - sql.as_ptr() as usize + word.len();
        mysql_leading_keyword(&sql[end..])
    };
    let next = after(set);
    let next = if ["SESSION", "GLOBAL"]
        .iter()
        .any(|w| w.eq_ignore_ascii_case(next))
    {
        after(next)
    } else {
        next
    };
    next.eq_ignore_ascii_case("TRANSACTION")
}

/// UPDATE or DELETE without WHERE, or a DROP, in the first command of `sql`, also under
/// WITH and EXPLAIN; UPSERT and trigger bodies are not flagged; a parse failure reports nothing.
fn unguarded(sql: &str) -> Vec<Unguarded> {
    let bump = Bump::new();
    let text = parser_text(sql);
    let mut parser = Parser::new(&bump, text.as_bytes());
    match parser.next() {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "Stmt has too many variants to list; the rest share one arm"
        )]
        Ok(Some(Cmd::Stmt(s) | Cmd::Explain(s) | Cmd::ExplainQueryPlan(s))) => match s {
            Stmt::Delete {
                where_clause: None, ..
            } => vec![Unguarded::DeleteWithoutWhere],
            Stmt::Update {
                where_clause: None, ..
            } => vec![Unguarded::UpdateWithoutWhere],
            Stmt::DropTable { .. }
            | Stmt::DropIndex { .. }
            | Stmt::DropView { .. }
            | Stmt::DropTrigger { .. } => vec![Unguarded::Drop],
            _ => vec![],
        },
        _ => vec![],
    }
}

/// `sql` with what SQLite reads as whitespace and the parser refuses made readable: a vertical tab
/// and a byte order mark each become a space, and a block comment that never closes is dropped.
/// Quoted text and other comments stay as written. For reading only: it is never sent.
pub(crate) fn parser_text(sql: &str) -> Cow<'_, str> {
    if !sql.contains(['\x0b', '\u{feff}']) && !sql.contains("/*") {
        return Cow::Borrowed(sql);
    }
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(&first) = rest.as_bytes().first() {
        if let Some(after) = rest.strip_prefix(['\x0b', '\u{feff}']) {
            out.push(' ');
            rest = after;
            continue;
        }
        // How far the piece at `rest` runs; a mark inside one belongs to it, as in SQLite.
        let end =
            |close: &str, from: usize| rest[from..].find(close).map(|p| from + p + close.len());
        let len = match first {
            // The line end itself is copied by the next turn.
            b'-' if rest.starts_with("--") => rest.find(line_comment_ends(Engine::Sqlite)),
            b'/' if rest.starts_with("/*") => match end("*/", 2) {
                Some(len) => Some(len),
                None => break,
            },
            // A doubled quote reads as two adjacent strings, which copies the same.
            b'\'' => end("'", 1),
            b'"' => end("\"", 1),
            b'`' => end("`", 1),
            b'[' => end("]", 1),
            b'?' => rest[1..].find(|c: char| !c.is_ascii_digit()).map(|p| p + 1),
            c if is_id_byte(c) => rest.bytes().position(|b| !is_id_byte(b)),
            _ => Some(1),
        }
        .unwrap_or(rest.len());
        out.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    Cow::Owned(out)
}

/// Why `sql`, one SQLite statement, does not parse, or `None` when it does. The message leaves out
/// the parser's position, which would count from where `sql` starts. The parser keeps its stack on
/// the heap, so this needs no parse thread. It reads `sql` as sqld's own parser will, so not
/// through `parser_text`.
#[cfg(feature = "libsql")]
pub(crate) fn sqlite_syntax_error(sql: &str) -> Option<String> {
    let bump = Bump::new();
    let error = Parser::new(&bump, sql.as_bytes()).next().err()?;
    let text = error.to_string();
    let why = text
        .rsplit_once(" at ")
        .map_or(text.as_str(), |(why, _)| why);
    Some(why.to_owned())
}

/// Postgres classification plus the reason a statement is refused outright, if any.
pub(crate) struct PgClass {
    pub(crate) classification: Classification,
    pub(crate) refusal: Option<&'static str>,
    /// A top-level SET or RESET changes session settings (not SET TRANSACTION or SESSION
    /// CHARACTERISTICS, nor a SET clause nested in another statement).
    pub(crate) sets_session: bool,
    /// How the text, a lone transaction command, ends the open block or part of it.
    pub(crate) block_end: Option<BlockEnd>,
}

/// How a command ends the open transaction block, or undoes its latest part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockEnd {
    /// COMMIT, END or PREPARE TRANSACTION; on a failed block the server rolls back instead.
    Commit,
    /// ROLLBACK or ABORT of the whole transaction, not to a savepoint.
    Rollback,
    /// ROLLBACK TO a savepoint; the block stays open.
    RollbackTo,
}

impl PgClass {
    /// What is known of a text without its tree: nothing, beyond whether it is refused.
    fn unknown(refusal: Option<&'static str>) -> Self {
        Self {
            classification: Classification {
                writes: Writes::Unknown,
                unguarded: vec![],
                transaction_control: false,
                categories: Vec::new(),
                implicit_commit: false,
                session_only: false,
            },
            refusal,
            sets_session: false,
            block_end: None,
        }
    }
}

/// Classifies one Postgres script with the server's own parser. Text it rejects is
/// `Writes::Unknown` and never a refusal. COPY to or from the client and changes to
/// `client_encoding` are refused because the driver cannot honour them, and so is text whose
/// tree could not be read, since it may hold either.
pub(crate) fn pg_classification(sql: &str) -> PgClass {
    pg_class_or_unread(sql).unwrap_or_else(|_| PgClass::unknown(Some(UNCHECKED)))
}

/// `pg_classification` without its refusal of unread text: Err is only ever `Unread`.
pub(crate) fn pg_class_or_unread(sql: &str) -> Result<PgClass, NoTree> {
    match with_pg_tree(sql, pg_tree_classification) {
        Err(NoTree::Unparsable) => Ok(PgClass::unknown(None)),
        read => read,
    }
}

/// `pg_classification` of a parsed script.
fn pg_tree_classification(parsed: &pg_query::ParseResult) -> PgClass {
    // Top-level shape decides plain reads; the node walk finds writes hidden in CTEs.
    let mut writes = parsed.protobuf.stmts.iter().any(|s| {
        !matches!(
            s.stmt.as_ref().and_then(|n| n.node.as_ref()),
            Some(
                NodeEnum::SelectStmt(_) | NodeEnum::ExplainStmt(_) | NodeEnum::VariableShowStmt(_)
            )
        )
    });
    // Only top-level statements count: the walk below also visits the SET clause of
    // CREATE FUNCTION and ALTER ROLE, which change no setting of this session.
    let sets_session = parsed.protobuf.stmts.iter().any(|s| {
        matches!(
            s.stmt.as_ref().and_then(|n| n.node.as_ref()),
            Some(NodeEnum::VariableSetStmt(v))
                if v.name != "TRANSACTION" && v.name != "SESSION CHARACTERISTICS"
        )
    });
    let session_only = !parsed.protobuf.stmts.is_empty()
        && parsed
            .protobuf
            .stmts
            .iter()
            .all(|s| pg_session_only(s.stmt.as_ref().and_then(|n| n.node.as_ref())));
    let (mut unguarded, mut refusal, mut transaction_control) = (vec![], None, false);
    let mut merges = false;
    // pg_query's walk stops at PREPARE, so its body is queued by hand: a later EXECUTE
    // runs it without another prompt.
    let mut queue: VecDeque<NodeRef> = parsed.protobuf.nodes().into_iter().map(|n| n.0).collect();
    while let Some(node) = queue.pop_front() {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "NodeRef has too many variants to list; the rest share one arm"
        )]
        match node {
            NodeRef::PrepareStmt(p) => {
                if let Some(body) = p.query.as_ref().and_then(|q| q.node.as_ref()) {
                    queue.extend(body.nodes().into_iter().map(|n| n.0));
                }
            }
            NodeRef::InsertStmt(_) => writes = true,
            NodeRef::MergeStmt(m) => {
                writes = true;
                merges |= merge::pg_merge_unguarded(m);
            }
            NodeRef::UpdateStmt(s) => {
                writes = true;
                if s.where_clause.is_none() {
                    unguarded.push(Unguarded::UpdateWithoutWhere);
                }
            }
            NodeRef::DeleteStmt(s) => {
                writes = true;
                if s.where_clause.is_none() {
                    unguarded.push(Unguarded::DeleteWithoutWhere);
                }
            }
            NodeRef::TruncateStmt(_) => {
                writes = true;
                unguarded.push(Unguarded::Truncate);
            }
            NodeRef::DropStmt(_)
            | NodeRef::DropdbStmt(_)
            | NodeRef::DropRoleStmt(_)
            | NodeRef::DropOwnedStmt(_)
            | NodeRef::DropTableSpaceStmt(_)
            | NodeRef::DropSubscriptionStmt(_)
            | NodeRef::DropUserMappingStmt(_) => {
                writes = true;
                unguarded.push(Unguarded::Drop);
            }
            NodeRef::SelectStmt(s) if s.into_clause.is_some() || !s.locking_clause.is_empty() => {
                writes = true;
            }
            NodeRef::CopyStmt(c) if c.filename.is_empty() && !c.is_program => {
                refusal = Some("COPY to or from the client is not supported");
            }
            NodeRef::VariableSetStmt(v)
                if v.name == "client_encoding" && v.kind == VariableSetKind::VarSetValue as i32 =>
            {
                refusal = Some("changing client_encoding is not supported");
            }
            // SET TRANSACTION and SET SESSION CHARACTERISTICS change the wrapper's own
            // transaction, so they count as transaction control.
            NodeRef::TransactionStmt(_) => transaction_control = true,
            NodeRef::VariableSetStmt(v)
                if v.name == "TRANSACTION" || v.name == "SESSION CHARACTERISTICS" =>
            {
                transaction_control = true;
            }
            _ => {}
        }
    }
    // Last, so that a question which names the first kind keeps the one it had.
    if merges {
        unguarded.push(Unguarded::MergeWithoutCondition);
    }
    PgClass {
        classification: Classification {
            writes: if writes { Writes::Yes } else { Writes::No },
            unguarded,
            transaction_control,
            categories: Vec::new(),
            implicit_commit: false,
            session_only,
        },
        refusal,
        sets_session,
        block_end: pg_block_end(parsed),
    }
}

/// Whether the own transaction of `sql`, reported as cancelled by `engine`, is sure to have saved
/// nothing; what `setval` or `dblink_exec` did is outside it. `sql` must be one statement's text.
/// Each engine lists the kinds known to be atomic, so a forgotten one reads as unsure.
pub(crate) fn cancel_saves_nothing(engine: Engine, sql: &str) -> bool {
    match engine {
        Engine::Postgres => with_pg_tree(sql, pg_is_atomic).unwrap_or(false),
        Engine::Sqlite => keyword_in(engine, sql, SQLITE_ATOMIC),
        #[cfg(feature = "duckdb")]
        Engine::Duckdb => crate::duckdb::stop_undoes(sql),
        #[cfg(not(feature = "duckdb"))]
        Engine::Duckdb => false,
        // These can apply a write before the stop reaches them.
        Engine::Mysql
        | Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => false,
    }
}

/// VACUUM stays out: a stopped VACUUM INTO can leave a partial file behind.
const SQLITE_ATOMIC: &[&str] = &[
    "SELECT", "VALUES", "WITH", "INSERT", "REPLACE", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER",
    "REINDEX", "ANALYZE",
];

/// Whether a script is one statement of a kind that runs in a single transaction, or a COMMIT of
/// one, which a cancel rolls back. CALL, DO and the CONCURRENTLY forms commit as they go, so a
/// cancel leaves their earlier steps in place.
fn pg_is_atomic(parsed: &pg_query::ParseResult) -> bool {
    let [only] = parsed.protobuf.stmts.as_slice() else {
        return false;
    };
    match only.stmt.as_ref().and_then(|n| n.node.as_ref()) {
        Some(NodeEnum::TransactionStmt(t)) => pg_commits(t),
        Some(
            NodeEnum::SelectStmt(_)
            | NodeEnum::InsertStmt(_)
            | NodeEnum::UpdateStmt(_)
            | NodeEnum::DeleteStmt(_)
            | NodeEnum::MergeStmt(_)
            | NodeEnum::CreateTableAsStmt(_)
            | NodeEnum::CreateStmt(_)
            | NodeEnum::TruncateStmt(_),
        ) => true,
        Some(NodeEnum::IndexStmt(s)) => !s.concurrent,
        Some(NodeEnum::DropStmt(s)) => !s.concurrent,
        Some(NodeEnum::AlterTableStmt(s)) => !s.cmds.iter().any(pg_detaches_partition),
        _ => false,
    }
}

/// Whether this is a COMMIT or END, with or without AND CHAIN, of the session's own transaction.
fn pg_commits(t: &pg_query::protobuf::TransactionStmt) -> bool {
    use pg_query::protobuf::TransactionStmtKind as Kind;
    matches!(Kind::try_from(t.kind), Ok(Kind::TransStmtCommit))
}

/// Whether `sql` on Postgres is one COMMIT or END; see `pg_commits`.
pub(crate) fn is_pg_commit(sql: &str) -> bool {
    let commit = |parsed: &pg_query::ParseResult| {
        let [only] = parsed.protobuf.stmts.as_slice() else {
            return false;
        };
        let node = only.stmt.as_ref().and_then(|n| n.node.as_ref());
        matches!(node, Some(NodeEnum::TransactionStmt(t)) if pg_commits(t))
    };
    with_pg_tree(sql, commit).unwrap_or(false)
}

/// Whether an ALTER TABLE command is a DETACH PARTITION, which may be CONCURRENTLY or FINALIZE.
fn pg_detaches_partition(cmd: &pg_query::protobuf::Node) -> bool {
    matches!(
        &cmd.node,
        Some(NodeEnum::AlterTableCmd(c)) if matches!(
            AlterTableType::try_from(c.subtype),
            Ok(AlterTableType::AtDetachPartition | AlterTableType::AtDetachPartitionFinalize)
        )
    )
}

/// Whether an error that `engine` answered the write `sql` with surely undid it, outside a
/// transaction. Postgres does, but for a kind that commits as it goes; a text whose tree cannot be
/// read counts as one. A new engine says false until it is measured. `sql` must be one statement's
/// text.
pub(crate) fn error_undoes_write(engine: Engine, sql: &str) -> bool {
    match engine {
        Engine::Postgres => with_pg_tree(sql, |tree| !pg_commits_as_it_goes(tree)).unwrap_or(false),
        Engine::Sqlite | Engine::Duckdb => true,
        Engine::Mysql
        | Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => false,
    }
}

/// Whether a script holds a kind that commits on its own before it ends. Unlike `pg_is_atomic`
/// it lists the kinds that do, so a refused GRANT or CREATE FUNCTION reads as undone.
fn pg_commits_as_it_goes(parsed: &pg_query::ParseResult) -> bool {
    let mut kinds = parsed.protobuf.stmts.iter();
    kinds.any(|s| match s.stmt.as_ref().and_then(|n| n.node.as_ref()) {
        Some(
            NodeEnum::CallStmt(_)
            | NodeEnum::DoStmt(_)
            | NodeEnum::VacuumStmt(_)
            | NodeEnum::ClusterStmt(_)
            | NodeEnum::ReindexStmt(_)
            | NodeEnum::DropdbStmt(_),
        ) => true,
        Some(NodeEnum::IndexStmt(s)) => s.concurrent,
        Some(NodeEnum::DropStmt(s)) => s.concurrent,
        Some(NodeEnum::AlterTableStmt(s)) => s.cmds.iter().any(pg_detaches_concurrently),
        // The move to another tablespace commits before it removes the old files.
        Some(NodeEnum::AlterDatabaseStmt(s)) => s
            .options
            .iter()
            .any(|o| matches!(&o.node, Some(NodeEnum::DefElem(d)) if d.defname == "tablespace")),
        _ => false,
    })
}

/// Whether an ALTER TABLE command is a DETACH PARTITION CONCURRENTLY.
fn pg_detaches_concurrently(cmd: &pg_query::protobuf::Node) -> bool {
    let Some(NodeEnum::AlterTableCmd(c)) = &cmd.node else {
        return false;
    };
    let def = c.def.as_ref().and_then(|d| d.node.as_ref());
    matches!(def, Some(NodeEnum::PartitionCmd(p)) if p.concurrent)
}

/// How a script of one statement ends the open block or undoes part of it, if it does.
fn pg_block_end(parsed: &pg_query::ParseResult) -> Option<BlockEnd> {
    use pg_query::protobuf::TransactionStmtKind as Kind;
    let [only] = parsed.protobuf.stmts.as_slice() else {
        return None;
    };
    let Some(NodeEnum::TransactionStmt(t)) = only.stmt.as_ref()?.node.as_ref() else {
        return None;
    };
    match Kind::try_from(t.kind) {
        Ok(Kind::TransStmtCommit | Kind::TransStmtPrepare) => Some(BlockEnd::Commit),
        Ok(Kind::TransStmtRollback) => Some(BlockEnd::Rollback),
        Ok(Kind::TransStmtRollbackTo) => Some(BlockEnd::RollbackTo),
        _ => None,
    }
}

/// Whether one top-level statement only steers the transaction or sets a session setting.
/// The two-phase commands stay out: they settle a prepared transaction that may hold writes.
fn pg_session_only(node: Option<&NodeEnum>) -> bool {
    use pg_query::protobuf::TransactionStmtKind as Kind;
    match node {
        Some(NodeEnum::VariableSetStmt(_)) => true,
        Some(NodeEnum::TransactionStmt(t)) => !matches!(
            Kind::try_from(t.kind),
            Ok(Kind::TransStmtPrepare
                | Kind::TransStmtCommitPrepared
                | Kind::TransStmtRollbackPrepared)
                | Err(_)
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dml_shaped_text_counts_rows() {
        for sql in [
            "insert into t values (1)",
            "/* x */ With d AS (DELETE FROM t) SELECT 1",
        ] {
            assert!(counts_rows(Engine::Postgres, sql), "{sql}");
        }
        for sql in [
            "CREATE TABLE t(a)",
            "-- c\nSET x = 1",
            "BEGIN",
            "PRAGMA foo",
            "",
        ] {
            assert!(!counts_rows(Engine::Postgres, sql), "{sql}");
        }
    }

    #[test]
    fn a_parse_failure_or_empty_text_reports_nothing() {
        assert!(unguarded("SELEC x").is_empty());
        assert!(unguarded("").is_empty());
    }

    #[test]
    fn the_parser_reads_sqlite_s_odd_whitespace_as_spaces_and_the_rest_as_written() {
        for (sql, want) in [
            ("DELETE FROM t", "DELETE FROM t"),
            ("DELETE\x0bFROM t", "DELETE FROM t"),
            ("\u{feff}\u{feff}x \u{feff}y", "  x  y"),
            ("a = ?1\u{feff}", "a = ?1 "),
            ("a = ?\u{feff}", "a = ? "),
            ("t /* c */ x /* open \x0b", "t /* c */ x "),
            ("t /*/", "t "),
            // After an identifier byte the mark is part of the name.
            ("t\u{feff} \u{e9}\u{feff}", "t\u{feff} \u{e9}\u{feff}"),
            (
                "'\x0b''/*' \"\u{feff}\" `/*` [\x0b]",
                "'\x0b''/*' \"\u{feff}\" `/*` [\x0b]",
            ),
            (
                "/* \x0b */-- /* \u{feff}\n\x0b",
                "/* \x0b */-- /* \u{feff}\n ",
            ),
            ("'open \x0b", "'open \x0b"),
            ("-- open /*", "-- open /*"),
            ("a / b - c * d /", "a / b - c * d /"),
        ] {
            assert_eq!(parser_text(sql), want, "{sql:?}");
        }
    }

    #[test]
    fn comments_and_explain_query_plan_are_seen_through() {
        assert_eq!(
            unguarded("-- note\nEXPLAIN QUERY PLAN DELETE FROM t;"),
            vec![Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(sqlite_classification("SELECT 1;", true).writes, Writes::No);
        assert_eq!(
            sqlite_classification("DELETE FROM t;", false).writes,
            Writes::Yes
        );
    }

    #[test]
    fn sqlite_statements_that_end_a_transaction_are_transaction_control() {
        // SQLite calls these read-only, so this flag is what keeps a dropped one's failure.
        for sql in ["COMMIT", "end", "/* c */ RELEASE x"] {
            assert!(
                sqlite_classification(sql, true).transaction_control,
                "{sql}"
            );
        }
        assert!(!sqlite_classification("EXPLAIN COMMIT", true).transaction_control);
    }

    #[test]
    fn sqlite_reads_that_name_a_transaction_keyword_are_not_transaction_control() {
        for sql in [
            "/* COMMIT */ SELECT 1",
            "-- END\nSELECT 1",
            "WITH \"commit\" AS (SELECT 1) SELECT * FROM \"commit\"",
            "\"commit\"",
            "SELECT 'ROLLBACK'",
        ] {
            assert!(
                !sqlite_classification(sql, true).transaction_control,
                "{sql}"
            );
        }
    }

    #[test]
    fn sqlite_transaction_control_is_the_leading_keyword_after_comments() {
        for sql in [
            "BEGIN",
            "begin immediate",
            "BEGIN EXCLUSIVE TRANSACTION",
            "COMMIT",
            "END",
            "end transaction",
            "ROLLBACK",
            "ROLLBACK TO a",
            "SAVEPOINT a",
            "RELEASE a",
            "RELEASE SAVEPOINT a",
            "  -- note\n/* x */ COMMIT",
            "/* a */\n-- b\nBEGIN;",
        ] {
            assert!(
                sqlite_classification(sql, true).transaction_control,
                "{sql}"
            );
        }
        for sql in [
            "SELECT 1",
            "SELECT 'BEGIN'",
            "beginx",
            "-- BEGIN\nSELECT 1",
            "/* COMMIT */ SELECT 1",
            "EXPLAIN BEGIN",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM u; END",
            "",
            "/* unterminated",
        ] {
            assert!(
                !sqlite_classification(sql, false).transaction_control,
                "{sql}"
            );
        }
    }

    #[test]
    fn sqlite_drops_are_unguarded_and_create_is_not() {
        for sql in [
            "DROP TABLE t",
            "drop table if exists main.t",
            "DROP INDEX i",
            "DROP VIEW IF EXISTS v",
            "DROP TRIGGER tr",
            "/* c */ DROP TABLE t",
            "EXPLAIN DROP TABLE t",
        ] {
            assert_eq!(unguarded(sql), vec![Unguarded::Drop], "{sql}");
        }
        assert!(unguarded("CREATE TABLE t(a)").is_empty());
        assert!(unguarded("DELETE FROM t WHERE a = 1").is_empty());
    }
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use Unguarded::{DeleteWithoutWhere as D, UpdateWithoutWhere as U};

    fn class(sql: &str) -> (Writes, Vec<Unguarded>) {
        let c = pg_classification(sql);
        assert!(c.refusal.is_none(), "{sql}");
        (c.classification.writes, c.classification.unguarded)
    }

    #[test]
    fn reads_are_selects_shows_and_explains_of_reads() {
        for sql in [
            "SELECT 1",
            "VALUES (1)",
            "TABLE t",
            "SHOW search_path",
            "EXPLAIN SELECT * FROM t",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "-- c\nSELECT 2;",
        ] {
            assert_eq!(class(sql), (Writes::No, vec![]), "{sql}");
        }
    }

    #[test]
    fn writes_include_ddl_locks_select_into_and_utility_statements() {
        for sql in [
            "CREATE TABLE x(a int)",
            "SELECT 1 FOR UPDATE",
            "SELECT * INTO t2 FROM t",
            "INSERT INTO t VALUES (1)",
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
            "SET work_mem = '8MB'",
            "DO $$ BEGIN END $$",
            "VACUUM",
        ] {
            assert_eq!(class(sql).0, Writes::Yes, "{sql}");
        }
    }

    #[test]
    fn update_or_delete_without_where_is_found_at_any_depth() {
        assert_eq!(class("UPDATE t SET a = 1"), (Writes::Yes, vec![U]));
        assert_eq!(class("DELETE FROM t"), (Writes::Yes, vec![D]));
        assert_eq!(
            class("UPDATE t SET a = 1 WHERE id = 2"),
            (Writes::Yes, vec![])
        );
        assert_eq!(class("DELETE FROM t WHERE true"), (Writes::Yes, vec![]));
        assert_eq!(
            class("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            (Writes::Yes, vec![D])
        );
        assert_eq!(
            class("EXPLAIN ANALYZE DELETE FROM t"),
            (Writes::Yes, vec![D])
        );
        assert_eq!(
            class("WITH u AS (UPDATE t SET a = 1 RETURNING *) DELETE FROM t"),
            (Writes::Yes, vec![D, U])
        );
    }

    #[test]
    fn a_prepared_delete_without_where_is_flagged_at_prepare() {
        assert_eq!(class("PREPARE p AS DELETE FROM t"), (Writes::Yes, vec![D]));
        assert_eq!(
            class("PREPARE p AS UPDATE t SET a = 1 WHERE id = $1"),
            (Writes::Yes, vec![])
        );
    }

    #[test]
    fn a_parse_failure_is_unknown_and_unchecked() {
        assert_eq!(class("SELEC x"), (Writes::Unknown, vec![]));
        // Newer-server syntax the bundled parser rejects: a bare GROUP BY ALL.
        assert_eq!(
            class("CREATE TABLE v AS SELECT a FROM t GROUP BY ALL"),
            (Writes::Unknown, vec![])
        );
    }

    #[test]
    fn a_virtual_generated_column_is_ddl_like_any_other() {
        for sql in [
            "CREATE TABLE v (a int GENERATED ALWAYS AS (1) VIRTUAL)",
            "CREATE TABLE v (a int GENERATED ALWAYS AS (1) STORED)",
            "ALTER TABLE t ADD COLUMN b int GENERATED ALWAYS AS (1) VIRTUAL",
        ] {
            assert_eq!(class(sql), (Writes::Yes, vec![]), "{sql}");
        }
    }

    #[test]
    fn transaction_control_is_flagged_but_not_refused() {
        for sql in [
            "BEGIN",
            "START TRANSACTION READ WRITE",
            "COMMIT",
            "END",
            "ROLLBACK",
            "SAVEPOINT a",
            "RELEASE a",
            "ROLLBACK TO a",
            "PREPARE TRANSACTION 'x'",
            "COMMIT PREPARED 'x'",
            "COMMIT AND CHAIN",
            "SET TRANSACTION READ WRITE",
            "SET LOCAL TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
        ] {
            let c = pg_classification(sql);
            assert!(c.classification.transaction_control, "{sql}");
            assert!(c.refusal.is_none(), "{sql}");
        }
        for sql in [
            "SET transaction_read_only = off",
            "SELECT set_config('transaction_read_only', 'off', true)",
            "RESET ALL",
            "SET search_path = app",
            "SELECT 1",
            "SELEC x",
        ] {
            assert!(
                !pg_classification(sql).classification.transaction_control,
                "{sql}"
            );
        }
    }

    #[test]
    fn copy_with_the_client_and_encoding_changes_are_refused() {
        for sql in [
            "COPY t FROM STDIN",
            "COPY t TO STDOUT",
            "COPY (SELECT 1) TO STDOUT",
            "SET NAMES 'LATIN1'",
            "SET client_encoding = 'LATIN1'",
            "SET LOCAL CLIENT_ENCODING TO latin1",
        ] {
            assert!(pg_classification(sql).refusal.is_some(), "{sql}");
        }
        for sql in [
            "COPY t TO '/tmp/x'",
            "COPY t FROM PROGRAM 'cat'",
            "RESET client_encoding",
            "SET client_encoding TO DEFAULT",
            "SELECT set_config('client_encoding', 'LATIN1', false)",
            "SET search_path = app",
        ] {
            assert!(pg_classification(sql).refusal.is_none(), "{sql}");
        }
    }

    #[test]
    fn only_a_lone_commit_or_rollback_ends_the_block_or_a_part_of_it() {
        use BlockEnd::{Commit, Rollback, RollbackTo};
        for (sql, want) in [
            ("BEGIN", None),
            ("START TRANSACTION", None),
            ("COMMIT", Some(Commit)),
            ("END", Some(Commit)),
            ("COMMIT AND CHAIN", Some(Commit)),
            ("PREPARE TRANSACTION 'x'", Some(Commit)),
            ("ROLLBACK", Some(Rollback)),
            ("ABORT", Some(Rollback)),
            ("/* a */ rollback work and chain;", Some(Rollback)),
            ("SAVEPOINT a", None),
            ("RELEASE a", None),
            ("ROLLBACK TO a", Some(RollbackTo)),
            ("ROLLBACK TO SAVEPOINT a", Some(RollbackTo)),
            ("ROLLBACK TO a; SELECT 1", None),
            ("COMMIT PREPARED 'x'", None),
            ("ROLLBACK PREPARED 'x'", None),
            ("ROLLBACK; SELECT 1", None),
            ("SELECT 'ROLLBACK'", None),
            ("ROLLBACK nonsense here", None),
            ("", None),
        ] {
            assert_eq!(pg_classification(sql).block_end, want, "{sql}");
        }
    }

    #[test]
    fn only_top_level_set_and_reset_change_session_settings() {
        for sql in [
            "SET DateStyle = 'SQL, DMY'",
            "SET LOCAL extra_float_digits = 0",
            "RESET IntervalStyle",
            "RESET ALL",
            "SET search_path = app",
            "SET TIME ZONE 'UTC'",
            "SET ROLE NONE",
        ] {
            assert!(pg_classification(sql).sets_session, "{sql}");
        }
        for sql in [
            "SELECT 1",
            "SHOW DateStyle",
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
            "SELECT set_config('DateStyle', 'SQL', false)",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = public AS 'SELECT 1'",
            "ALTER ROLE CURRENT_USER SET work_mem = '64MB'",
            "ALTER DATABASE postgres SET DateStyle = 'SQL'",
            "not sql at all",
        ] {
            assert!(!pg_classification(sql).sets_session, "{sql}");
        }
    }

    #[test]
    fn every_drop_and_truncate_form_is_unguarded() {
        for sql in [
            "DROP TABLE t",
            "DROP TABLE IF EXISTS a, b CASCADE",
            "DROP DATABASE d",
            "DROP ROLE r",
            "DROP USER u",
            "DROP GROUP g",
            "DROP OWNED BY r",
            "DROP TABLESPACE s",
            "DROP SUBSCRIPTION s",
            "DROP USER MAPPING FOR u SERVER s",
            "DROP SCHEMA s CASCADE",
            "DROP EXTENSION e",
            "DROP SERVER s",
            "DROP POLICY p ON t",
            "DROP TRIGGER tr ON t",
            "DROP RULE r ON t",
            "DROP CAST (int AS text)",
            "DROP PUBLICATION p",
            "DROP EVENT TRIGGER e",
            "DROP TRANSFORM FOR int LANGUAGE sql",
            "DROP INDEX CONCURRENTLY i",
            "DROP MATERIALIZED VIEW m",
            "DROP FUNCTION f()",
            "DROP PROCEDURE p()",
            "DROP ROUTINE r()",
            "DROP AGGREGATE a(int)",
            "DROP OPERATOR + (int, int)",
            "DROP OPERATOR CLASS c USING btree",
            "DROP OPERATOR FAMILY f USING btree",
            "DROP DOMAIN d",
            "DROP TYPE ty",
            "DROP SEQUENCE s",
            "DROP VIEW v",
            "DROP FOREIGN TABLE f",
            "DROP FOREIGN DATA WRAPPER w",
            "DROP ACCESS METHOD a",
            "DROP STATISTICS s",
            "DROP TEXT SEARCH CONFIGURATION c",
            "DROP LANGUAGE l",
            "DROP COLLATION c",
            "DROP CONVERSION c",
            "-- note\ndrop table t",
        ] {
            assert_eq!(class(sql), (Writes::Yes, vec![Unguarded::Drop]), "{sql}");
        }
        for sql in [
            "TRUNCATE t",
            "truncate table only a, b restart identity cascade",
        ] {
            assert_eq!(
                class(sql),
                (Writes::Yes, vec![Unguarded::Truncate]),
                "{sql}"
            );
        }
        assert_eq!(class("ALTER TABLE t DROP COLUMN c"), (Writes::Yes, vec![]));
        assert_eq!(
            class("CREATE RULE r AS ON DELETE TO t DO INSTEAD NOTHING"),
            (Writes::Yes, vec![])
        );
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::{cancel_saves_nothing, error_undoes_write};
    use crate::{Engine, parse_stack::fail_next_reads};

    fn check(engine: Engine, atomic: bool, statements: &[&str]) {
        for sql in statements {
            assert_eq!(
                cancel_saves_nothing(engine, sql),
                atomic,
                "{engine:?}: {sql}"
            );
        }
    }

    #[test]
    fn a_cancelled_postgres_statement_that_runs_in_one_transaction_saved_nothing() {
        check(
            Engine::Postgres,
            true,
            &[
                "SELECT f()",
                "SELECT * INTO u FROM t",
                "INSERT INTO t VALUES (1) RETURNING a;",
                "UPDATE t SET a = 1",
                "/* c */ DELETE FROM t",
                "WITH d AS (DELETE FROM t RETURNING a) INSERT INTO u SELECT a FROM d",
                "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
                "MERGE INTO t USING u ON t.a = u.a WHEN MATCHED THEN DELETE",
                "CREATE TABLE u AS SELECT * FROM t",
                "CREATE TABLE t(a int)",
                "TRUNCATE t",
                "CREATE INDEX i ON t(a)",
                "DROP TABLE t",
                "DROP INDEX i",
                "ALTER TABLE t ADD COLUMN b int, DROP COLUMN a",
                "ALTER TABLE t ATTACH PARTITION p DEFAULT",
                "COMMIT",
                "/* c */ end transaction;",
                "COMMIT WORK AND CHAIN",
            ],
        );
    }

    #[test]
    fn a_cancelled_postgres_statement_that_may_commit_as_it_goes_is_unsure() {
        check(
            Engine::Postgres,
            false,
            &[
                "CALL p()",
                "DO $$ BEGIN COMMIT; END $$",
                "VACUUM t",
                "REINDEX TABLE CONCURRENTLY t",
                "CLUSTER t",
                "COPY t FROM '/tmp/x'",
                "COMMIT PREPARED 'x'",
                "PREPARE TRANSACTION 'x'",
                "INSERT INTO t VALUES (1); COMMIT",
                "CREATE INDEX CONCURRENTLY i ON t(a)",
                "DROP INDEX CONCURRENTLY i",
                "ALTER TABLE t DETACH PARTITION p",
                "ALTER TABLE t DETACH PARTITION p CONCURRENTLY",
                "ALTER TABLE t DETACH PARTITION p FINALIZE",
                "GRANT SELECT ON t TO u",
                "EXPLAIN ANALYZE CALL p()",
                "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
                "INSERT INTO t VALUES (1); CALL p()",
                "not a statement",
                "",
            ],
        );
    }

    #[test]
    fn a_postgres_error_undoes_every_write_but_a_kind_that_commits_as_it_goes() {
        for sql in [
            "CALL p()",
            "/* c */ call p(1);",
            "DO $$ BEGIN COMMIT; END $$",
            "VACUUM t",
            "ANALYZE a, b",
            "CLUSTER",
            "REINDEX TABLE CONCURRENTLY t",
            "REINDEX SCHEMA s",
            "DROP DATABASE d",
            "ALTER DATABASE d SET TABLESPACE s",
            "CREATE INDEX CONCURRENTLY i ON t(a)",
            "DROP INDEX CONCURRENTLY i",
            "ALTER TABLE t DETACH PARTITION p CONCURRENTLY",
        ] {
            assert!(!error_undoes_write(Engine::Postgres, sql), "{sql}");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
            "GRANT SELECT ON t TO u",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$",
            "CREATE INDEX i ON t(a)",
            "DROP INDEX i",
            "ALTER DATABASE d CONNECTION LIMIT 5",
            "ALTER TABLE t DETACH PARTITION p",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY v",
            "COPY t FROM '/tmp/x'",
            "COMMIT",
        ] {
            assert!(error_undoes_write(Engine::Postgres, sql), "{sql}");
        }
    }

    #[test]
    fn an_error_undoes_a_write_only_on_engines_known_to_roll_it_back() {
        for sql in ["INSERT INTO t VALUES (1)", "CALL p()", "not a statement"] {
            for engine in [Engine::Sqlite, Engine::Duckdb] {
                assert!(error_undoes_write(engine, sql), "{engine:?}: {sql}");
            }
            for engine in [
                Engine::Mysql,
                Engine::Mssql,
                Engine::Mongodb,
                Engine::Surrealdb,
                Engine::Redis,
                Engine::Dynamodb,
                Engine::S3,
                Engine::Libsql,
            ] {
                assert!(!error_undoes_write(engine, sql), "{engine:?}: {sql}");
            }
        }
        fail_next_reads(1);
        assert!(!error_undoes_write(
            Engine::Postgres,
            "INSERT INTO t VALUES (1)"
        ));
    }

    #[test]
    fn a_cancelled_postgres_statement_whose_tree_was_not_read_is_unsure() {
        fail_next_reads(1);
        check(Engine::Postgres, false, &["INSERT INTO t VALUES (1)"]);
        check(Engine::Postgres, true, &["INSERT INTO t VALUES (1)"]);
    }

    #[test]
    fn a_cancelled_sqlite_statement_is_sure_only_for_the_kinds_known_to_roll_back() {
        check(
            Engine::Sqlite,
            true,
            &[
                "SELECT 1",
                "VALUES (1)",
                "WITH d AS (SELECT 1) INSERT INTO t SELECT * FROM d",
                "-- c\ninsert into t values (1)",
                "REPLACE INTO t VALUES (1)",
                "UPDATE t SET a = 1",
                "DELETE FROM t",
                "CREATE TABLE t(a)",
                "DROP TABLE t",
                "ALTER TABLE t ADD COLUMN b",
                "REINDEX t",
                "ANALYZE",
            ],
        );
        check(
            Engine::Sqlite,
            false,
            &[
                "VACUUM",
                "VACUUM INTO 'copy.db'",
                "COMMIT",
                "PRAGMA journal_mode = WAL",
                "ATTACH 'x.db' AS x",
                "nonsense",
                "",
            ],
        );
    }

    /// DuckDB applies a write as it starts, except one that a query reads from its WITH.
    #[cfg(feature = "duckdb")]
    #[test]
    fn a_cancelled_duckdb_query_over_writes_that_all_return_rows_saved_nothing() {
        check(
            Engine::Duckdb,
            true,
            &[
                "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
                "WITH d AS (DELETE FROM t RETURNING 1a) SELECT * FROM d",
            ],
        );
        check(
            Engine::Duckdb,
            false,
            &[
                "WITH d AS (DELETE FROM t) SELECT 1",
                "WITH d AS (DELETE FROM t RETURNING a) PIVOT d ON a USING count(*)",
                "EXPLAIN ANALYZE WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
                "DELETE FROM t RETURNING a",
            ],
        );
    }

    #[test]
    fn a_cancel_on_any_other_engine_is_always_unsure() {
        for engine in [
            Engine::Duckdb,
            Engine::Mysql,
            Engine::Mssql,
            Engine::Mongodb,
            Engine::Surrealdb,
            Engine::Redis,
            Engine::Dynamodb,
            Engine::S3,
            Engine::Libsql,
        ] {
            check(engine, false, &["SELECT 1", "INSERT INTO t VALUES (1)", ""]);
        }
    }
}

#[cfg(test)]
mod mysql_keyword_tests {
    use super::{
        mysql_changes_settings, mysql_counts_rows, mysql_leading_keyword,
        mysql_sets_next_transaction, mysql_table_locks,
    };

    #[test]
    fn only_a_scope_less_set_transaction_waits_for_the_next_transaction() {
        for sql in [
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "# c\nset transaction read write",
            "/*!80000 SET TRANSACTION READ ONLY */",
        ] {
            assert!(mysql_sets_next_transaction(sql), "{sql}");
        }
        for sql in [
            "SET SESSION TRANSACTION READ ONLY",
            "SET GLOBAL TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "SET @@SESSION.transaction_read_only = 1",
            "SELECT 'SET TRANSACTION READ ONLY'",
            "START TRANSACTION READ ONLY",
        ] {
            assert!(!mysql_sets_next_transaction(sql), "{sql}");
        }
    }

    #[test]
    fn lock_and_unlock_tables_are_told_apart_from_other_locks() {
        for sql in [
            "LOCK TABLES t WRITE",
            "# c\nlock table t READ",
            "/*!40000 LOCK TABLES `t` WRITE */",
            "FLUSH TABLES t WITH READ LOCK",
            "flush tables t for export",
        ] {
            assert_eq!(mysql_table_locks(sql), Some(true), "{sql}");
        }
        for sql in [
            "UNLOCK TABLES",
            "/* c */ unlock table",
            "/*!40000 UNLOCK TABLES */",
        ] {
            assert_eq!(mysql_table_locks(sql), Some(false), "{sql}");
        }
        for sql in [
            "SELECT 'LOCK TABLES'",
            "LOCK INSTANCE FOR BACKUP",
            "FLUSH TABLES",
            "SELECT 1 FOR UPDATE",
            "-- LOCK TABLES t\nSELECT 1",
        ] {
            assert_eq!(mysql_table_locks(sql), None, "{sql}");
        }
    }

    #[test]
    fn the_mysql_leading_keyword_skips_mysql_comments_only() {
        assert_eq!(
            mysql_leading_keyword("  # c\n-- d\n/* e */ Delete FROM t"),
            "Delete"
        );
        assert_eq!(mysql_leading_keyword("--\tc\nSET @x = 1"), "SET");
        assert_eq!(mysql_leading_keyword("--1\nSELECT 1"), "");
        assert_eq!(mysql_leading_keyword("/*!40101 SET NAMES utf8mb4 */"), "");
        assert_eq!(mysql_leading_keyword("-- only a comment"), "");
        assert!(mysql_counts_rows("# c\nDELETE FROM t WHERE a = 1"));
        assert!(!mysql_counts_rows("# c\nCREATE TABLE t (a INT)"));
    }

    #[test]
    fn a_set_or_use_counts_bare_or_inside_a_versioned_comment() {
        for sql in [
            "SET @x = 1",
            "# c\nset names utf8mb4",
            "/*!40101 SET NAMES utf8mb4 */",
            "/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */",
            "/*M!100100 SET @x = 1 */",
            "  /*! SET autocommit = 0 */",
            "USE shop",
            "# c\nuse `shop`",
            "/*!40101 USE shop */",
        ] {
            assert!(mysql_changes_settings(sql), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "/*!40101 SELECT 1 */",
            "/* SET x = 1 */ SELECT 1",
            "SELECT '/*!40101 SET NAMES utf8mb4 */'",
            "-- SET\nSELECT 1",
            "SELECT 'USE shop'",
            "/* USE shop */ SELECT 1",
        ] {
            assert!(!mysql_changes_settings(sql), "{sql}");
        }
    }
}

#[cfg(test)]
mod mysql_tests {
    use super::mysql_classification;
    use crate::session::{Unguarded, Writes};

    fn writes(sql: &str) -> Writes {
        mysql_classification(sql).writes
    }
    fn unguarded(sql: &str) -> Vec<Unguarded> {
        mysql_classification(sql).unguarded
    }
    fn tx(sql: &str) -> bool {
        mysql_classification(sql).transaction_control
    }

    #[test]
    fn reads_are_no_and_everything_else_that_parses_is_yes() {
        for sql in [
            "SELECT 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "SELECT 1 UNION SELECT 2",
            "SELECT * FROM t1 FOR UPDATE",
            "SHOW TABLES",
            "SHOW CREATE TABLE t1",
            "DESCRIBE t1",
            "EXPLAIN SELECT 1",
            "USE shop",
        ] {
            assert_eq!(writes(sql), Writes::No, "{sql}");
        }
        for sql in [
            "INSERT INTO t1 VALUES (1)",
            "REPLACE INTO t1 VALUES (1)",
            "UPDATE t1 SET a = 1 WHERE id = 2",
            "DELETE FROM t1 WHERE id = 2",
            "WITH d AS (SELECT 1) DELETE FROM t1 WHERE a IN (SELECT * FROM d)",
            "CREATE TABLE t2 (a INT)",
            "CALL p(1)",
            "SET GLOBAL max_connections = 10",
            "SET @x = 1",
            "LOCK TABLES t1 WRITE",
        ] {
            assert_eq!(writes(sql), Writes::Yes, "{sql}");
        }
    }

    #[test]
    fn parse_failures_are_unknown_and_never_refused_for_that_alone() {
        for sql in [
            "LOAD DATA INFILE '/x' INTO TABLE t1",
            "HANDLER t1 OPEN",
            "SELECT * FROM t1 INTO OUTFILE '/tmp/x'",
            "TABLE t1",
            "DO SLEEP(1)",
        ] {
            let c = mysql_classification(sql);
            assert_eq!(
                (c.writes, c.unguarded.len(), c.transaction_control),
                (Writes::Unknown, 0, false),
                "{sql}"
            );
        }
    }

    #[test]
    fn updates_and_deletes_without_where_are_unguarded_in_every_form() {
        assert_eq!(
            unguarded("UPDATE t1 SET a = 1"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert_eq!(
            unguarded("UPDATE t1 JOIN t2 ON t1.id = t2.id SET t1.a = 1"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert_eq!(unguarded("DELETE FROM t1"), [Unguarded::DeleteWithoutWhere]);
        assert_eq!(
            unguarded("delete from t1 order by id limit 10"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("DELETE t1, t2 FROM t1 JOIN t2 ON t1.id = t2.id"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("WITH x AS (SELECT 1) DELETE FROM t1"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("WITH d AS (SELECT 1) UPDATE t1 SET a = 1"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert!(unguarded("UPDATE t1 SET a = 1 WHERE id = 2").is_empty());
        assert!(
            unguarded("DELETE t1 FROM t1 JOIN t2 ON t1.id = t2.id WHERE t2.gone = 1").is_empty()
        );
        assert!(
            unguarded("WITH x AS (SELECT 1) DELETE FROM t1 WHERE a IN (SELECT * FROM x)")
                .is_empty()
        );
        assert!(unguarded("INSERT INTO t1 VALUES (1) ON DUPLICATE KEY UPDATE a = 2").is_empty());
    }

    #[test]
    fn drop_and_truncate_are_unguarded_also_when_the_parser_fails() {
        for sql in [
            "DROP TABLE t1",
            "DROP DATABASE shop",
            "DROP VIEW v",
            "DROP PROCEDURE p",
            "DROP FUNCTION f",
            "DROP RULE r ON t1",
        ] {
            assert_eq!(unguarded(sql), [Unguarded::Drop], "{sql}");
        }
        assert_eq!(unguarded("TRUNCATE TABLE t1"), [Unguarded::Truncate]);
        assert_eq!(unguarded("TRUNCATE t1"), [Unguarded::Truncate]);
        // Trailing junk makes the parser fail; the leading keyword still flags the statement.
        assert_eq!(writes("DROP TABLE t1 junk junk"), Writes::Unknown);
        assert_eq!(
            unguarded("# why\nDROP TABLE t1 junk junk"),
            [Unguarded::Drop]
        );
        assert_eq!(
            unguarded("-- why\ntruncate table t1 junk junk"),
            [Unguarded::Truncate]
        );
    }

    #[test]
    fn transaction_control_is_found_with_and_without_the_parser() {
        for sql in [
            "START TRANSACTION",
            "START TRANSACTION READ ONLY",
            "BEGIN",
            "BEGIN WORK",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT s",
            "RELEASE SAVEPOINT s",
            "ROLLBACK TO SAVEPOINT s",
            "SET TRANSACTION READ WRITE",
            "SET SESSION TRANSACTION READ WRITE",
            "LOCK TABLES t1 READ",
            "UNLOCK TABLES",
            "XA START 'x'",
            "# c\nXA COMMIT 'x'",
            "-- c\n  xa rollback 'x'",
        ] {
            assert!(tx(sql), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "SET @x = 1",
            "SET SESSION sql_mode = ''",
            "--1\nSELECT 1",
            "BEGINNING",
            "UPDATE t1 SET started = 1 WHERE id = 1",
        ] {
            assert!(!tx(sql), "{sql}");
        }
    }

    #[test]
    fn explain_analyze_classifies_the_statement_it_runs() {
        let c = mysql_classification("EXPLAIN ANALYZE DELETE FROM t1");
        assert_eq!(
            (c.writes, c.unguarded),
            (Writes::Yes, vec![Unguarded::DeleteWithoutWhere])
        );
        assert_eq!(
            writes("EXPLAIN ANALYZE UPDATE t1 SET a = 1 WHERE id = 2"),
            Writes::Yes
        );
        assert_eq!(writes("EXPLAIN ANALYZE SELECT * FROM t1"), Writes::No);
        assert!(unguarded("EXPLAIN ANALYZE SELECT * FROM t1").is_empty());
    }

    #[test]
    fn plain_explain_stays_a_read() {
        let c = mysql_classification("EXPLAIN DELETE FROM t1");
        assert_eq!((c.writes, c.unguarded.len()), (Writes::No, 0));
        assert_eq!(writes("EXPLAIN SELECT * FROM t1"), Writes::No);
    }

    #[test]
    fn unparsed_updates_and_deletes_without_where_are_still_unguarded() {
        for sql in [
            "UPDATE t1, t2 SET t1.a = 1",
            "UPDATE LOW_PRIORITY IGNORE t SET a = 1",
        ] {
            let c = mysql_classification(sql);
            assert_eq!(
                (c.writes, c.unguarded),
                (Writes::Yes, vec![Unguarded::UpdateWithoutWhere]),
                "{sql}"
            );
        }
        for sql in [
            "DELETE t.* FROM t",
            "ANALYZE DELETE FROM t",
            "DELETE LOW_PRIORITY QUICK IGNORE FROM t",
        ] {
            let c = mysql_classification(sql);
            assert_eq!(
                (c.writes, c.unguarded),
                (Writes::Yes, vec![Unguarded::DeleteWithoutWhere]),
                "{sql}"
            );
        }
        for sql in [
            "UPDATE t1, t2 SET t1.a = 1 WHERE t1.id = t2.id",
            "UPDATE LOW_PRIORITY IGNORE t SET a = 1 WHERE id = 2",
            "DELETE t.* FROM t WHERE id = 2",
            "ANALYZE DELETE FROM t WHERE id = 2",
            "DELETE LOW_PRIORITY QUICK IGNORE FROM t WHERE id = 2",
        ] {
            assert!(unguarded(sql).is_empty(), "{sql}");
        }
        // A WHERE inside a quote, an identifier or a comment is not one.
        assert_eq!(
            unguarded("UPDATE t1, t2 SET t1.a = 'WHERE', t1.`where` = 1 -- WHERE"),
            [Unguarded::UpdateWithoutWhere]
        );
    }

    #[test]
    fn only_a_top_level_where_guards_an_unparsed_update() {
        assert_eq!(
            unguarded("UPDATE t1, t2 SET t1.a = (SELECT 1 FROM u WHERE u.x = 1)"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert!(unguarded("UPDATE t1, t2 SET t1.a = (SELECT 1) WHERE t1.id = t2.id").is_empty());
    }

    #[test]
    fn versioned_comments_count_both_as_code_and_as_skipped() {
        assert_eq!(
            unguarded("DELETE FROM t /*!99999 WHERE id = 1 */"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("DELETE FROM t /*M!999999 WHERE id = 1 */"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("/*!40000 DELETE FROM t */"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("SELECT 1 /*M!100000 ; DELETE FROM t */"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert_eq!(
            unguarded("/*!80000 TRUNCATE t junk */"),
            [Unguarded::Truncate]
        );
        assert!(tx("/*!40000 START TRANSACTION */"));
        assert!(unguarded("DELETE FROM t WHERE id = 1 /*!99999 AND a = 2 */").is_empty());
        assert!(unguarded("SELECT '/*!40000 DELETE FROM t */'").is_empty());
        assert_eq!(writes("SELECT 1 /*!40000 , 2 */"), Writes::No);
    }

    #[test]
    fn every_statement_of_a_mis_split_text_counts() {
        let c = mysql_classification("SELECT 1; DELETE FROM t1; COMMIT");
        assert_eq!(
            (c.writes, c.unguarded, c.transaction_control),
            (Writes::Yes, vec![Unguarded::DeleteWithoutWhere], true)
        );
    }

    #[test]
    fn a_string_that_no_backslash_escapes_would_end_cannot_hide_a_statement() {
        let c = mysql_classification(r"SELECT 'a\'; DELETE FROM t; -- '");
        assert_eq!(
            (c.writes, c.unguarded, c.transaction_control),
            (Writes::Yes, vec![Unguarded::DeleteWithoutWhere], false)
        );
        assert!(mysql_classification(r#"SELECT "a\"; COMMIT; -- ""#).transaction_control);
        let c = mysql_classification(r"SELECT 'it\'s'");
        assert_eq!(
            (c.writes, c.unguarded, c.transaction_control),
            (Writes::No, vec![], false)
        );
    }

    fn commits(sql: &str) -> bool {
        mysql_classification(sql).implicit_commit
    }

    // Session-only spares the write question; the implicit commit is asked separately, so a
    // typed BEGIN carries both while DDL and LOCK TABLES stay out of session-only.
    #[test]
    fn session_only_and_implicit_commit_agree() {
        let both = |sql: &str| {
            let c = mysql_classification(sql);
            (c.session_only, c.implicit_commit)
        };
        for sql in ["BEGIN", "START TRANSACTION", "SET autocommit = 1"] {
            assert_eq!(both(sql), (true, true), "{sql}");
        }
        for sql in ["COMMIT", "ROLLBACK", "SAVEPOINT a", "SET autocommit = 0"] {
            assert_eq!(both(sql), (true, false), "{sql}");
        }
        for sql in [
            "CREATE TABLE t2 (a INT)",
            "ALTER TABLE t1 ADD COLUMN b INT",
            "LOCK TABLES t1 WRITE",
        ] {
            assert_eq!(both(sql), (false, true), "{sql}");
        }
    }

    #[test]
    fn ddl_typed_begin_lock_tables_and_autocommit_on_commit_implicitly() {
        for sql in [
            "CREATE TABLE t2 (a INT)",
            "CREATE INDEX i ON t1 (a)",
            "CREATE OR REPLACE VIEW v AS SELECT 1",
            "ALTER TABLE t1 ADD COLUMN b INT",
            "DROP TABLE t1",
            "DROP INDEX i ON t1",
            "RENAME TABLE t1 TO t3",
            "TRUNCATE TABLE t1",
            "GRANT SELECT ON db.* TO u",
            "REVOKE SELECT ON db.* FROM u",
            "BEGIN",
            "begin work",
            "START TRANSACTION",
            "START TRANSACTION READ ONLY",
            "LOCK TABLES t1 WRITE",
            "LOCK TABLE t1 READ",
            "SET autocommit = 1",
            "SET autocommit=ON",
            "SET SESSION autocommit = TRUE",
            "SET @@autocommit = 1",
            "set @@session.autocommit = on",
            "/* lead */ create table t2 (a int)",
            "# note\nDROP TABLE t1",
            "/*!50000 CREATE TABLE t2 (a INT) */",
        ] {
            assert!(commits(sql), "{sql}");
        }
    }

    #[test]
    fn dml_reads_temporary_tables_and_autocommit_off_do_not() {
        for sql in [
            "SELECT 1",
            "INSERT INTO t1 VALUES (1)",
            "UPDATE t1 SET a = 1 WHERE id = 2",
            "DELETE FROM t1 WHERE id = 2",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT a",
            "SET autocommit = 0",
            "SET autocommit = OFF",
            "SET @@session.autocommit = false",
            "SET @x = 1",
            "UNLOCK TABLES",
            "CREATE TEMPORARY TABLE tmp (a INT)",
            "DROP TEMPORARY TABLE tmp",
            "DROP TEMPORARY TABLE IF EXISTS tmp",
            "SHOW TABLES",
            "DO 0",
        ] {
            assert!(!commits(sql), "{sql}");
        }
    }

    #[test]
    fn a_snapshot_start_only_steers_the_transaction_unless_more_stands_beside_it() {
        for (sql, only) in [
            ("START TRANSACTION WITH CONSISTENT SNAPSHOT", true),
            (
                "start transaction /* c */ with consistent snapshot, read only;",
                true,
            ),
            (
                "START TRANSACTION /*!50000 WITH CONSISTENT SNAPSHOT */",
                true,
            ),
            (
                "START TRANSACTION WITH CONSISTENT SNAPSHOT; DELETE FROM t",
                false,
            ),
            ("START TRANSACTION WITH CONSISTENT SNAPSHOT 'x'", false),
            (
                "START TRANSACTION WITH CONSISTENT SNAPSHOT /*! ; CALL p() */",
                false,
            ),
            ("START SLAVE", false),
        ] {
            let c = mysql_classification(sql);
            assert_eq!(c.session_only, only, "{sql}");
            assert_ne!(c.writes, Writes::No, "{sql}: only the flag tells it apart");
        }
    }

    #[test]
    fn text_the_parser_rejects_still_finds_ddl() {
        let c = mysql_classification(
            "CREATE TABLE t2 (a INT) SOME_ENGINE_OPTION_SQLPARSER_REJECTS = 1",
        );
        assert_eq!(c.writes, Writes::Unknown, "the parser must reject the text");
        assert!(c.implicit_commit, "keyword reading");
    }

    #[test]
    fn a_comment_running_to_the_end_after_a_keyword_is_not_a_commit() {
        for sql in [
            "SET # c",
            "SET /* open",
            "CREATE OR # c",
            "CREATE OR REPLACE /* open",
            "CREATE -- c",
            "DROP # c",
            "START /* open",
            "LOCK -- c",
            "SET SESSION # c",
            "SET LOCAL /* open",
            "SET @@",
            "SET @@session.",
            "SET autocommit",
            "SET autocommit =",
            "SET autocommit = # c",
            "/* open",
            "# only",
        ] {
            let ddl = ["CREATE", "DROP"].iter().any(|w| sql.starts_with(w));
            assert_eq!(commits(sql), ddl, "{sql}");
        }
    }

    // Any session-scope autocommit assignment whose value is not provably off commits, in
    // whichever position of the SET list it sits; compound bodies commit only through a body
    // statement that does.
    #[test]
    fn every_session_autocommit_on_form_and_committing_compound_bodies_commit() {
        for sql in [
            "SET @x=1, autocommit=1",
            "SET SESSION a=1, autocommit=1",
            "SET @x = 1, SESSION autocommit = ON",
            "SET autocommit='ON'",
            "SET autocommit=\"1\"",
            "SET autocommit = 'on'",
            "SET @@autocommit=1",
            "SET @@session.autocommit=true",
            "SET autocommit=DEFAULT",
            "SET autocommit=@v",
            "SET autocommit=0+1",
            "SET @x=IF(a,1,2), autocommit=1",
            "SET GLOBAL a=1, SESSION autocommit=1",
            "SET @@global.a=1, autocommit=1",
            "SET @@session.`autocommit`=1",
            "SET @@`autocommit`=1",
            "SET @@local.`autocommit`=1",
            "BEGIN NOT ATOMIC CREATE TABLE t(a INT); END",
            "BEGIN NOT ATOMIC IF 1 THEN DROP TABLE t; END IF; END",
            "BEGIN NOT ATOMIC SET autocommit=1; END",
            "BEGIN;",
        ] {
            assert!(commits(sql), "{sql}");
        }
    }

    #[test]
    fn autocommit_off_other_scopes_quoted_text_and_harmless_compound_bodies_do_not_commit() {
        for sql in [
            "SET autocommit=0",
            "SET autocommit='off'",
            "SET autocommit=\"0\"",
            "SET autocommit=FALSE",
            "SET @autocommit=1",
            "SET @x=1, @autocommit=1",
            "SET GLOBAL autocommit=1",
            "SET GLOBAL a=1, autocommit=1",
            "SET @@global.autocommit=1",
            "SET @@global.`autocommit`=1",
            "SET PERSIST autocommit=1",
            "SET @x='autocommit=1'",
            "SET @x=1, # autocommit=1",
            "SET @x=1 /* , autocommit=1 */",
            "SET a=1,",
            "SET NAMES utf8mb4",
            "BEGIN NOT ATOMIC SELECT 1; END",
            "begin not atomic select 'drop table t'; end",
            "BEGIN NOT ATOMIC BEGIN SELECT 1; END; END",
            "BEGIN NOT ATOMIC CREATE TEMPORARY TABLE t(a INT); END",
            "BEGIN NOT ATOMIC DROP TEMPORARY TABLE t; END",
            "BEGIN NOT ATOMIC SELECT TRUNCATE(1.5,0); END",
        ] {
            assert!(!commits(sql), "{sql}");
        }
    }

    // A MariaDB compound statement outside BEGIN NOT ATOMIC, labelled or not, commits through
    // any body statement that does, at whatever depth it is nested.
    #[test]
    fn compound_statements_with_a_committing_body_commit() {
        for sql in [
            "IF 1 THEN CREATE TABLE t (a int); END IF",
            "IF (1) THEN DROP TABLE t; END IF",
            "IF 0 THEN SELECT 1; ELSEIF 1 THEN DROP TABLE t; END IF",
            "IF 0 THEN SELECT 1; ELSE DROP TABLE t; END IF",
            "IF 1 THEN DROP TABLE IF EXISTS t; END IF",
            "CASE x WHEN 1 THEN ALTER TABLE t ADD b INT; END CASE",
            "CASE WHEN @a = 1 THEN TRUNCATE TABLE t; END CASE",
            "LOOP SET autocommit=1; LEAVE; END LOOP",
            "WHILE 1 DO LOCK TABLES t WRITE; END WHILE",
            "REPEAT START TRANSACTION; UNTIL 1 END REPEAT",
            "lbl: LOOP CREATE TABLE t(a INT); LEAVE lbl; END LOOP lbl",
            "`a b`: WHILE 1 DO DROP TABLE t; END WHILE",
            "l1 : REPEAT DROP TABLE t; UNTIL 1 END REPEAT l1",
            "lbl: BEGIN NOT ATOMIC CREATE TABLE t(a INT); END lbl",
            "lbl: BEGIN CREATE TABLE t(a INT); END lbl",
            "/* c */ lbl: LOOP DROP TABLE t; END LOOP",
            "IF 1 THEN WHILE 1 DO CREATE TABLE t(a int); END WHILE; END IF",
            "BEGIN NOT ATOMIC lbl: LOOP DROP TABLE t; END LOOP; END",
            "if 1 then repeat create table t(a int); until 1 end repeat; end if",
            "SET@@autocommit=1",
            "SET@@session.autocommit=1",
            "IF 1 THEN SET@@autocommit=1; END IF",
        ] {
            assert!(commits(sql), "{sql}");
        }
    }

    #[test]
    fn compound_statements_with_a_harmless_body_and_non_compounds_do_not_commit() {
        for sql in [
            "IF 1 THEN SELECT 1; END IF",
            "IF 1 THEN INSERT INTO t VALUES (1); ELSE UPDATE t SET a=1 WHERE b=2; END IF",
            "CASE x WHEN 1 THEN DELETE FROM t WHERE a=1; END CASE",
            "CASE WHEN 1 THEN CREATE TEMPORARY TABLE t(a INT); END CASE",
            "LOOP SELECT 'drop table t'; LEAVE; END LOOP",
            "WHILE 1 DO SELECT TRUNCATE(1.5,0); END WHILE",
            "REPEAT DROP TEMPORARY TABLE t; UNTIL 1 END REPEAT",
            "lbl: LOOP SELECT 1; LEAVE lbl; END LOOP lbl",
            "`a b`: WHILE 1 DO SELECT 1; END WHILE",
            "lbl: BEGIN SELECT 1; END lbl",
            "IF 1 THEN WHILE 1 DO lbl: LOOP SELECT 1; END LOOP; END WHILE; END IF",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a=1 WHERE b=2",
            "SELECT IF(1,2,3)",
            "IF(1,2,3)",
            "SET @x := 1",
            "lbl: SELECT 1",
            "lbl: DROP TABLE t",
        ] {
            assert!(!commits(sql), "{sql}");
        }
    }

    // MariaDB runs a FOR loop outside stored programs too, labelled or not.
    #[test]
    fn for_loops_with_a_committing_body_commit() {
        for sql in [
            "FOR i IN 1..3 DO CREATE TABLE t(a INT); END FOR",
            "for rec IN (SELECT a FROM t) DO drop table t; END FOR",
            "lbl: FOR i IN 1..3 DO LOCK TABLES t WRITE; END FOR lbl",
            "IF 1 THEN FOR i IN 1..3 DO TRUNCATE TABLE t; END FOR; END IF",
        ] {
            assert!(commits(sql), "{sql}");
        }
        for sql in [
            "FOR i IN 1..3 DO INSERT INTO t VALUES (i); END FOR",
            "lbl: FOR i IN 1..3 DO SELECT a FROM t FOR UPDATE; END FOR lbl",
        ] {
            assert!(!commits(sql), "{sql}");
        }
    }

    // A keyword read off the front of a longer identifier is not that keyword, as a statement,
    // a compound opener or the word after a label.
    #[test]
    fn identifiers_that_start_with_a_keyword_do_not_commit() {
        for sql in [
            "IF 1 THEN SELECT create_time FROM t; END IF",
            "IF 1 THEN SELECT a, drop_count FROM t; END IF",
            "WHILE 1 DO SELECT alter_x, rename_at, truncate_flag FROM t; END WHILE",
            "LOOP SELECT lock_x, start_y, begin_z, set_w FROM t; LEAVE; END LOOP",
            "create_time",
            "drop_x TABLE t",
            "if_x THEN DROP TABLE t; END IF",
            "loop_count DROP TABLE t",
            "begin_x NOT ATOMIC DROP TABLE t; END",
            "lbl: loop_x DROP TABLE t",
        ] {
            assert!(!commits(sql), "{sql}");
        }
        assert!(commits("loop_count: LOOP DROP TABLE t; END LOOP"));
    }

    // Only blocks take a label, so a labelled IF or CASE is a syntax error the server never runs.
    #[test]
    fn a_label_before_a_compound_that_takes_none_does_not_commit() {
        for sql in [
            "lbl: IF 1 THEN DROP TABLE t; END IF",
            "lbl: CASE WHEN 1 THEN DROP TABLE t; END CASE",
        ] {
            assert!(!commits(sql), "{sql}");
        }
    }

    // Nested compounds are scanned once as plain words, so deep nesting stays linear. The check
    // is called alone because sqlparser's own nesting limit is not under test here.
    #[test]
    fn deeply_nested_harmless_compounds_do_not_commit() {
        let depth = 2000;
        let nested = |body: &str| {
            format!(
                "{}{body}{}",
                "IF 1 THEN WHILE 1 DO ".repeat(depth),
                " END WHILE; END IF;".repeat(depth)
            )
        };
        assert!(!super::mysql_commits_implicitly(&nested("SELECT 1;")));
        assert!(super::mysql_commits_implicitly(&nested("DROP TABLE t;")));
    }
}

#[cfg(test)]
mod mysql_set_statement_tests {
    use super::{
        mysql_classification, mysql_counts_rows, mysql_keyword_classification, mysql_may_commit,
        mysql_set_statement, mysql_sets_next_transaction, mysql_table_locks,
        mysql_wraps_more_than_a_read,
    };
    use crate::session::{Classification, Unguarded, Writes};
    use std::time::{Duration, Instant};

    const DELETE: (Writes, &[Unguarded]) = (Writes::Yes, &[Unguarded::DeleteWithoutWhere]);

    fn class(sql: &str) -> (Writes, Vec<Unguarded>) {
        let c = mysql_classification(sql);
        (c.writes, c.unguarded)
    }

    /// Asserts that every text is read as a DELETE without WHERE.
    fn deletes(texts: &[&str]) {
        for sql in texts {
            let (writes, unguarded) = class(sql);
            assert_eq!((writes, &unguarded[..]), DELETE, "{sql:?}");
        }
    }

    #[test]
    fn the_wrapped_statement_is_what_counts() {
        deletes(&[
            "SET STATEMENT max_statement_time=5 FOR DELETE FROM t",
            "set statement max_statement_time=5 for delete from t",
            "SET STATEMENT max_statement_time=5, sort_buffer_size=1000000 FOR DELETE FROM t",
            "SET STATEMENT a=5 FOR SET STATEMENT b=5 FOR DELETE FROM t",
            "SET STATEMENT max_statement_time=5 FOR ANALYZE DELETE FROM t",
            "SET STATEMENT max_statement_time=5 FOR ANALYZE FORMAT=JSON DELETE FROM t",
            "SET STATEMENT max_statement_time=5 FOR DELETE FROM t RETURNING a",
            "SET STATEMENT `max_statement_time`=5 FOR DELETE FROM t",
            "SET STATEMENT max_statement_time:=5 FOR DELETE FROM t",
            "SET STATEMENT sql_mode=@@sql_mode FOR DELETE FROM t",
            "SET STATEMENT max_statement_time={x 5}FOR DELETE FROM t",
        ]);
        let update = class("SET STATEMENT max_statement_time=5 FOR UPDATE t SET a = 1");
        assert_eq!(update, (Writes::Yes, vec![Unguarded::UpdateWithoutWhere]));
        let guarded = class("SET STATEMENT max_statement_time=5 FOR DELETE FROM t WHERE a = 1");
        assert_eq!(guarded, (Writes::Yes, vec![]));
    }

    #[test]
    fn comments_and_odd_spacing_do_not_hide_the_wrapped_statement() {
        deletes(&[
            "# c\nSET/**/STATEMENT max_statement_time=5/* FOR SELECT 1 */FOR/**/DELETE FROM t",
            "SET STATEMENT max_statement_time=5 -- FOR SELECT 1\n FOR DELETE FROM t",
            "SET STATEMENT max_statement_time=5 #x\r FOR SELECT\n FOR DELETE FROM t",
            "SET STATEMENT max_statement_time=5 /* a /* b */ FOR DELETE FROM t",
            "SET STATEMENT max_statement_time=5 FOR/*+ x */DELETE FROM t",
            "\u{b}SET\u{b}STATEMENT\u{c}max_statement_time=5\u{b}FOR\u{b}DELETE FROM t",
        ]);
    }

    #[test]
    fn a_for_in_the_list_is_not_the_one_that_ends_it() {
        deletes(&[
            "SET STATEMENT max_statement_time=(SELECT 5 FOR UPDATE) FOR DELETE FROM t",
            "SET STATEMENT sql_mode='x FOR y' FOR DELETE FROM t",
            "SET STATEMENT sql_mode='x'' FOR y'FOR DELETE FROM t",
            "SET STATEMENT `a for b`=1 FOR DELETE FROM t",
            "SET STATEMENT a.for=1, b=@for, c=@@for, d=$for, e=\u{e6}for, f=for_x FOR DELETE FROM t",
            "SET STATEMENT a=5for, b=1+1FOR, c=0x5FOR FOR DELETE FROM t",
        ]);
        // The WHERE of a subquery in the list guards nothing.
        deletes(&["SET STATEMENT a=(SELECT 1 FROM u WHERE b > 0) FOR DELETE FROM t"]);
    }

    #[test]
    fn a_for_glued_to_a_decimal_literal_ends_the_list() {
        for value in [
            "5.", "5.0", ".5", "1e1", "1E+1", "1.e1", "1.5e-0", "5--1.", "''",
        ] {
            deletes(&[&format!(
                "SET STATEMENT max_statement_time={value}FOR DELETE FROM t"
            )]);
        }
    }

    #[test]
    fn a_backslash_in_the_list_counts_under_both_string_rules() {
        deletes(&[
            r"SET STATEMENT a=LENGTH('\'') FOR DELETE FROM t",
            r"SET STATEMENT a=LENGTH('\') FOR DELETE FROM t",
            r"SET STATEMENT a=LENGTH('\') FOR DELETE FROM t -- '",
        ]);
    }

    #[test]
    fn versioned_comments_around_any_part_count() {
        deletes(&[
            "/*!100000 SET STATEMENT max_statement_time=5 FOR */ DELETE FROM t",
            "SET STATEMENT max_statement_time=5 /*M!100100 FOR DELETE FROM t */",
            "SET /*! STATEMENT */ max_statement_time=5 /*!100000FOR*/ DELETE FROM t",
            "SET STATEMENT max_statement_time=5 FOR /*!100000 DELETE */ FROM t",
            "SET STATEMENT max_statement_time=5 /*!999999 FOR SELECT */ FOR DELETE FROM t",
            // The server closes a plain comment inside a versioned one on its own.
            "/*!100000 SET STATEMENT max_statement_time=5 /* c */ FOR DELETE FROM t */",
            "SET STATEMENT max_statement_time=5 /*!100000 /* x */ FOR */DELETE FROM t",
            "/*!100000 SET STATEMENT a=LENGTH('*/') FOR DELETE FROM t */",
            // One `*/` closes every versioned comment that is running.
            "/*!100000 SET STATEMENT max_statement_time=5 /*M!100000 FOR DELETE FROM t */",
            "/*! SET STATEMENT max_statement_time=5 /*!100000 FOR */ DELETE FROM t",
            // A skipped one counts the comments inside it.
            "SET STATEMENT a=5 /*!999999 a /*! b */ FOR SELECT 1 */ FOR DELETE FROM t",
        ]);
    }

    #[test]
    fn the_wrapped_statements_other_findings_are_added() {
        let of = |inner: &str| {
            mysql_classification(&format!("SET STATEMENT max_statement_time=5 FOR {inner}"))
        };
        // Transaction control and implicit commit, for each wrapped statement.
        for (inner, control, commit) in [
            ("BEGIN", true, true),
            ("START TRANSACTION", true, true),
            ("COMMIT", true, false),
            ("LOCK TABLES t WRITE", true, true),
            ("SET TRANSACTION READ WRITE", true, false),
            ("CREATE TABLE z (a INT)", false, true),
            ("SET autocommit=1", false, true),
            (
                "IF 1 THEN COMMIT; CREATE TABLE z (a INT); END IF",
                false,
                true,
            ),
            ("CALL p()", false, false),
            ("DELETE FROM t", false, false),
        ] {
            let c = of(inner);
            assert_eq!(
                (c.transaction_control, c.implicit_commit, c.session_only),
                (control, commit, false),
                "{inner}"
            );
        }
        assert_eq!(of("CALL p()").writes, Writes::Yes);
        assert_eq!(of("DROP TABLE t").unguarded, [Unguarded::Drop]);
        assert_eq!(of("TRUNCATE t").unguarded, [Unguarded::Truncate]);
    }

    #[test]
    fn a_wrapped_read_stays_unknown_and_asks_nothing() {
        for inner in ["SELECT 1", "SELECT * FROM t FOR UPDATE", "SHOW TABLES"] {
            let c = mysql_classification(&format!("SET STATEMENT a=5 FOR {inner}"));
            assert_eq!(
                (c.writes, c.unguarded.len(), c.transaction_control),
                (Writes::Unknown, 0, false),
                "{inner}"
            );
        }
    }

    #[test]
    fn without_a_for_the_class_is_the_keyword_reading() {
        for sql in [
            "SET STATEMENT max_statement_time=5",
            "SET STATEMENT max_statement_time=5; SELECT 1 FOR UPDATE",
            "SET STATEMENT a=(SELECT 1 FOR DELETE FROM t",
            "SET STATEMENT",
        ] {
            let parts = |c: Classification| {
                (
                    c.writes,
                    c.unguarded,
                    c.transaction_control,
                    c.implicit_commit,
                    c.session_only,
                )
            };
            assert_eq!(
                parts(mysql_classification(sql)),
                parts(mysql_keyword_classification(sql)),
                "{sql}"
            );
            assert_eq!(mysql_set_statement(sql), None, "{sql}");
        }
        for sql in ["SET @statement = 1", "SET x = 1", "SELECT 1 FOR UPDATE", ""] {
            assert_eq!(mysql_set_statement(sql), None, "{sql}");
        }
    }

    #[test]
    fn only_a_wrapper_around_a_plain_read_passes_a_read_only_session() {
        for sql in [
            "SELECT 1",
            "SET @statement = 1",
            r"SELECT '\' /*!40000 , 2 */",
            "SET STATEMENT max_statement_time=5 FOR SELECT 1",
            "SET STATEMENT a=5 FOR SET STATEMENT b=(SELECT 5 FOR UPDATE) FOR (SELECT 1)",
            "SET STATEMENT a=5 FOR SELECT * FROM t FOR UPDATE",
            "SET STATEMENT a=5 FOR SHOW TABLES",
        ] {
            assert!(!mysql_wraps_more_than_a_read(sql), "{sql}");
        }
        for sql in [
            "SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT)",
            "SET STATEMENT a=5 FOR BEGIN",
            "SET STATEMENT a=5 FOR SET STATEMENT b=5",
            "SET STATEMENT a=5",
            "SET STATEMENT a=5 FOR HANDLER t OPEN",
            "SET STATEMENT a=5 FOR SELECT 1; CREATE TABLE z (a INT)",
            r"SET STATEMENT a=5 FOR SELECT '\'",
            "SET STATEMENT a=5 FOR SELECT 1 /*!40000 , 2 */",
            "/*!100000SET*/ STATEMENT a=5 FOR SELECT 1",
            "/*!999999 a /*! b */ c */ SET STATEMENT a=5 FOR SELECT 1",
            // A plain comment does not nest, so the CREATE is code.
            "SET STATEMENT a=5 FOR /* /* */ CREATE TABLE z (a INT) -- */ SELECT 1",
            "SET STATEMENT a=5 FOR --\u{1} SELECT 1\n CREATE TABLE z (a INT)",
        ] {
            assert!(mysql_wraps_more_than_a_read(sql), "{sql}");
        }
    }

    #[test]
    fn ten_thousand_nested_wrappers_are_read_quickly() {
        let sql = format!("{}DELETE FROM t", "SET STATEMENT a=5 FOR ".repeat(10_000));
        let started = Instant::now();
        assert_eq!(
            mysql_set_statement(&sql).map(str::trim),
            Some("DELETE FROM t")
        );
        deletes(&[&sql]);
        let nested = format!(
            "/*!1 {}DELETE FROM t */",
            "/*! SET STATEMENT a=5 FOR ".repeat(10_000)
        );
        deletes(&[&nested]);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// Reads `sql` every way a statement is read, and fails after ten seconds. The thread is left
    /// behind then, since a quadratic reading would hold the test for minutes.
    fn read_in_time(shape: &str, sql: String) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            mysql_classification(&sql);
            mysql_wraps_more_than_a_read(&sql);
            mysql_table_locks(&sql);
            mysql_may_commit(&sql);
            mysql_counts_rows(&sql);
            let _ = done.send(());
        });
        assert!(
            finished.recv_timeout(Duration::from_secs(10)).is_ok(),
            "{shape} took over ten seconds"
        );
    }

    #[test]
    fn long_hostile_texts_are_read_in_linear_time() {
        const N: usize = 100_000;
        let of = |part: &str| part.repeat(N);
        for (shape, sql) in [
            ("openers", format!("SELECT 1 {} */", of("/*!"))),
            ("openers without an end", format!("SELECT 1 {}", of("/*!"))),
            (
                "openers after a nested comment",
                format!("/*! /* */ {}", of("/*!")),
            ),
            ("nested comments", of("/*! /* */ ")),
            ("comments opened by the mark", of("/*! /*/ ")),
            ("nested comments that end", of("/*! /* */ */ ")),
            (
                "wrappers",
                format!("{}DELETE FROM t", of("SET STATEMENT a=5 FOR ")),
            ),
            ("versioned wrappers", of("/*! SET STATEMENT a=5 FOR */ ")),
            ("quotes in versioned comments", of("/*! ' */ ")),
            ("quotes", format!("SET STATEMENT a={}", of("' \" ` "))),
            (
                "null tokens",
                format!("SET STATEMENT a={}FOR DELETE FROM t", of("\\N")),
            ),
            (
                "exponents",
                format!("SET STATEMENT a={}FOR DELETE FROM t", of("1e+")),
            ),
        ] {
            read_in_time(shape, sql);
        }
    }

    #[test]
    fn the_null_token_ends_before_the_word_glued_to_it() {
        deletes(&[
            r"SET STATEMENT max_statement_time=5<=>\NFOR DELETE FROM t",
            r"SET STATEMENT max_statement_time=5<=>\N/**/FOR DELETE FROM t",
            r"SET STATEMENT a=5<=>\NFOR SET STATEMENT b=5<=>\NFOR DELETE FROM t",
        ]);
        let truncate = r"SET STATEMENT max_statement_time=5<=>\NFOR TRUNCATE t";
        assert_eq!(class(truncate).1, [Unguarded::Truncate]);
        let lock = r"SET STATEMENT max_statement_time=5<=>\NFOR LOCK TABLES t WRITE";
        assert_eq!(mysql_table_locks(lock), Some(true));
        assert!(mysql_may_commit(r"SET STATEMENT a=5<=>\NFOR COMMIT"));
        assert!(mysql_table_locks(r"FLUSH TABLES t WITH \NREAD LOCK").is_some());
        // The server knows only the capital, and no other word starts inside a longer one.
        assert_eq!(
            mysql_set_statement(r"SET STATEMENT a=\nFOR DELETE FROM t"),
            None
        );
        assert_eq!(
            mysql_set_statement(r"SET STATEMENT a=\N_FOR DELETE FROM t"),
            None
        );
    }

    #[test]
    fn a_read_that_only_names_set_and_statement_passes_a_read_only_session() {
        for sql in [
            "SELECT /*!40001 1 */ AS `set`, 2 AS `statement`",
            "SELECT /*!40001 1 */ AS a, 'SET STATEMENT' AS b",
            "/* SET STATEMENT */ SELECT /*!40001 1 */ -- SET STATEMENT",
            "SELECT /*!40001 'SET', */ 1 # STATEMENT",
        ] {
            assert!(!mysql_wraps_more_than_a_read(sql), "{sql}");
        }
        for sql in [
            "/*!999999 ' */ SET STATEMENT a=5 FOR CREATE TABLE z (a INT) -- '",
            "/*!999999 -- */ SET STATEMENT a=5 FOR CREATE TABLE z (a INT)",
            "/*!999999 # */ SET STATEMENT a=5 FOR CREATE TABLE z (a INT)",
            "/*!999999 ' */ /*!100000 SET */ STATEMENT a=5 FOR CREATE TABLE z (a INT) -- '",
            "/*!999999 `*/ SET STATEMENT a=5 FOR CREATE TABLE z (a INT) -- `",
            "/*!100000 -- ' */ '\nSET STATEMENT a=5 FOR CREATE TABLE z (a INT) -- '",
            "/*!100000 /* ' */ SET */ STATEMENT a=5 FOR CREATE TABLE z (a INT) -- '",
            "SET /*!100000 STATEMENT */ a='x' FOR CREATE TABLE z (a INT)",
            "/*!1000000SET*/ STATEMENT a=5 FOR CREATE TABLE z (a INT)",
            r"SELECT /*!40001 1 */ '\' SET STATEMENT '",
        ] {
            assert!(mysql_wraps_more_than_a_read(sql), "{sql}");
        }
    }

    /// `/*/` at the end of a versioned body opens a comment that takes the mark's own star, and the
    /// versioned comment goes on to the next mark.
    #[test]
    fn a_comment_that_takes_the_closing_mark_hides_nothing() {
        deletes(&[
            "SET STATEMENT max_statement_time=5 /*!100000 /*/ # */ FOR DELETE FROM t */\n",
            "SET STATEMENT max_statement_time=5 /*M!100000 /*/ ' */ FOR DELETE FROM t */ -- '",
            "/*!100000 /*/ # */ DELETE FROM t */\n",
            "SET STATEMENT a=5 /*!999999 /*/ # */ FOR SELECT 1 */ FOR DELETE FROM t",
            // A line comment in one that runs hides the mark up to the end of its line.
            "/*!100000 # */ \n*/ DELETE FROM t",
            "SET STATEMENT a=5 FOR/*!100000 -- */ \n*/ DELETE FROM t /*M!100000 */",
            // A star before a comment closes nothing outside a versioned one.
            "SET STATEMENT a=2*/* ' */1 /*!100000 /*/ # */ FOR DELETE FROM t */\n",
        ]);
        let update = class("/*!100000 /*/ # */ UPDATE t SET a = 1 */\n");
        assert_eq!(update, (Writes::Yes, vec![Unguarded::UpdateWithoutWhere]));
        let drop = class("SET STATEMENT a=5 /*!100000 /*/ # */ FOR DROP TABLE t */\n");
        assert_eq!(drop.1, [Unguarded::Drop]);
        for lock in [
            "/*!100000 /*/ # */ LOCK TABLES t WRITE */\n",
            "SET STATEMENT a=5 /*!100000 /*/ # */ FOR LOCK TABLES t WRITE */\n",
        ] {
            assert_eq!(mysql_table_locks(lock), Some(true), "{lock}");
        }
        for wrapper in [
            "/*!100000 /*/ # */ SET STATEMENT a=5 FOR DROP TABLE t */\n",
            "/*!100000 /*/ ' */ SET STATEMENT a=5 FOR DROP TABLE t */ -- '",
            "/*M!100000 /*/ # */ SET STATEMENT a=5 FOR DROP TABLE t */\n",
            "/*!999999 /*/ # */ x */ SET STATEMENT a=5 FOR DROP TABLE t",
            "/*!999999/*/ ' */ x */ SET STATEMENT a=5 FOR DROP TABLE t -- '",
        ] {
            assert!(mysql_wraps_more_than_a_read(wrapper), "{wrapper}");
        }
        let read = "SELECT /*! 4 / */ 2 AS `set`, 1 AS `statement`";
        assert!(!mysql_wraps_more_than_a_read(read), "{read}");
        assert_eq!(class("SELECT /*!100000 4 / */ 2").1, []);
    }

    #[test]
    fn multibyte_and_cut_text_never_panics() {
        let sql = "/*!1 SET STATEMENT \u{e6}=1.\u{1f371}, b='\u{1f371}\\' /* \u{e6} */ FOR \u{1f371}5.FOR */ x";
        for (from, _) in sql.char_indices() {
            for (to, c) in sql[from..].char_indices() {
                mysql_classification(&sql[from..from + to + c.len_utf8()]);
            }
        }
    }

    #[test]
    fn locks_and_transaction_ends_are_seen_through_the_wrapper() {
        let wrap = |inner: &str| format!("SET STATEMENT max_statement_time=5 FOR {inner}");
        for lock in [
            wrap("LOCK TABLES t WRITE"),
            wrap("/*!40000 LOCK TABLES t WRITE */"),
            "/*!100000 SET STATEMENT a=5 /* c */ FOR LOCK TABLES t WRITE */".to_owned(),
        ] {
            assert_eq!(mysql_table_locks(&lock), Some(true), "{lock}");
        }
        assert_eq!(mysql_table_locks(&wrap("UNLOCK TABLES")), Some(false));
        assert!(mysql_sets_next_transaction(&wrap(
            "SET TRANSACTION READ ONLY"
        )));
        assert!(mysql_may_commit(&wrap("COMMIT")) && mysql_may_commit(&wrap("CALL p()")));
        assert!(!mysql_may_commit(&wrap("SELECT 'COMMIT'")));
        assert!(mysql_counts_rows(&wrap("DELETE FROM t WHERE a = 1")));
        assert!(!mysql_counts_rows(&wrap("CREATE TABLE z (a INT)")));
    }
}

#[cfg(test)]
mod mysql_depth_tests {
    use super::mysql_classification;
    use crate::{
        parse_stack::nesting::{PARSES, SHARED, Shape, nest, on_small_stack},
        session::{Unguarded, Writes},
    };

    const IF: Shape = ("", "IF 1 THEN ", "SELECT 1; ", "END IF; ");

    #[test]
    fn deep_nesting_is_unknown_rather_than_a_stack_overflow() {
        // A parsed IF block counts as a write, so only the plain reads must stay reads.
        mysql_classification(&nest(IF, 40));
        for shape in PARSES {
            let parsed = nest(shape, 15);
            assert_eq!(mysql_classification(&parsed).writes, Writes::No, "{parsed}");
        }
        for shape in SHARED {
            let within = nest(shape, 40);
            assert_ne!(
                mysql_classification(&within).writes,
                Writes::Yes,
                "{within}"
            );
        }
        for shape in SHARED.into_iter().chain([IF]) {
            let past = nest(shape, 2000);
            assert_eq!(
                mysql_classification(&past).writes,
                Writes::Unknown,
                "{shape:?}"
            );
        }
    }

    #[test]
    fn the_callers_stack_size_does_not_matter() {
        on_small_stack(|| {
            for shape in [SHARED[2], IF] {
                assert_eq!(
                    mysql_classification(&nest(shape, 2000)).writes,
                    Writes::Unknown
                );
            }
        });
    }

    #[test]
    fn deep_nesting_keeps_the_no_where_findings() {
        let past = format!("DELETE FROM t; {}", nest(SHARED[1], 2000));
        assert!(
            mysql_classification(&past)
                .unguarded
                .contains(&Unguarded::DeleteWithoutWhere)
        );
        let within = nest(("UPDATE t SET a = ", "(SELECT ", "1", ")"), 10);
        let class = mysql_classification(&within);
        assert_eq!(class.writes, Writes::Yes);
        assert_eq!(class.unguarded, [Unguarded::UpdateWithoutWhere]);
    }
}
