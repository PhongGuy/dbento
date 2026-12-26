//! DuckDB's own reading of a text: how many statements it holds, what they do, and what the
//! first one is.
//!
//! The tokens come from `duck_lex`; this half judges what running them, or running them again,
//! would do, and what they answer with.

use crate::classify::merge::{MergeToken, Merges};
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};
use crate::session::{Unguarded, Writes};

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
    tokens.any(is_pivot)
}

fn is_pivot(token: Token<'_>) -> bool {
    token.is_word(&["PIVOT", "PIVOT_WIDER"])
}

/// Whether `sql` holds a PIVOT, whose source runs while the statement is only prepared.
pub(crate) fn pivots(sql: &str) -> bool {
    has_pivot(Tokens::new(&strip_unicode_spaces(sql)))
}

/// What DuckDB's own tokens say a text does.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reading {
    /// `Yes` when a verb that writes data runs, `Unknown` when the text is not known to read.
    pub writes: Writes,
    /// Each kind of unguarded change that runs, once.
    pub unguarded: Vec<Unguarded>,
    /// The statement itself begins or ends a transaction.
    pub transaction_control: bool,
}

/// Reads what `sql` does as DuckDB would run it. A verb counts only where a statement starts;
/// anywhere else it is a name.
pub(crate) fn reading(sql: &str) -> Reading {
    let text = strip_unicode_spaces(sql);
    let mut scan = Scan::default();
    let mut tokens = Tokens::new(&text);
    while let Some(token) = tokens.next() {
        scan.take(token, &mut tokens);
    }
    scan.end_statement();
    let first = Tokens::new(&text).find(|t| *t != Token::Symbol(b';'));
    let writes = if scan.writes {
        Writes::Yes
    } else if first.is_some() && lead(Tokens::new(&text)) != Lead::Reads {
        Writes::Unknown
    } else {
        Writes::No
    };
    Reading {
        writes,
        unguarded: scan.unguarded,
        transaction_control: scan.transaction_control,
    }
}

/// What a statement answers with once it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// How many rows it wrote.
    Count,
    /// Nothing but that it ran.
    Done,
    /// Rows, whatever their columns are named; also when that is all that can be told.
    Rows,
}

/// What the first statement of `sql` answers with, told from its main verb: past a WITH and its
/// CTEs, while a PREPARE and an EXPLAIN answer for themselves. A write with a RETURNING clause of
/// its own answers with rows; one inside a CTE or another bracket changes nothing.
pub(crate) fn answer(sql: &str) -> Answer {
    let text = strip_unicode_spaces(sql);
    let scan = first_statement(&text);
    match scan.main {
        Some(Answer::Count) if scan.returning => Answer::Rows,
        Some(answer) => answer,
        None => Answer::Rows,
    }
}

/// The scan of the first statement of a stripped `text`.
fn first_statement(text: &[u8]) -> Scan<'_> {
    let mut scan = Scan::default();
    let mut tokens = Tokens::new(text);
    while let Some(token) = tokens.next() {
        if token == Token::Symbol(b';') && scan.main.is_some() {
            break;
        }
        scan.take(token, &mut tokens);
    }
    scan.end_statement();
    scan
}

/// Whether `sql` is a query over a write in its WITH that DuckDB may save only once the rows are
/// read to their end. One such write is enough: whether the others make DuckDB finish the
/// statement first depends on the order it binds them in, and reading a finished result on is
/// harmless. An EXPLAIN, EXECUTE or CALL is finished before its first row.
pub(crate) fn writes_as_read(sql: &str) -> bool {
    let text = strip_unicode_spaces(sql);
    let scan = first_statement(&text);
    scan.query && scan.cte.any && (scan.cte.returning || (scan.cte.copy && returns_files(&text)))
}

/// Whether a stop of `sql`, a query over writes in its WITH, surely undoes them all. A PIVOT may
/// run them before its first row, a COPY leaves its file, and a write without a RETURNING can
/// make DuckDB finish the statement first.
pub(crate) fn stop_undoes(sql: &str) -> bool {
    let text = strip_unicode_spaces(sql);
    let scan = first_statement(&text);
    scan.query
        && scan.cte.any
        && !(scan.cte.silent || scan.cte.copy)
        && !has_pivot(Tokens::new(&text))
}

/// Whether an option that makes a COPY answer with rows is named anywhere.
fn returns_files(text: &[u8]) -> bool {
    let option = b"RETURN_";
    Tokens::new(text).any(|t| match t {
        Token::Word(w) | Token::Quoted(w) => w
            .get(..option.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(option)),
        Token::Literal | Token::Symbol(_) => false,
    })
}

/// Whether `sql` calls `nextval` or `setval` in its own text; a view or a macro can hide one.
pub(crate) fn moves_sequence(sql: &str) -> bool {
    let text = strip_unicode_spaces(sql);
    let mut called = false;
    Tokens::new(&text).any(|t| {
        let moves = called && t == Token::Symbol(b'(');
        called = t.is_name(&["NEXTVAL", "SETVAL"]);
        moves
    })
}

/// Whether DuckDB's first word of `sql` is COMMIT, or END, which means the same.
pub(crate) fn commits(sql: &str) -> bool {
    Tokens::new(&strip_unicode_spaces(sql))
        .find(|t| *t != Token::Symbol(b';'))
        .is_some_and(|t| t.is_word(&["COMMIT", "END"]))
}

/// What a statement that starts with `verb` answers with when it has no RETURNING.
fn verb_answer(verb: Token<'_>) -> Answer {
    if verb.is_word(&["INSERT", "UPDATE", "DELETE", "MERGE", "COPY"]) {
        Answer::Count
    } else if first_word(Some(verb)) == Lead::Reads
        || verb.is_word(&["EXPLAIN", "PRAGMA", "CALL", "EXECUTE"])
    {
        Answer::Rows
    } else {
        Answer::Done
    }
}

/// Where a bracket's content, or the text outside all of them, stands.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum At {
    /// The next token starts a statement.
    #[default]
    Start,
    /// Just inside a bracket that is no CTE's body, where only a WITH leads to a statement.
    Bracket,
    /// In a PREPARE, before the AS its statement follows.
    Prepare,
    /// Among the CTEs of a WITH.
    With,
    /// After a closing parenthesis among them: the statement starts here unless they go on.
    AfterCte,
    /// Inside a statement, where a verb is a name.
    Within,
}

/// What one bracket holds so far.
#[derive(Clone, Copy, Default)]
struct Frame {
    at: At,
    /// Under a plain EXPLAIN, so what runs here does so only for a PIVOT.
    explained: bool,
    /// The plain EXPLAIN is of this very statement, which even a PIVOT leaves unrun.
    idle: bool,
    /// Under a PREPARE of this frame, so its verb is not the one that runs now.
    prepared: bool,
    /// The UPDATE or DELETE whose WHERE has not been seen.
    open: Option<Unguarded>,
    /// A CTE's write that has shown no RETURNING of its own.
    silent: bool,
}

/// The writes that run in the CTEs of a statement.
#[derive(Default)]
struct CteWrites {
    any: bool,
    copy: bool,
    /// One has a RETURNING of its own.
    returning: bool,
    /// One has none.
    silent: bool,
}

/// What the token before says about the one after it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Before {
    #[default]
    Other,
    /// `.` or `$`, which make any word a name.
    Name,
    /// The keyword AS, which makes a WHERE a name and may open a CTE's body.
    As,
    /// NOT or MATERIALIZED on the way from AS to a CTE's body.
    Materialized,
}

/// The findings of a statement that count only once a PIVOT is seen in it.
#[derive(Default)]
struct Explained {
    pivot: bool,
    writes: bool,
    unguarded: Vec<Unguarded>,
}

/// One pass over the tokens, with the open brackets on an explicit stack.
#[derive(Default)]
struct Scan<'a> {
    base: Frame,
    nested: Vec<Frame>,
    before: Before,
    explained: Explained,
    merges: Merges<'a>,
    writes: bool,
    unguarded: Vec<Unguarded>,
    transaction_control: bool,
    /// The answer of the first verb outside all brackets, a WITH left out.
    main: Option<Answer>,
    /// A RETURNING clause stood outside all brackets.
    returning: bool,
    /// That first verb is a query's.
    query: bool,
    cte: CteWrites,
}

impl<'a> Scan<'a> {
    fn take(&mut self, token: Token<'a>, rest: &mut Tokens<'_>) {
        // Told at the branch's own verb, while the bracket the MERGE stands in is still the top.
        if self.merges.take(match token {
            Token::Word(word) => MergeToken::Word(word),
            Token::Quoted(name) => MergeToken::Quoted(name),
            Token::Symbol(b) => MergeToken::Symbol(b),
            Token::Literal => MergeToken::Other,
        }) {
            self.found(Unguarded::MergeWithoutCondition);
        }
        if token == Token::Symbol(b';') {
            self.end_statement();
            return;
        }
        let before = std::mem::take(&mut self.before);
        // A word after a dot or a dollar is a name, whatever it spells.
        let is = |words: &[&str]| before != Before::Name && token.is_word(words);
        self.explained.pivot |= is_pivot(token);
        let at = self.top().at;
        match at {
            At::AfterCte if token == Token::Symbol(b',') || is(&["AS", "USING"]) => {
                self.top().at = At::With;
            }
            At::Start | At::AfterCte => self.start(token, rest),
            At::Bracket if is(&["WITH"]) => self.top().at = At::With,
            At::Bracket => self.top().at = At::Within,
            At::Prepare if is(&["AS"]) => self.top().at = At::Start,
            At::Within if before != Before::As && is(&["WHERE"]) => self.top().open = None,
            At::Within if before != Before::As && is(&["RETURNING"]) => {
                self.returning |= self.nested.is_empty();
                self.cte.returning |= std::mem::take(&mut self.top().silent);
                self.close_verb();
            }
            At::Prepare | At::With | At::Within => {}
        }
        self.before = match token {
            Token::Symbol(b'(' | b'[' | b'{') => {
                let body = token == Token::Symbol(b'(')
                    && matches!(before, Before::As | Before::Materialized);
                self.push(body);
                Before::Other
            }
            Token::Symbol(b')' | b']' | b'}') => {
                self.pop(token == Token::Symbol(b')'));
                Before::Other
            }
            Token::Symbol(b'.' | b'$') => Before::Name,
            Token::Word(_) if is(&["AS"]) => Before::As,
            Token::Word(_)
                if matches!(before, Before::As | Before::Materialized)
                    && is(&["NOT", "MATERIALIZED"]) =>
            {
                Before::Materialized
            }
            Token::Symbol(_) | Token::Word(_) | Token::Quoted(_) | Token::Literal => Before::Other,
        };
    }

    fn top(&mut self) -> &mut Frame {
        self.nested.last_mut().unwrap_or(&mut self.base)
    }

    /// Reads the token a statement starts with; an EXPLAIN takes its options from `rest`.
    fn start(&mut self, token: Token<'_>, rest: &mut Tokens<'_>) {
        let outer = self.nested.is_empty();
        if outer && !token.is_word(&["WITH"]) && self.main.is_none() {
            self.main = Some(verb_answer(token));
            self.query = first_word(Some(token)) == Lead::Reads;
        }
        let frame = self.top();
        frame.at = At::Within;
        if token.is_word(&["EXPLAIN"]) {
            let plain = !analyzes(rest);
            frame.explained |= plain;
            frame.idle |= plain;
            frame.at = At::Start;
        } else if token.is_word(&["PREPARE"]) {
            frame.prepared = true;
            frame.at = At::Prepare;
        } else if token.is_word(&["WITH"]) {
            frame.at = At::With;
        } else if frame.idle {
            // Only explained, so whatever its verb is does not run.
        } else if token.is_word(&["UPDATE"]) {
            frame.open = Some(Unguarded::UpdateWithoutWhere);
            self.wrote();
        } else if token.is_word(&["DELETE"]) {
            frame.open = Some(Unguarded::DeleteWithoutWhere);
            self.wrote();
        } else if token.is_word(&["TRUNCATE"]) {
            self.wrote();
            self.found(Unguarded::Truncate);
        } else if token.is_word(&["DROP"]) {
            self.wrote();
            self.found(Unguarded::Drop);
        } else if token.is_word(&["MERGE"]) {
            self.merges.start();
            self.wrote();
        } else if token.is_word(&["INSERT"]) {
            self.wrote();
        } else if token.is_word(&["COPY"]) {
            self.wrote();
            self.cte.copy |= !outer;
        } else if outer && !frame.prepared {
            self.transaction_control |=
                token.is_word(&["BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT"]);
        }
    }

    /// Enters a bracket; a CTE's `body` starts a statement of its own.
    fn push(&mut self, body: bool) {
        let above = *self.top();
        self.nested.push(Frame {
            at: if body { At::Start } else { At::Bracket },
            explained: above.explained,
            idle: above.idle && !body,
            prepared: false,
            open: None,
            silent: false,
        });
    }

    /// Leaves a bracket, a `parenthesis` or not; a closer that nothing opened means nothing.
    fn pop(&mut self, parenthesis: bool) {
        if self.nested.is_empty() {
            return;
        }
        self.close_verb();
        self.nested.pop();
        let frame = self.top();
        if parenthesis && frame.at == At::With {
            frame.at = At::AfterCte;
        }
    }

    /// Nothing further can guard the verb of the innermost bracket.
    fn close_verb(&mut self) {
        if let Some(kind) = self.top().open.take() {
            self.found(kind);
        }
        self.cte.silent |= std::mem::take(&mut self.top().silent);
    }

    fn wrote(&mut self) {
        if !self.nested.is_empty() {
            self.cte.any = true;
            self.top().silent = true;
        }
        if self.top().explained {
            self.explained.writes = true;
        } else {
            self.writes = true;
        }
    }

    fn found(&mut self, kind: Unguarded) {
        if self.top().explained {
            add(&mut self.explained.unguarded, kind);
        } else {
            add(&mut self.unguarded, kind);
        }
    }

    /// Ends the statement whatever brackets it left open, and starts the next.
    fn end_statement(&mut self) {
        while !self.nested.is_empty() {
            self.close_verb();
            self.nested.pop();
        }
        self.close_verb();
        let explained = std::mem::take(&mut self.explained);
        if explained.pivot {
            self.writes |= explained.writes;
            for kind in explained.unguarded {
                add(&mut self.unguarded, kind);
            }
        }
        self.base = Frame::default();
        self.before = Before::Other;
    }
}

/// Adds `kind` unless it is there already.
pub(super) fn add(kinds: &mut Vec<Unguarded>, kind: Unguarded) {
    if !kinds.contains(&kind) {
        kinds.push(kind);
    }
}

/// Whether DuckDB's first word of `sql` is SET, RESET or USE.
pub(crate) fn sets_session(sql: &str) -> bool {
    Tokens::new(&strip_unicode_spaces(sql))
        .find(|t| *t != Token::Symbol(b';'))
        .is_some_and(|t| t.is_word(&["SET", "RESET", "USE"]))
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
mod answer_tests;
#[cfg(test)]
mod reading_tests;
#[cfg(test)]
mod streamed_tests;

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
