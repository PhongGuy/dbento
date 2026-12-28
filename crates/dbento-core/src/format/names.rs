//! Which words of a text are keywords and nothing else, on the engines that keep a name in the
//! case it was written in. A word is a name until its place proves otherwise: recasing a name
//! renames a column, a heading or a table, and leaving a keyword as written costs nothing.

use super::lex::{Kind, Tok};
use super::listed;
use crate::Engine;

/// The words of the keyword list that no SQLite table, column or alias can be called unquoted.
pub(super) const SQLITE_RESERVED: &str = "all alter and as between case commit constraint create default delete \
    distinct drop else escape except exists foreign from group having in index insert intersect \
    into is join limit not nothing null on or order primary references returning select set table \
    then union unique update using values when where";

/// The words of the keyword list in DuckDB's `reserved` category. After AS, as a struct key and as
/// a label before a colon they are names all the same.
pub(super) const DUCKDB_RESERVED: &str = "all and any as asc case constraint create default desc distinct do else end \
    except false fetch for foreign from group having in intersect into lateral limit not null \
    offset on only or order primary references returning select some table then true union unique \
    using when where window with";

/// The words of the keyword list that every MySQL and MariaDB version reserves.
pub(super) const MYSQL_RESERVED: &str = "all alter and as asc before between by case constraint create cross default delete \
    desc distinct drop each else exists explain false fetch for foreign from group having if in \
    index inner insert interval into is join key left like limit natural not null on or order \
    outer partition primary references replace right select set table then trigger true union \
    unique update using values when where with";

/// Words outside the keyword list that take an operand, so what follows them is one.
const OPERATORS: &str = "collate div glob match mod regexp rlike similar xor";

const JOIN_WORDS: [&str; 7] = [
    "natural", "left", "right", "full", "inner", "cross", "outer",
];

/// Whether `engine` keeps the case of an unquoted name somewhere a user can see it.
pub(super) fn keeps_case(engine: Engine) -> bool {
    matches!(
        engine,
        Engine::Sqlite | Engine::Libsql | Engine::Duckdb | Engine::Mysql
    )
}

/// For each of `toks`, whether it is a word that can only be a keyword there. `complete` says that
/// no text follows the last token; otherwise nothing is known about that token.
pub(super) fn keywords(engine: Engine, sql: &str, toks: &[Tok], complete: bool) -> Vec<bool> {
    let mut code = Vec::with_capacity(toks.len());
    let mut hidden = false;
    for (at, t) in toks.iter().enumerate() {
        let text = &sql[t.range.clone()];
        match t.kind {
            Kind::Space | Kind::LineComment => {}
            // What a versioned comment holds is code to some servers.
            Kind::BlockComment => {
                hidden |= ["/*!", "/*M!", "/*m!"].iter().any(|m| text.starts_with(m));
            }
            Kind::Word
            | Kind::QuotedIdent
            | Kind::String
            | Kind::Number
            | Kind::Param
            | Kind::Punct
            | Kind::Op => {
                let text = if t.kind == Kind::Word {
                    text.to_ascii_lowercase()
                } else if text.len() <= 2 {
                    text.to_owned()
                } else {
                    // Only the first two bytes of a longer literal or operator are ever asked for.
                    String::from_utf8_lossy(&text.as_bytes()[..2]).into_owned()
                };
                code.push(Code {
                    at,
                    kind: t.kind,
                    text,
                    hidden: std::mem::take(&mut hidden),
                    keyword: false,
                    opener: None,
                });
            }
        }
    }
    let mut reader = Reader {
        engine,
        complete,
        code,
        now: Frame::default(),
        outer: Vec::new(),
        statement: Statement::default(),
    };
    for k in 0..reader.code.len() {
        reader.read(k);
    }
    let mut out = vec![false; toks.len()];
    for c in reader.code {
        out[c.at] = c.keyword;
    }
    out
}

/// One token that is code: its place among all tokens, and its text with a word in lower case.
struct Code {
    at: usize,
    kind: Kind,
    text: String,
    /// A versioned comment stands before it.
    hidden: bool,
    keyword: bool,
    /// The `(` that this `)` closes.
    opener: Option<usize>,
}

/// The part of a query a token stands in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Clause {
    #[default]
    Start,
    Into,
    /// Table references, where a word after a name is its alias.
    Tables,
    /// The condition of a join.
    On,
    Order,
    Limit,
    Windows,
    Other,
}

/// What a paren holds, where that decides what a word in it can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Holds {
    #[default]
    Code,
    Window,
    IndexColumns,
    TableColumns,
}

/// One paren level, or the statement itself.
#[derive(Debug, Default)]
struct Frame {
    holds: Holds,
    opener: usize,
    clause: Clause,
    /// A `SELECT`, `FROM` or `VALUES` has started a query.
    query: bool,
    with: bool,
    insert: bool,
    update: bool,
    joined: bool,
    conflict: bool,
    /// `ROWS`, `RANGE` or `GROUPS` has started a window's frame.
    span: bool,
    cases: usize,
    /// A `SELECT` has started the query, so its columns and tables can have aliases.
    selects: bool,
    /// The open brackets, each with whether a `FOR` has made it a list comprehension.
    lists: Vec<bool>,
}

/// What a statement is, from its first words.
#[derive(Debug, Default)]
struct Statement {
    /// Past the first word, and past `EXPLAIN` and what follows it.
    started: bool,
    verb: String,
    /// What a `CREATE`, `ALTER` or `DROP` is about.
    object: String,
    /// A `CREATE VIRTUAL TABLE`.
    module: bool,
    /// The open `BEGIN`s of a trigger, a routine or an event, each with whether it was a sure
    /// keyword, so its `END` comes out alike.
    blocks: Vec<bool>,
}

/// A single forward pass that keeps what it needs of the text behind it, so its cost is linear.
struct Reader {
    engine: Engine,
    complete: bool,
    code: Vec<Code>,
    /// The innermost open paren, or the statement when none is.
    now: Frame,
    outer: Vec<Frame>,
    statement: Statement,
}

impl Reader {
    fn read(&mut self, k: usize) {
        if self.code[k].kind == Kind::Word {
            self.code[k].keyword = self.is_keyword(k);
        }
        self.advance(k);
    }

    /// The text of token `k`, empty outside the text.
    fn text(&self, k: Option<usize>) -> &str {
        k.and_then(|k| self.code.get(k))
            .map_or("", |c| c.text.as_str())
    }

    fn back(&self, k: usize, n: usize) -> &str {
        self.text(k.checked_sub(n))
    }

    fn ahead(&self, k: usize, n: usize) -> &str {
        self.text(Some(k + n))
    }

    fn ahead_kind(&self, k: usize, n: usize) -> Option<Kind> {
        self.code.get(k + n).map(|c| c.kind)
    }

    /// Whether the token `n` before `k` is a sure keyword and one of `words`.
    fn after(&self, k: usize, n: usize, words: &[&str]) -> bool {
        k.checked_sub(n)
            .is_some_and(|p| self.code[p].keyword && words.contains(&self.code[p].text.as_str()))
    }

    fn top(&self) -> bool {
        self.outer.is_empty()
    }

    fn reserved(&self, word: &str) -> bool {
        let list = match self.engine {
            Engine::Sqlite | Engine::Libsql => SQLITE_RESERVED,
            Engine::Duckdb => DUCKDB_RESERVED,
            Engine::Mysql => MYSQL_RESERVED,
            Engine::Postgres
            | Engine::Mssql
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3 => "",
        };
        listed(list, word)
    }

    /// Whether token `k` ends a value or a name, so that no name can follow but an alias.
    fn ends_operand(&self, k: Option<usize>) -> bool {
        let Some(c) = k.and_then(|k| self.code.get(k)) else {
            return false;
        };
        match c.kind {
            Kind::QuotedIdent | Kind::String | Kind::Number | Kind::Param => true,
            Kind::Punct | Kind::Op => matches!(c.text.as_str(), ")" | "]" | "}"),
            Kind::Word if c.keyword => {
                matches!(c.text.as_str(), "null" | "true" | "false" | "end")
            }
            Kind::Word => !listed(OPERATORS, &c.text),
            Kind::Space | Kind::LineComment | Kind::BlockComment => false,
        }
    }

    /// Whether token `k` can only open a value, so that the word before it is no alias.
    fn opens_operand(&self, k: usize) -> bool {
        let Some(c) = self.code.get(k) else {
            return false;
        };
        match c.kind {
            Kind::QuotedIdent | Kind::String | Kind::Number | Kind::Param => true,
            Kind::Punct => c.text == "(",
            Kind::Op => matches!(c.text.as_str(), "-" | "+" | "~" | "{"),
            Kind::Word => {
                matches!(
                    c.text.as_str(),
                    "null" | "true" | "false" | "case" | "not" | "any" | "all" | "some"
                ) || !(self.reserved(&c.text) || JOIN_WORDS.contains(&c.text.as_str()))
            }
            Kind::Space | Kind::LineComment | Kind::BlockComment => false,
        }
    }

    fn is_keyword(&self, k: usize) -> bool {
        let word = self.code[k].text.as_str();
        let (prev, next) = (self.back(k, 1), self.ahead(k, 1));
        if !super::recasable(word) || prev == "." || next == "." {
            return false;
        }
        if !self.complete && k + 1 == self.code.len() {
            return false;
        }
        // A virtual table's module gets its arguments as they are written.
        if self.statement.module && !self.top() {
            return false;
        }
        // A struct key and a label before its value take any word.
        let duck = self.engine == Engine::Duckdb;
        if duck && next.starts_with(':') && next != "::" {
            return false;
        }
        let after_as = self.after(k, 1, &["as"]);
        if after_as && (duck || !self.reserved(word)) {
            return self.opens_query_after_as(k);
        }
        self.reserved(word) || (!self.code[k].hidden && self.placed(k))
    }

    /// Whether the word after the `AS` before `k` starts the query of a view, a table or a common
    /// table expression, and is no label.
    fn opens_query_after_as(&self, k: usize) -> bool {
        let f = &self.now;
        let word = self.code[k].text.as_str();
        if f.query {
            return false;
        }
        if f.with {
            return word == "not" && self.ahead(k, 1) == "materialized";
        }
        self.top()
            && matches!(self.statement.verb.as_str(), "create" | "prepare")
            && matches!(word, "select" | "with" | "values" | "from" | "table")
    }

    /// Whether a word that can be a name stands where only the keyword fits.
    fn placed(&self, k: usize) -> bool {
        let word = self.code[k].text.as_str();
        let (prev, next, next2) = (self.back(k, 1), self.ahead(k, 1), self.ahead(k, 2));
        let f = &self.now;
        let s = &self.statement;
        let operand = self.ends_operand(k.checked_sub(1));
        // EXPLAIN takes a statement or, on MySQL, the name of a table.
        let first = !s.started;
        let alone = first && !self.after(k, 1, &["explain"]);
        // The main statement after its common table expressions.
        let after_with = f.with && !f.query && prev == ")";
        let leads = first || after_with;
        let ddl = matches!(s.verb.as_str(), "create" | "alter" | "drop");
        let trigger = s.verb == "create" && s.object == "trigger";
        let orders = (f.clause == Clause::Order || f.holds == Holds::IndexColumns)
            && (operand || (word == "nulls" && self.after(k, 1, &["asc", "desc"])));
        let expression = f.holds != Holds::TableColumns
            && !matches!(f.clause, Clause::Tables | Clause::Into)
            && !(self.top() && f.clause == Clause::Start);
        let span_part = f.span
            && (self.after(k, 1, &["rows", "between", "and"])
                || matches!(prev, "range" | "groups"));
        match word {
            "explain" | "commit" => alone,
            "execute" => alone || (trigger && self.after(k, 1, &["row"])),
            "rollback" => {
                alone
                    || self.after(k, 1, &["conflict"])
                    || (self.after(k, 1, &["or"]) && self.after(k, 2, &["insert", "update"]))
            }
            "replace" => {
                (leads && next != "(")
                    || self.after(k, 1, &["conflict"])
                    || (self.after(k, 1, &["or"])
                        && self.after(k, 2, &["insert", "update", "create"]))
            }
            "do" => alone || (f.conflict && matches!(next, "nothing" | "update")),
            "nothing" => self.after(k, 1, &["do"]),
            "alter" => alone || (s.verb == "alter" && operand && next == "column"),
            "drop" => {
                alone
                    || (s.verb == "alter"
                        && operand
                        && matches!(next, "column" | "constraint" | "default" | "not"))
            }
            "begin" => self.begins(k),
            "end" => self.ends(k),
            "with" => {
                leads
                    || (prev == "("
                        && f.holds == Holds::Code
                        && matches!(self.ahead_kind(k, 1), Some(Kind::Word | Kind::QuotedIdent))
                        && (next2 == "as" || next == "recursive"))
                    || (f.clause == Clause::Into && operand && matches!(next2, "as" | "("))
            }
            "recursive" => {
                self.after(k, 1, &["with"])
                    && matches!(self.ahead_kind(k, 1), Some(Kind::Word | Kind::QuotedIdent))
                    && next != "as"
            }
            "insert" | "update" | "delete" => {
                leads
                    || (trigger
                        && matches!(prev, "after" | "before" | "of" | "or")
                        && matches!(next, "on" | "of" | "or"))
                    || (ddl
                        && self.after(k, 1, &["on"])
                        && matches!(next, "cascade" | "set" | "no" | "restrict"))
                    || (word == "update" && self.after(k, 1, &["for", "do"]))
                    || (s.verb == "merge" && self.after(k, 1, &["then"]))
            }
            "set" => {
                alone
                    || self.after(k, 1, &["update", "delete"])
                    || (f.update && f.clause == Clause::Tables && operand && next != "set")
                    || (s.verb == "alter" && operand && matches!(next, "default" | "not" | "data"))
            }
            "values" => {
                self.after(k, 1, &["default"])
                    || (next == "("
                        && (leads
                            || prev == "("
                            || (f.clause == Clause::Into && operand)
                            || self.after(k, 1, &["union", "all", "except", "intersect"])))
            }
            "view" | "trigger" | "index" | "function" => {
                self.after(k, 1, &["create", "alter", "drop"])
                    || (self.after(k, 1, &["replace"]) && self.after(k, 2, &["or"]))
                    || (matches!(prev, "temp" | "temporary" | "materialized" | "unique")
                        && self.back(k, 2) == "create")
                    || (word == "function" && self.after(k, 1, &["execute"]))
            }
            "if" => {
                (ddl && (next == "exists" || (next == "not" && next2 == "exists")))
                    || (operand && f.lists.last() == Some(&true))
            }
            "exists" => {
                self.after(k, 1, &["if"])
                    || (self.after(k, 1, &["not"]) && self.after(k, 2, &["if"]))
                    || (next == "(" && matches!(next2, "select" | "with" | "from"))
            }
            "after" | "before" => {
                trigger
                    && matches!(next, "insert" | "update" | "delete")
                    && !matches!(prev, "trigger" | "exists")
            }
            "for" => {
                (trigger && next == "each" && next2 == "row")
                    || (f.query && operand && next == "update")
            }
            "each" => self.after(k, 1, &["for"]) && next == "row",
            "row" => self.after(k, 1, &["each", "current"]),
            "by" => {
                self.after(k, 1, &["group", "order", "partition"])
                    || (next == "name"
                        && ((f.clause == Clause::Into && operand)
                            || self.after(k, 1, &["union", "all"])))
            }
            "partition" => {
                f.holds == Holds::Window
                    && f.clause == Clause::Start
                    && next == "by"
                    && (prev == "(" || operand)
            }
            "natural" | "left" | "right" | "full" | "inner" | "cross" | "outer" => {
                // MySQL has no full join, so there `t full join u` calls t `full`.
                !(word == "full" && self.engine == Engine::Mysql)
                    && self.joins(k)
                    && (operand || self.after(k, 1, &JOIN_WORDS))
            }
            "join" => {
                matches!(f.clause, Clause::Tables | Clause::On)
                    && (operand || self.after(k, 1, &JOIN_WORDS))
            }
            "between" if f.span => {
                self.after(k, 1, &["rows"]) || matches!(prev, "range" | "groups")
            }
            "like" | "between" => {
                expression && (operand || self.after(k, 1, &["not"])) && self.opens_operand(k + 1)
            }
            "ilike" => {
                self.engine == Engine::Duckdb
                    && expression
                    && (operand || self.after(k, 1, &["not"]))
                    && self.opens_operand(k + 1)
            }
            "is" => {
                expression
                    && operand
                    && (matches!(next, "not" | "distinct") || self.opens_operand(k + 1))
            }
            "escape" => {
                self.after(k, 2, &["like", "ilike"])
                    && operand
                    && matches!(self.ahead_kind(k, 1), Some(Kind::String | Kind::Param))
            }
            "asc" | "desc" => {
                orders || (self.after(k, 1, &["key"]) && self.after(k, 2, &["primary"]))
            }
            "nulls" => orders && matches!(next, "first" | "last"),
            "first" | "last" => self.after(k, 1, &["nulls"]),
            "key" => self.after(k, 1, &["primary", "foreign"]),
            "conflict" => {
                self.after(k, 1, &["on"])
                    && ((f.insert && (next == "do" || f.clause != Clause::On || !f.joined))
                        || (ddl
                            && matches!(
                                next,
                                "rollback" | "abort" | "fail" | "ignore" | "replace"
                            )))
            }
            "filter" => {
                f.clause != Clause::Tables && self.closes_call(k) && next == "(" && next2 == "where"
            }
            "over" => {
                f.clause != Clause::Tables
                    && self.closes_call(k)
                    && (next == "("
                        || self.ahead_kind(k, 1) == Some(Kind::QuotedIdent)
                        || (self.ahead_kind(k, 1) == Some(Kind::Word)
                            // After an alias these go on with the query.
                            && !matches!(
                                next,
                                "window" | "lock" | "except" | "intersect" | "procedure"
                            )
                            && !self.reserved(next)))
            }
            "window" => {
                f.query
                    && operand
                    && matches!(self.ahead_kind(k, 1), Some(Kind::Word | Kind::QuotedIdent))
                    && next2 == "as"
                    && self.ahead(k, 3) == "("
            }
            "rows" => self.starts_span(k),
            "unbounded" => span_part && matches!(next, "preceding" | "following"),
            "current" => span_part && next == "row",
            "preceding" | "following" => f.span && (operand || self.after(k, 1, &["unbounded"])),
            "offset" => f.clause == Clause::Limit && operand,
            "except" | "intersect" => {
                f.query
                    && operand
                    && (matches!(next, "select" | "all" | "distinct" | "values" | "with")
                        || (next == "(" && next2 == "select"))
            }
            // Only MySQL gets here, which has no RETURNING and takes the word for an alias in a
            // select list or behind a table. What may follow an alias differs by version, so only
            // the places where none can stand are sure. `INSERT IGNORE returning VALUE (1)` names
            // a table.
            "returning" => {
                (f.insert || f.update || s.verb == "delete")
                    && operand
                    && !f.selects
                    && (f.insert || f.clause != Clause::Tables)
                    && next != "("
                    && !(next == "value" && next2 == "(")
                    && (next == "*" || self.opens_operand(k + 1))
            }
            "returns" => s.verb == "create" && s.object == "function" && prev == ")",
            "any" | "some" => {
                self.engine == Engine::Mysql
                    && k > 0
                    && self.code[k - 1].kind == Kind::Op
                    && next == "("
                    && next2 == "select"
            }
            "interval" => {
                self.engine == Engine::Duckdb
                    && !operand
                    && matches!(self.ahead_kind(k, 1), Some(Kind::String | Kind::Number))
            }
            "lateral" => {
                self.engine == Engine::Mysql
                    && (prev == "," || self.after(k, 1, &["join"]))
                    && next == "("
                    && next2 == "select"
            }
            "skip" | "nowait" => self.after(k, 1, &["update"]) && self.after(k, 2, &["for"]),
            "locked" => self.after(k, 1, &["skip"]),
            _ => false,
        }
    }

    /// Whether the join words from `k` on lead to a `JOIN` between two table references.
    fn joins(&self, k: usize) -> bool {
        matches!(self.now.clause, Clause::Tables | Clause::On)
            && (1..=JOIN_WORDS.len())
                .map(|n| self.ahead(k, n))
                .find(|w| !JOIN_WORDS.contains(w) && !matches!(*w, "semi" | "anti" | "asof"))
                == Some("join")
    }

    /// Whether the `)` before `k` closes the arguments of a call or of its `FILTER`.
    fn closes_call(&self, k: usize) -> bool {
        k.checked_sub(1)
            .and_then(|p| self.code[p].opener)
            .and_then(|open| open.checked_sub(1))
            .map(|name| &self.code[name])
            .is_some_and(|c| {
                c.kind == Kind::QuotedIdent
                    || (c.kind == Kind::Word && (!c.keyword || c.text == "filter"))
            })
    }

    /// Whether `ROWS`, `RANGE` or `GROUPS` at `k` starts the frame of a window.
    fn starts_span(&self, k: usize) -> bool {
        self.now.holds == Holds::Window
            && (self.back(k, 1) == "("
                || self.ends_operand(k.checked_sub(1))
                || self.after(k, 1, &["asc", "desc", "first", "last"]))
            && (matches!(self.ahead(k, 1), "between" | "unbounded" | "current")
                || self.ahead_kind(k, 1) == Some(Kind::Number))
    }

    /// Whether the statement is a trigger, a routine or an event, whose body has statements.
    fn has_body(&self) -> bool {
        self.statement.verb == "create"
            && matches!(
                self.statement.object.as_str(),
                "trigger" | "function" | "procedure" | "event"
            )
    }

    /// Whether the word at `k` can open the body of such a statement, and names nothing.
    fn opens_body(&self, k: usize) -> bool {
        self.has_body()
            && self.top()
            && !matches!(
                self.back(k, 1),
                "trigger" | "function" | "procedure" | "event" | "exists" | "on" | "."
            )
    }

    fn begins(&self, k: usize) -> bool {
        if !self.opens_body(k) {
            return !self.statement.started && !self.after(k, 1, &["explain"]);
        }
        matches!(
            self.ahead(k, 1),
            "select"
                | "insert"
                | "update"
                | "delete"
                | "with"
                | "values"
                | "replace"
                | "declare"
                | "if"
                | "set"
                | "call"
                | "begin"
                | "start"
                | "return"
                | "signal"
                | "while"
                | "case"
        )
    }

    fn ends(&self, k: usize) -> bool {
        if self.now.cases > 0 {
            return self.ends_operand(k.checked_sub(1));
        }
        matches!(self.back(k, 1), "" | ";") && self.statement.blocks.last() != Some(&false)
    }

    /// Takes token `k` into account for the ones after it.
    fn advance(&mut self, k: usize) {
        match self.code[k].text.as_str() {
            "(" if self.code[k].kind == Kind::Punct => self.open(k),
            ")" if self.code[k].kind == Kind::Punct => {
                if let Some(outer) = self.outer.pop() {
                    self.code[k].opener = Some(self.now.opener);
                    self.now = outer;
                }
            }
            ";" => {
                // The next statement of a body belongs to the same trigger or routine.
                if self.statement.blocks.is_empty() {
                    self.statement = Statement::default();
                }
                self.statement.started = false;
                self.outer.clear();
                self.now = Frame::default();
            }
            // Only DuckDB's lexer leaves a bracket as code, for a list or a subscript.
            "[" if self.code[k].kind == Kind::Punct => {
                self.now.lists.push(false);
                self.statement.started = true;
            }
            "]" if self.code[k].kind == Kind::Punct => {
                self.now.lists.pop();
            }
            "," => {
                if self.now.clause == Clause::On {
                    self.now.clause = Clause::Tables;
                }
                self.statement.started = true;
            }
            _ if self.code[k].kind == Kind::Word => self.advance_word(k),
            _ => self.statement.started = true,
        }
    }

    fn open(&mut self, k: usize) {
        let outer = &self.now;
        let s = &self.statement;
        let windows = outer.clause == Clause::Windows && self.after(k, 1, &["as"]);
        let creates = self.top() && s.verb == "create" && !outer.query;
        let holds = if windows || self.after(k, 1, &["over"]) {
            Holds::Window
        } else if self.after(k, 1, &["key", "unique", "conflict"])
            || (creates && s.object == "index")
        {
            Holds::IndexColumns
        } else if creates && s.object == "table" {
            Holds::TableColumns
        } else {
            Holds::Code
        };
        let inner = Frame {
            holds,
            opener: k,
            ..Frame::default()
        };
        self.outer.push(std::mem::replace(&mut self.now, inner));
        self.statement.started = true;
    }

    fn advance_word(&mut self, k: usize) {
        let (word, keyword) = (self.code[k].text.clone(), self.code[k].keyword);
        let word = word.as_str();
        let span = matches!(word, "rows" | "range" | "groups") && self.starts_span(k);
        let block = word == "begin" && self.opens_body(k);
        let closes_case = word == "end" && self.ends_operand(k.checked_sub(1));
        let ends_statement = word == "end" && self.back(k, 1) == ";";
        let part = matches!(
            self.ahead(k, 1),
            "if" | "while" | "loop" | "repeat" | "case"
        );
        let distinct = self.after(k, 1, &["distinct"]) && !self.after(k, 2, &["select"]);
        // An event of a trigger or a foreign key, and a lock, change no rows here.
        let names_event = matches!(
            self.back(k, 1),
            "after" | "before" | "of" | "on" | "for" | "do"
        ) || (self.back(k, 1) == "or" && self.statement.object == "trigger");
        let leads = !self.statement.started
            || self.back(k, 1) == ")"
            || self.after(k, 2, &["insert", "update"]);
        let top = self.top();
        let virtual_table = word == "virtual" && self.after(k, 1, &["create"]);

        let s = &mut self.statement;
        let explains = !s.started
            && (word == "explain"
                || (s.verb == "explain"
                    && matches!(word, "analyze" | "query" | "plan" | "verbose" | "extended")));
        if !s.started && s.blocks.is_empty() && (word == "explain" || !explains) {
            word.clone_into(&mut s.verb);
        }
        if top
            && s.object.is_empty()
            && matches!(s.verb.as_str(), "create" | "alter" | "drop")
            && matches!(
                word,
                "table" | "view" | "index" | "trigger" | "function" | "procedure" | "event"
            )
        {
            word.clone_into(&mut s.object);
        }
        s.module |= virtual_table;
        if block {
            s.blocks.push(keyword);
        } else if ends_statement && !part {
            s.blocks.pop();
        }
        s.started = !(block || explains);

        if block {
            self.now = Frame::default();
        }
        let f = &mut self.now;
        f.span |= span;
        if closes_case {
            f.cases = f.cases.saturating_sub(1);
        }
        if !keyword {
            return;
        }
        match word {
            "case" => f.cases += 1,
            "for" => {
                if let Some(comprehends) = f.lists.last_mut() {
                    *comprehends = true;
                }
            }
            "with" => f.with |= !f.query,
            "insert" | "replace" if leads && !names_event => f.insert = true,
            "into" => f.clause = Clause::Into,
            "update" if !names_event => (f.update, f.clause) = (true, Clause::Tables),
            "select" | "values" => {
                f.selects |= word == "select";
                (f.query, f.clause) = (true, Clause::Other);
            }
            "when" if f.clause == Clause::Start => f.clause = Clause::Other,
            // `IS DISTINCT FROM` is one operator.
            "from" if !distinct => (f.query, f.clause) = (true, Clause::Tables),
            "join" => (f.joined, f.clause) = (true, Clause::Tables),
            "on" | "using" if f.clause == Clause::Tables => f.clause = Clause::On,
            "order" => f.clause = Clause::Order,
            "limit" => f.clause = Clause::Limit,
            "window" => f.clause = Clause::Windows,
            "conflict" => (f.conflict, f.clause) = (true, Clause::Other),
            "where" | "group" | "having" | "offset" | "set" | "returning" | "union" | "except"
            | "intersect" | "rows" => f.clause = Clause::Other,
            _ => {}
        }
    }
}
