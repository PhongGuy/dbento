//! The SELECT a grid browses an edit target with: locators first, an optional user filter,
//! one sort column and, past a parked page, a keyset continuation.

use super::sql::{Affinity, pg_hex, sqlite_affinity};
use super::{EditTarget, EditValue};
use crate::format::{closes_unopened, stops_short};
use crate::introspect::{nuls_fit, quote_ident, quote_literal};
use crate::ranges::statement_ranges;
use crate::{ColumnFilter, Engine, FilterTextError};

mod columns;
mod sorted;
mod tail;
#[cfg(test)]
mod tests;

#[allow(unused_imports, reason = "the wrapped query is the only caller")]
pub(crate) use columns::{ResultCondition, ResultRefusal, result_condition};
use sorted::Continue;
pub(crate) use sorted::number_ok;
pub use sorted::{SortValue, keyset_refusal};
use tail::Tail;

/// How a target is browsed: an optional WHERE filter and an optional sort.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Browse {
    /// SQL placed inside `WHERE (...)`; blank counts as no filter.
    pub filter: Option<String>,
    /// The column filters, all of which a row must pass as well.
    pub columns: Vec<ColumnFilter>,
    /// The column the rows are ordered by.
    pub sort: Option<Sort>,
    /// Continue after this key.
    pub after: Option<Keyset>,
}

impl Browse {
    /// A browse with the given filter and sort.
    pub fn new(filter: Option<String>, sort: Option<Sort>) -> Self {
        Self {
            filter,
            columns: Vec::new(),
            sort,
            after: None,
        }
    }

    /// The same browse with these column filters in place of its own.
    pub fn with_columns(self, columns: Vec<ColumnFilter>) -> Self {
        Self { columns, ..self }
    }

    /// The same browse, continued past the row keyed `after`.
    pub fn with_after(self, after: Keyset) -> Self {
        Self {
            after: Some(after),
            ..self
        }
    }
}

/// Where the last row already loaded stands: its key on an unsorted browse, its sort value
/// and key on a sorted one. Each value keeps the storage class it was delivered with, since
/// SQLite orders a number and the same digits as text apart. The browse resumes after it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keyset {
    cursor: Cursor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Cursor {
    Key(Vec<(String, SortValue)>),
    Sorted {
        value: SortValue,
        key: Vec<(String, SortValue)>,
    },
}

impl Keyset {
    /// A continuation of an unsorted browse after the row whose identity columns hold `key`.
    pub fn new(key: Vec<(String, SortValue)>) -> Self {
        Self {
            cursor: Cursor::Key(key),
        }
    }

    /// A continuation of a sorted browse after the row whose sort cell holds `value` and
    /// whose identity columns hold `key`.
    pub fn sorted(value: SortValue, key: Vec<(String, SortValue)>) -> Self {
        Self {
            cursor: Cursor::Sorted { value, key },
        }
    }

    /// The key rows must follow; None on a sorted cursor.
    pub fn key(&self) -> Option<&[(String, SortValue)]> {
        match &self.cursor {
            Cursor::Key(key) => Some(key),
            Cursor::Sorted { .. } => None,
        }
    }

    /// The sort value rows must follow; None on an unsorted cursor.
    pub fn value(&self) -> Option<&SortValue> {
        match &self.cursor {
            Cursor::Sorted { value, .. } => Some(value),
            Cursor::Key(_) => None,
        }
    }
}

/// One sort column and its direction.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sort {
    /// A column or locator of the target.
    pub column: String,
    /// Sort descending instead of ascending.
    pub descending: bool,
}

impl Sort {
    /// A sort on `column`.
    pub fn new(column: impl Into<String>, descending: bool) -> Self {
        Self {
            column: column.into(),
            descending,
        }
    }
}

/// Why browse SQL could not be built.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowseError {
    /// The filter ends the statement or starts another one.
    #[error("the filter must stay inside one statement")]
    MultipleStatements,
    /// The filter leaves a comment, quoted text or dollar quote open, or the engine may stop reading
    /// inside it: it holds a NUL or, on SQLite, a token that never ends. Also when only some session
    /// reads it as left open, and a name or value written after it could close it there.
    #[error("the filter leaves a comment or quoted text open")]
    Unterminated,
    /// The filter closes a parenthesis it did not open, so rows could pass around the conditions
    /// that follow it.
    #[error("the filter closes a parenthesis it did not open")]
    Unbalanced,
    /// A column filter's text does not read, or does not fit the column's type.
    #[error("the filter on {column}: {reason}")]
    ColumnFilter {
        /// The filtered column.
        column: String,
        /// What is wrong with its text.
        reason: FilterTextError,
    },
    /// A column filter names a column the target does not have.
    #[error("no column {column} to filter")]
    UnknownFilter {
        /// The requested column.
        column: String,
    },
    /// The sort column's type has no ordering, so the engine would refuse the browse.
    #[error("column {column} cannot be sorted")]
    Unsortable {
        /// The requested column.
        column: String,
    },
    /// The sort column is not a column or locator of the target.
    #[error("no column {column} to sort by")]
    UnknownSort {
        /// The requested column.
        column: String,
    },
    /// The cursor does not fit the browse: the wrong kind for its sort, a key that does not
    /// name the identity columns in order, a NULL key part, a target without a stable key, an
    /// engine whose NULL placement is unknown, or, unsorted on an engine other than SQLite, a
    /// key part with no literal. A key type that compares unlike its literal is `Unkeyable`.
    #[error("the browse cannot continue from this cursor by key")]
    Keyset,
    /// A sort or key column's value cannot be written exactly into SQL, or its type does not
    /// compare like its literal, so the browse cannot continue after it.
    #[error("column {column} cannot continue by key")]
    Unkeyable {
        /// The sort or key column whose value was refused.
        column: String,
    },
}

/// The SELECT that browses `target`, one clause per line. It refuses a column filter that does not
/// fit its column, and a filter that would make it more than one statement or leave a comment or
/// quote open, as the engine's splitter sees it, that the engine may stop reading at a NUL, or that
/// closes a parenthesis it did not open.
/// On a stable-key target the order ends with the key, so pages split at the same rows.
pub fn browse_sql(target: &EditTarget, browse: &Browse) -> Result<String, BrowseError> {
    let engine = target.engine();
    let ident = |name: &str| quote_ident(engine, name);
    let tail = Tail::of(engine, browse);
    let keyset = browse
        .after
        .as_ref()
        .map(|k| keyset_condition(target, browse, k, tail))
        .transpose()?;
    let loc = matches!(keyset, Some(Continue::Union(_))).then(|| locator_name(target));
    let order = browse_order(target, browse, loc.as_deref())?;
    if let (Some(Continue::Union(branches)), Some(loc)) = (&keyset, &loc) {
        // Only a target with a rowid tiebreak continues through a union.
        let alias = target.row_tiebreak().ok_or(BrowseError::Keyset)?;
        let sql = wrapped_union(target, browse, alias, loc, branches, &order)?;
        // Its branches repeat the WHERE text, so no part of it could be judged as the tail. SQLite,
        // its only engine, has no text that is open somewhere.
        contained(engine, &sql, browse)?;
        return Ok(sql);
    }
    let mut sql = String::from("SELECT ");
    for locator in target.locators() {
        sql.push_str(&ident(locator));
        sql.push_str(", ");
    }
    // MySQL reads a bare `*` after other select items as a syntax error, so it qualifies it.
    if engine == Engine::Mysql && !target.locators().is_empty() {
        sql.push_str(&format!("{}.", qualified(target)));
    }
    sql.push_str("*\n");
    let from = from_where(target, browse, tail)?;
    let joiner = from.joiner;
    let tail_at = sql.len() + from.tail_at;
    sql.push_str(&from.sql);
    if let Some(Continue::Where(keyset)) = keyset {
        sql.push_str(&format!("\n{joiner} {keyset}"));
    }
    if !order.is_empty() {
        sql.push_str(&format!("\nORDER BY {}", order.join(", ")));
    }
    contained(engine, &sql, browse)?;
    tail.check(&sql[tail_at..])?;
    Ok(sql)
}

/// The terms of `browse`'s ORDER BY: the sort, the key tiebreak and, in the NULL-key gate, the
/// rowid alias, spelled as the wrapped union's locator `loc` when the cursor continues through one.
fn browse_order(
    target: &EditTarget,
    browse: &Browse,
    loc: Option<&str>,
) -> Result<Vec<String>, BrowseError> {
    let ident = |name: &str| quote_ident(target.engine(), name);
    let mut order = Vec::new();
    if let Some(sort) = &browse.sort {
        let known =
            target.column(&sort.column).is_some() || target.locators().contains(&sort.column);
        if !known {
            return Err(BrowseError::UnknownSort {
                column: sort.column.clone(),
            });
        }
        if !target.sortable(&sort.column) {
            return Err(BrowseError::Unsortable {
                column: sort.column.clone(),
            });
        }
        let dir = if sort.descending { "DESC" } else { "ASC" };
        order.push(format!("{} {dir}", ident(&sort.column)));
    }
    // The key tiebreak runs in the sort's direction, so (sort, key) is one tuple a sorted
    // cursor can compare against with a single direction.
    if target.stable_key() {
        let sorted = browse.sort.as_ref().map(|s| s.column.as_str());
        let dir = match &browse.sort {
            Some(sort) if sort.descending => "DESC",
            _ => "ASC",
        };
        let native = browse.sort.as_ref().is_some_and(|s| target.native_desc(s));
        for key in target
            .identity()
            .iter()
            .filter(|k| sorted.is_none_or(|s| target.breaks_ties(k, s)))
        {
            order.push(target.key_order(key, dir, native));
        }
        // Keys that may hold NULL tie, so the rowid makes the order total: a continuation and
        // a re-read of the base then agree on where every tied row falls.
        if let Some(alias) = target.row_tiebreak() {
            let descending = browse.sort.as_ref().is_some_and(|s| s.descending);
            let term = loc.map_or_else(|| ident(alias), str::to_owned);
            order.push(format!("{term} {}", target.row_dir(descending)));
        }
    }
    Ok(order)
}

/// `__dbento_loc`, or the first `__dbento_loc_N` that no column name matches without regard to
/// case: the name the wrapped union gives the rowid it orders by.
fn locator_name(target: &EditTarget) -> String {
    let taken = |n: &str| {
        target
            .columns()
            .iter()
            .any(|c| c.name().eq_ignore_ascii_case(n))
    };
    let mut name = "__dbento_loc".to_owned();
    let mut suffix = 0;
    while taken(&name) {
        suffix += 1;
        name = format!("__dbento_loc_{suffix}");
    }
    name
}

/// The continuation of a native DESC sort: each branch selects rowid `alias` as locator `loc`
/// beside the browse's rows, and the outer select drops it again, listing the target's columns.
fn wrapped_union(
    target: &EditTarget,
    browse: &Browse,
    alias: &str,
    loc: &str,
    branches: &[String],
    order: &[String],
) -> Result<String, BrowseError> {
    let engine = target.engine();
    let Source {
        sql: from, joiner, ..
    } = from_where(target, browse, Tail::of(engine, browse))?;
    let head = format!(
        "SELECT {} AS {}, *\n{from}",
        quote_ident(engine, alias),
        quote_ident(engine, loc)
    );
    let parts: Vec<String> = branches
        .iter()
        .map(|b| format!("{head}\n{joiner} {b}"))
        .collect();
    let columns: Vec<String> = target
        .columns()
        .iter()
        .map(|c| quote_ident(engine, c.name()))
        .collect();
    // The row order holds because SQLite keeps a subquery's ORDER BY when the outer query has no
    // ORDER BY, join or aggregate; the test guarding it is
    // the_wrapped_continuation_merges_index_searches_without_a_sort.
    Ok(format!(
        "SELECT {}\nFROM (\n{}\nORDER BY {}\n)",
        columns.join(", "),
        parts.join("\nUNION ALL\n"),
        order.join(", ")
    ))
}

/// `SELECT count(*)` over the rows [`browse_sql`] would show, with its filter checked the same
/// way; locators, sort and keyset change no count, so they are left out.
pub fn browse_count_sql(target: &EditTarget, browse: &Browse) -> Result<String, BrowseError> {
    let tail = Tail::of(target.engine(), browse);
    let from = from_where(target, browse, tail)?;
    let sql = format!("SELECT count(*)\n{}", from.sql);
    contained(target.engine(), &sql, browse)?;
    tail.check(&from.sql[from.tail_at..])?;
    Ok(sql)
}

/// The browse's filter, unless it is blank.
fn filter(browse: &Browse) -> Option<&str> {
    browse.filter.as_deref().filter(|f| !f.trim().is_empty())
}

/// The target's quoted `schema.name`.
fn qualified(target: &EditTarget) -> String {
    let rel = target.relation();
    let engine = target.engine();
    format!(
        "{}.{}",
        quote_ident(engine, rel.schema()),
        quote_ident(engine, rel.name())
    )
}

/// What [`from_where`] wrote.
struct Source {
    sql: String,
    /// The word that joins one more condition.
    joiner: &'static str,
    /// Where in `sql` the text after the browse's filter starts.
    tail_at: usize,
}

/// `FROM [ONLY ]<target>` with the browse's filter and column filters as a `WHERE`. The filter
/// goes in untrimmed on its own lines so a trailing `--` comment ends before `)`.
fn from_where(target: &EditTarget, browse: &Browse, tail: Tail) -> Result<Source, BrowseError> {
    let only = if target.only() { "ONLY " } else { "" };
    let mut sql = format!("FROM {only}{}", qualified(target));
    let mut joiner = "WHERE";
    let mut tail_at = sql.len();
    if let Some(filter) = filter(browse) {
        sql.push_str(&format!("\nWHERE (\n{filter}"));
        tail_at = sql.len();
        sql.push_str("\n)");
        joiner = "AND";
    }
    for filter in &browse.columns {
        if let Some(condition) = columns::condition(target, filter, tail)? {
            sql.push_str(&format!("\n{joiner} {condition}"));
            joiner = "AND";
        }
    }
    Ok(Source {
        sql,
        joiner,
        tail_at,
    })
}

/// The refusal [`browse_sql`] gives `filter` on an `engine` target, checked before a table is
/// described, against a stand-in browse: several statements, a comment or quote left open, a NUL, or a
/// parenthesis closed that the filter did not open. Only the filter is blamed: on an engine whose
/// browse is refused even unfiltered, every filter passes here and the browse fails on its own.
pub fn check_filter(engine: Engine, filter: &str) -> Result<(), BrowseError> {
    let base = "SELECT *\nFROM t";
    if filter.trim().is_empty() || one_statement(engine, base).is_err() {
        return Ok(());
    }
    one_statement(engine, &format!("{base}\nWHERE (\n{filter}\n)"))?;
    if stops_short(engine, filter) {
        return Err(BrowseError::Unterminated);
    }
    // Rows matching the `a` of `a) OR (b` would skip the conditions after the filter, the cursor of
    // the next page among them.
    if closes_unopened(engine, filter) {
        return Err(BrowseError::Unbalanced);
    }
    Ok(())
}

// Refuses `sql` unless it is one statement and the filter of `browse` stays inside its parentheses.
// The filter is judged alone too: the wrapped union holds two copies of it, and a quote that one
// copy opens can end in the other.
fn contained(engine: Engine, sql: &str, browse: &Browse) -> Result<(), BrowseError> {
    one_statement(engine, sql)?;
    filter(browse).map_or(Ok(()), |f| check_filter(engine, f))
}

// Refuses `sql` unless the engine's splitter reads it as exactly one statement.
fn one_statement(engine: Engine, sql: &str) -> Result<(), BrowseError> {
    if statement_ranges(engine, sql).len() != 1 {
        return Err(BrowseError::MultipleStatements);
    }
    // A filter that leaves a comment or quote open would swallow whatever follows it, so a
    // probe statement appended after the browse must still split off on its own.
    if statement_ranges(engine, &format!("{sql};\nSELECT 1")).len() != 2 {
        return Err(BrowseError::Unterminated);
    }
    Ok(())
}

/// `col = literal AND ...` with quoted columns. On SQLite each literal keeps its value's
/// storage class (a Number bare, a Text quoted), so an untyped column matches exactly what it
/// holds; elsewhere a Number is quoted like a Text and the server resolves the column's type.
/// None when `pairs` is empty or holds a Null, a value SQLite cannot write as its class, or text
/// with more NULs than the engine can read spelled out.
pub fn key_filter(engine: Engine, pairs: &[(String, SortValue)]) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let mut terms = Vec::with_capacity(pairs.len());
    for (column, value) in pairs {
        let literal = filter_literal(engine, value)?;
        terms.push(format!("{} = {literal}", quote_ident(engine, column)));
    }
    Some(terms.join(" AND "))
}

// The literal `key_filter` writes for `value`, None for a Null or one the engine cannot read.
fn filter_literal(engine: Engine, value: &SortValue) -> Option<String> {
    Some(match (value, engine) {
        (SortValue::Number(n), Engine::Sqlite) => {
            (sorted::number_ok(n) && n.len() <= sorted::MAX_LITERAL).then(|| n.clone())?
        }
        (SortValue::Text(t), _) if !nuls_fit(engine, t) => return None,
        (SortValue::Number(t) | SortValue::Text(t), _) => quote_literal(engine, t),
        (SortValue::Bytes(b), _) => literal(engine, &EditValue::Bytes(b.clone()))?,
        (SortValue::Null, _) => return None,
    })
}

/// One column of a foreign key as [`referencing_filter`] matches it: the child column, the
/// parent's value, and the parent key column's declared type and collation.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferencingPart {
    child_column: String,
    value: SortValue,
    parent_type: String,
    collation: Option<String>,
}

impl ReferencingPart {
    /// A part with the parent's collation unknown, which SQLite treats as BINARY.
    pub fn new(
        child_column: impl Into<String>,
        value: SortValue,
        parent_type: impl Into<String>,
    ) -> Self {
        Self {
            child_column: child_column.into(),
            value,
            parent_type: parent_type.into(),
            collation: None,
        }
    }

    /// The part with the parent key column's declared collation, None meaning BINARY.
    pub fn with_collation(mut self, collation: Option<impl Into<String>>) -> Self {
        self.collation = collation.map(Into::into);
        self
    }
}

/// The filter for the rows that refer to a parent key. On SQLite each term matches what the
/// foreign key does: the parent's affinity applied to the child value, and text compared under
/// the parent's collation. Elsewhere it is [`key_filter`]. None as [`key_filter`] answers None.
pub fn referencing_filter(engine: Engine, parts: &[ReferencingPart]) -> Option<String> {
    if engine != Engine::Sqlite || parts.is_empty() {
        let plain: Vec<_> = parts
            .iter()
            .map(|p| (p.child_column.clone(), p.value.clone()))
            .collect();
        return key_filter(engine, &plain);
    }
    let mut terms = Vec::with_capacity(parts.len());
    for part in parts {
        let (value, decl) = (&part.value, &part.parent_type);
        let mut lit = filter_literal(engine, value)?;
        // A bare or cast child column keeps its own collation, so the parent's is named on the
        // literal, BINARY included, to compare text the way the foreign key does.
        if let SortValue::Text(_) = value {
            lit = format!(
                "{lit} COLLATE {}",
                collation_name(part.collation.as_deref())
            );
        }
        let c = quote_ident(engine, &part.child_column);
        // A numeric CAST literal carries its affinity into the comparison, so SQLite applies it
        // to the child value. A TEXT one does not reach an untyped child, so TEXT affinity is
        // spelled out: a stored number compares as its text. With no affinity, classes must match.
        terms.push(match (sqlite_affinity(decl), value) {
            (Affinity::Integer | Affinity::Real | Affinity::Numeric, SortValue::Number(_)) => {
                format!("{c} = CAST({lit} AS NUMERIC)")
            }
            (Affinity::Text, SortValue::Text(_)) => {
                format!("CAST({c} AS TEXT) = {lit} AND typeof({c}) IN ('integer', 'real', 'text')")
            }
            (Affinity::None, SortValue::Number(_)) => {
                format!("{c} = {lit} AND typeof({c}) IN ('integer', 'real')")
            }
            (Affinity::None, SortValue::Text(_)) => format!("{c} = {lit} AND typeof({c}) = 'text'"),
            _ => format!("{c} = {lit}"),
        });
    }
    Some(terms.join(" AND "))
}

// A collation as SQL: the built-in ones bare in upper case, any other quoted as a name.
fn collation_name(collation: Option<&str>) -> String {
    let name = collation.unwrap_or("BINARY");
    if ["BINARY", "NOCASE", "RTRIM"]
        .iter()
        .any(|b| b.eq_ignore_ascii_case(name))
    {
        name.to_ascii_uppercase()
    } else {
        quote_ident(Engine::Sqlite, name)
    }
}

/// What `browse_sql` would answer about `browse`'s cursor, without building the statement or
/// running the engine splitter: Ok when there is no cursor or it fits, else the same error.
/// Cheap enough to call on every frame.
pub fn keyset_fits(target: &EditTarget, browse: &Browse) -> Result<(), BrowseError> {
    match &browse.after {
        Some(keyset) => {
            let tail = Tail::of(target.engine(), browse);
            match keyset_condition(target, browse, keyset, tail)? {
                Continue::Where(sql) => tail.check(&sql),
                Continue::Union(_) => Ok(()),
            }
        }
        None => Ok(()),
    }
}

/// The condition past the keyset: a sorted cursor on a sorted browse goes to
/// [`sorted::sorted_condition`]; an unsorted one gives `(k1, k2) > (l1, l2)`, refused unless
/// the target has a stable key and the key names its identity columns in order, each of a type
/// that compares like its literal (off SQLite) and with a value [`key_literal`] can write.
fn keyset_condition(
    target: &EditTarget,
    browse: &Browse,
    keyset: &Keyset,
    tail: Tail,
) -> Result<Continue, BrowseError> {
    let pairs = match (&keyset.cursor, &browse.sort) {
        (Cursor::Sorted { value, key }, Some(sort)) => {
            return sorted::sorted_condition(target, sort, value, key, tail);
        }
        (Cursor::Key(key), None) => key,
        _ => return Err(BrowseError::Keyset),
    };
    let named = pairs.iter().map(|(c, _)| c).eq(target.identity());
    if !target.stable_key() || !named {
        return Err(BrowseError::Keyset);
    }
    // A key whose order differs from how its literal compares (an ENUM sorts by position, a
    // float's text rounds) would skip or repeat rows at the page break. SQLite judges each
    // value by its stored class in `key_literal` instead, where a declared BLOB pages fine.
    if target.engine() != Engine::Sqlite
        && let Some(column) = target
            .identity()
            .iter()
            .find(|k| !sorted::type_keyable(target, k))
    {
        return Err(BrowseError::Unkeyable {
            column: column.clone(),
        });
    }
    let literals = pairs
        .iter()
        .map(|(c, v)| Ok(target.key_value(c, key_literal(target, c, v, tail)?)))
        .collect::<Result<Vec<_>, BrowseError>>()?;
    let columns: Vec<String> = pairs
        .iter()
        .map(|(c, _)| quote_ident(target.engine(), c))
        .collect();
    Ok(Continue::Where(format!(
        "({}) > ({})",
        columns.join(", "),
        literals.join(", ")
    )))
}

/// The literal an unsorted cursor writes for key part `column`. SQLite takes the sorted
/// cursor's literal, which keeps the storage class; elsewhere the column's type decides, so a
/// number and its text are written alike: quoted, or bare on a MySQL integer or decimal.
fn key_literal(
    target: &EditTarget,
    column: &str,
    value: &SortValue,
    tail: Tail,
) -> Result<String, BrowseError> {
    let engine = target.engine();
    if engine == Engine::Sqlite {
        return sorted::sort_literal(target, value, column, tail)?.ok_or(BrowseError::Keyset);
    }
    let exact = engine == Engine::Mysql
        && target
            .column(column)
            .is_some_and(sorted::mysql_exact_number);
    let written = match value {
        SortValue::Number(t) | SortValue::Text(t) if exact => {
            (sorted::exact_number_ok(t) && t.len() <= sorted::MAX_LITERAL).then(|| t.clone())
        }
        SortValue::Number(t) | SortValue::Text(t) => nuls_fit(engine, t).then(|| tail.literal(t)),
        SortValue::Bytes(b) if !exact => literal(engine, &EditValue::Bytes(b.clone())),
        SortValue::Bytes(_) | SortValue::Null => None,
    };
    written.ok_or(BrowseError::Keyset)
}

/// An untyped literal for `value`, so the server resolves it against the column's type; None
/// for Null and Default, which match no row, and for bytes on SQL Server, which has no byte
/// literal here yet.
fn literal(engine: Engine, value: &EditValue) -> Option<String> {
    Some(match (value, engine) {
        (EditValue::Text(t), _) => quote_literal(engine, t),
        (EditValue::Bytes(b), Engine::Sqlite | Engine::Mysql) => {
            format!("X'{}'", &pg_hex(b)[2..])
        }
        (EditValue::Bytes(_), Engine::Mssql) => return None,
        (EditValue::Bytes(b), _) => quote_literal(engine, &pg_hex(b)),
        _ => return None,
    })
}
