//! Query parameters: placeholder detection per engine and the values bound to them.
//!
//! Detection is pure and needs no connection. Values never appear in any `Debug` output.

use std::collections::BTreeMap;
use std::fmt;

use crate::Engine;
use crate::parse_stack::UNCHECKED;

pub(crate) mod pg;
pub(crate) mod sqlite;

#[cfg(test)]
mod tests;

/// How a placeholder is keyed: by its written name, sigil included, or by its number.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ParamName {
    /// A named placeholder as written, sigil included: `:a`, `@a`, `$a`.
    Named(String),
    /// A numbered placeholder: Postgres `$n`, SQLite `?n` or a bare `?`.
    Numbered(u32),
}

/// One placeholder a script takes, with the label it is shown and asked by.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Placeholder {
    /// The key its value is bound by.
    pub name: ParamName,
    /// The placeholder as written: `:customer_id`, `$2`, `?3`.
    pub label: String,
}

impl Placeholder {
    /// Whether a user-given key names this placeholder: the label as written, a bare name
    /// for a `:name`, or a bare number for a numbered placeholder.
    pub fn matches(&self, key: &str) -> bool {
        if key == self.label {
            return true;
        }
        match &self.name {
            // A bare number never names a placeholder SQLite keys by name, such as `:1`.
            ParamName::Named(name) => name
                .strip_prefix(':')
                .is_some_and(|bare| bare == key && !key.bytes().all(|b| b.is_ascii_digit())),
            ParamName::Numbered(n) => key == n.to_string(),
        }
    }
}

/// A value bound to one placeholder.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParamValue {
    /// Text the engine parses against the parameter's type.
    Text(String),
    /// SQL NULL, only ever by explicit choice.
    Null,
}

impl fmt::Debug for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParamValue::Text(_) => f.write_str("Text(..)"),
            ParamValue::Null => f.write_str("Null"),
        }
    }
}

/// The values for one run, keyed by placeholder.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct ParamValues(BTreeMap<ParamName, ParamValue>);

impl ParamValues {
    /// Sets the value for `name`, replacing any earlier one.
    pub fn set(&mut self, name: ParamName, value: ParamValue) {
        self.0.insert(name, value);
    }

    /// The value for `name`, if one was given.
    pub fn get(&self, name: &ParamName) -> Option<&ParamValue> {
        self.0.get(name)
    }

    /// Whether no value was given at all.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every name and its value, ordered by name.
    pub fn iter(&self) -> impl Iterator<Item = (&ParamName, &ParamValue)> {
        self.0.iter()
    }
}

impl fmt::Debug for ParamValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// Why a script's parameters cannot run with the values given.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParamError {
    /// Values were given for an engine that does not take parameters yet.
    #[error("parameters are not supported on {} yet", engine.name())]
    Unsupported {
        /// The connection's engine.
        engine: Engine,
    },
    /// Placeholders with no value, labelled as written, in order of first appearance.
    #[error("no value for {}", names.join(", "))]
    Missing {
        /// The placeholders' labels.
        names: Vec<String>,
    },
    /// Values that no placeholder takes.
    #[error("{} match no parameter; only queries and DML take parameters", names.join(", "))]
    Unused {
        /// The values' labels.
        names: Vec<String>,
    },
    /// A statement's numbering skips indexes.
    #[error(
        "{by} leaves {} unnumbered; number parameters from {}1 without gaps",
        gap_list(by, missing),
        sigil(by)
    )]
    Gap {
        /// The placeholder whose number leaves the gap, as written: `$3`, `?5`.
        by: String,
        /// The indexes nothing takes, ascending.
        missing: Vec<u32>,
    },
    /// Dbento could not read the statement, so it cannot say what parameters it takes.
    #[error("{UNCHECKED}")]
    Unchecked,
}

fn sigil(by: &str) -> &str {
    by.get(..1).unwrap_or("$")
}

/// `$2`, `?3 to ?4` for one contiguous run of two or more, or `?1, ?3`.
fn gap_list(by: &str, missing: &[u32]) -> String {
    let s = sigil(by);
    match missing {
        [first, .., last] if last - first + 1 == missing.len() as u32 => {
            format!("{s}{first} to {s}{last}")
        }
        _ => missing
            .iter()
            .map(|n| format!("{s}{n}"))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// The indexes from 1 up to `max` that `taken` leaves out.
pub(crate) fn gaps(taken: impl IntoIterator<Item = u32>, max: u32) -> Vec<u32> {
    let taken: std::collections::BTreeSet<u32> = taken.into_iter().collect();
    (1..max).filter(|n| !taken.contains(n)).collect()
}

/// The placeholders `sql` takes on `engine`, unique by name in order of first appearance
/// across its statements. Empty for other engines, for text the lexer rejects, and for
/// statements outside queries and DML; `Gap` when a statement's numbering skips an index, and
/// `Unchecked` when a Postgres statement could not be read.
pub fn placeholders(engine: Engine, sql: &str) -> Result<Vec<Placeholder>, ParamError> {
    if engine == Engine::Sqlite {
        return sqlite::placeholders(sql);
    }
    let mut out: Vec<Placeholder> = Vec::new();
    if engine != Engine::Postgres {
        return Ok(out);
    }
    for piece in crate::split::split(sql).iter().filter(|p| !p.blank) {
        let Some(parsed) = pg::piece(sql[piece.range.clone()].trim())? else {
            continue;
        };
        for p in parsed.placeholders() {
            if !out.iter().any(|seen| seen.name == p.name) {
                out.push(p.clone());
            }
        }
    }
    Ok(out)
}

/// Checks `values` against the placeholders of `sql` before anything runs: the engine
/// takes parameters, the numbering has no gaps, every placeholder has a value and every
/// value has a placeholder.
pub fn check_params(engine: Engine, sql: &str, values: &ParamValues) -> Result<(), ParamError> {
    if !matches!(engine, Engine::Postgres | Engine::Sqlite) {
        return if values.is_empty() {
            Ok(())
        } else {
            Err(ParamError::Unsupported { engine })
        };
    }
    let found = placeholders(engine, sql)?;
    let missing: Vec<&Placeholder> = found
        .iter()
        .filter(|p| values.get(&p.name).is_none())
        .collect();
    let unused: Vec<&ParamName> = values
        .iter()
        .map(|(name, _)| name)
        .filter(|name| !found.iter().any(|p| &p.name == *name))
        .collect();
    // A value numbered like a missing placeholder but under another sigil (`?1` for `$1`)
    // is a sigil mix-up, so the value is the one to report; otherwise the missing value is.
    let mixed_up = unused.iter().any(|u| {
        missing
            .iter()
            .any(|m| number(u).is_some_and(|n| Some(n) == number(&m.name)))
    });
    if !missing.is_empty() && !mixed_up {
        return Err(ParamError::Missing {
            names: missing.iter().map(|p| p.label.clone()).collect(),
        });
    }
    if !unused.is_empty() {
        return Err(ParamError::Unused {
            names: unused.iter().map(|name| label(engine, name)).collect(),
        });
    }
    Ok(())
}

/// The number a name carries whatever its sigil: `?1`, `$1`, `:1` and `@1` all carry 1.
fn number(name: &ParamName) -> Option<u32> {
    match name {
        ParamName::Numbered(n) => Some(*n),
        ParamName::Named(n) => n.get(1..).and_then(|digits| digits.parse().ok()),
    }
}

/// A name as the engine writes it: Postgres numbers with `$`, SQLite with `?`.
pub(crate) fn label(engine: Engine, name: &ParamName) -> String {
    match name {
        ParamName::Named(n) => n.clone(),
        ParamName::Numbered(n) if engine == Engine::Postgres => format!("${n}"),
        ParamName::Numbered(n) => format!("?{n}"),
    }
}
