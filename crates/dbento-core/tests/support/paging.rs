//! Pages a browse by key as the grid does, so a test can compare it with one full run.
use super::Cell;
use dbento_core::{
    Browse, BrowseError, CellRef, EditTarget, Keyset, Limits, Session, SortValue, browse_sql,
    keyset_refusal,
};

/// One delivered cell and whether the engine stored it as a number.
#[derive(Debug, Clone, PartialEq)]
pub struct Typed {
    pub cell: Cell,
    pub number: bool,
}

/// The rows a paged browse read and how many of its cursors had a NULL sort value.
pub struct Paged {
    pub rows: Vec<Vec<Typed>>,
    pub null_cursors: usize,
}

/// The rows of `sql`, at most `cap` of them, with each cell's number flag.
pub async fn typed_rows(s: &mut Session, sql: &str, cap: Option<u64>) -> Vec<Vec<Typed>> {
    let mut limits = Limits::default();
    limits.max_rows = cap;
    let mut out = Vec::new();
    let mut script = s.script(sql);
    while let Some(next) = script.next().await {
        let pending = next.expect("the browse prepares");
        let mut stream = pending.execute(limits).await.expect("the browse runs");
        while let Some(batch) = stream.next_batch().await.expect("a batch") {
            for r in 0..batch.len() {
                out.push(
                    (0..batch.column_count())
                        .map(|c| Typed {
                            cell: match batch.cell(r, c) {
                                CellRef::Null => Cell::Null,
                                CellRef::Text(t) => Cell::Text(t.to_owned()),
                                CellRef::Bytes(b) => Cell::Bytes(b.to_vec()),
                                other => panic!("unexpected cell {other:?}"),
                            },
                            number: batch.is_number(r, c),
                        })
                        .collect(),
                );
            }
        }
    }
    out
}

/// The cursor after `row` of a browse of `target`: the row's identity parts and, sorted on
/// `column`, its sort value, typed as delivered. The browse selects the locators, then the columns.
pub fn cursor(target: &EditTarget, row: &[Typed], column: Option<&str>) -> Option<Keyset> {
    let names: Vec<&str> = target
        .locators()
        .iter()
        .map(String::as_str)
        .chain(target.columns().iter().map(|c| c.name()))
        .collect();
    let typed = |name: &str| {
        let t = &row[names.iter().position(|n| *n == name)?];
        let cell = match &t.cell {
            Cell::Null => CellRef::Null,
            Cell::Text(s) => CellRef::Text(s),
            Cell::Bytes(b) => CellRef::Bytes(b),
        };
        Some(SortValue::from_cell(cell, t.number))
    };
    let key = target
        .identity()
        .iter()
        .map(|k| Some((k.clone(), typed(k)?)))
        .collect::<Option<Vec<_>>>()?;
    Some(match column {
        Some(column) => Keyset::sorted(typed(column)?, key),
        None => Keyset::new(key),
    })
}

/// `browse` read `cap` rows at a time, each page after the cursor of the previous page's last row.
pub async fn paged(
    s: &mut Session,
    target: &EditTarget,
    browse: &Browse,
    cap: u64,
) -> Result<Paged, BrowseError> {
    let column = browse.sort.as_ref().map(|s| s.column.as_str());
    let mut rows: Vec<Vec<Typed>> = Vec::new();
    let mut null_cursors = 0;
    let mut next = browse.clone();
    loop {
        let page = typed_rows(s, &browse_sql(target, &next)?, Some(cap)).await;
        let full = page.len() as u64 == cap;
        rows.extend(page);
        if !full {
            return Ok(Paged { rows, null_cursors });
        }
        let last = rows.last().expect("a full page has rows");
        let after = cursor(target, last, column).expect("the last row gives a cursor");
        if after.value() == Some(&SortValue::Null) {
            null_cursors += 1;
        }
        next = browse.clone().with_after(after);
        assert!(rows.len() < 10_000, "paging never ended: {browse:?}");
    }
}

/// Asserts that paging `browse` by `cap` reads exactly the rows of one uncapped run; returns
/// how many of its cursors had a NULL sort value.
pub async fn assert_pages_match(
    s: &mut Session,
    target: &EditTarget,
    browse: &Browse,
    cap: u64,
) -> usize {
    let full = typed_rows(s, &browse_sql(target, browse).unwrap(), None).await;
    let paged = paged(s, target, browse, cap)
        .await
        .unwrap_or_else(|e| panic!("{browse:?}: {e}"));
    assert_eq!(paged.rows.len(), full.len(), "{browse:?}");
    assert_eq!(paged.rows, full, "{browse:?}");
    paged.null_cursors
}

/// Pages each of `columns` both ways, unfiltered and filtered by `filter`, `cap` rows a page,
/// after checking each can page by key; returns the NULL cursors seen.
pub async fn page_all(
    s: &mut Session,
    t: &EditTarget,
    columns: &[&str],
    filter: &str,
    cap: u64,
    label: &str,
) -> usize {
    let mut nulls = 0;
    for column in columns {
        assert_eq!(keyset_refusal(t, column), None, "{label} {column}");
        for descending in [false, true] {
            for f in [None, Some(filter.to_owned())] {
                let browse = Browse::new(f, Some(dbento_core::Sort::new(*column, descending)));
                nulls += assert_pages_match(s, t, &browse, cap).await;
            }
        }
    }
    nulls
}

/// The rows a paged browse read, how many pages continued after a cursor, and every cursor
/// refusal that sent it back to a re-read.
pub struct Reread {
    pub rows: Vec<Vec<Typed>>,
    pub continued: usize,
    pub refusals: Vec<BrowseError>,
}

/// `browse` read `cap` rows at a time as the grid does: each page continues after the previous
/// page's last row while `browse_sql` takes that cursor; otherwise the browse is read again
/// without one and the rows already loaded are dropped.
pub async fn paged_or_reread(
    s: &mut Session,
    target: &EditTarget,
    browse: &Browse,
    cap: u64,
) -> Reread {
    let column = browse.sort.as_ref().map(|s| s.column.as_str());
    let whole = browse_sql(target, browse).expect("the browse without a cursor builds");
    let mut rows: Vec<Vec<Typed>> = typed_rows(s, &whole, Some(cap)).await;
    let mut refusals = Vec::new();
    let mut continued = 0;
    let mut full = rows.len() as u64 == cap;
    while full {
        let last = rows.last().expect("a full page has rows");
        let after = cursor(target, last, column).expect("the last row gives a cursor");
        let page = match browse_sql(target, &browse.clone().with_after(after)) {
            Ok(sql) => {
                continued += 1;
                typed_rows(s, &sql, Some(cap)).await
            }
            Err(e) => {
                refusals.push(e);
                let loaded = rows.len();
                let again = typed_rows(s, &whole, Some(loaded as u64 + cap)).await;
                again.into_iter().skip(loaded).collect()
            }
        };
        full = page.len() as u64 == cap;
        rows.extend(page);
        assert!(rows.len() < 10_000, "paging never ended: {browse:?}");
    }
    Reread {
        rows,
        continued,
        refusals,
    }
}
