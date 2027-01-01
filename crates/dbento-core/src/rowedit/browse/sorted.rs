//! The predicate a sorted browse continues with: rows after the last row's sort value, ties
//! broken by the key in the sort's direction, with NULLs placed where the engine sorts them.

use super::tail::Tail;
use super::{BrowseError, Sort};
use crate::introspect::{nuls_fit, quote_ident};
use crate::rowedit::sql::pg_hex;
use crate::rowedit::target::mysql_bytes;
use crate::rowedit::{EditColumn, EditTarget};
use crate::{CellRef, Engine};

/// One sort or key cell of the last row loaded, as the grid holds it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SortValue {
    /// SQL NULL.
    Null,
    /// Text the server parses against the column's type.
    Text(String),
    /// A number, written into the SQL as is.
    Number(String),
    /// Raw bytes.
    Bytes(Vec<u8>),
}

impl SortValue {
    /// The value of a delivered cell: Number when the engine stored it as a number.
    pub fn from_cell(cell: CellRef<'_>, number: bool) -> SortValue {
        match cell {
            CellRef::Null => SortValue::Null,
            CellRef::Text(t) if number => SortValue::Number(t.to_owned()),
            CellRef::Text(t) => SortValue::Text(t.to_owned()),
            CellRef::Bytes(b) => SortValue::Bytes(b.to_vec()),
        }
    }
}

/// The longest literal a cursor writes into SQL; a longer value cannot continue by key.
pub(crate) const MAX_LITERAL: usize = 8192;

/// Whether `text` is a plain decimal number, `-?digits(.digits)?([eE][+-]?digits)?`, so it can
/// be written into SQL verbatim; `inf`, `NaN` and anything else are refused.
pub(crate) fn number_ok(text: &str) -> bool {
    match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => {
            let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            exact_number_ok(mantissa) && ascii_digits(exponent)
        }
        None => exact_number_ok(text),
    }
}

/// Whether `text` is `-?digits(.digits)?`, an exact integer or decimal literal; with an exponent
/// MySQL would read it as a DOUBLE, so none is allowed.
pub(crate) fn exact_number_ok(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    match unsigned.split_once('.') {
        Some((whole, fraction)) => ascii_digits(whole) && ascii_digits(fraction),
        None => ascii_digits(unsigned),
    }
}

// At least one character, every one an ASCII digit.
pub(super) fn ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a MySQL column holds exact integers or decimals, which compare exactly only against
/// a bare number literal: a quoted one makes a row comparison compare as doubles.
pub(crate) fn mysql_exact_number(column: &EditColumn) -> bool {
    let base = mysql_base(column.meta().type_name()).to_ascii_lowercase();
    matches!(
        base.as_str(),
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "integer"
            | "bigint"
            | "decimal"
            | "dec"
            | "numeric"
            | "fixed"
    )
}

/// How a multi-column comparison is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TupleForm {
    /// A row value: `(a, b) > (1, 2)`.
    Row,
    /// The same comparison spelled out as `a > 1 OR (a = 1 AND b > 2)`.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "kept for MySQL; the measurement may pick the row form"
        )
    )]
    Expanded,
}

/// MySQL's row value comparison uses the composite index, so it keeps the row form.
pub(crate) const MYSQL_TUPLES: TupleForm = TupleForm::Row;

/// Whether a sorted cursor may continue after a MySQL text holding a backslash. A text with a NUL
/// and no backslash is written as the same hex literal and always may.
pub(crate) const MYSQL_CONVERT_KEYABLE: bool = false;
/// Whether MySQL renders DOUBLE as text that parses back to the same value.
pub(crate) const MYSQL_DOUBLE_KEYABLE: bool = true;
/// Whether Postgres types outside `pg_catalog` round-trip through their text output.
pub(crate) const PG_USER_TYPES_KEYABLE: bool = true;

/// The MySQL binary string types, whose bytes compare as written in an `X'..'` literal.
const MYSQL_BINARY: [&str; 6] = [
    "binary",
    "varbinary",
    "tinyblob",
    "blob",
    "mediumblob",
    "longblob",
];

/// Whether a browse of `target` sorted on `column` can continue by key at all, judged by type,
/// so the app decides once per browse. Keyset on a target without a stable key; UnknownSort
/// for a name that is neither a column nor a locator; Unkeyable naming the first of the sort
/// column and the identity columns whose type cannot be compared losslessly; else None.
pub fn keyset_refusal(target: &EditTarget, column: &str) -> Option<BrowseError> {
    // Only these engines' NULL placement is known; elsewhere a NULL run could be skipped.
    let placed = matches!(
        target.engine(),
        Engine::Postgres | Engine::Sqlite | Engine::Mysql
    );
    if !target.stable_key() || !placed {
        return Some(BrowseError::Keyset);
    }
    let locator = |c: &str| target.locators().iter().any(|l| l == c);
    if target.column(column).is_none() && !locator(column) {
        return Some(BrowseError::UnknownSort {
            column: column.to_owned(),
        });
    }
    std::iter::once(column)
        .chain(target.identity().iter().map(String::as_str))
        .find(|c| !type_keyable(target, c))
        .map(|c| BrowseError::Unkeyable {
            column: c.to_owned(),
        })
}

// A locator (rowid) is never refused; a column is refused when its values would not come back
// from their literal as the engine compares them.
pub(super) fn type_keyable(target: &EditTarget, name: &str) -> bool {
    let Some(column) = target.column(name) else {
        return true;
    };
    match target.engine() {
        Engine::Mysql => {
            let base = mysql_base(column.meta().type_name()).to_ascii_lowercase();
            match base.as_str() {
                "float" | "json" | "enum" | "set" => false,
                "double" | "real" => MYSQL_DOUBLE_KEYABLE,
                _ => !mysql_bytes(column.meta()) || mysql_binary(column),
            }
        }
        Engine::Sqlite => !column
            .meta()
            .type_name()
            .to_ascii_uppercase()
            .contains("BLOB"),
        Engine::Postgres => {
            let cast = column.cast_type();
            let float = ["float4", "float8", "_float4", "_float8"]
                .iter()
                .any(|f| cast.strip_prefix("pg_catalog.") == Some(*f));
            if float {
                // Below one extra digit the text form rounds, so the cursor would miss rows.
                target.pins().iter().any(|(k, v)| {
                    k == "extra_float_digits" && v.trim().parse::<i32>().is_ok_and(|d| d >= 1)
                })
            } else {
                cast.starts_with("pg_catalog.") || PG_USER_TYPES_KEYABLE
            }
        }
        // keyset_refusal stops these engines before a sorted cursor; their unsorted keys
        // compare like their literals.
        Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => true,
    }
}

/// The type's name without its length, labels or attributes.
pub(crate) fn mysql_base(type_name: &str) -> &str {
    type_name.split(['(', ' ']).next().unwrap_or_default()
}

/// Whether a MySQL column is a binary string type, whose bytes compare as an `X'..'` reads.
fn mysql_binary(column: &EditColumn) -> bool {
    let base = mysql_base(column.meta().type_name()).to_ascii_lowercase();
    MYSQL_BINARY.contains(&base.as_str())
}

/// `columns op values` as one comparison of tuples, in `form`.
pub(crate) fn tuple_cmp(
    form: TupleForm,
    columns: &[String],
    values: &[String],
    op: &str,
) -> String {
    match form {
        TupleForm::Row => format!("({}) {op} ({})", columns.join(", "), values.join(", ")),
        TupleForm::Expanded => format!("({})", expanded(columns, values, op)),
    }
}

// The lexicographic OR chain: the first column strictly past, or equal and the rest past.
fn expanded(columns: &[String], values: &[String], op: &str) -> String {
    let (c, v) = (&columns[0], &values[0]);
    if columns.len() == 1 {
        return format!("{c} {op} {v}");
    }
    let rest = expanded(&columns[1..], &values[1..], op);
    let rest = if columns.len() > 2 {
        format!("({rest})")
    } else {
        rest
    };
    format!("{c} {op} {v} OR ({c} = {v} AND {rest})")
}

/// What a cursor continues with: one condition ANDed into the browse, or the disjoint
/// branches of a wrapped UNION ALL, deepest level first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Continue {
    Where(String),
    Union(Vec<String>),
}

/// What keeps rows after `value` in the sort column and `key` among its ties: one condition
/// (`Where`), or, on a native DESC sort, the disjoint branches of a wrapped UNION ALL (`Union`).
/// Refused (`Keyset`) unless the engine's NULL placement is known, the target has a stable key,
/// `key` names its identity columns in order with values, and a NULL value can be placed.
pub(crate) fn sorted_condition(
    target: &EditTarget,
    sort: &Sort,
    value: &SortValue,
    key: &[(String, SortValue)],
    tail: Tail,
) -> Result<Continue, BrowseError> {
    if let Some(refusal) = keyset_refusal(target, &sort.column) {
        return Err(refusal);
    }
    let engine = target.engine();
    // keyset_refusal has ruled out a name that is neither a column nor a locator.
    let not_null = target
        .column(&sort.column)
        .is_none_or(|column| !column.meta().nullable());
    let a = quote_ident(engine, &sort.column);
    let op = if sort.descending { "<" } else { ">" };
    let form = if engine == Engine::Mysql {
        MYSQL_TUPLES
    } else {
        TupleForm::Row
    };
    // The key must name the identity columns in order, each with a value. The sort column is set
    // aside, unless its collation merges keys and it is needed again to break the tie.
    let breaks_tie = |c: &&String| target.breaks_ties(c, &sort.column);
    let named = key
        .iter()
        .map(|(c, _)| c)
        .filter(breaks_tie)
        .eq(target.identity().iter().filter(breaks_tie));
    if !named || key.iter().any(|(_, v)| *v == SortValue::Null) {
        return Err(BrowseError::Keyset);
    }
    let (mut cols, mut vals) = (Vec::new(), Vec::new());
    for (column, v) in key.iter().filter(|(c, _)| breaks_tie(&c)) {
        cols.push(target.key_term(column));
        // A NULL key part was refused above, so every key part has a literal.
        vals.extend(sort_literal(target, v, column, tail)?);
    }
    // A native DESC sort descends level by level, the sort column first, over the key parts
    // just written; its cursor value is never NULL.
    if target.native_desc(sort) {
        let x = sort_literal(target, value, &sort.column, tail)?.ok_or(BrowseError::Keyset)?;
        let nullable = |c: &str| target.column(c).is_some_and(|c| c.meta().nullable());
        let mut levels = vec![(target.key_term(&sort.column), x, !not_null)];
        let names = key.iter().filter(|(c, _)| breaks_tie(&c)).map(|(c, _)| c);
        for ((term, literal), name) in cols.into_iter().zip(vals).zip(names) {
            levels.push((term, literal, nullable(name)));
        }
        return Ok(Continue::Union(native_branches(&levels)));
    }
    // A NULL cursor has no place to resume from unless key columns order the NULL run.
    let x = match sort_literal(target, value, &sort.column, tail)? {
        None if cols.is_empty() || not_null => return Err(BrowseError::Keyset),
        x => x,
    };
    // Postgres sorts NULLs as the largest value, SQLite and MySQL as the smallest.
    let nulls_after = (engine == Engine::Postgres) != sort.descending;
    // A sort on the only key column still owes the NULL keys sorted after the cursor; a cursor
    // on one of those is refused above, so the page past it never skips the rest.
    if cols.is_empty()
        && let Some(x) = &x
    {
        return Ok(Continue::Where(if nulls_after && !not_null {
            format!("({a} {op} {x} OR {a} IS NULL)")
        } else {
            format!("({a} {op} {x})")
        }));
    }
    let t = |c: &[String], v: &[String]| tuple_cmp(form, c, v, op);
    Ok(Continue::Where(match x {
        Some(x) => {
            let all_cols = [vec![a.clone()], cols].concat();
            let all_vals = [vec![x], vals].concat();
            let past = t(&all_cols, &all_vals);
            if nulls_after && !not_null {
                format!("({past} OR {a} IS NULL)")
            } else {
                format!("({past})")
            }
        }
        None if nulls_after => format!("({a} IS NULL AND {})", t(&cols, &vals)),
        None => format!("(({a} IS NULL AND {}) OR {a} IS NOT NULL)", t(&cols, &vals)),
    }))
}

/// The disjoint branches past a cursor on a native DESC sort, deepest level first. Each level is
/// a key term, its cursor literal and whether it may be NULL: rows equal on the levels above and
/// below on this one, then those NULL on it when it may be. Each branch walks the key index alone.
fn native_branches(levels: &[(String, String, bool)]) -> Vec<String> {
    let mut branches = Vec::new();
    for depth in (0..levels.len()).rev() {
        let mut equal: Vec<String> = levels[..depth]
            .iter()
            .map(|(c, v, _)| format!("{c} = {v}"))
            .collect();
        let (c, v, nullable) = &levels[depth];
        equal.push(format!("{c} < {v}"));
        branches.push(equal.join(" AND "));
        if *nullable {
            equal.pop();
            equal.push(format!("{c} IS NULL"));
            branches.push(equal.join(" AND "));
        }
    }
    branches
}

/// The literal a sort cursor writes for `value`, None for Null; a value with no exact literal
/// on `engine` is `Unkeyable` on `column`. An unsorted SQLite cursor writes its key with it too.
pub(super) fn sort_literal(
    target: &EditTarget,
    value: &SortValue,
    column: &str,
    tail: Tail,
) -> Result<Option<String>, BrowseError> {
    let engine = target.engine();
    let unkeyable = || BrowseError::Unkeyable {
        column: column.to_owned(),
    };
    // On MySQL only a binary string column compares bytes the way the X'..' literal reads.
    let binary = || target.column(column).is_some_and(mysql_binary);
    let literal = match (value, engine) {
        (SortValue::Null, _) => return Ok(None),
        // A TIMESTAMP at a DST fold renders two instants alike; that rare tie is accepted.
        (SortValue::Text(t), Engine::Mysql) => {
            if t.contains('\\') && !MYSQL_CONVERT_KEYABLE {
                return Err(unkeyable());
            }
            tail.literal(t)
        }
        (SortValue::Text(t), _) if !nuls_fit(engine, t) => return Err(unkeyable()),
        (SortValue::Text(t), _) => tail.literal(t),
        (SortValue::Number(n), _) if number_ok(n) => n.clone(),
        (SortValue::Bytes(b), Engine::Mysql) if binary() => format!("X'{}'", &pg_hex(b)[2..]),
        // Text that is UTF-8 is delivered as Text, so these bytes are a blob; any others may be
        // either, and SQLite orders the two apart.
        (SortValue::Bytes(b), Engine::Sqlite) if std::str::from_utf8(b).is_ok() => {
            format!("X'{}'", &pg_hex(b)[2..])
        }
        (SortValue::Bytes(b), Engine::Postgres) => tail.literal(&pg_hex(b)),
        _ => return Err(unkeyable()),
    };
    if literal.len() > MAX_LITERAL {
        return Err(unkeyable());
    }
    Ok(Some(literal))
}
