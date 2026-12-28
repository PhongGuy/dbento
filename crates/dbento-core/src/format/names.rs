//! Where a keyword of the layout's list may be a name instead, on engines that keep a name's case.

use super::lex::Kind;
use super::{Layout, listed};
use crate::Engine;

/// The words of the keyword list that every MySQL and MariaDB version reserves, so that bare they
/// are never a name.
const MYSQL_RESERVED: &str = "all alter and as asc before between by case constraint create cross default delete \
    desc distinct drop each else exists explain false fetch for foreign from group having if in \
    index inner insert interval into is join key left like limit natural not null on or order \
    outer partition primary references replace right select set table then trigger true union \
    unique update using values when where with";

/// The words of the keyword list that SQLite takes for a name. WITH is one too, but it opens the
/// query of a view after AS.
const SQLITE_NAMES: &str = "after any asc before begin by conflict cross current desc do each end execute explain \
    fetch filter first following for full function if ilike inner interval key language last \
    lateral left like locked natural next nothing nowait nulls offset only outer over partition \
    preceding recursive replace returns right rollback row rows skip some trigger unbounded view \
    window within";

impl Layout<'_> {
    /// Whether the keyword `word` at `i`, in lower case, may be a name whose case the engine
    /// keeps, so it stays as written.
    pub(super) fn may_be_name(&self, i: usize, word: &str) -> bool {
        match self.engine {
            Engine::Mysql => !listed(MYSQL_RESERVED, word) && !self.mysql_keyword(i, word),
            // An alias heads a column of the result, and a bare DEFAULT is stored as a string.
            Engine::Sqlite | Engine::Libsql | Engine::Duckdb => {
                matches!(self.prev_word(i).as_deref(), Some("as" | "default"))
                    && listed(SQLITE_NAMES, word)
            }
            // Postgres folds a bare name, and the T-SQL list holds reserved words only.
            Engine::Postgres
            | Engine::Mssql
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3 => false,
        }
    }

    /// Whether the word at `i`, which MySQL allows as a table name or an alias, stands where only
    /// the keyword can. A place this does not know leaves the word as written.
    fn mysql_keyword(&self, i: usize, word: &str) -> bool {
        let prev = self.prev_code(i);
        // What a versioned comment adds in front of the word is code to some servers.
        let hidden = (prev.map_or(0, |p| p + 1)..i).any(|j| {
            self.toks[j].kind == Kind::BlockComment
                && ["/*!", "/*M!", "/*m!"]
                    .iter()
                    .any(|mark| self.text(j).starts_with(mark))
        });
        if hidden {
            return false;
        }
        let is = |at: Option<usize>, words: &[&str]| {
            at.is_some_and(|j| words.iter().any(|w| self.text(j).eq_ignore_ascii_case(w)))
        };
        let kind = prev.map(|p| self.toks[p].kind);
        let (earlier, next) = (prev.and_then(|p| self.prev_code(p)), self.next_code(i + 1));
        let starts = prev.is_none() || is(prev, &[";"]);
        match word {
            "commit" | "rollback" | "execute" | "do" => starts,
            "begin" => starts || (is(prev, &["row"]) && is(earlier, &["each"])),
            "end" => starts || self.closes_case(i),
            // `1a` can be a name, so only digits count.
            "offset" => {
                kind == Some(Kind::Param)
                    || prev.is_some_and(|p| self.text(p).bytes().all(|c| c.is_ascii_digit()))
            }
            "escape" => matches!(kind, Some(Kind::String | Kind::Param)),
            "any" | "some" => kind == Some(Kind::Op) && is(next, &["("]),
            "view" | "function" => {
                is(prev, &["create", "alter", "drop"])
                    || (is(prev, &["replace"]) && is(earlier, &["or"]))
            }
            "recursive" => is(prev, &["with"]),
            "over" => is(prev, &[")"]) && is(next, &["("]),
            "after" => is(next, &["insert", "update", "delete"]),
            "skip" | "nowait" => is(prev, &["update"]) && is(earlier, &["for"]),
            "locked" => prev.is_some_and(|p| is(prev, &["skip"]) && self.mysql_keyword(p, "skip")),
            "row" if is(prev, &["each"]) => true,
            "row" | "rows" | "current" | "unbounded" | "preceding" | "following" => {
                self.in_window(i)
            }
            _ => false,
        }
    }

    /// Whether the `END` at `i` closes a `CASE` of its own paren level.
    fn closes_case(&self, i: usize) -> bool {
        let (mut depth, mut ends) = (0usize, 0usize);
        for j in (0..i).rev() {
            let text = self.text(j);
            let word = depth == 0 && self.toks[j].kind == Kind::Word;
            if text == ")" {
                depth += 1;
            } else if depth == 0 && matches!(text, "(" | ";") {
                return false;
            } else if text == "(" {
                depth -= 1;
            } else if word && text.eq_ignore_ascii_case("end") {
                ends += 1;
            } else if word && text.eq_ignore_ascii_case("case") {
                if ends == 0 {
                    return true;
                }
                ends -= 1;
            }
        }
        false
    }

    /// Whether token `i` stands directly in the parens of an `OVER (...)`, which hold no table.
    fn in_window(&self, i: usize) -> bool {
        let mut depth = 0usize;
        for j in (0..i).rev() {
            match self.text(j) {
                ")" => depth += 1,
                "(" if depth == 0 => {
                    return self
                        .prev_code(j)
                        .is_some_and(|p| self.text(p).eq_ignore_ascii_case("over"));
                }
                "(" => depth -= 1,
                ";" if depth == 0 => return false,
                _ => {}
            }
        }
        false
    }
}
