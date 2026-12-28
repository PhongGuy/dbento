//! The SurrealQL lexer. Its comment, quote, regex and script rules match the server's observed
//! behaviour.

use std::ops::Range;

use crate::Engine;
use crate::comments::{certain_line_comment_ends, line_comment_ends};

/// The ends of a `//` comment in a script body: JavaScript's own, the same on every version.
const SCRIPT_LINE_ENDS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];

/// The JavaScript words after which a `/` opens a regex.
const SCRIPT_OPERATORS: [&str; 14] = [
    "await",
    "case",
    "delete",
    "do",
    "else",
    "in",
    "instanceof",
    "new",
    "of",
    "return",
    "throw",
    "typeof",
    "void",
    "yield",
];

/// The letters that make a following quote a prefixed string.
const STRING_PREFIXES: &[u8] = b"rdubsf";

/// The infix operators and clause words: after a value, each of these wants another one.
const INFIX_WORDS: [&str; 44] = [
    "allinside",
    "and",
    "anyinside",
    "assert",
    "at",
    "by",
    "comment",
    "contains",
    "containsall",
    "containsany",
    "containsnone",
    "containsnot",
    "content",
    "default",
    "else",
    "fetch",
    "from",
    "if",
    "in",
    "inside",
    "intersects",
    "is",
    "limit",
    "merge",
    "noneinside",
    "not",
    "notinside",
    "omit",
    "or",
    "order",
    "outside",
    "patch",
    "replace",
    "return",
    "select",
    "set",
    "split",
    "start",
    "then",
    "throw",
    "timeout",
    "value",
    "when",
    "where",
];

/// Where a value belongs, these open an expression rather than name a field. They are
/// reserved at an expression start (fence probe F6), so none of them can be a bare name.
const OPENING_WORDS: [&str; 4] = ["if", "return", "select", "throw"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A name, with any quoting removed; `quoted` names are never keywords.
    Ident {
        name: String,
        quoted: bool,
    },
    /// A string; `prefix` is the letter of `r'..'`, `d'..'` and the like.
    Str {
        prefix: Option<u8>,
    },
    Num,
    Param,
    Regex,
    /// The `{ .. }` body of a `function(..)`.
    Script,
    /// `::`, whatever the spacing around it.
    PathSep,
    /// `..`, which unlike `.` does not make the next word a field.
    DotDot,
    /// `...`, which flattens what is before it; the next word is no field.
    Spread,
    Punct(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tok {
    pub(crate) kind: Kind,
    pub(crate) range: Range<usize>,
}

impl Tok {
    /// The name of an unquoted identifier, which may be a keyword.
    pub(crate) fn word(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ident {
                name,
                quoted: false,
            } => Some(name),
            Kind::Ident { .. }
            | Kind::Str { .. }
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

    /// The name of any identifier, quoted or not.
    pub(crate) fn name(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ident { name, .. } => Some(name),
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

    /// Whether this is the unquoted keyword `word`, in any case.
    pub(crate) fn is_word(&self, word: &str) -> bool {
        self.word().is_some_and(|w| w.eq_ignore_ascii_case(word))
    }

    /// Whether this is the unquoted keyword of any of `words`, in any case.
    pub(crate) fn is_any_word(&self, words: &[&str]) -> bool {
        words.iter().any(|word| self.is_word(word))
    }

    pub(crate) fn is_punct(&self, c: char) -> bool {
        self.kind == Kind::Punct(c)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LexError {
    pub(crate) message: &'static str,
    pub(crate) at: usize,
}

/// How far a `function(..)` head has got: only the `{` straight after its argument list
/// opens a script body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Head {
    Idle,
    Named,
    Args(usize),
    Closed,
}

impl Head {
    // `fn::function` and `$a.function` are plain names, so a block after them stays code.
    fn after(self, tok: &Tok, prev: Option<&Tok>) -> Self {
        match self {
            Self::Named if tok.is_punct('(') => Self::Args(1),
            Self::Args(1) if tok.is_punct(')') => Self::Closed,
            Self::Args(depth) if tok.is_punct(')') => Self::Args(depth - 1),
            Self::Args(depth) if tok.is_punct('(') => Self::Args(depth + 1),
            Self::Args(_) => self,
            _ if tok.is_word("function") && !on_path(prev) => Self::Named,
            Self::Idle | Self::Named | Self::Closed => Self::Idle,
        }
    }
}

/// Whether a value could start here: the guess at a `/` whose [`Slash`] is doubtful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    ExpectValue,
    AfterValue,
}

impl Position {
    fn after(self, tok: &Tok, prev: Option<&Tok>, reading: Reading) -> Self {
        match tok.kind {
            Kind::Ident { quoted: false, .. } => self.after_word(tok, prev),
            Kind::PathSep | Kind::DotDot => Self::ExpectValue,
            // A `*` where a value belongs is the wildcard of `SELECT *` or `a.*`, unless
            // it completes a `**`.
            Kind::Punct('*')
                if self == Self::ExpectValue && !prev.is_some_and(|p| p.is_punct('*')) =>
            {
                Self::AfterValue
            }
            Kind::Punct(')' | ']' | '}') => Self::AfterValue,
            // One `?` ends a path such as `->?` or `a.?`; the second of a `??` wants an operand.
            Kind::Punct('?') if reading != Reading::Strict => {
                match prev.is_some_and(|p| p.is_punct('?')) {
                    true => Self::ExpectValue,
                    false => Self::AfterValue,
                }
            }
            Kind::Spread if reading == Reading::Strict => Self::ExpectValue,
            Kind::Punct(_) => Self::ExpectValue,
            Kind::Spread
            | Kind::Ident { .. }
            | Kind::Str { .. }
            | Kind::Num
            | Kind::Param
            | Kind::Regex
            | Kind::Script => Self::AfterValue,
        }
    }

    // A word is a name unless its place makes it a keyword. The second word of `IS NOT`,
    // `NOT IN`, `SELECT VALUE`, `ORDER BY` and `LIMIT BY` still has the operand to come, so
    // it keeps expecting one.
    fn after_word(self, tok: &Tok, prev: Option<&Tok>) -> Self {
        let follows = |word| prev.is_some_and(|p: &Tok| p.is_word(word));
        let wants_value = match self {
            _ if on_path(prev) => false,
            Self::AfterValue => tok.is_any_word(&INFIX_WORDS),
            Self::ExpectValue => {
                tok.is_any_word(&OPENING_WORDS)
                    || (tok.is_word("not") && follows("is"))
                    || (tok.is_word("in") && follows("not"))
                    || (tok.is_word("value") && follows("select"))
                    || (tok.is_word("by") && (follows("order") || follows("limit")))
            }
        };
        if wants_value {
            Self::ExpectValue
        } else {
            Self::AfterValue
        }
    }
}

/// What the token before a `/` makes of it. Only what every supported server agrees on is
/// certain; a token not named here is doubtful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slash {
    Divide,
    Regex,
    Doubtful,
}

impl Slash {
    fn after(toks: &[Tok]) -> Self {
        let Some((last, rest)) = toks.split_last() else {
            return Self::Regex;
        };
        match last.kind {
            Kind::Num
            | Kind::Str { .. }
            | Kind::Param
            | Kind::Regex
            | Kind::Script
            | Kind::Ident { quoted: true, .. }
            | Kind::Punct(')' | ']' | '}') => Self::Divide,
            Kind::Ident { quoted: false, .. } | Kind::Punct('*') if on_path(rest.last()) => {
                Self::Divide
            }
            Kind::PathSep
            | Kind::Punct(
                '(' | '[' | '{' | ',' | ';' | ':' | '=' | '+' | '-' | '!' | '~' | '<' | '&',
            ) => Self::Regex,
            Kind::Ident { quoted: false, .. } | Kind::DotDot | Kind::Spread | Kind::Punct(_) => {
                Self::Doubtful
            }
        }
    }
}

/// How a scan settles its doubtful slashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// By [`Position`]; one with no closing `/` divides.
    Guess,
    /// Each the other way round.
    Flipped,
    /// By [`Position`] with every `?` wanting a value, and an unclosed regex is an error.
    Strict,
}

/// One reading of a text.
struct Lexed {
    toks: Vec<Tok>,
    error: Option<LexError>,
    /// The first doubtful `/` that a later one could close. All readings of the slashes agree
    /// before it.
    doubt: Option<usize>,
    /// Where the first disputed comment ends on some version only; see [`dispute`].
    dispute: Option<usize>,
    /// The first `/` in a script that nobody can tell from a regex; see [`undecided`].
    undecided: Option<usize>,
}

/// The ends that close a line comment on some version, by which the text is read first.
fn some_ends() -> &'static [char] {
    line_comment_ends(Engine::Surrealdb)
}

/// The ends that close a line comment on every version.
fn certain_ends() -> &'static [char] {
    certain_line_comment_ends(Engine::Surrealdb)
}

// Whether the next word is a path segment or field, which is a name whatever it spells.
pub(crate) fn on_path(prev: Option<&Tok>) -> bool {
    prev.is_some_and(|p| p.kind == Kind::PathSep || p.is_punct('.'))
}

/// Tokens in order, comments and whitespace skipped; on a bad token, those before it and the error.
pub(crate) fn lex(src: &str) -> (Vec<Tok>, Option<LexError>) {
    let lexed = scan(src, Reading::Guess, some_ends());
    (lexed.toks, lexed.error)
}

// The versions that end comments at the certain ends only are also the ones that know a regex in
// a script body, so one choice of ends stands for one kind of version.
fn knows_script_regexes(line_ends: &[char]) -> bool {
    line_ends == certain_ends()
}

/// The first byte that some versions read otherwise: where a line comment ends on some only, if
/// more than blanks stand between it and the next certain end, or a script body that a regex in it
/// closes elsewhere on some. All versions agree before it.
pub(crate) fn dispute(text: &str) -> Option<usize> {
    if !may_dispute(text) {
        return None;
    }
    let guess = scan(text, Reading::Guess, some_ends());
    // A wrong guess at a `/` can hide the comment.
    let others = guess.doubt.map(|_| {
        [Reading::Flipped, Reading::Strict].map(|reading| scan(text, reading, some_ends()).dispute)
    });
    let others = others.into_iter().flatten().flatten();
    guess.dispute.into_iter().chain(others).min()
}

// Whether `text` has an uncertain end with more than blanks between it and the next certain one, in
// a comment or not, or a script that could hold a regex. Few texts do, and the others need no
// reading of their own.
fn may_dispute(text: &str) -> bool {
    if may_hold_script_regex(text) {
        return true;
    }
    let mut open = false;
    text.chars().any(|c| {
        if certain_ends().contains(&c) {
            open = false;
        } else if some_ends().contains(&c) {
            open = true;
        }
        open && !c.is_whitespace()
    })
}

fn may_hold_script_regex(text: &str) -> bool {
    let bytes = text.as_bytes();
    let script = bytes
        .windows(b"function".len())
        .position(|word| word.eq_ignore_ascii_case(b"function"));
    // A `/` that opens a regex has neither of these after it.
    let regex = |tail: &[u8]| {
        tail.windows(2)
            .any(|pair| pair[0] == b'/' && !matches!(pair[1], b'/' | b'*'))
    };
    script.is_some_and(|at| regex(&bytes[at..]))
}

/// The first `/` in a script body, by any reading, that may divide or open a regex on the versions
/// that know regexes there. What they run past it no reading shows, so only the raw text counts.
pub(crate) fn undecided(text: &str) -> Option<usize> {
    if !may_hold_script_regex(text) {
        return None;
    }
    [some_ends(), certain_ends()]
        .into_iter()
        .flat_map(|ends| {
            [Reading::Guess, Reading::Flipped, Reading::Strict]
                .map(|reading| scan(text, reading, ends).undecided)
        })
        .flatten()
        .min()
}

/// Every run of word bytes from `from` on.
pub(crate) fn raw_words(text: &str, from: usize) -> impl Iterator<Item = Range<usize>> {
    let bytes = text.as_bytes();
    let mut at = from;
    std::iter::from_fn(move || {
        let start = at + bytes[at..].iter().position(|&b| is_word_byte(b))?;
        let len = bytes[start..].iter().position(|&b| !is_word_byte(b));
        at = len.map_or(bytes.len(), |len| start + len);
        Some(start..at)
    })
}

// Whether the comment that some version ends at `end` goes on past code on another.
fn is_disputed(src: &str, end: usize) -> bool {
    src[end..]
        .chars()
        .take_while(|c| !certain_ends().contains(c))
        .any(|c| !c.is_whitespace())
}

/// The other readings that differ from [`lex`]'s: every doubtful `/` read the other way and, where
/// a comment is disputed, both again with comments ended where every version ends them. Whoever
/// judges a text judges all of them and the raw text past each of [`doubts`], since one right and
/// one wrong guess match no reading.
pub(crate) fn alternates(text: &str) -> Vec<Vec<Tok>> {
    let (primary, _) = lex(text);
    let mut readings = vec![scan(text, Reading::Flipped, some_ends()).toks];
    if dispute(text).is_some() {
        let certain = |reading| scan(text, reading, certain_ends()).toks;
        readings.extend([Reading::Guess, Reading::Flipped].map(certain));
    }
    let mut out = Vec::new();
    for toks in readings {
        if toks != primary && !out.contains(&toks) {
            out.push(toks);
        }
    }
    out
}

/// The first byte past which the readings of `text` may differ, if any: a `/` that may be a
/// division or a regex, or a [`dispute`]. A `/` with no other after it can only divide, since no
/// server takes an open regex.
pub(crate) fn doubt(text: &str) -> Option<usize> {
    let slash = scan(text, Reading::Guess, some_ends()).doubt;
    slash.into_iter().chain(dispute(text)).min()
}

/// A place past which the raw text counts, and the readings that judged what follows it.
#[cfg(feature = "surrealdb")]
pub(crate) struct Doubt {
    pub(crate) from: usize,
    /// One that ends in an error is empty: what it shows was never judged.
    pub(crate) judged: Vec<Vec<Tok>>,
    /// Where comments end past `from`.
    pub(crate) ends: &'static [char],
}

/// Every [`Doubt`] of `text`: its first doubtful `/`, by each way to end comments, its [`dispute`],
/// which stands for versions that end them in yet another way, and its [`undecided`] one.
#[cfg(feature = "surrealdb")]
pub(crate) fn doubts(text: &str) -> Vec<Doubt> {
    let by = |ends| {
        let guess = scan(text, Reading::Guess, ends);
        // With no doubtful `/` there is nothing to flip.
        let flipped = guess.doubt.map(|_| scan(text, Reading::Flipped, ends).toks);
        let mut judged: Vec<_> = flipped
            .into_iter()
            .filter(|toks| *toks != guess.toks)
            .collect();
        if guess.error.is_none() {
            judged.push(guess.toks);
        }
        (guess.doubt, judged)
    };
    let slash = |(from, judged): (Option<usize>, Vec<Vec<Tok>>), ends| {
        from.map(|from| Doubt { from, judged, ends })
    };
    let some = by(some_ends());
    let Some(from) = dispute(text) else {
        return slash(some, some_ends()).into_iter().collect();
    };
    let certain = by(certain_ends());
    let disputed = Doubt {
        from,
        judged: [some.1.clone(), certain.1.clone()].concat(),
        ends: some_ends(),
    };
    slash(some, some_ends())
        .into_iter()
        .chain(slash(certain, certain_ends()))
        .chain([disputed])
        // Nothing judged what follows, so a condition that some reading shows guards nothing.
        .chain(undecided(text).map(|from| Doubt {
            from,
            judged: Vec::new(),
            ends: some_ends(),
        }))
        .collect()
}

/// The strictest reading by each way to end comments that `text` needs: each `?` wants a value,
/// and a regex left open is an error. A text that one of them cannot read is never taken for a
/// plain read.
pub(crate) fn stricts(text: &str) -> Vec<(Vec<Tok>, Option<LexError>)> {
    let certain = dispute(text).map(|_| certain_ends());
    std::iter::once(some_ends())
        .chain(certain)
        .map(|ends| {
            let lexed = scan(text, Reading::Strict, ends);
            (lexed.toks, lexed.error)
        })
        .collect()
}

/// The first byte from `start` on that is no blank and in no comment, unless a disputed comment
/// comes first: then the byte that opens it. `start` must stand outside every token and comment.
pub(crate) fn code_start(src: &str, start: usize) -> usize {
    let mut i = start;
    while let Some(c) = src[i..].chars().next() {
        let rest = &src[i..];
        i = if c.is_whitespace() {
            i + c.len_utf8()
        } else if opens_line_comment(rest) {
            let end = line_end(src, i, some_ends());
            if is_disputed(src, end) {
                break;
            }
            end
        } else if rest.starts_with("/*") {
            let Some(end) = block_comment_end(src.as_bytes(), i) else {
                break;
            };
            end
        } else {
            break;
        };
    }
    i
}

fn opens_line_comment(rest: &str) -> bool {
    rest.starts_with("--") || rest.starts_with("//") || rest.starts_with('#')
}

/// The first reading of a text by one way to end comments, for tests that compare the two.
#[cfg(test)]
pub(crate) fn lex_by(src: &str, certain: bool) -> (Vec<Tok>, Option<LexError>) {
    let ends = if certain { certain_ends() } else { some_ends() };
    let lexed = scan(src, Reading::Guess, ends);
    (lexed.toks, lexed.error)
}

#[cfg(test)]
thread_local! {
    /// How many readings this thread has made, for tests that bound what one call costs.
    pub(crate) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn scan(src: &str, reading: Reading, line_ends: &[char]) -> Lexed {
    #[cfg(test)]
    SCANS.set(SCANS.get() + 1);
    let bytes = src.as_bytes();
    let mut toks: Vec<Tok> = Vec::new();
    let mut head = Head::Idle;
    let mut position = Position::ExpectValue;
    let mut doubt = None;
    let mut dispute = None;
    let mut undecided = None;
    let mut i = 0;
    while let Some(c) = src[i..].chars().next() {
        let start = i;
        let rest = &src[i..];
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        // Comments come before the regex check, so `//` is never an empty regex.
        if opens_line_comment(rest) {
            i = line_end(src, i, line_ends);
            if dispute.is_none() && is_disputed(src, i) {
                dispute = Some(i);
            }
            continue;
        }
        if rest.starts_with("/*") {
            let Some(end) = block_comment_end(bytes, i) else {
                let message = "unterminated comment";
                let error = Some(LexError { message, at: start });
                return Lexed {
                    toks,
                    error,
                    doubt,
                    dispute,
                    undecided,
                };
            };
            i = end;
            continue;
        }
        let next = if c == '/' {
            let class = Slash::after(&toks);
            if class == Slash::Doubtful && rest[1..].contains('/') {
                doubt.get_or_insert(start);
            }
            slash(bytes, start, class, position, reading)
        } else if c == '{' && head == Head::Closed {
            let [plain, regexes] = [false, true].map(|known| script_end(src, start, known));
            if dispute.is_none() && plain != regexes {
                dispute = Some(start);
            }
            if let Err(Some(at)) = regexes {
                undecided.get_or_insert(at);
            }
            let end = if knows_script_regexes(line_ends) {
                regexes
            } else {
                plain
            };
            end.map(|end| (Kind::Script, end))
                .map_err(|_| "unterminated script")
        } else {
            token(src, start, c)
        };
        match next {
            Ok((kind, end)) => {
                i = end;
                let tok = Tok {
                    kind,
                    range: start..end,
                };
                head = head.after(&tok, toks.last());
                position = position.after(&tok, toks.last(), reading);
                toks.push(tok);
            }
            Err(message) => {
                let error = Some(LexError { message, at: start });
                return Lexed {
                    toks,
                    error,
                    doubt,
                    dispute,
                    undecided,
                };
            }
        }
    }
    Lexed {
        toks,
        error: None,
        doubt,
        dispute,
        undecided,
    }
}

/// `name` as a backticked SurrealQL identifier, which takes every name.
pub(crate) fn quote_ident(name: &str) -> String {
    quote(name, '`')
}

/// `text` as a single-quoted SurrealQL string; backslash is the only escape.
pub(crate) fn quote_string(text: &str) -> String {
    quote(text, '\'')
}

fn quote(text: &str, mark: char) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push(mark);
    for c in text.chars() {
        if c == mark || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push(mark);
    out
}

// The token starting with `c`, neither a `/` nor a script body, at `start`, and the byte after it.
fn token(src: &str, start: usize, c: char) -> Result<(Kind, usize), &'static str> {
    let bytes = src.as_bytes();
    let rest = &src[start..];
    let string = |prefix, open| {
        let end = quoted_end(bytes, open).ok_or("unterminated string")?;
        Ok((Kind::Str { prefix }, end))
    };
    match c {
        '\'' | '"' => string(None, start),
        '`' => {
            let end = quoted_end(bytes, start).ok_or("unterminated identifier")?;
            let name = unescape_ident(&src[start + 1..end - 1]);
            Ok((Kind::Ident { name, quoted: true }, end))
        }
        // The server decodes escapes here, but none writes a `⟩`, so the first one closes the
        // name, which keeps any escape as written.
        '⟨' => {
            let body = start + c.len_utf8();
            let close = src[body..].find('⟩').ok_or("unterminated identifier")?;
            let name = src[body..body + close].to_owned();
            let end = body + close + '⟩'.len_utf8();
            Ok((Kind::Ident { name, quoted: true }, end))
        }
        '$' if bytes.get(start + 1).is_some_and(|&b| is_word_byte(b)) => {
            Ok((Kind::Param, word_end(bytes, start + 1)))
        }
        '0'..='9' => Ok((Kind::Num, number_end(bytes, start))),
        '.' if rest.starts_with("...") => Ok((Kind::Spread, start + 3)),
        '.' if rest.starts_with("..") => Ok((Kind::DotDot, start + 2)),
        ':' if rest.starts_with("::") => Ok((Kind::PathSep, start + 2)),
        _ if c.is_ascii_alphabetic() || c == '_' => {
            let end = word_end(bytes, start);
            let quote_next = matches!(bytes.get(end), Some(b'\'' | b'"'));
            if end == start + 1 && quote_next && STRING_PREFIXES.contains(&bytes[start]) {
                return string(Some(bytes[start]), end);
            }
            let name = src[start..end].to_owned();
            Ok((
                Kind::Ident {
                    name,
                    quoted: false,
                },
                end,
            ))
        }
        _ => Ok((Kind::Punct(c), start + c.len_utf8())),
    }
}

// Reads the `/` at `start`. Where a divide is possible and no `/` closes a regex, the server
// can only have divided.
fn slash(
    bytes: &[u8],
    start: usize,
    class: Slash,
    position: Position,
    reading: Reading,
) -> Result<(Kind, usize), &'static str> {
    let divide = (Kind::Punct('/'), start + 1);
    let regex = match class {
        Slash::Divide => false,
        Slash::Regex => true,
        Slash::Doubtful => (position == Position::ExpectValue) != (reading == Reading::Flipped),
    };
    if !regex {
        return Ok(divide);
    }
    match quoted_end(bytes, start) {
        Some(end) => Ok((Kind::Regex, end)),
        None if class == Slash::Doubtful && reading != Reading::Strict => Ok(divide),
        None => Err("unterminated regex"),
    }
}

pub(crate) fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn word_end(bytes: &[u8], start: usize) -> usize {
    let tail = &bytes[start..];
    start
        + tail
            .iter()
            .position(|&b| !is_word_byte(b))
            .unwrap_or(tail.len())
}

// Digits with any unit or type suffix; a `.` joins only when a digit follows, so that
// `1..3` is a range and `seed:1.delete` a field.
fn number_end(bytes: &[u8], start: usize) -> usize {
    let end = word_end(bytes, start);
    let fraction =
        bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
    if fraction {
        word_end(bytes, end + 1)
    } else {
        end
    }
}

// The byte after the mark that closes the one at `open`; a backslash hides the next byte.
// Every mark is ASCII, so the walk cannot stop inside a multi-byte char.
fn quoted_end(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while let Some(&b) = bytes.get(i) {
        if b == bytes[open] {
            return Some(i + 1);
        }
        i += if b == b'\\' { 2 } else { 1 };
    }
    None
}

/// The byte after the blanks and comments at `start`, with a line comment ended at any of `ends`;
/// an unterminated comment runs to the end.
pub(crate) fn past_blanks(src: &str, start: usize, ends: &[char]) -> usize {
    let mut i = start;
    while let Some(c) = src[i..].chars().next() {
        let rest = &src[i..];
        i = match c {
            _ if c.is_whitespace() => i + c.len_utf8(),
            _ if opens_line_comment(rest) => line_end(src, i, ends),
            _ if rest.starts_with("/*") => {
                block_comment_end(src.as_bytes(), i).unwrap_or(src.len())
            }
            _ => break,
        };
    }
    i
}

fn line_end(src: &str, start: usize, ends: &[char]) -> usize {
    src[start..].find(ends).map_or(src.len(), |n| start + n)
}

// Block comments do not nest: the first `*/` closes this one.
fn block_comment_end(bytes: &[u8], open: usize) -> Option<usize> {
    let close = bytes[open + 2..].windows(2).position(|w| w == b"*/")?;
    Some(open + 2 + close + 2)
}

// Balances the braces of a script body at `open`. Strings, templates and `//` and `/* */`
// comments hide braces on every version, `--` and `#` on none, and a regex only where `regexes`
// says so. The error of a body with no known end names the `/` after a nested `}`, if one stopped
// the reading: it may divide or open a regex.
fn script_end(src: &str, open: usize, regexes: bool) -> Result<usize, Option<usize>> {
    let bytes = src.as_bytes();
    let run = |from: usize, more: &[u8]| {
        let in_run = |b: &u8| is_word_byte(*b) || more.contains(b);
        from + bytes[from..].iter().take_while(|b| in_run(b)).count()
    };
    let mut i = open;
    let mut depth = 0usize;
    // What a `/` would be here.
    let mut slash = Slash::Regex;
    while let Some(&b) = bytes.get(i) {
        let rest = &bytes[i..];
        (i, slash) = match b {
            b'\'' | b'"' | b'`' => (quoted_end(bytes, i).ok_or(None)?, Slash::Divide),
            b'/' if rest.starts_with(b"//") => {
                let end = line_end(src, i, &SCRIPT_LINE_ENDS);
                let mark = src[end..].chars().next().map_or(0, char::len_utf8);
                (end + mark, slash)
            }
            b'/' if rest.starts_with(b"/*") => (block_comment_end(bytes, i).ok_or(None)?, slash),
            b'/' if regexes => match slash {
                Slash::Divide => (i + 1, Slash::Regex),
                Slash::Regex => (script_regex_end(bytes, i).ok_or(None)?, Slash::Divide),
                Slash::Doubtful => return Err(Some(i)),
            },
            b'{' => {
                depth += 1;
                (i + 1, Slash::Regex)
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i + 1);
                }
                (i + 1, Slash::Doubtful)
            }
            b')' | b']' => (i + 1, Slash::Divide),
            // `a++` is as much a value as `a`.
            b'+' | b'-' if rest.get(1) == Some(&b) => (i + 2, slash),
            b'0'..=b'9' => (run(i, b"."), Slash::Divide),
            b'$' | b'_' | b'a'..=b'z' | b'A'..=b'Z' => {
                let end = run(i, b"$");
                let slash = match SCRIPT_OPERATORS.contains(&&src[i..end]) {
                    true => Slash::Regex,
                    false => Slash::Divide,
                };
                (end, slash)
            }
            b' ' | b'\t'..=b'\r' => (i + 1, slash),
            _ => (i + 1, Slash::Regex),
        };
    }
    Err(None)
}

// The byte after the JavaScript regex at `open` and its flags; it closes on its own line, at the
// first `/` outside a `[..]`.
fn script_regex_end(bytes: &[u8], open: usize) -> Option<usize> {
    let ends_line = |b: u8| matches!(b, b'\n' | b'\r');
    let mut class = false;
    let mut i = open + 1;
    loop {
        let b = *bytes.get(i).filter(|&&b| !ends_line(b))?;
        i += 1;
        match b {
            b'\\' => {
                bytes.get(i).filter(|&&b| !ends_line(b))?;
                i += 1;
            }
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => break,
            _ => {}
        }
    }
    let flags = bytes[i..].iter().take_while(|b| b.is_ascii_alphabetic());
    Some(i + flags.count())
}

// Decodes only its own mark and the backslash, which are all a name needs for matching.
// The server also unescapes `\n` and the like and rejects `\q`; those stay as written here.
fn unescape_ident(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&next @ ('`' | '\\')) if c == '\\' => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
