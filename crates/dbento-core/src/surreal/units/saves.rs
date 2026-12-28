//! Which part of a unit's answer proves that its writes were saved, or were not.

use super::{first_doubt, statements};
use crate::session::Writes;
use crate::surreal::classify::{doubt_hides_write, surreal_classification};
use crate::surreal::lex::{alternates, dispute, lex};

/// How much of a unit's answer must be read before its writes are known to be saved or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Saves {
    /// The unit saves nothing, whatever became of it.
    Never,
    /// The result of this statement, counted from 0, settles the last write.
    Through(u64),
    /// Only the unit's own end does.
    AtEnd,
}

/// What the unit `text` may save, and when that is settled.
pub(crate) fn saves(text: &str) -> Saves {
    let writes = |text: &str| surreal_classification(text).writes != Writes::No;
    let (toks, error) = lex(text);
    let doubtful = error.is_some()
        || dispute(text).is_some()
        || first_doubt(text, &toks, &alternates(text)).is_some()
        || doubt_hides_write(text).is_some();
    if doubtful {
        return if writes(text) {
            Saves::AtEnd
        } else {
            Saves::Never
        };
    }
    let mut last = Saves::Never;
    // The open transaction, and whether it wrote; one that never commits saves nothing.
    let mut open: Option<bool> = None;
    for (at, statement) in (0..).zip(statements(text, &toks, None)) {
        if statement.headed(&toks, "begin") {
            open.get_or_insert(false);
        } else if statement.headed(&toks, "cancel") {
            open = None;
        } else if statement.headed(&toks, "commit") {
            if open.take() == Some(true) {
                return Saves::AtEnd;
            }
        } else if writes(&text[statement.range.clone()]) {
            match &mut open {
                Some(wrote) => *wrote = true,
                None => last = Saves::Through(at),
            }
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::{Saves, saves};

    #[test]
    fn a_units_writes_settle_at_its_last_one_or_at_the_end_of_a_transaction() {
        for (src, settled) in [
            ("SELECT * FROM a", Saves::Never),
            ("CREATE a", Saves::Through(0)),
            ("RETURN fn::unknown()", Saves::Through(0)),
            ("LET $x = 1; RETURN $x", Saves::Never),
            (
                "LET $x = 1; CREATE a; CREATE b; RETURN $x",
                Saves::Through(2),
            ),
            ("BEGIN; CREATE a; COMMIT", Saves::AtEnd),
            ("BEGIN; SELECT * FROM a; COMMIT", Saves::Never),
            ("BEGIN; CREATE a", Saves::Never),
            ("BEGIN; CREATE a; CANCEL", Saves::Never),
            // A LET holds what follows the transaction in the same unit.
            (
                "BEGIN; LET $x = 1; CREATE a; CANCEL; CREATE b",
                Saves::Through(4),
            ),
            (
                "LET $x = 1; BEGIN; CREATE a; COMMIT; RETURN 1",
                Saves::AtEnd,
            ),
        ] {
            assert_eq!(saves(src), settled, "{src}");
        }
    }

    // Where the statements cannot be told apart, no index can be trusted.
    #[test]
    fn a_doubtful_text_settles_only_at_its_end() {
        for src in [
            "CREATE a; CREATE 'b",
            "SELECT * FROM vt ORDER value / 2; CREATE o1:1; RETURN 4 / 2",
            // Here neither reading shows the CREATE.
            "RETURN 1.. / ->x.?; RETURN /\"/ && a:..; CREATE zz; RETURN /\"/",
            // One version saves the second record, another reads it as a comment.
            "CREATE a; SELECT 1 -- c\r, 2",
            "-- c\rCREATE a; CREATE b\n",
        ] {
            assert_eq!(saves(src), Saves::AtEnd, "{src}");
        }
    }
}
