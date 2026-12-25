//! The yes-or-no prompt asked before an unguarded statement runs: an `UPDATE` or `DELETE`
//! without `WHERE`, a `MERGE` that nothing limits, a `DROP`, a `TRUNCATE`, a MongoDB update or
//! delete with an empty filter, or a Redis `FLUSHDB` or `FLUSHALL`, and before any statement that
//! may write on a connection that confirms writes.

use std::io::{self, BufRead, IsTerminal, Write};

use dbento_core::{Unguarded, WriteQuestion};

use crate::interrupt::Interrupt;

/// The phrase for the prompt and refusal, and the JSON `reason`, for an unguarded write.
pub(crate) fn unguarded_words(kind: Unguarded) -> (&'static str, &'static str) {
    let reason = match kind {
        Unguarded::DeleteWithoutWhere => "delete_without_where",
        Unguarded::UpdateWithoutWhere => "update_without_where",
        Unguarded::Drop => "drop",
        Unguarded::Truncate => "truncate",
        Unguarded::UpdateAllDocuments => "update_all_documents",
        Unguarded::DeleteAllDocuments => "delete_all_documents",
        Unguarded::FlushKeys => "flush_keys",
        Unguarded::MergeWithoutCondition => "merge_without_condition",
        _ => "unguarded_write",
    };
    (kind.label(), reason)
}

/// Why a statement was asked about, and on which connection; it words the prompt, the
/// refusal note and the JSON fields alike.
pub(crate) struct Refusal {
    why: Why,
    connection: String,
    /// `Some(is_production)` when the connection confirms writes, else `None`.
    production: Option<bool>,
}

/// What made the statement need a yes.
pub(crate) enum Why {
    Unguarded(Unguarded),
    Write { label: String, unreadable: bool },
}

impl Refusal {
    /// The question for `connection`; `production` is `Some(is_production)` only when the
    /// connection confirms writes.
    pub(crate) fn new(why: Why, connection: &str, production: Option<bool>) -> Self {
        Self {
            why,
            connection: connection.to_owned(),
            production,
        }
    }

    /// A refusal for a statement that may write, from its core question.
    pub(crate) fn write(question: WriteQuestion, connection: &str, production: bool) -> Self {
        let why = Why::Write {
            label: question.label,
            unreadable: question.unreadable,
        };
        Self::new(why, connection, Some(production))
    }

    /// The JSON `reason`: the unguarded kind, or `confirm_write`.
    pub(crate) fn reason(&self) -> &'static str {
        match &self.why {
            Why::Unguarded(kind) => unguarded_words(*kind).1,
            Why::Write { .. } => "confirm_write",
        }
    }

    /// The JSON `production` flag, present only on a connection that confirms writes.
    pub(crate) fn production(&self) -> Option<bool> {
        self.production
    }

    /// The question asked on a terminal.
    pub(crate) fn prompt(&self) -> String {
        let place = self.place();
        match &self.why {
            Why::Unguarded(kind) => format!("{} on {place}; run it?", unguarded_words(*kind).0),
            Why::Write {
                unreadable: true, ..
            } => format!("Dbento cannot read this statement, so it may write, on {place}; run it?"),
            Why::Write { label, .. } => format!("{label} may change data on {place}; run it?"),
        }
    }

    /// The stderr note for statement `index` (counted from 0) once it was refused.
    pub(crate) fn note(&self, index: usize) -> String {
        let n = index + 1;
        let place = self.place();
        match &self.why {
            // Off a confirming connection the note keeps its older, placeless wording.
            Why::Unguarded(kind) if self.production.is_none() => format!(
                "refused: statement {n}: {}; pass --yes to run it",
                unguarded_words(*kind).0
            ),
            Why::Unguarded(kind) => format!(
                "refused: statement {n}: {} on {place}; pass --yes to run it",
                unguarded_words(*kind).0
            ),
            Why::Write {
                unreadable: true, ..
            } => format!(
                "refused: statement {n}: Dbento cannot read it, so it may write, on {place}; \
                 pass --yes to run it"
            ),
            Why::Write { label, .. } => format!(
                "refused: statement {n}: {label} may change data on {place}; pass --yes to run it"
            ),
        }
    }

    /// `production '<conn>'` on a production connection, else `'<conn>'`.
    fn place(&self) -> String {
        if self.production == Some(true) {
            format!("production '{}'", self.connection)
        } else {
            format!("'{}'", self.connection)
        }
    }
}

/// Whether stdin is a person at a terminal. Debug builds also accept the test seam
/// `DBENTO_TEST_ASSUME_TTY`, so integration tests can answer through a pipe.
pub(crate) fn stdin_is_terminal() -> bool {
    io::stdin().is_terminal()
        || (cfg!(debug_assertions) && std::env::var_os("DBENTO_TEST_ASSUME_TTY").is_some())
}

/// True when `yes` is set, or a terminal answers `y` or `yes` to `question` on stderr.
/// Without a terminal, on any other answer, a read failure or a Ctrl-C, the answer is no.
pub(crate) async fn confirm(question: &str, yes: bool, interrupt: &Interrupt) -> bool {
    if yes {
        return true;
    }
    if !stdin_is_terminal() {
        return false;
    }
    let mut stderr = io::stderr();
    if write!(stderr, "{question} [y/N] ")
        .and_then(|()| stderr.flush())
        .is_err()
    {
        return false;
    }
    // The read blocks a pool thread that a Ctrl-C cannot wake, so the press wins the race
    // and the read is abandoned; `main` shuts the runtime down without waiting for it.
    let read = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).map(|_| line)
    });
    let line = tokio::select! {
        read = read => match read {
            Ok(Ok(line)) => line,
            _ => return false,
        },
        () = interrupt.wait() => {
            eprintln!();
            return false;
        }
    };
    let answer = line.trim().to_ascii_lowercase();
    answer == "y" || answer == "yes"
}

#[cfg(test)]
mod tests {
    use super::{Refusal, Why};
    use dbento_core::{Unguarded, WriteQuestion};

    fn write(label: &str, unreadable: bool, production: bool) -> Refusal {
        Refusal::write(WriteQuestion::new(label, unreadable), "lite", production)
    }

    fn unguarded(production: Option<bool>) -> Refusal {
        Refusal::new(
            Why::Unguarded(Unguarded::DeleteWithoutWhere),
            "lite",
            production,
        )
    }

    #[test]
    fn the_prompt_names_the_statement_and_where_it_runs() {
        assert_eq!(
            write("UPDATE", false, true).prompt(),
            "UPDATE may change data on production 'lite'; run it?"
        );
        assert_eq!(
            write("UPDATE", false, false).prompt(),
            "UPDATE may change data on 'lite'; run it?"
        );
        assert_eq!(
            write("statement", true, true).prompt(),
            "Dbento cannot read this statement, so it may write, on production 'lite'; run it?"
        );
        assert_eq!(
            unguarded(Some(true)).prompt(),
            "DELETE without WHERE on production 'lite'; run it?"
        );
        assert_eq!(
            unguarded(None).prompt(),
            "DELETE without WHERE on 'lite'; run it?"
        );
    }

    #[test]
    fn the_note_counts_from_one_and_keeps_the_old_wording_off_a_confirming_connection() {
        assert_eq!(
            write("INSERT", false, true).note(0),
            "refused: statement 1: INSERT may change data on production 'lite'; pass --yes to run it"
        );
        assert_eq!(
            write("INSERT", false, false).note(2),
            "refused: statement 3: INSERT may change data on 'lite'; pass --yes to run it"
        );
        assert_eq!(
            write("statement", true, false).note(1),
            "refused: statement 2: Dbento cannot read it, so it may write, on 'lite'; \
             pass --yes to run it"
        );
        assert_eq!(
            unguarded(Some(false)).note(0),
            "refused: statement 1: DELETE without WHERE on 'lite'; pass --yes to run it"
        );
        assert_eq!(
            unguarded(None).note(0),
            "refused: statement 1: DELETE without WHERE; pass --yes to run it"
        );
    }
}
