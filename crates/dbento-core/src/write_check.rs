//! The question to ask before a statement that may write runs on a connection that confirms writes.

use crate::Engine;
use crate::session::{Classification, Outcome, Writes};

mod label;
pub use label::statement_label;

/// What to ask before a statement that may write runs on a connection that confirms writes.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteQuestion {
    /// What runs, as [`statement_label`] names it: "UPDATE", "SET", "insertOne" or "statement".
    pub label: String,
    /// The parser could not read the statement (`Writes::Unknown`).
    pub unreadable: bool,
}

impl WriteQuestion {
    /// A question naming `label`, flagged `unreadable` when the parser could not read it.
    pub fn new(label: impl Into<String>, unreadable: bool) -> Self {
        Self {
            label: label.into(),
            unreadable,
        }
    }
}

/// The question to ask before `sql` runs on `engine`, or `None` when its classification says it
/// only reads, or only controls the transaction or the session's settings.
pub fn write_question(
    engine: Engine,
    sql: &str,
    classification: &Classification,
) -> Option<WriteQuestion> {
    if classification.session_only {
        return None;
    }
    let unreadable = match classification.writes {
        Writes::No => return None,
        Writes::Yes => false,
        Writes::Unknown => true,
    };
    let label = statement_label(
        engine,
        sql,
        classification.writes,
        &classification.unguarded,
    );
    Some(WriteQuestion::new(label, unreadable))
}

/// What to warn after a statement classified as `writes` when the server ran more statements than
/// Dbento counted, so nobody was asked about the rest. SurrealDB only, and never on a read-only
/// session, which undoes them.
pub fn unasked_note(
    engine: Engine,
    writes: Writes,
    outcome: &Outcome,
    read_only: bool,
) -> Option<String> {
    let more = outcome.extra_results;
    if engine != Engine::Surrealdb || read_only || writes != Writes::No || more == 0 {
        return None;
    }
    let (noun, them) = match more {
        1 => ("statement", "it"),
        _ => ("statements", "them"),
    };
    Some(format!(
        "The server ran {more} more {noun} than Dbento counted, so it did not ask about {them}. \
         Check what was saved."
    ))
}

#[cfg(test)]
mod tests;
