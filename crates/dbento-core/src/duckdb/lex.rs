//! DuckDB's own reading of a text: how many statements it holds and what the first one is.
//!
//! DuckDB splits a text with its own tokenizer, which differs from the Postgres lexer on nested
//! comments, backticks, numbers and Unicode spaces. This is a port of the boundaries alone:
//! `Parser::StripUnicodeSpaces`, then `Tokenizer::TokenizeInputInternal`.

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
    let text = strip_unicode_spaces(sql.as_bytes());
    let mut statements = 0;
    let mut inside = false;
    for token in Tokens::new(&text) {
        let ends = token == Token::Symbol(b';');
        if !ends && !inside {
            statements += 1;
        }
        inside = !ends;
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
    let mut analyze = false;
    let mut next = tokens.next();
    if next.is_some_and(|t| t.is_word(ANALYZE)) {
        analyze = true;
        next = tokens.next();
    }
    // A parenthesis opens either the options or a query; no query starts with an option's name.
    let opens_options = next == Some(Token::Symbol(b'('))
        && tokens
            .clone()
            .next()
            .is_some_and(|t| t.is_name(ANALYZE) || t.is_name(&["FORMAT", "SQL"]));
    if opens_options {
        analyze |= options_analyze(&mut tokens);
        next = tokens.next();
    }
    if analyze {
        would_run(next, tokens)
    } else if copies_in_cte(tokens.clone())
        && next
            .into_iter()
            .chain(tokens)
            .any(|t| t.is_word(&["PIVOT", "PIVOT_WIDER"]))
    {
        Lead::Other
    } else {
        Lead::Reads
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    /// A keyword or a bare name.
    Word(&'a [u8]),
    /// A quoted name, without its quotes.
    Quoted(&'a [u8]),
    /// A string or a number.
    Literal,
    /// One byte of punctuation; an operator of several bytes is several of these.
    Symbol(u8),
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

/// The tokens of a text whose Unicode spaces are already stripped; comments are skipped.
#[derive(Clone)]
struct Tokens<'a> {
    text: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        loop {
            let c = self.at(self.pos)?;
            let next = self.at(self.pos + 1);
            return Some(match c {
                b'-' if next == Some(b'-') => {
                    self.line_comment();
                    continue;
                }
                b'/' if next == Some(b'*') => {
                    self.block_comment();
                    continue;
                }
                _ if is_space(c) => {
                    self.pos += 1;
                    continue;
                }
                b'\'' => self.string(1, false),
                b'E' | b'e' if next == Some(b'\'') => self.string(2, true),
                b'N' | b'n' | b'X' | b'x' | b'B' | b'b' if next == Some(b'\'') => {
                    self.string(2, false)
                }
                b'"' | b'`' => self.quoted(c),
                b'$' => self.dollar(),
                b'0'..=b'9' => self.number(),
                b'.' if next.is_some_and(|n| n.is_ascii_digit()) => self.number(),
                _ if is_symbol(c) => {
                    self.pos += 1;
                    Token::Symbol(c)
                }
                _ => self.word(),
            });
        }
    }
}

impl<'a> Tokens<'a> {
    fn new(text: &'a [u8]) -> Self {
        Tokens { text, pos: 0 }
    }

    fn at(&self, pos: usize) -> Option<u8> {
        self.text.get(pos).copied()
    }

    /// The first position from `from` on whose byte `stop` accepts, or the end of the text.
    fn find_from(&self, from: usize, stop: impl Fn(u8) -> bool) -> usize {
        let mut pos = from;
        while self.at(pos).is_some_and(|c| !stop(c)) {
            pos += 1;
        }
        pos
    }

    fn line_comment(&mut self) {
        self.pos = self.find_from(self.pos, |c| matches!(c, b'\n' | b'\r'));
    }

    fn block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1usize;
        while depth > 0
            && let Some(c) = self.at(self.pos)
        {
            match (c, self.at(self.pos + 1)) {
                (b'/', Some(b'*')) => {
                    depth += 1;
                    self.pos += 2;
                }
                (b'*', Some(b'/')) => {
                    depth -= 1;
                    self.pos += 2;
                }
                _ => self.pos += 1,
            }
        }
    }

    /// Moves past the closing `quote` from `self.pos` on; a doubled one stays inside, and so
    /// does whatever a backslash precedes when `escapes`.
    fn close_quote(&mut self, quote: u8, escapes: bool) {
        while let Some(c) = self.at(self.pos) {
            let next = self.at(self.pos + 1);
            if (escapes && c == b'\\' && next.is_some()) || (c == quote && next == Some(quote)) {
                self.pos += 2;
            } else {
                self.pos += 1;
                if c == quote {
                    return;
                }
            }
        }
    }

    /// A string whose text starts `open` bytes on.
    fn string(&mut self, open: usize, escapes: bool) -> Token<'a> {
        self.pos += open;
        self.close_quote(b'\'', escapes);
        Token::Literal
    }

    fn quoted(&mut self, quote: u8) -> Token<'a> {
        let start = self.pos + 1;
        self.pos = start;
        self.close_quote(quote, false);
        // An unterminated name can end before its closing quote would, so the range is checked.
        Token::Quoted(self.text.get(start..self.pos - 1).unwrap_or_default())
    }

    /// `$tag$ ... $tag$`, or the bare `$` of a parameter.
    fn dollar(&mut self) -> Token<'a> {
        let end = self.find_from(self.pos + 1, |c| !is_tag(c));
        let numbered = self.at(self.pos + 1).is_some_and(|c| c.is_ascii_digit());
        if numbered || self.at(end) != Some(b'$') {
            self.pos += 1;
            return Token::Symbol(b'$');
        }
        let marker = &self.text[self.pos..=end];
        let body = &self.text[end + 1..];
        self.pos = body
            .windows(marker.len())
            .position(|w| w == marker)
            .map_or(self.text.len(), |at| end + 1 + at + marker.len());
        Token::Literal
    }

    /// A number, given back up to its last digit or point when what follows is not part of it:
    /// `1a` is `1` and `a`, and `1e'x'` is `1` and the escape string `e'x'`.
    fn number(&mut self) -> Token<'a> {
        let start = self.pos;
        let digit = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_digit());
        let exponent = |c: u8| matches!(c, b'e' | b'E');
        let mut pos = start + 1;
        while let Some(c) = self.at(pos) {
            let before = self.text[pos - 1];
            let goes_on = match c {
                b'0'..=b'9' | b'.' => true,
                b'_' => before.is_ascii_digit() && digit(self.at(pos + 1)),
                b'e' | b'E' => {
                    !exponent(before) && (digit(self.at(start)) || before.is_ascii_digit())
                }
                b'+' | b'-' => exponent(before),
                _ => false,
            };
            if !goes_on {
                while !matches!(self.text[pos - 1], b'0'..=b'9' | b'.') {
                    pos -= 1;
                }
                break;
            }
            pos += 1;
        }
        self.pos = pos;
        Token::Literal
    }

    fn word(&mut self) -> Token<'a> {
        let start = self.pos;
        self.pos = self.find_from(start, |c| c != b'$' && (is_symbol(c) || is_space(c)));
        Token::Word(&self.text[start..self.pos])
    }
}

/// The ASCII spaces, the vertical tab among them, which `is_ascii_whitespace` leaves out.
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t'..=b'\r')
}

fn is_symbol(c: u8) -> bool {
    c.is_ascii_punctuation() && c != b'_'
}

fn is_tag(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || !c.is_ascii()
}

/// `text` with the Unicode spaces DuckDB strips turned into ASCII ones, byte for byte. DuckDB
/// does this before it reads tokens, by simpler rules that know no block comment, backtick or
/// escape string; the same rules are kept so that the same spaces are missed.
fn strip_unicode_spaces(text: &[u8]) -> Vec<u8> {
    let mut out = text.to_vec();
    let mut pos = 0;
    // The last two bytes are never looked at.
    while let Some(&[a, b, c]) = text.get(pos..pos + 3) {
        let width = match [a, b, c] {
            [0xC2, 0xA0, _] => 2,
            [0xE2, 0x80, 0x80..=0x8B | 0xAF]
            | [0xE2, 0x81, 0x9F | 0xA0]
            | [0xE3, 0x80, 0x80]
            | [0xEF, 0xBB, 0xBF] => 3,
            _ => 0,
        };
        out[pos..pos + width].fill(b' ');
        pos = match a {
            b'"' | b'\'' => after_quote(text, pos + 1, a),
            b'$' if b == b'$' || (is_tag(b) && !b.is_ascii_digit()) => after_dollar(text, pos + 1),
            b'-' if b == b'-' => text[pos..]
                .iter()
                .position(|c| matches!(c, b'\n' | b'\r'))
                .map_or(text.len(), |at| pos + at),
            _ => pos + 1,
        };
    }
    out
}

/// Where stripping resumes after a quote whose text starts at `pos`.
fn after_quote(text: &[u8], mut pos: usize, quote: u8) -> usize {
    while let Some(&[c, next]) = text.get(pos..pos + 2) {
        match (c == quote, next == quote) {
            (true, true) => pos += 2,
            (true, false) => return pos + 1,
            (false, _) => pos += 1,
        }
    }
    text.len()
}

/// Where stripping resumes after a `$` whose tag starts at `start`: at the last `$` of the
/// closing marker, or at the byte that shows there is no tag.
fn after_dollar(text: &[u8], start: usize) -> usize {
    let mut end = start;
    while text.get(end).is_some_and(|&c| is_tag(c)) {
        end += 1;
    }
    if end + 2 >= text.len() {
        return text.len();
    }
    if text[end] != b'$' {
        return end;
    }
    // The search starts at the opening marker's own last `$`, as DuckDB's does.
    let marker = &text[start - 1..=end];
    text[end..]
        .windows(marker.len())
        .position(|w| w == marker)
        .map_or(text.len(), |at| end + at + marker.len() - 1)
}

#[cfg(test)]
mod tests {
    use super::{Lead, rerun};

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
