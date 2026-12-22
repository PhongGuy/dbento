//! The statement generator: one walk over a batch that emits either bound statements for
//! `apply` or literal SQL for the preview, so the two cannot drift.

use std::fmt::Write as _;

use super::browse::number_ok;
use super::target::mysql_bytes;
use super::{Change, EditBatch, EditTarget, EditValue, RowKey, SortValue};
use crate::introspect::{quote_ident, quote_literal};
use crate::workspace::Engine;

/// The engines row edits generate SQL for; `EditBatch::new` refuses every other engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    Postgres,
    Sqlite,
    Mysql,
}

impl Dialect {
    /// The dialect of `engine`, or None when row edits cannot target it.
    pub(crate) fn of(engine: Engine) -> Option<Dialect> {
        match engine {
            Engine::Postgres => Some(Dialect::Postgres),
            Engine::Sqlite => Some(Dialect::Sqlite),
            Engine::Mysql => Some(Dialect::Mysql),
            Engine::Mssql => None,
            Engine::Duckdb => None,
            Engine::Mongodb => None,
            Engine::Surrealdb => None,
            Engine::Redis => None,
            Engine::Dynamodb => None,
            Engine::S3 => None,
            Engine::Libsql => None,
        }
    }

    /// The engine whose identifier quoting the dialect uses.
    pub(crate) fn engine(self) -> Engine {
        match self {
            Dialect::Postgres => Engine::Postgres,
            Dialect::Sqlite => Engine::Sqlite,
            Dialect::Mysql => Engine::Mysql,
        }
    }
}

/// One bound parameter: Postgres and MySQL receive every value as text, SQLite text, a blob
/// or a number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Param {
    Text(String),
    Bytes(Vec<u8>),
    /// A SQLite key part stored as a number, in the text form a browse delivered it in.
    Number(String),
}

/// One statement with its parameters in placeholder order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundStatement {
    pub(crate) sql: String,
    pub(crate) params: Vec<Param>,
    /// Whether the statement returns the row's identity columns, as `Gen::returning` reads them.
    pub(crate) returning: bool,
    /// MySQL: the SELECT that reads back the key an Update wrote; `returning` is true on it.
    pub(crate) reread: Option<Box<BoundStatement>>,
    /// The read run before the write; None when `expected` is empty or the write reads itself.
    pub(crate) guard: Option<Box<BoundStatement>>,
    /// The expected values in the order the guard returns its columns.
    pub(crate) expected: Vec<SortValue>,
}

/// One bound statement per change, in batch order. An Update that writes an identity
/// column, or moves a Postgres row its ctid locates, also returns the identity, so the
/// caller learns the key the database stored; a target whose rules refuse it never does.
/// MySQL has no RETURNING, so such an Update carries a re-read of the key instead.
/// An Update with expected values carries a guard that reads them first (a locking read
/// on Postgres and MySQL), as does a SQLite or MySQL Delete; a Postgres Delete returns them.
pub(crate) fn bound(batch: &EditBatch) -> Vec<BoundStatement> {
    let target = batch.target();
    let identity = target.identity();
    let located = batch.dialect() == Dialect::Postgres && !target.locators().is_empty();
    batch
        .changes()
        .iter()
        .map(|c| {
            let mut g = Gen::new(batch, true);
            let mut sql = g.change(c);
            let returning = batch.dialect() != Dialect::Mysql
                && target.returning()
                && matches!(c, Change::Update { set, .. }
                    if located || set.iter().any(|(col, _)| identity.contains(col)));
            if returning {
                sql.push_str(&g.returning());
            }
            let reread = match c {
                Change::Update { key, set, .. } if batch.dialect() == Dialect::Mysql => {
                    Gen::new(batch, true).reread(key, set).map(Box::new)
                }
                Change::Update { .. } | Change::Insert { .. } | Change::Delete { .. } => None,
            };
            // A Postgres or MySQL guard locks the row it reads, so no other writer can change it
            // before the write; a Postgres Update that rewrites the identity takes the
            // key-share-blocking lock.
            let (guard, expected) = match c {
                Change::Update { key, set, expected } if !expected.is_empty() => {
                    let lock = match batch.dialect() {
                        Dialect::Postgres if set.iter().any(|(col, _)| identity.contains(col)) => {
                            " FOR UPDATE"
                        }
                        Dialect::Postgres => " FOR NO KEY UPDATE",
                        Dialect::Mysql => " FOR UPDATE",
                        Dialect::Sqlite => "",
                    };
                    let guard = Gen::new(batch, true).guard(key, expected, lock);
                    let values = guarded_values(batch.dialect(), expected);
                    (Some(Box::new(guard)), values)
                }
                // A MySQL Delete locks the row it reads, as an Update does; SQLite already
                // holds the database write lock.
                Change::Delete { key, expected }
                    if batch.dialect() != Dialect::Postgres && !expected.is_empty() =>
                {
                    let lock = match batch.dialect() {
                        Dialect::Mysql => " FOR UPDATE",
                        Dialect::Sqlite | Dialect::Postgres => "",
                    };
                    let guard = Gen::new(batch, true).guard(key, expected, lock);
                    let values = guarded_values(batch.dialect(), expected);
                    (Some(Box::new(guard)), values)
                }
                // A Postgres Delete reads its guarded columns back as it deletes, so a row
                // lock is never needed; the caller compares the returned row and rolls back.
                Change::Delete { expected, .. }
                    if batch.dialect() == Dialect::Postgres && !expected.is_empty() =>
                {
                    sql.push_str(&g.returning_read(expected));
                    let values = guarded_values(batch.dialect(), expected);
                    (None, values)
                }
                Change::Update { .. } | Change::Insert { .. } | Change::Delete { .. } => {
                    (None, Vec::new())
                }
            };
            BoundStatement {
                sql,
                params: g.params,
                returning,
                reread,
                guard,
                expected,
            }
        })
        .collect()
}

/// The values a guard compares against. Only SQLite reads numbers back in their own class, so
/// elsewhere a number expected compares as its text.
fn guarded_values(dialect: Dialect, expected: &[(String, SortValue)]) -> Vec<SortValue> {
    expected
        .iter()
        .map(|(_, v)| match v {
            SortValue::Number(n) if dialect != Dialect::Sqlite => SortValue::Text(n.clone()),
            other @ (SortValue::Number(_)
            | SortValue::Null
            | SortValue::Text(_)
            | SortValue::Bytes(_)) => other.clone(),
        })
        .collect()
}

/// The batch as literal SQL, one `;`-terminated statement per line, for preview and copy.
pub fn render_sql(batch: &EditBatch) -> String {
    render_sql_loaded(batch, &[])
}

/// The batch as `render_sql` writes it, except that on SQLite an Insert value or Update SET
/// value whose column `loaded` holds a `SortValue::Number` and whose text is a canonical
/// SQLite number is written bare, so the copied statement stores the class the cell was
/// loaded in.
pub fn render_sql_loaded(batch: &EditBatch, loaded: &[(String, SortValue)]) -> String {
    batch
        .changes()
        .iter()
        .map(|c| {
            let mut g = Gen::new(batch, false);
            g.loaded = loaded;
            g.change(c) + ";"
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The SELECT that reads every target column of the row `key` names, in target order and
/// in the form a guard reads it, without a lock.
pub(super) fn read_row(target: &EditTarget, dialect: Dialect, key: &RowKey) -> BoundStatement {
    let batch = EditBatch {
        target: target.clone(),
        changes: Vec::new(),
        dialect,
    };
    let mut g = Gen::new(&batch, true);
    let cols = target
        .columns()
        .iter()
        .map(|c| g.read_form(c.name()))
        .collect::<Vec<_>>()
        .join(", ");
    let rel = g.relation(true);
    let filter = g.key(key);
    BoundStatement {
        sql: format!("SELECT {cols} FROM {rel} WHERE {filter}"),
        params: g.params,
        returning: false,
        reread: None,
        guard: None,
        expected: Vec::new(),
    }
}

/// Bytes as Postgres `bytea` hex input: `\x` and lowercase hex.
pub(crate) fn pg_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::from("\\x"), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

struct Gen<'a> {
    batch: &'a EditBatch,
    bind: bool,
    params: Vec<Param>,
    /// The values a copied row was loaded with; empty for every write and plain preview.
    loaded: &'a [(String, SortValue)],
}

impl<'a> Gen<'a> {
    fn new(batch: &'a EditBatch, bind: bool) -> Self {
        Gen {
            batch,
            bind,
            params: Vec::new(),
            loaded: &[],
        }
    }

    fn dialect(&self) -> Dialect {
        self.batch.dialect()
    }

    fn ident(&self, name: &str) -> String {
        quote_ident(self.dialect().engine(), name)
    }

    fn relation(&self, only: bool) -> String {
        let r = self.batch.target().relation();
        let only = if only && self.batch.target().only() {
            "ONLY "
        } else {
            ""
        };
        format!("{only}{}.{}", self.ident(r.schema()), self.ident(r.name()))
    }

    /// SET or VALUES are rendered before the key so parameters number in that order.
    fn change(&mut self, change: &Change) -> String {
        match change {
            Change::Update { key, set, expected } => {
                let rel = self.relation(true);
                let set = set
                    .iter()
                    .map(|(c, v)| {
                        let number = self
                            .number_set(c, v, self.loaded)
                            .or_else(|| self.number_set(c, v, expected));
                        let value = match number {
                            Some(n) => self.param(c, Param::Number(n)),
                            None => self.value(c, v),
                        };
                        format!("{} = {value}", self.ident(c))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("UPDATE {rel} SET {set} WHERE {}", self.key(key))
            }
            Change::Insert { values } => {
                let rel = self.relation(false);
                let given: Vec<_> = values
                    .iter()
                    .filter(|(_, v)| *v != EditValue::Default)
                    .collect();
                if given.is_empty() {
                    return match self.dialect() {
                        Dialect::Mysql => format!("INSERT INTO {rel} () VALUES ()"),
                        Dialect::Postgres | Dialect::Sqlite => {
                            format!("INSERT INTO {rel} DEFAULT VALUES")
                        }
                    };
                }
                let cols = given
                    .iter()
                    .map(|(c, _)| self.ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let vals = given
                    .iter()
                    .map(|(c, v)| match self.number_set(c, v, self.loaded) {
                        Some(n) => self.param(c, Param::Number(n)),
                        None => self.value(c, v),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("INSERT INTO {rel} ({cols}) VALUES ({vals})")
            }
            Change::Delete { key, .. } => {
                let rel = self.relation(true);
                format!("DELETE FROM {rel} WHERE {}", self.key(key))
            }
        }
    }

    /// ` RETURNING` the identity in the form a browse reads it: SQLite's own values, and on
    /// Postgres each type's output text, which `format('%s')` writes and `::text` may not.
    fn returning(&self) -> String {
        let cols = self
            .batch
            .target()
            .identity()
            .iter()
            .map(|c| {
                let k = self.ident(c);
                match self.dialect() {
                    // MySQL never asks: it re-reads the key instead of returning it.
                    Dialect::Sqlite | Dialect::Mysql => k,
                    Dialect::Postgres => format!(
                        "CASE WHEN {k} IS NULL THEN NULL ELSE pg_catalog.format('%s', {k}) END"
                    ),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(" RETURNING {cols}")
    }

    /// ` RETURNING` the `expected` columns, in that order, in the form a guard reads them.
    fn returning_read(&self, expected: &[(String, SortValue)]) -> String {
        format!(" RETURNING {}", self.read_list(expected))
    }

    /// The `expected` columns, in that order, each in its read form.
    fn read_list(&self, expected: &[(String, SortValue)]) -> String {
        expected
            .iter()
            .map(|(c, _)| self.read_form(c))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The SELECT that reads back the key an Update with `set` left on the row `key` named:
    /// each identity column's set value, else its old one. None when the Update writes no
    /// identity column or a new key value is NULL or DEFAULT, which no `=` can match.
    /// Text columns come back as `CAST(.. AS CHAR)` text, byte columns as their bytes.
    fn reread(mut self, key: &RowKey, set: &[(String, EditValue)]) -> Option<BoundStatement> {
        let identity = self.batch.target().identity();
        if !set.iter().any(|(c, _)| identity.contains(c)) {
            return None;
        }
        let lookup = |pairs: &[(String, EditValue)], col: &str| {
            pairs.iter().find(|(c, _)| c == col).map(|(_, v)| v.clone())
        };
        let mut new_key = Vec::new();
        for col in identity {
            let value = lookup(set, col).or_else(|| lookup(key.values(), col))?;
            if !matches!(value, EditValue::Text(_) | EditValue::Bytes(_)) {
                return None;
            }
            new_key.push((col.clone(), value));
        }
        let cols = new_key
            .iter()
            .map(|(c, v)| match v {
                EditValue::Bytes(_) => self.ident(c),
                EditValue::Null | EditValue::Default | EditValue::Text(_) => {
                    format!("CAST({} AS CHAR)", self.ident(c))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let rel = self.relation(false);
        let filter = self.key(&RowKey::new(new_key));
        Some(BoundStatement {
            sql: format!("SELECT {cols} FROM {rel} WHERE {filter}"),
            params: self.params,
            returning: true,
            reread: None,
            guard: None,
            expected: Vec::new(),
        })
    }

    /// The SELECT that reads the `expected` columns, in that order, of the row `key` names,
    /// so the caller can compare them with the loaded values before writing; `lock` is the
    /// row-locking clause it ends with, if any.
    fn guard(
        mut self,
        key: &RowKey,
        expected: &[(String, SortValue)],
        lock: &str,
    ) -> BoundStatement {
        let cols = self.read_list(expected);
        let rel = self.relation(true);
        let filter = self.key(key);
        BoundStatement {
            sql: format!("SELECT {cols} FROM {rel} WHERE {filter}{lock}"),
            params: self.params,
            returning: false,
            reread: None,
            guard: None,
            expected: Vec::new(),
        }
    }

    /// The form a read selects `column` in to get the value a browse shows: on SQLite the
    /// column itself, on Postgres its output text, on MySQL its text unless its type always
    /// reads as bytes. The Postgres NULL test is on the datum, as `IS NULL` also holds for a
    /// composite whose fields are all NULL, which browses as `(,)`.
    fn read_form(&self, column: &str) -> String {
        let c = self.ident(column);
        match self.dialect() {
            Dialect::Sqlite => c,
            Dialect::Mysql => {
                let bytes = self
                    .batch
                    .target()
                    .column(column)
                    .is_some_and(|col| mysql_bytes(col.meta()));
                if bytes {
                    c
                } else {
                    format!("CAST({c} AS CHAR)")
                }
            }
            Dialect::Postgres => format!(
                "CASE WHEN pg_catalog.num_nonnulls({c}) = 0 THEN NULL ELSE pg_catalog.format('%s', {c}) END"
            ),
        }
    }

    /// The condition that names the row at `key`. Each `=` takes the target's key term, so a key
    /// never matches a row its column's collation merely calls equal. On SQLite a part matches
    /// only the class it was stored in, which holds under every affinity; elsewhere a Number
    /// part is plain text.
    fn key(&mut self, key: &RowKey) -> String {
        let sqlite = self.dialect() == Dialect::Sqlite;
        key.parts()
            .into_iter()
            .map(|(c, v)| {
                let term = self.batch.target().key_term(&c);
                match v {
                    SortValue::Null => format!("{} IS NULL", self.ident(&c)),
                    SortValue::Number(n) if sqlite => {
                        format!("{term} = {}", self.param(&c, Param::Number(n)))
                    }
                    SortValue::Number(t) | SortValue::Text(t) => {
                        format!("{term} = {}", self.value(&c, &EditValue::Text(t)))
                    }
                    SortValue::Bytes(b) => {
                        format!("{term} = {}", self.value(&c, &EditValue::Bytes(b)))
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// The Postgres type a value of `column` is cast to; locators have fixed system types.
    fn cast_type(&self, column: &str) -> &'a str {
        let target = self.batch.target();
        match (target.column(column), column) {
            (Some(c), _) => c.cast_type(),
            (None, "ctid") => "pg_catalog.tid",
            (None, "xmin") => "pg_catalog.xid",
            (None, _) => "pg_catalog.text",
        }
    }

    /// A SQLite value that writes back as a number: `loaded` holds a number for the column and
    /// the text is a number SQLite stores as written, so an untyped, BLOB or ANY column keeps
    /// its class.
    fn number_set(
        &self,
        column: &str,
        value: &EditValue,
        loaded: &[(String, SortValue)],
    ) -> Option<String> {
        let EditValue::Text(t) = value else {
            return None;
        };
        let loaded_number = loaded
            .iter()
            .any(|(c, v)| c == column && matches!(v, SortValue::Number(_)));
        (self.dialect() == Dialect::Sqlite && loaded_number && crate::sqlite::canonical_number(t))
            .then(|| t.clone())
    }

    fn value(&mut self, column: &str, value: &EditValue) -> String {
        let dialect = self.dialect();
        match value {
            EditValue::Null => "NULL".to_owned(),
            EditValue::Default => match dialect {
                Dialect::Sqlite => match self
                    .batch
                    .target()
                    .column(column)
                    .and_then(|c| c.meta().default())
                {
                    Some(d) => format!("({d})"),
                    None => "NULL".to_owned(),
                },
                Dialect::Postgres | Dialect::Mysql => "DEFAULT".to_owned(),
            },
            EditValue::Text(s) => self.param(column, Param::Text(s.clone())),
            EditValue::Bytes(b) => {
                let param = match dialect {
                    // MySQL binds bytes as hex text that `UNHEX` decodes, decided here
                    // because the placeholder no longer knows the text was bytes.
                    Dialect::Mysql if self.bind => {
                        let hex = pg_hex(b);
                        let placeholder =
                            self.placeholder(column, Param::Text(hex[2..].to_owned()));
                        return format!("UNHEX({placeholder})");
                    }
                    Dialect::Sqlite | Dialect::Mysql => Param::Bytes(b.clone()),
                    Dialect::Postgres => Param::Text(pg_hex(b)),
                };
                self.param(column, param)
            }
        }
    }

    /// `param` as a placeholder when binding, else as a literal.
    fn param(&mut self, column: &str, param: Param) -> String {
        if self.bind {
            self.placeholder(column, param)
        } else {
            self.literal(column, &param)
        }
    }

    fn placeholder(&mut self, column: &str, param: Param) -> String {
        self.params.push(param);
        let n = self.params.len();
        match self.dialect() {
            Dialect::Sqlite => format!("?{n}"),
            Dialect::Mysql => "?".to_owned(),
            Dialect::Postgres => format!("${n}::text::{}", self.cast_type(column)),
        }
    }

    fn literal(&self, column: &str, param: &Param) -> String {
        if let Param::Text(s) = param
            && let Some(bare) = self.bare(column, s)
        {
            return bare;
        }
        match (param, self.dialect()) {
            (Param::Number(n), _) if number_ok(n) => n.clone(),
            // `inf` overflows to infinity from a literal too large for a double.
            (Param::Number(n), _) if n == "inf" => "9e999".to_owned(),
            (Param::Number(n), _) if n == "-inf" => "-9e999".to_owned(),
            (Param::Number(n) | Param::Text(n), Dialect::Sqlite) => {
                format!("'{}'", n.replace('\'', "''"))
            }
            (Param::Bytes(b), _) => {
                let hex = pg_hex(b);
                format!("X'{}'", &hex[2..])
            }
            (Param::Text(s) | Param::Number(s), Dialect::Mysql) => quote_literal(Engine::Mysql, s),
            (Param::Text(s) | Param::Number(s), Dialect::Postgres) => {
                let cast = self.cast_type(column);
                let quoted = s.replace('\'', "''");
                if s.contains('\\') {
                    format!("E'{}'::{cast}", quoted.replace('\\', "\\\\"))
                } else {
                    format!("'{quoted}'::{cast}")
                }
            }
        }
    }

    /// `text` as a bare literal when the column reads it exactly as it reads the bound
    /// text: Postgres in-range integers, numerics and booleans, and SQLite numbers under
    /// INTEGER, REAL or NUMERIC affinity. Anything else keeps its quoted form.
    fn bare(&self, column: &str, text: &str) -> Option<String> {
        if self.dialect() == Dialect::Mysql {
            return None;
        }
        if self.dialect() == Dialect::Sqlite {
            let t = self.batch.target().column(column)?.meta().type_name();
            let numeric = match sqlite_affinity(t) {
                Affinity::Integer => is_integer(text),
                Affinity::Text | Affinity::None => false,
                Affinity::Real | Affinity::Numeric => is_decimal(text),
            };
            return numeric.then(|| text.to_owned());
        }
        // Postgres reads `-N` as minus the literal N, so N itself must fit the column's type:
        // a wider N (an out-of-range value, or the type's minimum) compares as a wider type.
        let magnitude = text.strip_prefix('-').unwrap_or(text);
        let fits = match self.cast_type(column).replace('"', "").as_str() {
            "pg_catalog.int2" => is_integer(text) && magnitude.parse::<i16>().is_ok(),
            "pg_catalog.int4" => is_integer(text) && magnitude.parse::<i32>().is_ok(),
            "pg_catalog.int8" => is_integer(text) && magnitude.parse::<i64>().is_ok(),
            "pg_catalog.numeric" => is_decimal(text),
            "pg_catalog.bool" => {
                let word = text.to_ascii_lowercase();
                return match word.as_str() {
                    "t" | "true" | "y" | "yes" | "on" | "1" => Some("true".to_owned()),
                    "f" | "false" | "n" | "no" | "off" | "0" => Some("false".to_owned()),
                    _ => None,
                };
            }
            _ => false,
        };
        fits.then(|| text.to_owned())
    }
}

/// A SQLite column affinity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Affinity {
    Integer,
    Text,
    None,
    Real,
    Numeric,
}

/// The affinity SQLite gives a column declared `decl`, by its rules in their order. `ANY`
/// reads as none, as a STRICT table stores each value in its own class.
pub(crate) fn sqlite_affinity(decl: &str) -> Affinity {
    let t = decl.trim().to_ascii_uppercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if t.contains("INT") {
        Affinity::Integer
    } else if has(&["CHAR", "CLOB", "TEXT"]) {
        Affinity::Text
    } else if t.contains("BLOB") || t.is_empty() || t == "ANY" {
        Affinity::None
    } else if has(&["REAL", "FLOA", "DOUB"]) {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// `^-?[0-9]+$`
fn is_integer(text: &str) -> bool {
    digits(text.strip_prefix('-').unwrap_or(text))
}

/// `^-?[0-9]+(\.[0-9]+)?$`
fn is_decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    match unsigned.split_once('.') {
        Some((whole, frac)) => digits(whole) && digits(frac),
        None => digits(unsigned),
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
