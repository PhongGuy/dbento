//! The predicate a sorted browse continues with: rows after the last row's sort value, ties
//! broken by the key in the sort's direction, with NULLs placed where the engine sorts them.

use super::{BrowseError, Sort};
use crate::introspect::{quote_ident, quote_literal};
use crate::rowedit::EditTarget;
use crate::rowedit::sql::pg_hex;
use crate::{CellRef, Engine};

/// One sort or key cell of the last row loaded, as the grid holds it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// None for a cell kind with no lossless text.
    pub fn from_cell(cell: CellRef<'_>, number: bool) -> Option<SortValue> {
        Some(match cell {
            CellRef::Null => SortValue::Null,
            CellRef::Text(t) if number => SortValue::Number(t.to_owned()),
            CellRef::Text(t) => SortValue::Text(t.to_owned()),
            CellRef::Bytes(b) => SortValue::Bytes(b.to_vec()),
        })
    }
}

/// The longest literal a cursor writes into SQL; a longer value cannot continue by key.
const MAX_LITERAL: usize = 8192;

/// Whether `text` is a plain decimal number, `-?digits(.digits)?([eE][+-]?digits)?`, so it can
/// be written into SQL verbatim; `inf`, `NaN` and anything else are refused.
pub(crate) fn number_ok(text: &str) -> bool {
    // Consumes a run of ASCII digits and says whether there was at least one.
    fn digits(c: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
        let mut any = false;
        while c.next_if(char::is_ascii_digit).is_some() {
            any = true;
        }
        any
    }
    let mut c = text.chars().peekable();
    c.next_if_eq(&'-');
    if !digits(&mut c) {
        return false;
    }
    if c.next_if_eq(&'.').is_some() && !digits(&mut c) {
        return false;
    }
    if c.next_if(|x| matches!(x, 'e' | 'E')).is_some() {
        c.next_if(|x| matches!(x, '+' | '-'));
        if !digits(&mut c) {
            return false;
        }
    }
    c.next().is_none()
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

/// The condition that keeps rows after `value` in the sort column and `key` among its ties,
/// refused (`Keyset`) unless the engine's NULL placement is known, the target has a stable key,
/// `key` names its identity columns in order with values, and a NULL value can be placed.
pub(crate) fn sorted_condition(
    target: &EditTarget,
    sort: &Sort,
    value: &SortValue,
    key: &[(String, SortValue)],
) -> Result<String, BrowseError> {
    // Only these engines' NULL placement is known; elsewhere a NULL run could be skipped.
    let engine = target.engine();
    let placed = matches!(engine, Engine::Postgres | Engine::Sqlite | Engine::Mysql);
    if !target.stable_key() || !placed {
        return Err(BrowseError::Keyset);
    }
    let not_null = match target.column(&sort.column) {
        Some(column) => !column.meta().nullable(),
        None if target.locators().contains(&sort.column) => true,
        None => {
            return Err(BrowseError::UnknownSort {
                column: sort.column.clone(),
            });
        }
    };
    let a = quote_ident(engine, &sort.column);
    let op = if sort.descending { "<" } else { ">" };
    let form = if engine == Engine::Mysql {
        MYSQL_TUPLES
    } else {
        TupleForm::Row
    };
    // The key must name the identity columns in order, each with a value, the sort column aside.
    let unsorted = |c: &&String| **c != sort.column;
    let named = key
        .iter()
        .map(|(c, _)| c)
        .filter(unsorted)
        .eq(target.identity().iter().filter(unsorted));
    if !named || key.iter().any(|(_, v)| *v == SortValue::Null) {
        return Err(BrowseError::Keyset);
    }
    let (mut cols, mut vals) = (Vec::new(), Vec::new());
    for (column, v) in key.iter().filter(|(c, _)| *c != sort.column) {
        cols.push(quote_ident(engine, column));
        vals.push(sort_literal(engine, v, column)?.ok_or(BrowseError::Keyset)?);
    }
    // A NULL cursor has no place to resume from unless key columns order the NULL run.
    let x = match sort_literal(engine, value, &sort.column)? {
        None if cols.is_empty() || not_null => return Err(BrowseError::Keyset),
        x => x,
    };
    if cols.is_empty()
        && let Some(x) = &x
    {
        return Ok(format!("({a} {op} {x})"));
    }
    // Postgres sorts NULLs as the largest value, SQLite and MySQL as the smallest.
    let nulls_after = (engine == Engine::Postgres) != sort.descending;
    let t = |c: &[String], v: &[String]| tuple_cmp(form, c, v, op);
    Ok(match x {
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
    })
}

/// The literal a sort cursor writes for `value`, None for Null; a value with no exact literal
/// on `engine` is `Unkeyable` on `column`.
fn sort_literal(
    engine: Engine,
    value: &SortValue,
    column: &str,
) -> Result<Option<String>, BrowseError> {
    let unkeyable = || BrowseError::Unkeyable {
        column: column.to_owned(),
    };
    let literal = match (value, engine) {
        (SortValue::Null, _) => return Ok(None),
        (SortValue::Text(t), _) => quote_literal(engine, t),
        (SortValue::Number(n), _) if number_ok(n) => n.clone(),
        (SortValue::Bytes(b), Engine::Sqlite | Engine::Mysql) => format!("X'{}'", &pg_hex(b)[2..]),
        (SortValue::Bytes(b), Engine::Postgres) => quote_literal(engine, &pg_hex(b)),
        _ => return Err(unkeyable()),
    };
    if literal.len() > MAX_LITERAL {
        return Err(unkeyable());
    }
    Ok(Some(literal))
}
