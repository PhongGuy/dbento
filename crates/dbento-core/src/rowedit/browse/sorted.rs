//! The predicate a sorted browse continues with: rows after the last row's sort value, ties
//! broken by the key in the sort's direction, with NULLs placed where the engine sorts them.

use super::{BrowseError, Sort};
use crate::Engine;
use crate::introspect::{quote_ident, quote_literal};
use crate::rowedit::EditTarget;
use crate::rowedit::sql::pg_hex;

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
/// refused unless the target has a stable key and a NULL value can be placed.
pub(crate) fn sorted_condition(
    target: &EditTarget,
    sort: &Sort,
    value: &SortValue,
    key: &[(String, SortValue)],
) -> Result<String, BrowseError> {
    if !target.stable_key() {
        return Err(BrowseError::Keyset);
    }
    let engine = target.engine();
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
    let (mut cols, mut vals) = (Vec::new(), Vec::new());
    for (column, v) in key.iter().filter(|(c, _)| *c != sort.column) {
        cols.push(quote_ident(engine, column));
        vals.push(sort_literal(engine, v).ok_or(BrowseError::Keyset)?);
    }
    // A NULL cursor has no place to resume from unless key columns order the NULL run.
    let x = match sort_literal(engine, value) {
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

/// The literal a sort cursor writes for `value`; None for Null, and for bytes on SQL Server.
fn sort_literal(engine: Engine, value: &SortValue) -> Option<String> {
    Some(match (value, engine) {
        (SortValue::Null, _) => return None,
        (SortValue::Text(t), _) => quote_literal(engine, t),
        (SortValue::Number(n), _) => n.clone(),
        (SortValue::Bytes(b), Engine::Sqlite | Engine::Mysql) => format!("X'{}'", &pg_hex(b)[2..]),
        (SortValue::Bytes(_), Engine::Mssql) => return None,
        (SortValue::Bytes(b), _) => quote_literal(engine, &pg_hex(b)),
    })
}
