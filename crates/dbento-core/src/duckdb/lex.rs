//! DuckDB's own reading of a text: how many statements it holds and what the first one is.
//!
//! The tokens come from `duck_lex`; this half judges what running them again would do.

use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};

/// What a statement does when it is run again, told from its first word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lead {
    /// A query without a COPY in it, or an EXPLAIN that runs at most such a query.
    Reads,
    /// SET, RESET, USE, PRAGMA or CALL, whose effect outlives a rolled-back transaction.
    Session,
    /// Every other statement, an unknown one included.
    Other,
}

/// A text as a re-run sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rerun {
    /// The statements DuckDB finds, empty ones left out.
    pub statements: usize,
    /// The first statement's kind; `Other` when there is none.
    pub lead: Lead,
}

/// Reads `sql` as DuckDB would. Never fails: an unterminated quote or comment runs to the end
/// of the text, so DuckDB's own error can still be shown.
pub(crate) fn rerun(sql: &str) -> Rerun {
    let text = strip_unicode_spaces(sql);
    let mut statements = 0;
    let mut tokens = Tokens::new(&text);
    loop {
        let piece = tokens.piece();
        statements += usize::from(piece.code);
        if !piece.ended {
            break;
        }
    }
    Rerun {
        statements,
        lead: lead(Tokens::new(&text)),
    }
}

fn lead(mut tokens: Tokens<'_>) -> Lead {
    let first = tokens.find(|t| *t != Token::Symbol(b';'));
    if first.is_some_and(|t| t.is_word(&["EXPLAIN"])) {
        explained(tokens)
    } else {
        would_run(first, tokens)
    }
}

/// The lead of a statement that runs, from its first token and the `rest`. A CTE's body may be a
/// COPY, whose file a read-only transaction does not stop, so a query holding one is no query.
fn would_run(first: Option<Token<'_>>, rest: Tokens<'_>) -> Lead {
    let lead = first_word(first);
    if lead == Lead::Reads && copies_in_cte(rest) {
        Lead::Other
    } else {
        lead
    }
}

/// Whether `AS [[NOT] MATERIALIZED] ( COPY` stands anywhere, as a CTE's body does. A window over
/// a window named copy reads the same and is taken for one, which only refuses a re-run.
fn copies_in_cte(mut tokens: Tokens<'_>) -> bool {
    while let Some(token) = tokens.next() {
        if !token.is_word(&["AS"]) {
            continue;
        }
        let mut body = tokens
            .clone()
            .skip_while(|t| t.is_word(&["NOT", "MATERIALIZED"]));
        if body.next() == Some(Token::Symbol(b'('))
            && body.next().is_some_and(|t| t.is_word(&["COPY"]))
        {
            return true;
        }
    }
    false
}

fn first_word(token: Option<Token<'_>>) -> Lead {
    let Some(token) = token else {
        return Lead::Other;
    };
    let reads = [
        "SELECT",
        "FROM",
        "WITH",
        "VALUES",
        "TABLE",
        "SHOW",
        "DESCRIBE",
        "DESC",
        "SUMMARIZE",
        "PIVOT",
        "PIVOT_WIDER",
        "UNPIVOT",
        "PIVOT_LONGER",
    ];
    if token == Token::Symbol(b'(') || token.is_word(&reads) {
        Lead::Reads
    } else if token.is_word(&["SET", "RESET", "USE", "PRAGMA", "CALL"]) {
        Lead::Session
    } else {
        Lead::Other
    }
}

const ANALYZE: &[&str] = &["ANALYZE", "ANALYSE"];

/// The lead of an EXPLAIN whose keyword is already taken from `tokens`: only ANALYZE, as a word
/// or as an option of any value, runs the statement, so only then does that statement decide.
/// A PIVOT runs a query for its columns even when only explained, and its CTEs with it.
fn explained(mut tokens: Tokens<'_>) -> Lead {
    if analyzes(&mut tokens) {
        would_run(tokens.next(), tokens)
    } else if copies_in_cte(tokens.clone()) && has_pivot(tokens) {
        Lead::Other
    } else {
        Lead::Reads
    }
}

fn has_pivot(mut tokens: Tokens<'_>) -> bool {
    tokens.any(|t| t.is_word(&["PIVOT", "PIVOT_WIDER"]))
}

/// Whether `sql` holds a PIVOT, whose source runs while the statement is only prepared.
pub(crate) fn pivots(sql: &str) -> bool {
    has_pivot(Tokens::new(&strip_unicode_spaces(sql)))
}

/// What to explain to see what running a statement would do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Planned {
    /// The text from this byte on: all of it, or the statement an EXPLAIN ANALYZE runs.
    From(usize),
    /// Nothing: a plain EXPLAIN does not run its statement.
    Nothing,
    /// The analyzed statement would read otherwise when it stands alone.
    Unclear,
}

/// What to explain to see what running the one statement of `sql` would do.
pub(crate) fn planned(sql: &str) -> Planned {
    let text = strip_unicode_spaces(sql);
    let mut tokens = Tokens::new(&text);
    let first = tokens.find(|t| *t != Token::Symbol(b';'));
    if !first.is_some_and(|t| t.is_word(&["EXPLAIN"])) {
        return Planned::From(0);
    }
    if !analyzes(&mut tokens) {
        return Planned::Nothing;
    }
    // DuckDB strips by the quotes before a space, which the part alone no longer has.
    let rest = tokens.rest();
    let start = text.len() - rest.len();
    match sql.get(start..) {
        Some(alone) if *strip_unicode_spaces(alone) == *rest => Planned::From(start),
        Some(_) | None => Planned::Unclear,
    }
}

/// Takes what stands between an EXPLAIN and its statement, and says whether ANALYZE is there.
fn analyzes(tokens: &mut Tokens<'_>) -> bool {
    let mut ahead = tokens.clone();
    let mut analyze = ahead.next().is_some_and(|t| t.is_word(ANALYZE));
    if analyze {
        *tokens = ahead;
    }
    // A parenthesis opens either the options or a query; no query starts with an option's name.
    let mut ahead = tokens.clone();
    if ahead.next() == Some(Token::Symbol(b'('))
        && ahead
            .clone()
            .next()
            .is_some_and(|t| t.is_name(ANALYZE) || t.is_name(&["FORMAT", "SQL"]))
    {
        analyze |= options_analyze(&mut ahead);
        *tokens = ahead;
    }
    analyze
}

/// Takes an option group up to its closing parenthesis and says whether ANALYZE is one of them.
fn options_analyze(tokens: &mut Tokens<'_>) -> bool {
    let mut analyze = false;
    let mut depth = 1usize;
    let mut at_name = true;
    for token in tokens {
        analyze |= at_name && token.is_name(ANALYZE);
        match token {
            Token::Symbol(b'(' | b'[' | b'{') => depth += 1,
            Token::Symbol(b')' | b']' | b'}') => depth -= 1,
            Token::Symbol(_) | Token::Word(_) | Token::Quoted(_) | Token::Literal => {}
        }
        if depth == 0 {
            break;
        }
        at_name = depth == 1 && token == Token::Symbol(b',');
    }
    analyze
}

impl Token<'_> {
    /// Whether this is one of the keywords `words`; a quoted name never is.
    fn is_word(self, words: &[&str]) -> bool {
        matches!(self, Token::Word(w) if any_is(words, w))
    }

    /// Whether this names one of `words`, quoted or not.
    fn is_name(self, words: &[&str]) -> bool {
        matches!(self, Token::Word(w) | Token::Quoted(w) if any_is(words, w))
    }
}

fn any_is(words: &[&str], text: &[u8]) -> bool {
    words
        .iter()
        .any(|w| w.as_bytes().eq_ignore_ascii_case(text))
}

#[cfg(test)]
mod tests {
    use super::{Lead, Planned, pivots, planned, rerun};

    /// Every text with another count or lead than its row says.
    fn wrong(table: &[(&str, usize, Lead)]) -> Vec<String> {
        table
            .iter()
            .filter_map(|&(sql, statements, lead)| {
                let got = rerun(sql);
                ((got.statements, got.lead) != (statements, lead))
                    .then(|| format!("{sql:?}: {got:?}, not {statements} {lead:?}"))
            })
            .collect()
    }

    #[test]
    fn a_semicolon_counts_only_where_duckdb_ends_a_statement() {
        let table: &[(&str, usize)] = &[
            ("SELECT 1", 1),
            (";; SELECT 1 ;; -- end\n; /* ; */ ;", 1),
            ("SELECT 1; SELECT 2", 2),
            ("SELECT 1; SELECT 2; SELECT 3;", 3),
            ("SELECT ';', 'it''s;'", 1),
            ("SELECT '\\'; SELECT 2", 2),
            ("SELECT E'\\';' ; SELECT 2", 2),
            ("SELECT e'a\\';b'", 1),
            ("SELECT x'\\'; SELECT 2", 2),
            ("SELECT \"a;\"\"b;\"", 1),
            ("SELECT 1 AS `;``;`", 1),
            ("SELECT 1 AS `'`; PRAGMA threads=2; SELECT 2 AS `'`", 3),
            ("SELECT a`;`", 1),
            ("SELECT $$;$$", 1),
            ("SELECT $a$ $$ ; $b$ $a$", 1),
            ("SELECT $\u{e9}$;$\u{e9}$", 1),
            ("SELECT $1; SELECT $a; SELECT $", 3),
            ("SELECT $1$;$1$", 2),
            ("SELECT a$$; SELECT b$$", 2),
            ("SELECT 1$$;$$", 1),
            ("SELECT 1e5$$;$$", 1),
            ("SELECT 1_0$$;$$", 1),
            ("SELECT 1a$$; SELECT 2$$", 2),
            ("SELECT 1e'\\';'", 1),
            ("SELECT .5e'\\';'", 1),
            ("SELECT t.e'\\';'", 1),
            ("SELECT 1 -- ;\n; SELECT 2", 2),
            ("SELECT 1 -- a\r; SELECT 2", 2),
            ("SELECT 1+--;\n2", 1),
            ("SELECT /* /* ; */ ; */ 1", 1),
            ("SELECT 1 /*/ ; */", 1),
            ("SELECT 2*/* ; */1", 1),
            ("SELECT 'open; SELECT 2", 1),
            ("SELECT \"", 1),
            ("SELECT /* open; SELECT 2", 1),
            ("SELECT $$ open; SELECT 2", 1),
        ];
        let table: Vec<_> = table.iter().map(|&(s, n)| (s, n, Lead::Reads)).collect();
        let wrong = wrong(&table);
        assert!(wrong.is_empty(), "{wrong:#?}");
        for blank in ["", " \n", ";", "-- a", "/* a", "\u{a0} "] {
            assert_eq!(rerun(blank).statements, 0, "{blank:?}");
        }
    }

    #[test]
    fn the_first_word_decides_and_a_quoted_name_is_no_keyword() {
        use Lead::{Other, Reads, Session};
        let reads = "( select FROM With VALUES TABLE SHOW DESCRIBE DESC SUMMARIZE PIVOT \
            PIVOT_WIDER UNPIVOT PIVOT_LONGER";
        let session = "SET reset USE Pragma CALL";
        let other = "INSERT COPY BEGIN ATTACH CREATE FORCE SELECTED 1 'SELECT' \"SELECT\" `SET`";
        for (words, want) in [(reads, Reads), (session, Session), (other, Other)] {
            for word in words.split_whitespace() {
                assert_eq!(rerun(&format!("{word} x")).lead, want, "{word}");
            }
        }
        let table = [
            ("; /* /* */ */ -- a\n PRAGMA threads=2", 1, Session),
            ("SET/**/threads=2", 1, Session),
            ("SELECT'a'", 1, Reads),
            ("PRAGMA a; SELECT 1", 2, Session),
        ];
        let wrong = wrong(&table);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_space_duckdb_strips_never_hides_the_first_word() {
        let spaces = [
            '\t', '\n', '\u{b}', '\u{c}', '\r', ' ', '\u{a0}', '\u{2000}', '\u{200b}', '\u{202f}',
            '\u{205f}', '\u{2060}', '\u{3000}', '\u{feff}',
        ];
        for space in spaces {
            let sql = format!("{space}USE{space}other");
            assert_eq!(rerun(&sql).lead, Lead::Session, "{space:?}");
        }
        // DuckDB strips neither of these, so each is part of the word and no keyword is read.
        for kept in ["\u{1680}USE other", "/* ' */ \u{a0}USE other"] {
            assert_eq!(rerun(kept).lead, Lead::Other, "{kept:?}");
        }
        // An unstripped space joins the name to the dollars, which then quote nothing.
        let table = [
            ("SELECT 1 AS a\u{a0}$$;$$", 1, Lead::Reads),
            ("SELECT /* ' */ 1 AS a\u{a0}$$;b$$", 2, Lead::Reads),
            (
                "SELECT '\u{a0}', $$\u{a0};$$, $a$\u{a0};$a$ -- \u{a0}\n",
                1,
                Lead::Reads,
            ),
        ];
        let wrong = wrong(&table);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_explain_is_its_statement_only_when_it_analyzes() {
        use Lead::{Other, Reads, Session};
        let table = [
            ("EXPLAIN SET threads=2", 1, Reads),
            ("EXPLAIN INSERT INTO t VALUES (1)", 1, Reads),
            ("EXPLAIN (SELECT 1)", 1, Reads),
            ("EXPLAIN (FORMAT json) SET threads=2", 1, Reads),
            ("EXPLAIN (FORMAT analyze) SET threads=2", 1, Reads),
            ("EXPLAIN (SQL) SELECT 1", 1, Reads),
            ("EXPLAIN ANALYZE SELECT 1", 1, Reads),
            ("EXPLAIN ANALYZE (SELECT 1)", 1, Reads),
            ("EXPLAIN ANALYZE (FORMAT json) SELECT 1", 1, Reads),
            ("EXPLAIN (ANALYZE) (SELECT 1)", 1, Reads),
            ("explain analyse set threads=2", 1, Session),
            ("EXPLAIN/**/ANALYZE PRAGMA threads=2", 1, Session),
            ("EXPLAIN ANALYZE (FORMAT json) SET threads=2", 1, Session),
            ("EXPLAIN (ANALYZE) SET threads=2", 1, Session),
            ("EXPLAIN (ANALYZE false) SET threads=2", 1, Session),
            ("EXPLAIN (FORMAT json, ANALYZE) SET threads=2", 1, Session),
            (
                "EXPLAIN (FORMAT f(1, 2), analyse 1) SET threads=2",
                1,
                Session,
            ),
            ("EXPLAIN (\"Analyze\") SET threads=2", 1, Session),
            ("EXPLAIN (`format` json, `analyze`) CALL f()", 1, Session),
            ("EXPLAIN ANALYZE COPY t TO 'f'", 1, Other),
            ("EXPLAIN ANALYZE INSERT INTO t VALUES (1)", 1, Other),
            ("EXPLAIN ANALYZE", 1, Other),
        ];
        let wrong = wrong(&table);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_analyzed_statement_is_planned_from_where_it_starts() {
        let table = [
            ("FROM v", "FROM v"),
            ("\u{feff}FROM v", "\u{feff}FROM v"),
            ("EXPLAIN ANALYZE FROM v", " FROM v"),
            ("EXPLAIN ANALYZE(FROM v)", "(FROM v)"),
            ("/* a */ explain (FORMAT json, ANALYZE) FROM v", " FROM v"),
            ("EXPLAIN ANALYZE (FORMAT json) (FROM v)", " (FROM v)"),
            ("EXPLAIN ANALYZE\u{a0}FROM\u{a0}v", "\u{a0}FROM\u{a0}v"),
            ("EXPLAIN ANALYZE SELECT '\u{a0}'", " SELECT '\u{a0}'"),
        ];
        for (sql, want) in table {
            let start = sql.len() - want.len();
            assert_eq!(planned(sql), Planned::From(start), "{sql:?}");
            assert!(sql.ends_with(want), "{sql:?}");
        }
        for sql in [
            "EXPLAIN FROM v",
            "EXPLAIN (FORMAT json) FROM v",
            "EXPLAIN (FROM v)",
        ] {
            assert_eq!(planned(sql), Planned::Nothing, "{sql:?}");
        }
        let hidden = "EXPLAIN /* ' */ ANALYZE FROM\u{a0}vv";
        assert_eq!(planned(hidden), Planned::Unclear);
    }

    #[test]
    fn a_pivot_is_found_anywhere_but_in_a_quote() {
        for sql in [
            "PIVOT t ON a",
            "FROM (FROM t pivot_wider (x))",
            "EXPLAIN PIVOT t ON a",
        ] {
            assert!(pivots(sql), "{sql}");
        }
        for sql in [
            "UNPIVOT t ON a",
            "SELECT 'PIVOT', \"PIVOT\"",
            "FROM t -- PIVOT",
        ] {
            assert!(!pivots(sql), "{sql}");
        }
    }

    #[test]
    fn a_copy_that_is_a_cte_body_is_no_query() {
        use Lead::{Other, Reads};
        let table = [
            ("WITH c AS (COPY t TO 'f') FROM c", 1, Other),
            (
                "WITH c(a) as/**/materialized ( copy t TO 'f') FROM c",
                1,
                Other,
            ),
            (
                "WITH c AS NOT MATERIALIZED (COPY t TO 'f') FROM c",
                1,
                Other,
            ),
            (
                "WITH b AS (SELECT 1), c AS (COPY t TO 'f') FROM c",
                1,
                Other,
            ),
            ("(WITH c AS (COPY t TO 'f') FROM c)", 1, Other),
            ("FROM (WITH c AS (COPY t TO 'f') FROM c)", 1, Other),
            ("EXPLAIN ANALYZE WITH c AS (COPY t TO 'f') FROM c", 1, Other),
            (
                "EXPLAIN (ANALYZE) (WITH c AS (COPY t TO 'f') FROM c)",
                1,
                Other,
            ),
            ("EXPLAIN WITH c AS (COPY t TO 'f') FROM c", 1, Reads),
            ("EXPLAIN WITH c AS (COPY t TO 'f') PIVOT t ON a", 1, Other),
            (
                "EXPLAIN WITH c AS (COPY t TO 'f') pivot_wider t ON a",
                1,
                Other,
            ),
            (
                "EXPLAIN PIVOT (WITH c AS (COPY t TO 'f') FROM c) ON a",
                1,
                Other,
            ),
            ("EXPLAIN FROM t PIVOT (count(*) FOR a IN e)", 1, Reads),
            ("EXPLAIN WITH c AS (COPY t TO 'f') UNPIVOT t ON a", 1, Reads),
            ("EXPLAIN WITH c AS (SELECT 1) PIVOT t ON a", 1, Reads),
            ("SELECT copy, f(copy), (copy + 1) AS x FROM t", 1, Reads),
            ("SELECT 1 AS copy, 'AS (COPY' FROM copy", 1, Reads),
            ("WITH copy AS (SELECT copy FROM t) FROM copy", 1, Reads),
            ("WITH c AS (SELECT 1 -- AS (COPY\n) FROM c", 1, Reads),
        ];
        let wrong = wrong(&table);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
