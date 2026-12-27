//! Editor snippets: a body with numbered stops, and the session that tracks those stops
//! while the inserted text is edited. Offsets are bytes; nothing here knows an editor.
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use crate::Engine;

mod files;
#[cfg(test)]
mod offer_tests;

pub use files::{SnippetFileError, SnippetFileProblem, WorkspaceSnippets};

/// The most stops one body may have, the final one included.
const MAX_STOPS: usize = 50;

/// A parsed snippet: the text to insert and the stops the caret visits in it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnippetBody {
    text: String,
    /// In visiting order, the final stop last.
    stops: Vec<Range<usize>>,
    /// Where each stop stands in the source, counted in stops. Offsets alone cannot order
    /// empty stops that touch.
    places: Vec<usize>,
}

impl SnippetBody {
    /// Parses a body. `${N}` and `${N:default}` are stops visited in number order, and
    /// `${0}` or `${0:text}` is the final one, by default empty at the end of the text.
    /// `\${` is a literal `${`; inside a default `\}` and `\\` are `}` and `\`. All else is
    /// literal, but every line break becomes one LF and trailing ones are dropped. Fails on an
    /// empty body, a malformed or repeated stop, or more than 49 numbered stops.
    pub fn parse(source: &str) -> Result<SnippetBody, SnippetSyntaxError> {
        let source = unix_lines(source);
        let source = source.trim_end_matches('\n');
        if source.is_empty() {
            return Err(SnippetSyntaxError::Empty);
        }
        let mut text = String::new();
        // Number, place in the source and range in the text of each stop.
        let mut found: Vec<(u32, usize, Range<usize>)> = Vec::new();
        let mut at = 0;
        while let Some(offset) = source[at..].find("${") {
            let open = at + offset;
            let literal = &source[at..open];
            if let Some(before) = literal.strip_suffix('\\') {
                text.push_str(before);
                text.push_str("${");
                at = open + 2;
                continue;
            }
            text.push_str(literal);
            let start = text.len();
            let number;
            (number, at) = parse_stop(source, open, &mut text)?;

            let (line, column) = position(source, open);
            if found.iter().any(|(seen, ..)| *seen == number) {
                return Err(SnippetSyntaxError::Repeated {
                    number,
                    line,
                    column,
                });
            }
            let numbered = found.iter().filter(|(seen, ..)| *seen != 0).count();
            if number != 0 && numbered == MAX_STOPS - 1 {
                return Err(SnippetSyntaxError::TooMany { line, column });
            }
            found.push((number, found.len(), start..text.len()));
        }
        text.push_str(&source[at..]);
        if found.iter().all(|(number, ..)| *number != 0) {
            found.push((0, found.len(), text.len()..text.len()));
        }
        found.sort_by_key(|(number, ..)| (*number == 0, *number));
        let (places, stops) = found
            .into_iter()
            .map(|(_, place, stop)| (place, stop))
            .unzip();
        Ok(SnippetBody {
            text,
            stops,
            places,
        })
    }

    /// The text to insert, defaults included.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The byte ranges of the stops in [`text`](Self::text), in visiting order. The last one
    /// is the final stop, and it always exists.
    pub fn stops(&self) -> &[Range<usize>] {
        &self.stops
    }

    /// The same body with `indent` put in front of every line but the first.
    pub fn indented(&self, indent: &str) -> SnippetBody {
        let moved =
            |offset: usize| offset + indent.len() * self.text[..offset].matches('\n').count();
        SnippetBody {
            text: self.text.replace('\n', &format!("\n{indent}")),
            stops: self
                .stops
                .iter()
                .map(|stop| moved(stop.start)..moved(stop.end))
                .collect(),
            places: self.places.clone(),
        }
    }
}

/// `text` with every line break as one LF: any run of CR before an LF is dropped, and every
/// other CR is an LF.
pub(crate) fn unix_lines(text: &str) -> String {
    let mut lines = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match line.strip_suffix('\n') {
            Some(line) => {
                lines.push_str(line.trim_end_matches('\r'));
                lines.push('\n');
            }
            None => lines.push_str(line),
        }
    }
    lines.replace('\r', "\n")
}

/// Reads the stop whose `${` is at `open`, appending its default to `text`. Returns its
/// number and the offset just past its `}`.
fn parse_stop(
    source: &str,
    open: usize,
    text: &mut String,
) -> Result<(u32, usize), SnippetSyntaxError> {
    let (line, column) = position(source, open);
    let not_a_stop = SnippetSyntaxError::NotAStop { line, column };
    let unclosed = SnippetSyntaxError::Unclosed { line, column };

    let inner = &source[open + 2..];
    let after = inner.trim_start_matches(|c: char| c.is_ascii_digit());
    let digits = &inner[..inner.len() - after.len()];
    if digits.len() > 3 || (digits.len() > 1 && digits.starts_with('0')) {
        return Err(not_a_stop);
    }
    if after.is_empty() {
        return Err(unclosed);
    }
    let number = digits.parse().map_err(|_| not_a_stop.clone())?;
    if let Some(rest) = after.strip_prefix('}') {
        return Ok((number, source.len() - rest.len()));
    }
    let mut rest = after.strip_prefix(':').ok_or(not_a_stop)?;
    loop {
        // An escape is tried first, so an escaped `}` or `${` is never taken for the real one.
        let escaped = rest.strip_prefix('\\').and_then(|tail| {
            ["${", "}", "\\"]
                .into_iter()
                .find(|token| tail.starts_with(token))
        });
        if let Some(token) = escaped {
            text.push_str(token);
            rest = &rest[1 + token.len()..];
            continue;
        }
        if rest.starts_with("${") {
            let (line, column) = position(source, source.len() - rest.len());
            return Err(SnippetSyntaxError::Nested { line, column });
        }
        let mut chars = rest.chars();
        let next = chars.next().ok_or_else(|| unclosed.clone())?;
        rest = chars.as_str();
        if next == '}' {
            return Ok((number, source.len() - rest.len()));
        }
        text.push(next);
    }
}

/// The line and column of a byte offset, both from 1, the column in characters.
fn position(source: &str, offset: usize) -> (usize, usize) {
    let before = &source[..offset];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    (
        before.matches('\n').count() + 1,
        before[line_start..].chars().count() + 1,
    )
}

/// Why a snippet body was refused. Lines and columns count from 1, columns in characters,
/// and point at the `${` at fault.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SnippetSyntaxError {
    /// The body has no text.
    #[error("the snippet is empty")]
    Empty,
    /// The body ends before the stop's `}`.
    #[error("line {line}, column {column}: this stop has no closing `}}`")]
    Unclosed {
        /// The line of the stop.
        line: usize,
        /// The column of the stop.
        column: usize,
    },
    /// What follows `${` is not a stop number with an optional default.
    #[error(
        "line {line}, column {column}: a stop is `${{1}}` or `${{1:default}}`, numbered 0 to 999; write `\\${{` for a plain `${{`"
    )]
    NotAStop {
        /// The line of the `${`.
        line: usize,
        /// The column of the `${`.
        column: usize,
    },
    /// A default holds another stop.
    #[error(
        "line {line}, column {column}: a stop cannot stand inside another; write `\\${{` for a plain `${{`"
    )]
    Nested {
        /// The line of the inner `${`.
        line: usize,
        /// The column of the inner `${`.
        column: usize,
    },
    /// Two stops have the same number.
    #[error("line {line}, column {column}: stop {number} is already used")]
    Repeated {
        /// The number used twice.
        number: u32,
        /// The line of the second use.
        line: usize,
        /// The column of the second use.
        column: usize,
    },
    /// The body has more than 49 numbered stops.
    #[error("line {line}, column {column}: a snippet has at most 49 numbered stops")]
    TooMany {
        /// The line of the fiftieth numbered stop.
        line: usize,
        /// The column of the fiftieth numbered stop.
        column: usize,
    },
}

/// Where [`SnippetSession::advance`] went.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// A numbered stop; the session goes on.
    Stop(Range<usize>),
    /// The final stop; the caller selects it and drops the session.
    Final(Range<usize>),
}

/// The stops of one inserted snippet, kept in step with the edits made in the current one.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SnippetSession {
    stops: Vec<Range<usize>>,
    places: Vec<usize>,
    current: usize,
}

impl SnippetSession {
    /// Starts on the first stop of `body`, whose text was inserted at byte `at`. `None` when
    /// the body has only a final stop, since there is nothing to walk.
    pub fn start(at: usize, body: &SnippetBody) -> Option<SnippetSession> {
        if body.stops.len() < 2 {
            return None;
        }
        Some(SnippetSession {
            stops: body
                .stops
                .iter()
                .map(|stop| at + stop.start..at + stop.end)
                .collect(),
            places: body.places.clone(),
            current: 0,
        })
    }

    /// The range of the stop the session is on.
    pub fn current(&self) -> Range<usize> {
        self.stops[self.current].clone()
    }

    /// Records that `start..old_end` was replaced by text now ending at `new_end`. An edit
    /// within the current stop, its edges included, resizes it and moves the stops after it.
    /// Returns false for any other edit; the ranges are then stale and the caller drops the
    /// session.
    pub fn edited(&mut self, start: usize, old_end: usize, new_end: usize) -> bool {
        let current = self.current();
        if start < current.start || old_end > current.end {
            return false;
        }
        let moved = |offset: usize| offset - old_end + new_end;
        let place = self.places[self.current];
        for (stop, &other) in self.stops.iter_mut().zip(&self.places) {
            if other > place {
                *stop = moved(stop.start)..moved(stop.end);
            }
        }
        self.stops[self.current].end = moved(current.end);
        true
    }

    /// Goes to the next stop. After [`Step::Final`] the caller drops the session.
    pub fn advance(&mut self) -> Step {
        let last = self.stops.len() - 1;
        self.current = (self.current + 1).min(last);
        if self.current == last {
            Step::Final(self.current())
        } else {
            Step::Stop(self.current())
        }
    }

    /// Goes to the previous stop, or stays on the first.
    pub fn back(&mut self) -> Range<usize> {
        self.current = self.current.saturating_sub(1);
        self.current()
    }
}

/// Where a snippet comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnippetOrigin {
    /// Shipped with Dbento.
    BuiltIn,
    /// A file in the workspace.
    Workspace,
}

/// A snippet body and the trigger that offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snippet {
    trigger: String,
    origin: SnippetOrigin,
    engine: Option<Engine>,
    body: SnippetBody,
}

impl Snippet {
    /// The word that offers the snippet.
    pub fn trigger(&self) -> &str {
        &self.trigger
    }

    /// Where the snippet comes from.
    pub fn origin(&self) -> SnippetOrigin {
        self.origin
    }

    /// The one engine the snippet is for, or `None` for every SQL engine that gets built-ins.
    pub fn engine(&self) -> Option<Engine> {
        self.engine
    }

    /// The text to insert and its stops.
    pub fn body(&self) -> &SnippetBody {
        &self.body
    }

    fn is_for(&self, engine: Engine) -> bool {
        match self.engine {
            Some(only) => only == engine,
            None => gets_built_ins(engine),
        }
    }
}

/// Whether the snippets written for every SQL engine run on `engine`. SurrealQL is too far from
/// SQL for them.
fn gets_built_ins(engine: Engine) -> bool {
    match engine {
        Engine::Postgres
        | Engine::Sqlite
        | Engine::Libsql
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb => true,
        Engine::Mongodb | Engine::Surrealdb | Engine::Redis | Engine::Dynamodb | Engine::S3 => {
            false
        }
    }
}

const SELECT_LIMIT: &str = "SELECT ${1:*}\nFROM ${2:table}\nWHERE ${3:condition}\nLIMIT ${4:100}";
const SELECT_TOP: &str = "SELECT TOP (${4:100}) ${1:*}\nFROM ${2:table}\nWHERE ${3:condition}";

/// The built-in triggers, engines and bodies. The conditions of `updw` and `delw` start empty,
/// so a statement run before one is typed fails instead of changing every row.
const BUILT_IN: [(&str, Option<Engine>, &str); 15] = [
    (
        "cte",
        None,
        "WITH ${1:name} AS (\n    ${2:query}\n)\nSELECT ${3:*}\nFROM ${4:name}",
    ),
    ("delw", None, "DELETE FROM ${1:table}\nWHERE ${2}"),
    ("exa", Some(Engine::Postgres), "EXPLAIN ANALYZE ${0}"),
    ("exa", Some(Engine::Duckdb), "EXPLAIN ANALYZE ${0}"),
    ("exa", Some(Engine::Sqlite), "EXPLAIN QUERY PLAN ${0}"),
    ("exa", Some(Engine::Libsql), "EXPLAIN QUERY PLAN ${0}"),
    ("exa", Some(Engine::Mysql), "EXPLAIN ${0}"),
    (
        "insv",
        None,
        "INSERT INTO ${1:table} (${2:columns})\nVALUES (${3:values})",
    ),
    ("selw", Some(Engine::Postgres), SELECT_LIMIT),
    ("selw", Some(Engine::Sqlite), SELECT_LIMIT),
    ("selw", Some(Engine::Libsql), SELECT_LIMIT),
    ("selw", Some(Engine::Mysql), SELECT_LIMIT),
    ("selw", Some(Engine::Duckdb), SELECT_LIMIT),
    ("selw", Some(Engine::Mssql), SELECT_TOP),
    (
        "updw",
        None,
        "UPDATE ${1:table}\nSET ${2:column} = ${3:value}\nWHERE ${4}",
    ),
];

/// The snippets an editor can offer.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SnippetSet {
    snippets: Vec<Arc<Snippet>>,
}

impl SnippetSet {
    /// The snippets shipped with Dbento.
    pub fn built_in() -> SnippetSet {
        let snippets = BUILT_IN
            .into_iter()
            .filter_map(|(trigger, engine, source)| {
                // A body that does not parse is left out; the tests ask for every trigger.
                let body = SnippetBody::parse(source).ok()?;
                Some(Arc::new(Snippet {
                    trigger: trigger.to_owned(),
                    origin: SnippetOrigin::BuiltIn,
                    engine,
                    body,
                }))
            })
            .collect();
        SnippetSet { snippets }
    }

    /// This set and a snippet per file: its word, the one engine it is for, and its body.
    pub(crate) fn with_workspace(
        mut self,
        files: Vec<(String, Option<Engine>, SnippetBody)>,
    ) -> SnippetSet {
        let files = files.into_iter().map(|(trigger, engine, body)| {
            Arc::new(Snippet {
                trigger,
                origin: SnippetOrigin::Workspace,
                engine,
                body,
            })
        });
        self.snippets.extend(files);
        self
    }

    /// The snippets for `engine` whose trigger starts with `prefix`, ignoring case: all
    /// built-ins by trigger, then all workspace snippets by trigger. A workspace snippet for
    /// just `engine` hides the general one of the same word. Nothing for an empty prefix or
    /// outside a statement start.
    pub fn offers(&self, engine: Engine, prefix: &str, statement_start: bool) -> Vec<Arc<Snippet>> {
        if prefix.is_empty() || !statement_start {
            return Vec::new();
        }
        let prefix = prefix.to_lowercase();
        let mut offers: Vec<(bool, String, &Arc<Snippet>)> = self
            .snippets
            .iter()
            .filter(|snippet| snippet.is_for(engine))
            .map(|snippet| {
                let from_file = snippet.origin == SnippetOrigin::Workspace;
                (from_file, snippet.trigger.to_lowercase(), snippet)
            })
            .filter(|(_, word, _)| word.starts_with(&prefix))
            .collect();
        // The words with a file for just this engine; the general file of such a word is hidden.
        let own: HashSet<String> = offers
            .iter()
            .filter(|(from_file, _, snippet)| *from_file && snippet.engine.is_some())
            .map(|(_, word, _)| word.clone())
            .collect();
        offers.retain(|(from_file, word, snippet)| {
            !from_file || snippet.engine.is_some() || !own.contains(word)
        });
        // One sort over both origins would put a file `dela` above the built-in `delw`.
        offers.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        offers
            .into_iter()
            .map(|(_, _, snippet)| Arc::clone(snippet))
            .collect()
    }
}
