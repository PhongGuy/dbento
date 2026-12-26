//! Whether MySQL's own syntax error proves that a statement never ran.

use super::{
    Lexeme, mysql_labelled_keyword, mysql_leading_keyword, mysql_lexemes, mysql_set_statement,
    mysql_whole_keyword,
};

/// Whether a syntax error (1064) that MySQL or MariaDB answered `sql` with came before anything
/// ran. A CALL, an EXECUTE and a MariaDB compound statement can raise it from a text they run
/// later, and a mis-split text of several statements can have run its first. A text whose reading
/// depends on the server proves nothing once it may hold one of these anywhere.
pub(crate) fn mysql_syntax_error_ran_nothing(sql: &str) -> bool {
    if reads_differently(sql) {
        return !may_hold_a_runner(sql);
    }
    let bare = without_comments(sql);
    let wrapped = mysql_set_statement(&bare);
    !holds_several(sql) && !runs_text(&bare) && !wrapped.is_some_and(runs_text)
}

/// Whether the server's version or its sql_mode decides what `sql` says: a versioned comment runs
/// or is skipped, and a backslash escapes or does not.
fn reads_differently(sql: &str) -> bool {
    ["\\", "/*!", "/*M!"].iter().any(|mark| sql.contains(mark))
}

/// Whether CALL, EXECUTE or a `;` before the end stands anywhere in `sql`, also inside a quote, a
/// comment or a longer word. A compound statement always holds such a `;`.
fn may_hold_a_runner(sql: &str) -> bool {
    let upper = sql.trim_end().to_ascii_uppercase();
    let body = upper.strip_suffix(';').unwrap_or(&upper);
    ["CALL", "EXECUTE", ";"].iter().any(|w| body.contains(w))
}

/// `sql` with a space for every comment, so that a label and its colon stand together.
fn without_comments(sql: &str) -> String {
    mysql_lexemes(sql, true)
        .iter()
        .map(|lexeme| match lexeme {
            Lexeme::Code(text) | Lexeme::Quoted(text) => *text,
            Lexeme::Comment(_) | Lexeme::Versioned(_) => " ",
        })
        .collect()
}

/// Whether anything but comments follows a `;` of `sql`.
fn holds_several(sql: &str) -> bool {
    let mut ended = false;
    mysql_lexemes(sql, true).iter().any(|lexeme| {
        let code = match lexeme {
            Lexeme::Code(code) => *code,
            Lexeme::Quoted(_) | Lexeme::Versioned(_) => return ended,
            Lexeme::Comment(_) => return false,
        };
        let rest = if ended {
            code
        } else {
            let Some((_, rest)) = code.split_once(';') else {
                return false;
            };
            ended = true;
            rest
        };
        !rest.trim().is_empty()
    })
}

/// Whether `sql` leads with a statement that runs others, whose own syntax error can come late.
fn runs_text(sql: &str) -> bool {
    let is = |word: &str, wanted: &[&str]| wanted.iter().any(|w| w.eq_ignore_ascii_case(word));
    let first = mysql_whole_keyword(sql);
    let compound = ["IF", "CASE", "LOOP", "WHILE", "REPEAT", "FOR"];
    if is(first, &["CALL", "EXECUTE"]) || is(first, &compound) {
        return true;
    }
    if is(first, &["BEGIN"]) {
        return is(
            mysql_leading_keyword(super::after_word(sql, first)),
            &["NOT"],
        );
    }
    // Only a compound statement takes a label.
    mysql_labelled_keyword(sql, first).is_some()
}
