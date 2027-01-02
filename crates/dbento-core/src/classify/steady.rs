//! Which MySQL texts can change no session setting, told from the text alone.

use super::unparsed::name_char;
use super::{Lexeme, mysql_leading_keyword, mysql_lexemes};

/// Whether `sql` reads one table and calls nothing by a name, so that no stored function runs in it.
/// The table itself may still be a view that calls one. Anything unclear is not steady.
pub(crate) fn mysql_steady(sql: &str) -> bool {
    // The session's sql_mode decides whether a backslash escapes, so both readings must hold.
    [true, false].into_iter().all(|e| calls_nothing(sql, e))
}

fn calls_nothing(sql: &str, backslash_escapes: bool) -> bool {
    let mut code = String::new();
    for lexeme in mysql_lexemes(sql, backslash_escapes) {
        match lexeme {
            Lexeme::Code(text) => code.push_str(text),
            // A quoted text may be a name, so what follows it must still see that one stood there.
            Lexeme::Quoted(_) => code.push_str(" ' "),
            Lexeme::Comment(_) | Lexeme::Versioned(_) => return false,
        }
    }
    let code = code.to_ascii_uppercase();
    let words = || code.split(|c| !name_char(c));
    let count = |word: &str| words().filter(|w| *w == word).count();
    let others = ["TABLE", "UNION", "WITH", "JOIN", "STRAIGHT_JOIN"];
    mysql_leading_keyword(&code) == "SELECT"
        && count("SELECT") == 1
        && count("FROM") == 1
        && others.iter().all(|word| count(word) == 0)
        && one_source(&code)
        && code.match_indices('(').all(|(at, _)| groups(&code[..at]))
}

/// Whether no comma stands between FROM and the clause after the table.
fn one_source(code: &str) -> bool {
    let spaced = code.replace(',', " , ");
    let mut source = spaced
        .split(|c| !name_char(c) && c != ',')
        .skip_while(|word| *word != "FROM")
        .take_while(|word| !["WHERE", "ORDER", "LIMIT"].contains(word));
    !source.any(|word| word == ",")
}

/// Whether a parenthesis after `before` groups or lists, and is not the one of a call.
fn groups(before: &str) -> bool {
    let text = before.trim_ascii_end();
    if text.ends_with(|c| "=<>!+-*/%&|^~(,".contains(c)) {
        return true;
    }
    let start = text.trim_end_matches(name_char);
    // After a dot or an `@` a keyword is a name like any other.
    if start.trim_ascii_end().ends_with(['.', '@']) {
        return false;
    }
    match &text[start.len()..] {
        "IN" | "AND" | "OR" | "NOT" | "WHERE" => true,
        // Only right before its parenthesis is CAST the server's own.
        "CAST" => text.len() == before.len(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::mysql_steady;

    #[test]
    fn a_read_of_one_table_that_calls_nothing_by_name_is_steady() {
        for sql in [
            "SELECT * FROM t",
            "select *\nfrom `d`.`t`\norder by `id` asc limit 5",
            "SELECT `x`, `d`.`t`.*\nFROM `d`.`t`\nWHERE (\nn IN (1, 2) AND NOT (a = 'x')\n)\nAND (`id`, `n`) > ('1', 2)",
            "SELECT * FROM t WHERE (a + (b * (2 - c))) % 2 = 0 OR (n IS NULL)",
            "SELECT * FROM t WHERE n not in(1) and(a) or(b)",
            "SELECT * FROM t WHERE `f` = 1.5 AND `f` = CAST(1.5 AS FLOAT)",
            "SELECT * FROM t WHERE a = 'f(1)' AND b = \"g(2)\" AND `h(3)` = 'it''s -- /* #'",
            "SELECT * FROM t WHERE a LIKE '%union table with from select%' ESCAPE '!'",
            "SELECT * FROM t WHERE a = 'C:\\\\dir' AND n = (1)",
            "SELECT * FROM t WHERE n = ((1))",
        ] {
            assert!(mysql_steady(sql), "{sql}");
        }
    }

    #[test]
    fn a_text_that_may_run_a_function_is_not_steady() {
        for sql in [
            "SELECT * FROM t WHERE f(1)",
            "SELECT * FROM t WHERE f (1)",
            "SELECT * FROM t WHERE f\u{b}(1)",
            "SELECT * FROM t WHERE f\u{a0}(1)",
            "SELECT * FROM t WHERE `f`(1)",
            "SELECT * FROM t WHERE `f` (1)",
            "SELECT * FROM t WHERE \"f\"(1)",
            "SELECT * FROM t WHERE d.f (1)",
            "SELECT * FROM t WHERE d.in(1)",
            "SELECT * FROM t WHERE d . and (1)",
            "SELECT * FROM t WHERE `d`.CAST(1)",
            "SELECT * FROM t WHERE CAST (1)",
            "SELECT * FROM t WHERE mycast(1)",
            "SELECT * FROM t WHERE ønot(1)",
            "SELECT * FROM t WHERE $in(1)",
            "SELECT * FROM t WHERE lower(a) = 'x'",
            "SELECT * FROM t WHERE n IN (SELECT n FROM v)",
            "SELECT * FROM t WHERE n IN (TABLE v)",
            "TABLE v",
            "SELECT * FROM t UNION TABLE v",
            "WITH v AS (SELECT 1) SELECT * FROM t",
            "SELECT * FROM t JOIN v",
            "SELECT * FROM t, v",
            "SELECT 1",
            "(SELECT * FROM t)",
            "SET time_zone = 'x'",
            "EXPLAIN SELECT * FROM t",
            "SELECT * FROM t WHERE /*! f(1) */ 1",
            "SELECT * FROM t WHERE /*!80000 f*/(1)",
            "SELECT * FROM t WHERE /*M! f(1) */ 1",
            "SELECT * FROM t WHERE f/* */(1)",
            "SELECT * FROM t WHERE n = 1 -- f(1)",
            "SELECT * FROM t # note",
            // A string that ends at another quote under each reading of the backslash.
            "SELECT * FROM t WHERE a = '\\' OR f(1) OR b = '\\'",
            "SELECT * FROM t WHERE a = '\\\\' OR f(1) OR b = ''",
            "SELECT * FROM t WHERE a = '\\'' OR f(1) OR b = ''",
            "",
        ] {
            assert!(!mysql_steady(sql), "{sql}");
        }
    }
}
