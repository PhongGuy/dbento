//! What the text of a statement and MySQL's own error for it prove about whether it ran.

use super::{
    Lexeme, may_end_elsewhere, mysql_backquoted_len, mysql_labelled_keyword, mysql_leading_keyword,
    mysql_lexemes, mysql_set_statement, mysql_whole_keyword,
};

/// Ends a line comment and then holds a character no statement can go on with.
const TAIL: &str = "\n]";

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
    !holds_several(sql, true) && !runs_text(&bare) && !wrapped.is_some_and(runs_text)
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
fn holds_several(sql: &str, backslash_escapes: bool) -> bool {
    let mut ended = false;
    mysql_lexemes(sql, backslash_escapes).iter().any(|lexeme| {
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

/// The table a single INSERT, REPLACE, UPDATE or DELETE writes, when it stands directly after
/// the verb and its modifiers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MissingTarget<'a> {
    /// The name as the text has it, quotes included.
    pub(crate) written: &'a str,
    pub(crate) schema: Option<String>,
    pub(crate) table: String,
}

/// The table `sql` writes, or `None` when the text leaves any doubt about which one that is, how
/// many statements there are, or where its quotes and comments end.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the MySQL driver asks with it next")
)]
pub(crate) fn mysql_missing_target(sql: &str) -> Option<MissingTarget<'_>> {
    // The sql_mode decides whether a backslash escapes, so the text must pass both ways.
    let settled = |escapes| {
        !holds_several(sql, escapes)
            && ends_in_code(sql, escapes)
            && mysql_lexemes(sql, escapes).iter().all(|l| match l {
                Lexeme::Versioned(_) => false,
                Lexeme::Code(code) => !holds_using(code),
                Lexeme::Quoted(_) | Lexeme::Comment(_) => true,
            })
    };
    if sql.contains('\0') || !settled(true) || !settled(false) {
        return None;
    }
    let (verb, mut rest) = leading_word(sql);
    let is = |word: &str, wanted: &[&str]| wanted.iter().any(|w| w.eq_ignore_ascii_case(word));
    let (modifiers, into, needed): (&[&str], &str, bool) = if is(verb, &["INSERT", "REPLACE"]) {
        (&["LOW_PRIORITY", "HIGH_PRIORITY", "IGNORE"], "INTO", false)
    } else if is(verb, &["UPDATE"]) {
        (&["LOW_PRIORITY", "IGNORE"], "", false)
    } else if is(verb, &["DELETE"]) {
        (&["LOW_PRIORITY", "QUICK", "IGNORE"], "FROM", true)
    } else {
        return None;
    };
    let (mut word, mut after) = leading_word(rest);
    while is(word, modifiers) {
        rest = after;
        (word, after) = leading_word(rest);
    }
    if !into.is_empty() && is(word, &[into]) {
        rest = after;
    } else if needed {
        return None;
    }
    written_table(skip_blank(rest))
}

/// The table name `sql` starts with, with at most one qualifier.
fn written_table(sql: &str) -> Option<MissingTarget<'_>> {
    let (first, mut len) = leading_name(sql)?;
    let (schema, table) = match sql[len..].strip_prefix('.') {
        Some(rest) => {
            let (table, table_len) = leading_name(rest)?;
            len += 1 + table_len;
            (Some(first), table)
        }
        None => (None, first),
    };
    // Whatever touches the name, or a dot further on, could make it a part of a longer one.
    let after = &sql[len..];
    let apart = after.starts_with(|c: char| c.is_ascii_whitespace() || "(,;/#".contains(c));
    let ends = after.is_empty() || (apart && !skip_blank(after).starts_with('.'));
    ends.then(|| MissingTarget {
        written: &sql[..len],
        schema,
        table,
    })
}

/// The plain or backquoted name `sql` starts with, unquoted, and its length in the text.
fn leading_name(sql: &str) -> Option<(String, usize)> {
    let (name, len) = if sql.starts_with('`') {
        let len = mysql_backquoted_len(sql)?;
        (sql[1..len - 1].replace("``", "`"), len)
    } else {
        let len = sql.find(|c| !name_char(c)).unwrap_or(sql.len());
        (sql[..len].to_owned(), len)
    };
    (!name.is_empty()).then_some((name, len))
}

/// Whether a plain MySQL name may hold `c`.
fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$') || !c.is_ascii()
}

/// The word `sql` leads with after white space and comments, empty when something else stands
/// there, and the text after it.
fn leading_word(sql: &str) -> (&str, &str) {
    let start = skip_blank(sql);
    start.split_at(start.find(|c| !name_char(c)).unwrap_or(start.len()))
}

/// `sql` from its first character outside white space and comments.
fn skip_blank(sql: &str) -> &str {
    // Comments read the same with and without backslash escapes while no quote has opened.
    let start = mysql_lexemes(sql, true).iter().find_map(|lexeme| {
        let text = match lexeme {
            Lexeme::Code(code) => code.trim_ascii_start(),
            Lexeme::Quoted(text) | Lexeme::Versioned(text) => *text,
            Lexeme::Comment(_) => "",
        };
        (!text.is_empty()).then(|| text.as_ptr() as usize - sql.as_ptr() as usize)
    });
    &sql[start.unwrap_or(sql.len())..]
}

/// Whether USING stands in `code` as a word of its own.
fn holds_using(code: &str) -> bool {
    code.split(|c| !name_char(c))
        .any(|word| word.eq_ignore_ascii_case("USING"))
}

/// Whether text after `sql` is read as code, not as part of a quote or a block comment.
fn ends_in_code(sql: &str, backslash_escapes: bool) -> bool {
    matches!(
        mysql_lexemes(&format!("{sql}{TAIL}"), backslash_escapes).last(),
        Some(Lexeme::Code(_))
    )
}

/// `sql` without trailing white space and `;`, plus a tail that can never parse. `None` when the
/// tail could be read as part of a quote or comment, or the text holds a NUL.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the MySQL driver asks with it next")
)]
pub(crate) fn mysql_unparsable_text(sql: &str) -> Option<String> {
    let body = sql.trim_end_matches(|c: char| c.is_ascii_whitespace() || c == ';');
    // A quote or comment left open inside a versioned comment swallows the end of that comment
    // on a server that runs it, and the tail with it.
    let closed = |escapes| {
        ends_in_code(body, escapes)
            && mysql_lexemes(body, escapes).iter().all(|l| match l {
                Lexeme::Versioned(inner) => {
                    ends_in_code(inner, escapes)
                        && !may_end_elsewhere(inner, &mysql_lexemes(inner, escapes))
                }
                Lexeme::Code(_) | Lexeme::Quoted(_) | Lexeme::Comment(_) => true,
            })
    };
    (!sql.contains('\0') && closed(true) && closed(false)).then(|| format!("{body}{TAIL}"))
}

/// Whether two 1064 messages, of a text and of `mysql_unparsable_text` of it, show that the
/// text broke before the tail.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the MySQL driver asks with it next")
)]
pub(crate) fn mysql_broke_before_the_tail(first: &str, second: &str) -> bool {
    // A quoted part that starts with the bracket means the text was fine up to its end.
    if first == second {
        return !first.is_empty() && !first.contains("']");
    }
    let Some(open) = first.find('\'') else {
        return false;
    };
    // The server quotes a limited length, so the tail can be cut. It ends the quoted part, and
    // directly after the opening quote it would again mean that nothing before it was wrong.
    [TAIL, &TAIL[..1]].iter().any(|tail| {
        second.match_indices(tail).any(|(at, _)| {
            at > open + 1
                && first.strip_prefix(&second[..at]) == Some(&second[at + tail.len()..])
                && second[at + tail.len()..].starts_with('\'')
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_syntax_error_proves_nothing_ran_only_for_one_statement_that_runs_no_other() {
        for sql in [
            "INSERT INTO t VALUES (1), (1)",
            "INSERT INTO t VALUES (1); -- end; of it\n # and; this\n /* ; */ ",
            "INSERT INTO t VALUES (';', \"a;b\", `c;d`) garbage",
            "INSERT INTO t VALUES ('it\\'s fine') garbage",
            "/*!80000 INSERT */ INTO t VALUES (1)",
            "/*!80000 INSERT */ INTO t VALUES (1) garbage;\n",
            "SET STATEMENT max_statement_time=5 FOR DELETE FROM t WHER a",
            "UPDATE t SET iff = 1 WHER a",
            "IFF x",
            "SELEC 1",
            "UPDAT t SET a=1;",
        ] {
            assert!(mysql_syntax_error_ran_nothing(sql), "{sql}");
        }
        for sql in [
            "CALL p()",
            "/* c */ call p()",
            "/*!50003 CALL p() */",
            "/*M!100100 CALL p() */",
            "SET STATEMENT max_statement_time=5 FOR CALL p()",
            "EXECUTE s",
            "EXECUTE IMMEDIATE 'x'",
            "BEGIN NOT ATOMIC INSERT INTO t VALUES (1); END",
            "BEGIN NOT ATOMIC EXECUTE IMMEDIATE 'x'",
            "IF 1 THEN EXECUTE IMMEDIATE 'x'",
            "IF(1) THEN EXECUTE IMMEDIATE 'x'",
            "CASE 1 WHEN 1 THEN EXECUTE IMMEDIATE 'x'",
            "LOOP EXECUTE IMMEDIATE 'x'",
            "WHILE 1 DO EXECUTE IMMEDIATE 'x'",
            "REPEAT EXECUTE IMMEDIATE 'x'",
            "FOR i IN 1..2 DO EXECUTE IMMEDIATE 'x'",
            "a: LOOP EXECUTE IMMEDIATE 'x'",
            "`a b`: BEGIN NOT ATOMIC EXECUTE IMMEDIATE 'x'",
            "a /* c */ : WHILE 1 DO EXECUTE IMMEDIATE 'x'",
            "INSERT INTO t VALUES (1); SELEC 1",
            "INSERT INTO t VALUES (1);;",
            "INSERT INTO t VALUES (1); 'x'",
            "INSERT INTO t VALUES (1); /*!80000 SELEC */",
            // With NO_BACKSLASH_ESCAPES the string ends before the semicolon.
            "INSERT INTO t VALUES ('\\'); SELEC 1 -- '",
            "SET STATEMENT default_master_connection='\\' FOR CALL p() -- '",
            // The server skips the first comment and runs the second.
            "/*!999999 SELECT */ /*!50003 CALL p() */",
            "/*!999999 SELECT */ /*!50003call p() */",
            "/*!999999 SELECT ' */ /*M!100100 BEGIN NOT ATOMIC DELETE FROM t; PREPARE s FROM 'x'; END */ -- '",
            "/*!999999 SELECT ' */ /*!50003 DELETE FROM t; SELEC 1 */ -- '",
        ] {
            assert!(!mysql_syntax_error_ran_nothing(sql), "{sql}");
        }
    }

    #[test]
    fn the_written_table_is_read_directly_after_the_verb() {
        for (sql, written, schema, table) in [
            ("INSERT INTO nope VALUES (1)", "nope", None, "nope"),
            (
                "insert low_priority ignore nope(a) values (1)",
                "nope",
                None,
                "nope",
            ),
            (
                "INSERT HIGH_PRIORITY INTO `no``pe` () VALUES ()",
                "`no``pe`",
                None,
                "no`pe",
            ),
            (
                "REPLACE INTO db.nope SET a = 1",
                "db.nope",
                Some("db"),
                "nope",
            ),
            (
                "REPLACE LOW_PRIORITY `my db`.`no.pe` VALUES (1)",
                "`my db`.`no.pe`",
                Some("my db"),
                "no.pe",
            ),
            (
                "UPDATE LOW_PRIORITY IGNORE nope AS n SET a = 1",
                "nope",
                None,
                "nope",
            ),
            (
                "DELETE LOW_PRIORITY QUICK IGNORE FROM nope WHERE a = 1;",
                "nope",
                None,
                "nope",
            ),
            ("-- why\nDELETE FROM nope", "nope", None, "nope"),
            (
                "INSERT INTO nope VALUES ('using; it')",
                "nope",
                None,
                "nope",
            ),
            ("INSERT INTO nope VALUES ('a\\nb')", "nope", None, "nope"),
            (
                "INSERT INTO bl\u{e5}b\u{e6}r VALUES (1)",
                "bl\u{e5}b\u{e6}r",
                None,
                "bl\u{e5}b\u{e6}r",
            ),
        ] {
            let want = MissingTarget {
                written,
                schema: schema.map(str::to_owned),
                table: table.to_owned(),
            };
            assert_eq!(mysql_missing_target(sql), Some(want), "{sql}");
        }
    }

    #[test]
    fn a_table_that_may_not_be_the_missing_one_is_never_named() {
        for sql in [
            "INSERT INTO \"nope\" VALUES (1)",
            "WITH a AS (SELECT 1) UPDATE nope SET a = 1",
            "DELETE a FROM nope AS a",
            "DELETE FROM a USING nope AS a",
            "INSERT INTO nope SELECT * FROM a JOIN b USING (id)",
            "UPDATE (nope AS a) SET a = 1",
            "INSERT INTO (nope) VALUES (1)",
            "UPDATE a.b.c SET x = 1",
            "INSERT INTO nope /*!80000 VALUES (1) */",
            "/*M!100100 INSERT */ INTO nope VALUES (1)",
            "INSERT INTO nope VALUES (1); DELETE FROM t",
            "INSERT INTO nope VALUES (1);;",
            // The two readings of the backslash disagree about the second statement.
            "INSERT INTO nope VALUES ('\\'); DELETE FROM t -- ')",
            "INSERT INTO nope VALUES ('a",
            "INSERT INTO nope VALUES (1) /* c",
            "INSERT INTO nope VALUES (1)\0",
            "INSERT INTO",
            "SELECT * FROM nope",
            "CALL nope()",
            "CREATE TABLE nope (a INT)",
            "EXPLAIN INSERT INTO nope VALUES (1)",
        ] {
            assert_eq!(mysql_missing_target(sql), None, "{sql:?}");
        }
    }

    #[test]
    fn the_tail_follows_only_a_text_that_cannot_swallow_it() {
        for (sql, want) in [
            ("UPDAT t SET a=1", "UPDAT t SET a=1\n]"),
            ("UPDAT t SET a=1;", "UPDAT t SET a=1\n]"),
            ("UPDAT t SET a=1 ; ;\n\t", "UPDAT t SET a=1\n]"),
            ("UPDAT t SET a=1 -- x", "UPDAT t SET a=1 -- x\n]"),
            ("UPDAT t SET a=1 # x", "UPDAT t SET a=1 # x\n]"),
            ("UPDAT t SET a='x' /* c */", "UPDAT t SET a='x' /* c */\n]"),
            ("/*!80000 UPDAT */ t", "/*!80000 UPDAT */ t\n]"),
        ] {
            assert_eq!(mysql_unparsable_text(sql).as_deref(), Some(want), "{sql:?}");
        }
        for sql in [
            "UPDAT t SET a='x",
            "UPDAT t SET a=\"x",
            "UPDAT `t SET a=1",
            "UPDAT t SET a=1 /* c",
            "UPDAT t SET a=1 /*!80000 c",
            "UPDAT t SET a=1 /*M! c",
            "UPDAT t\0",
            // Open in one reading of the backslash, closed in the other.
            "UPDAT t SET a='\\'",
        ] {
            assert_eq!(mysql_unparsable_text(sql), None, "{sql:?}");
        }
    }

    #[test]
    fn a_match_needs_the_tail_or_the_same_words_that_stop_before_it() {
        let near = |text: &str, line: u32| {
            format!(
                "You have an error in your SQL syntax; check the manual that corresponds to your \
                 MySQL server version for the right syntax to use near '{text}' at line {line}"
            )
        };
        let long = "x".repeat(80);
        for (first, second) in [
            (near("UPDAT t SET a=1", 1), near("UPDAT t SET a=1\n]", 1)),
            // The server quotes 80 characters, so only the first of the tail may fit.
            (near(&long[1..], 1), near(&format!("{}\n", &long[1..]), 1)),
            (near(&long, 1), near(&long, 1)),
            (
                near("UPDAT t SET a='x'", 3),
                near("UPDAT t SET a='x'\n]", 3),
            ),
        ] {
            assert!(
                mysql_broke_before_the_tail(&first, &second),
                "{first} / {second}"
            );
        }
        for (first, second) in [
            // The text itself was fine up to its end, so something else raised the first error.
            (near("", 1), near("]", 2)),
            (near("", 1), near("\n]", 1)),
            (near("]", 2), near("]", 2)),
            (near("a", 1), near("b", 1)),
            (near("a", 1), near("a\n]", 2)),
            (near("a", 1), near("a]", 1)),
            (near("a\n]", 1), near("a", 1)),
            ("syntax error, unexpected '-'".to_owned(), near("]", 2)),
            (String::new(), String::new()),
        ] {
            assert!(
                !mysql_broke_before_the_tail(&first, &second),
                "{first} / {second}"
            );
        }
    }
    #[test]
    fn a_text_the_server_may_read_on_past_its_seeming_end_proves_nothing() {
        for sql in [
            "INSERT INTO nope .t VALUES (1)",
            "UPDATE nope/* c */.t SET a = 1",
            "UPDATE nope. t SET a = 1",
            "UPDATE nope'x' SET a = 1",
            "INSERT INTO `` VALUES (1)",
        ] {
            assert_eq!(mysql_missing_target(sql), None, "{sql:?}");
        }
        for sql in [
            // A server that runs the comment reads its end mark as part of what is open in it.
            "UPDAT t /*!80000 SET a=' */",
            "UPDAT t /*!80000 SET a='\\'*/",
            "UPDAT t /*!80000 a -- b */",
            "UPDAT t /*!80000 a /* b */",
            "/*!999999 ' */ UPDAT t /*!50003 ' */",
        ] {
            assert_eq!(mysql_unparsable_text(sql), None, "{sql:?}");
        }
        for (first, second) in [
            ("near 'a']b' at line 1", "near 'a']b' at line 1"),
            ("near 'ab' at line 1", "near 'a\n]b' at line 1"),
            ("near 'a' at line 1", "near 'a' at line 1\n]"),
            ("near a at line 1", "near a\n] at line 1"),
        ] {
            assert!(!mysql_broke_before_the_tail(first, second), "{first}");
        }
    }
}
