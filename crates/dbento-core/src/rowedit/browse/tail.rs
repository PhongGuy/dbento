//! The one rule for what Dbento writes after a user's WHERE text that some session may read as
//! leaving a quote or comment open.

use super::{Browse, BrowseError, filter};
use crate::Engine;
use crate::format::{open_somewhere, tokens_hold_no_marks};
use crate::introspect::{mysql_hex, quote_literal};

/// How the SQL after the WHERE text of one browse is written.
#[derive(Debug, Clone, Copy)]
pub(super) struct Tail {
    engine: Engine,
    open: bool,
}

impl Tail {
    /// The tail of `browse`, whose WHERE text decides whether it needs the rule.
    pub(super) fn of(engine: Engine, browse: &Browse) -> Tail {
        let open = filter(browse).is_some_and(|text| open_somewhere(engine, text));
        Tail { engine, open }
    }

    /// The tail of a browse without a WHERE text.
    pub(super) fn plain(engine: Engine) -> Tail {
        Tail {
            engine,
            open: false,
        }
    }

    pub(super) fn engine(self) -> Engine {
        self.engine
    }

    /// `text` as a literal; on MySQL after an open text always in hex, which holds no mark.
    pub(super) fn literal(self, text: &str) -> String {
        if self.open && self.engine == Engine::Mysql {
            mysql_hex(text)
        } else {
            quote_literal(self.engine, text)
        }
    }

    /// Refuses `sql`, all that follows the WHERE text, when that text is open somewhere and a value
    /// or name in `sql` holds a mark.
    pub(super) fn check(self, sql: &str) -> Result<(), BrowseError> {
        // Dbento's own quotes come in pairs. When they hold no mark, whatever the text left open is
        // still open at the end, so the server refuses the statement instead of running a value. A
        // `;` counts as a mark, since MySQL runs what stands before it on its own.
        if self.open && !tokens_hold_no_marks(self.engine, sql) {
            return Err(BrowseError::Unterminated);
        }
        Ok(())
    }
}
