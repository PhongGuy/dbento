//! Whether MySQL's own syntax error proves that a statement never ran.

use super::{
    Lexeme, mysql_labelled_keyword, mysql_leading_keyword, mysql_lexemes, mysql_nested_readings,
    mysql_set_statement, mysql_versioned_readings, mysql_whole_keyword,
};

/// Whether a syntax error (1064) that MySQL or MariaDB answered `sql` with came before anything
/// ran. A CALL, an EXECUTE and a MariaDB compound statement can raise it from a text they run
/// later, and a mis-split text of several statements can have run its first. Every reading the
/// server may take of versioned comments and backslashes has to agree.
pub(crate) fn mysql_syntax_error_ran_nothing(sql: &str) -> bool {
    let mut readings = vec![sql.to_owned()];
    readings.extend(mysql_versioned_readings(sql).into_iter().flatten());
    readings.extend(mysql_nested_readings(sql, &mysql_lexemes(sql, true)));
    readings.iter().all(|text| {
        let bare = without_comments(text);
        let wrapped = mysql_set_statement(&bare);
        !holds_several(text) && !runs_text(&bare) && !wrapped.is_some_and(runs_text)
    })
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

/// Whether anything but comments follows a `;` of `sql`, with a backslash escaping or not.
fn holds_several(sql: &str) -> bool {
    [true, false].into_iter().any(|escapes| {
        let mut ended = false;
        mysql_lexemes(sql, escapes).iter().any(|lexeme| {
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
