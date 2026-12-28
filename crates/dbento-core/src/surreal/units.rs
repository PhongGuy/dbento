//! Splits a SurrealQL script into units, the pieces `execute` sends one call at a time.
//! A transaction span or a `LET` keeps later statements in its own call, and a literal
//! top-level `USE` becomes no text at all. The driver spec's "Scripts and units" has the rules.

#[cfg(feature = "surrealdb")]
pub(crate) mod saves;

use std::ops::Range;

use super::lex::{
    Kind, LexError, Tok, alternates, code_start, dispute, lex, on_path, raw_words, stricts,
    undecided,
};

/// A top-level `USE` wholly made of literal names; `None` keeps that part of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UseTarget {
    pub(crate) namespace: Option<String>,
    pub(crate) database: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnitKind {
    /// Text sent as written.
    Text,
    /// No text: a pre-check, then RPC `use`.
    Use(UseTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unit {
    /// From the first token to the closing `;` or last token; to the end of the text after a
    /// lex error. A comment that not all versions end alike belongs to it: it starts there at the
    /// latest and, as the last unit, runs to the end of the text.
    pub(crate) range: Range<usize>,
    /// Non-empty top-level statements in the unit, by the reading that finds most of them where
    /// a comment is disputed.
    pub(crate) statements: usize,
    pub(crate) kind: UnitKind,
    /// The unit holds a `USE` that `execute` must refuse: inside a multi-statement unit, nested,
    /// or with a target the literal grammar does not wholly consume.
    pub(crate) refused_use: bool,
    /// The refusal is for a `USE` past a script that cannot be read for sure.
    pub(crate) use_past_script: bool,
    /// The unit starts with `BEGIN`, so a failure ends what follows it.
    pub(crate) transaction: bool,
    /// An unterminated token ended the unit.
    pub(crate) lex_error: bool,
}

/// One top-level statement: its tokens, closing `;` included, and its bytes.
struct Statement {
    toks: Range<usize>,
    range: Range<usize>,
    lex_error: bool,
    /// More than one only where the readings cannot agree on the cuts.
    count: usize,
}

impl Statement {
    fn headed(&self, toks: &[Tok], word: &str) -> bool {
        toks[self.toks.clone()]
            .first()
            .is_some_and(|tok| tok.is_word(word))
    }
}

/// The script's units in order; a script of only comments and `;` has none.
pub(crate) fn units(src: &str) -> Vec<Unit> {
    let (toks, error) = lex(src);
    let others = alternates(src);
    let (statements, doubt) = if dispute(src).is_some() {
        (disputed_statements(src, &toks, error, &others), None)
    } else {
        let doubt = first_doubt(src, &toks, &others);
        (statements(src, &toks, error), doubt)
    };
    // A `USE` past a `/` that nobody can decide may be one the server runs.
    let undecided = undecided(src);
    let hides_use = |range: &Range<usize>| {
        undecided.is_some_and(|from| {
            from < range.end
                && raw_words(src, from).any(|word| {
                    range.contains(&word.start) && src[word].eq_ignore_ascii_case("use")
                })
        })
    };
    let mut out = Vec::new();
    let mut first = 0;
    while first < statements.len() {
        let mut last = span_end(&statements, &toks, first);
        // Past the doubt no cut can be trusted, so the unit holding it takes the rest.
        if let Some(doubt) = doubt
            && statements[first].range.start <= doubt
            && statements
                .get(last + 1)
                .is_none_or(|next| next.range.start > doubt)
        {
            last = statements.len() - 1;
        }
        let mut unit = unit(src, &toks, &others, &statements[first..=last]);
        unit.use_past_script = hides_use(&unit.range);
        unit.refused_use |= unit.use_past_script;
        out.push(unit);
        first = last + 1;
    }
    out
}

/// Each unit's byte range, as `statement_ranges` reports them.
pub(crate) fn statement_ranges(src: &str) -> Vec<Range<usize>> {
    units(src).into_iter().map(|unit| unit.range).collect()
}

/// Each unit's range once per statement it holds, so result `i` of a script maps to its unit.
pub(crate) fn result_ranges(src: &str) -> Vec<Range<usize>> {
    units(src)
        .into_iter()
        .flat_map(|unit| std::iter::repeat_n(unit.range, unit.statements))
        .collect()
}

/// How many top-level statements the script holds, by the lexer reading that finds more; the
/// reading the server took agrees with `statements` in its `begin` frame.
pub(crate) fn statement_count(src: &str) -> usize {
    let primary = units(src).iter().map(|unit| unit.statements).sum();
    let others = alternates(src);
    let counts = others.iter().map(|toks| statements(src, toks, None).len());
    counts.fold(primary, usize::max)
}

/// Whether some reading of `src` commits at a statement of its own, where a disputed comment may
/// have joined that statement to the ones ahead of it.
pub(crate) fn disputed_commit(src: &str) -> bool {
    let commits = |toks: &[Tok]| {
        let statements = statements(src, toks, None);
        statements.iter().any(|s| s.headed(toks, "commit"))
    };
    let named = src
        .as_bytes()
        .windows(b"commit".len())
        .any(|word| word.eq_ignore_ascii_case(b"commit"));
    named
        && dispute(src).is_some()
        && (commits(&lex(src).0) || alternates(src).iter().any(|toks| commits(toks)))
}

// The statements of a text with a disputed comment. Those ahead of the first `;` that some reading
// does not cut at, or of a statement that only some see steer a unit, stand as they are. All past
// that is one, since no cut in it holds on every version.
fn disputed_statements(
    src: &str,
    toks: &[Tok],
    error: Option<LexError>,
    others: &[Vec<Tok>],
) -> Vec<Statement> {
    let stricts = stricts(src);
    let failed = error.is_some() || stricts.iter().any(|(_, error)| error.is_some());
    let mut readings = vec![toks];
    readings.extend(others.iter().map(Vec::as_slice));
    readings.extend(stricts.iter().map(|(toks, _)| toks.as_slice()));
    let cuts: Vec<Vec<usize>> = readings
        .iter()
        .map(|toks| cuts(toks).iter().map(|&i| toks[i].range.start).collect())
        .collect();
    let mut out = Vec::new();
    let mut from = 0;
    for (nth, &cut) in cuts[0].iter().enumerate() {
        let bytes = from..cut;
        let same_head = |toks: &&[Tok]| steers(toks, &bytes) == steers(readings[0], &bytes);
        if cuts.iter().any(|cuts| cuts.get(nth) != Some(&cut)) || !readings.iter().all(same_head) {
            break;
        }
        // A reading may leave nothing ahead of the `;` where another has code.
        if readings.iter().any(|toks| !within(toks, &bytes).is_empty()) {
            out.push(Statement {
                toks: span(toks, &(from..cut + 1)),
                range: code_start(src, from)..cut + 1,
                lex_error: false,
                count: 1,
            });
        }
        from = cut + 1;
    }
    let rest = from..src.len();
    let last = span(toks, &rest);
    let primary = statements(src, &toks[last.clone()], error.clone()).len();
    let count = |toks: &&[Tok]| statements(src, within(toks, &rest), None).len();
    let count = readings.iter().map(count).fold(primary, usize::max);
    if count > 0 || failed {
        // Past the last token of one reading, another may still close what it opened.
        let to_the_end = failed || last.is_empty() || dispute(&src[from..]).is_some();
        let end = if to_the_end {
            src.len()
        } else {
            toks[last.end - 1].range.end
        };
        out.push(Statement {
            toks: last,
            range: code_start(src, from)..end,
            lex_error: error.is_some(),
            count: count.max(1),
        });
    }
    out
}

// The word at the head of `bytes` that decides which statements share a unit, if one is there.
fn steers(toks: &[Tok], bytes: &Range<usize>) -> Option<&'static str> {
    let head = within(toks, bytes).first()?;
    ["begin", "commit", "cancel", "let"]
        .into_iter()
        .find(|word| head.is_word(word))
}

// The first byte where another lexer reading, one of `others` or the strict one, cuts the text
// differently from `toks`.
fn first_doubt(src: &str, toks: &[Tok], others: &[Vec<Tok>]) -> Option<usize> {
    let stricts = stricts(src);
    others
        .iter()
        .chain(stricts.iter().map(|(toks, _)| toks))
        .filter_map(|other| first_other_cut(toks, other))
        .min()
}

fn first_other_cut(toks: &[Tok], second: &[Tok]) -> Option<usize> {
    let at = |toks: &[Tok]| -> Vec<usize> {
        cuts(toks)
            .into_iter()
            .map(|cut| toks[cut].range.start)
            .collect()
    };
    let (ours, theirs) = (at(toks), at(second));
    let same = ours.iter().zip(&theirs).take_while(|(a, b)| a == b).count();
    ours.get(same)
        .into_iter()
        .chain(theirs.get(same))
        .min()
        .copied()
}

// The token index of every `;` outside brackets. A stray closer must not hide a later cut.
fn cuts(toks: &[Tok]) -> Vec<usize> {
    let mut depth = 0usize;
    let mut out = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        match tok.kind {
            Kind::Punct('(' | '[' | '{') => depth += 1,
            Kind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
            Kind::Punct(';') if depth == 0 => out.push(i),
            Kind::Ident { .. }
            | Kind::Str { .. }
            | Kind::Num
            | Kind::Param
            | Kind::Regex
            | Kind::Script
            | Kind::PathSep
            | Kind::DotDot
            | Kind::Spread
            | Kind::Punct(_) => {}
        }
    }
    out
}

// Cuts the tokens into non-empty statements. A lex error ends the text inside an open
// statement, or else as a statement of its own, with no tokens, that a span can still hold.
fn statements(src: &str, toks: &[Tok], error: Option<LexError>) -> Vec<Statement> {
    let piece = |at: Range<usize>| Statement {
        range: toks[at.start].range.start..toks[at.end - 1].range.end,
        toks: at,
        lex_error: false,
        count: 1,
    };
    let mut out = Vec::new();
    let mut start = 0;
    for cut in cuts(toks) {
        if cut > start {
            out.push(piece(start..cut + 1));
        }
        start = cut + 1;
    }
    let open = start < toks.len();
    if open {
        out.push(piece(start..toks.len()));
    }
    if let Some(error) = error {
        if !open {
            out.push(Statement {
                toks: toks.len()..toks.len(),
                range: error.at..src.len(),
                lex_error: true,
                count: 1,
            });
        } else if let Some(last) = out.last_mut() {
            last.range.end = src.len();
            last.lex_error = true;
        }
    }
    out
}

// The index of the last statement in the unit starting at `first`. A `LET` must share its
// call with whatever reads it, so one anywhere in a span holds everything after it too.
fn span_end(statements: &[Statement], toks: &[Tok], first: usize) -> usize {
    let to_the_end = statements.len() - 1;
    if statements[first].headed(toks, "let") {
        return to_the_end;
    }
    if !statements[first].headed(toks, "begin") {
        return first;
    }
    for (i, statement) in statements.iter().enumerate().skip(first + 1) {
        if statement.headed(toks, "let") {
            return to_the_end;
        }
        if statement.headed(toks, "commit") || statement.headed(toks, "cancel") {
            return i;
        }
    }
    to_the_end
}

// The unit that the statements `held` make up, at least one.
fn unit(src: &str, toks: &[Tok], others: &[Vec<Tok>], held: &[Statement]) -> Unit {
    let (first, last) = (&held[0], &held[held.len() - 1]);
    let range = first.range.start..last.range.end;
    let toks = &toks[first.toks.start..last.toks.end];
    let others: Vec<&[Tok]> = others.iter().map(|toks| within(toks, &range)).collect();
    let statements = held.iter().map(|statement| statement.count).sum();
    let lex_error = last.lex_error;
    // Every reading must name the same target, and any refuses: a wrong guess at a `/` or a comment
    // must neither move the session nor hide a `USE` the server may run.
    let target = (statements == 1 && !lex_error)
        .then(|| literal_use(src, toks))
        .flatten()
        .filter(|target| {
            let same = |toks: &&[Tok]| literal_use(src, toks).as_ref() == Some(target);
            others.iter().all(same)
        });
    let refused_use = target.is_none()
        && (holds_refused_use(toks) || others.iter().any(|toks| holds_refused_use(toks)));
    let begins = |toks: &[Tok]| toks.first().is_some_and(|tok| tok.is_word("begin"));
    Unit {
        range,
        statements,
        refused_use,
        use_past_script: false,
        transaction: begins(toks) && others.iter().all(|toks| begins(toks)),
        kind: target.map_or(UnitKind::Text, UnitKind::Use),
        lex_error,
    }
}

// The tokens of a reading that start inside `range`.
fn within<'a>(toks: &'a [Tok], range: &Range<usize>) -> &'a [Tok] {
    &toks[span(toks, range)]
}

// The indexes of [`within`].
fn span(toks: &[Tok], range: &Range<usize>) -> Range<usize> {
    let from = toks.partition_point(|tok| tok.range.start < range.start);
    from..toks.partition_point(|tok| tok.range.start < range.end)
}

// `USE [NS name] [DB name]`, with at least one part and no token left over: a parser that
// stopped early would take `d` from `USE DB d-2`, which the server reads as `d-2`.
fn literal_use(src: &str, toks: &[Tok]) -> Option<UseTarget> {
    let toks = match toks.split_last() {
        Some((last, rest)) if last.is_punct(';') => rest,
        _ => toks,
    };
    let (head, mut rest) = toks.split_first()?;
    if !head.is_word("use") {
        return None;
    }
    let namespace = named_part(src, &mut rest, ["ns", "namespace"])?;
    let database = named_part(src, &mut rest, ["db", "database"])?;
    let any = namespace.is_some() || database.is_some();
    (any && rest.is_empty()).then_some(UseTarget {
        namespace,
        database,
    })
}

// Takes `keyword name` from the front of `rest`. The outer `None` is a keyword with no
// literal name after it; the inner one is a part that is absent.
fn named_part(src: &str, rest: &mut &[Tok], keywords: [&str; 2]) -> Option<Option<String>> {
    let Some((keyword, after)) = rest.split_first() else {
        return Some(None);
    };
    if !keyword.is_any_word(&keywords) {
        return Some(None);
    }
    let (name, after) = after.split_first()?;
    *rest = after;
    literal_name(src, name).map(Some)
}

// A quoted name counts only if every escape in it is its own mark or a backslash, and `⟨⟩`
// has neither. The server decodes more, so anything else could name another database.
fn literal_name(src: &str, tok: &Tok) -> Option<String> {
    let raw = &src[tok.range.clone()];
    match tok.kind {
        Kind::Ident { .. } if !raw.starts_with('`') => tok
            .name()
            .filter(|name| !name.contains('\\'))
            .map(str::to_owned),
        Kind::Ident { .. } | Kind::Str { prefix: None } => unquoted(raw),
        Kind::Str { .. }
        | Kind::Num
        | Kind::Param
        | Kind::Regex
        | Kind::Script
        | Kind::PathSep
        | Kind::DotDot
        | Kind::Spread
        | Kind::Punct(_) => None,
    }
}

fn unquoted(quoted: &str) -> Option<String> {
    let mut chars = quoted.chars();
    let mark = chars.next()?;
    let body = chars.as_str().strip_suffix(mark)?;
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => chars.next().filter(|&next| next == mark || next == '\\')?,
            _ => c,
        });
    }
    Some(out)
}

// An unquoted `USE` that starts a statement, or that a target keyword follows at any depth.
// After `.` or `::` the word is a field or path segment, and before `:` a key or record table.
fn holds_refused_use(toks: &[Tok]) -> bool {
    toks.iter().enumerate().any(|(i, tok)| {
        if !tok.is_word("use") {
            return false;
        }
        let prev = i.checked_sub(1).map(|p| &toks[p]);
        let next = toks.get(i + 1);
        let named = on_path(prev) || next.is_some_and(|n| n.is_punct(':'));
        let at_start = prev.is_none_or(|p| p.is_punct(';') || p.is_punct('{'));
        let targeted = next.is_some_and(|n| n.is_any_word(&["ns", "namespace", "db", "database"]));
        !named && (at_start || targeted)
    })
}

#[cfg(test)]
mod tests;
