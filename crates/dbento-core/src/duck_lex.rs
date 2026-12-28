//! DuckDB's tokens, and where they end each statement of a text.
//!
//! DuckDB splits a text with its own tokenizer, which differs from the Postgres lexer on nested
//! comments, backticks, numbers and Unicode spaces. This is a port of the boundaries alone:
//! `Parser::StripUnicodeSpaces`, then `Tokenizer::TokenizeInputInternal`.

use std::borrow::Cow;
use std::ops::Range;

use crate::Engine;
use crate::comments::ends_line_comment;

/// How much of a text with Unicode in it is stripped at first to find one statement's end.
const WINDOW: usize = 256;

/// How far past a `;` a window must reach before that `;` counts: DuckDB looks at three bytes
/// at a time, so nothing beyond them can change what was read.
const SPARE: usize = 3;

/// The statements of `sql` as DuckDB ends them: each range runs from the `;` before it to
/// after its own, and a piece without code is left out. Never fails: an unterminated quote or
/// comment runs to the end of the text.
///
/// Every piece is read afresh from its first character, because that is how it is handed to
/// DuckDB: read alone, none ever holds two statements.
pub(crate) fn statement_ranges(sql: &str) -> Vec<Range<usize>> {
    ranges_within(sql, WINDOW)
}

/// `statement_ranges`, with the first `window` of each statement given.
fn ranges_within(sql: &str, window: usize) -> Vec<Range<usize>> {
    let ascii = sql.is_ascii();
    // A piece is handed on trimmed, and Rust trims spaces that DuckDB can read as letters, so
    // what trimming takes from either end is not read here.
    let body = sql.trim_end();
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        let rest = body[start..].trim_start();
        let (piece, len) = if ascii {
            piece_of(rest.as_bytes())
        } else {
            stripped_piece(rest, window)
        };
        let end = if piece.ended {
            body.len() - rest.len() + len
        } else {
            sql.len()
        };
        if piece.code {
            out.push(start..end);
        }
        if !piece.ended {
            return out;
        }
        start = end;
    }
}

/// The first piece of a stripped `text`, and where it ends.
fn piece_of(text: &[u8]) -> (Piece, usize) {
    let mut tokens = Tokens::new(text);
    let piece = tokens.piece();
    (piece, if piece.ended { tokens.pos } else { text.len() })
}

/// `piece_of` for a text that is not stripped yet. Stripping all of it for every statement
/// would be quadratic, so a window is stripped, and doubled until the piece ends inside it.
fn stripped_piece(text: &str, window: usize) -> (Piece, usize) {
    let mut window = window;
    loop {
        let end = text.ceil_char_boundary(window);
        let (piece, len) = piece_of(&strip_unicode_spaces(&text[..end]));
        if end == text.len() || (piece.ended && len + SPARE <= end) {
            return (piece, len);
        }
        window *= 2;
    }
}

/// What stands before a `;`, or before the end of the text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Piece {
    /// Whether it holds a token at all.
    pub code: bool,
    /// Whether a `;` ends it.
    pub ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Token<'a> {
    /// A keyword or a bare name.
    Word(&'a [u8]),
    /// A quoted name, without its quotes.
    Quoted(&'a [u8]),
    /// A string or a number.
    Literal,
    /// One byte of punctuation; an operator of several bytes is several of these.
    Symbol(u8),
}

/// What `Tokens` reads past the spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lexeme<'a> {
    Token(Token<'a>),
    Comment,
}

/// The tokens of a text whose Unicode spaces are already stripped; comments are skipped.
#[derive(Clone)]
pub(crate) struct Tokens<'a> {
    text: &'a [u8],
    pos: usize,
    /// Where the token or comment taken last starts.
    start: usize,
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        loop {
            if let Lexeme::Token(token) = self.lexeme()? {
                return Some(token);
            }
        }
    }
}

impl<'a> Tokens<'a> {
    /// The next token or comment.
    pub(crate) fn lexeme(&mut self) -> Option<Lexeme<'a>> {
        loop {
            let c = self.at(self.pos)?;
            let next = self.at(self.pos + 1);
            self.start = self.pos;
            return Some(Lexeme::Token(match c {
                b'-' if next == Some(b'-') => {
                    self.line_comment();
                    return Some(Lexeme::Comment);
                }
                b'/' if next == Some(b'*') => {
                    self.block_comment();
                    return Some(Lexeme::Comment);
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
            }));
        }
    }

    pub(crate) fn new(text: &'a [u8]) -> Self {
        Tokens {
            text,
            pos: 0,
            start: 0,
        }
    }

    /// The token or comment taken last as it is written, with its quotes.
    pub(crate) fn written(&self) -> &'a [u8] {
        &self.text[self.start..self.pos]
    }

    /// The text no token has been taken from yet.
    #[cfg(feature = "duckdb")]
    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.text[self.pos..]
    }

    /// Reads on until after the next `;`, or to the end of the text.
    pub(crate) fn piece(&mut self) -> Piece {
        let mut code = false;
        for token in self.by_ref() {
            if token == Token::Symbol(b';') {
                return Piece { code, ended: true };
            }
            code = true;
        }
        Piece { code, ended: false }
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
        self.pos = self.find_from(self.pos, |c| ends_line_comment(Engine::Duckdb, c));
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
pub(crate) fn strip_unicode_spaces(text: &str) -> Cow<'_, [u8]> {
    let ascii = text.is_ascii();
    let text = text.as_bytes();
    let mut out = Cow::Borrowed(text);
    if ascii {
        return out;
    }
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
        if width > 0 {
            out.to_mut()[pos..pos + width].fill(b' ');
        }
        pos = match a {
            b'"' | b'\'' => after_quote(text, pos + 1, a),
            b'$' if b == b'$' || (is_tag(b) && !b.is_ascii_digit()) => after_dollar(text, pos + 1),
            b'-' if b == b'-' => text[pos..]
                .iter()
                .position(|&c| ends_line_comment(Engine::Duckdb, c))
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
    use super::{ranges_within, statement_ranges};
    use proptest::prelude::*;

    /// Whatever opens, closes, joins or splits something for the tokenizer or the stripping.
    const FRAGMENTS: &[&str] = &[
        "'", "\"", "`", "$$", "$a$", "$é$", "$", "E'", "\\", "\u{a0}", "\u{feff}", "\u{1680}",
        "\u{85}", "/*", "*/", "--", "\r", "\n", " ", ";", ";", ";", "SELECT", "a", "1", "1a", "é",
        "/* ' */", "-",
    ];

    fn text() -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(FRAGMENTS), 0..20).prop_map(|f| f.concat())
    }

    /// Whether `text` is only semicolons, spaces and comments, told without the tokenizer.
    fn blank(text: &str) -> bool {
        let space = |c: char| c == ';' || c == '\u{feff}' || c.is_whitespace();
        let mut rest = text.trim_start_matches(space);
        loop {
            if rest.starts_with("--") {
                rest = rest.trim_start_matches(|c| c != '\n' && c != '\r');
            } else if rest.starts_with("/*") {
                let (mut depth, mut at) = (0, 0);
                while at < rest.len() {
                    match rest.as_bytes().get(at..at + 2) {
                        Some(b"/*") => (depth, at) = (depth + 1, at + 2),
                        Some(b"*/") => (depth, at) = (depth - 1, at + 2),
                        _ => at += 1,
                    }
                    if depth == 0 {
                        break;
                    }
                }
                rest = &rest[at..];
            } else {
                return rest.is_empty();
            }
            rest = rest.trim_start_matches(space);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        #[test]
        fn a_window_never_changes_the_ranges(sql in text(), window in 1usize..12) {
            prop_assert_eq!(ranges_within(&sql, window), ranges_within(&sql, usize::MAX));
        }

        #[test]
        fn splitting_again_from_any_end_gives_the_rest(sql in text()) {
            let all = statement_ranges(&sql);
            for (i, r) in all.iter().enumerate() {
                let tail: Vec<_> = statement_ranges(&sql[r.end..])
                    .into_iter()
                    .map(|t| t.start + r.end..t.end + r.end)
                    .collect();
                prop_assert_eq!(&tail[..], &all[i + 1..]);
            }
        }

        #[test]
        fn only_blank_text_lies_outside_the_ranges(sql in text()) {
            let mut at = 0;
            for r in statement_ranges(&sql) {
                prop_assert!(at <= r.start && r.start < r.end);
                prop_assert!(blank(&sql[at..r.start]), "{:?}", &sql[at..r.start]);
                at = r.end;
            }
            prop_assert!(blank(&sql[at..]), "{:?}", &sql[at..]);
        }

        #[cfg(feature = "duckdb")]
        #[test]
        fn a_range_read_alone_is_one_statement(sql in text()) {
            for r in statement_ranges(&sql) {
                let piece = sql[r].trim();
                prop_assert_eq!(crate::duckdb::rerun(piece).statements, 1, "{:?}", piece);
            }
        }
    }

    #[test]
    fn a_statement_longer_than_the_window_is_one_range() {
        let long = format!("SELECT '{};', `;`", "é ".repeat(super::WINDOW));
        let sql = format!("{long};\u{a0}{long}");
        let end = long.len() + 1;
        assert_eq!(statement_ranges(&sql), [0..end, end..sql.len()]);
    }
}
