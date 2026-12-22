//! Random nullable SQLite key shapes paged the grid way: every row once, in one full read's order.
use crate::support::paging::{paged_or_reread, typed_rows};
use crate::support::sqlite_fixture;
use dbento_core::{Browse, BrowseError, SessionOptions, Sort, browse_sql};
use proptest::prelude::*;

/// A table `t` keyed by `keys` columns `k0..`, of INT or TEXT, declared DESC when `desc`, holding
/// `rows` (a None part is NULL) with a distinct `v`; a repeated non-NULL key is skipped.
fn shape_sql(keys: usize, text: bool, desc: bool, rows: &[Vec<Option<i64>>]) -> String {
    let ty = if text { "TEXT" } else { "INT" };
    let dir = if desc { " DESC" } else { "" };
    let names: Vec<String> = (0..keys).map(|i| format!("k{i}")).collect();
    let columns: Vec<String> = names.iter().map(|n| format!("{n} {ty}")).collect();
    let key: Vec<String> = names.iter().map(|n| format!("{n}{dir}")).collect();
    let mut sql = format!(
        "CREATE TABLE t({}, v INTEGER, PRIMARY KEY ({}));",
        columns.join(", "),
        key.join(", ")
    );
    for (v, row) in rows.iter().enumerate() {
        let parts: Vec<String> = row[..keys]
            .iter()
            .map(|part| match part {
                None => "NULL".to_owned(),
                Some(n) if text => format!("'t{n}'"),
                Some(n) => n.to_string(),
            })
            .collect();
        sql.push_str(&format!(
            " INSERT OR IGNORE INTO t VALUES ({}, {v});",
            parts.join(", ")
        ));
    }
    sql
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 500, ..ProptestConfig::default() })]
    #[test]
    fn any_nullable_key_shape_pages_every_row_once(
        keys in 1usize..=3,
        text in any::<bool>(),
        desc in any::<bool>(),
        rows in prop::collection::vec(
            prop::collection::vec(prop::option::weighted(0.6, 0i64..3), 3),
            0..40,
        ),
        sort in 0usize..=4,
        descending in any::<bool>(),
        filtered in any::<bool>(),
        cap in 1u64..=12,
    ) {
        let fx = sqlite_fixture(&shape_sql(keys, text, desc, &rows), "");
        let column = match sort {
            0 => None,
            4 => Some("v".to_owned()),
            i => Some(format!("k{}", (i - 1).min(keys - 1))),
        };
        let filter = filtered.then(|| "v % 3 <> 1".to_owned());
        let browse = Browse::new(filter, column.map(|c| Sort::new(c, descending)));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        let (full, read) = runtime.block_on(async {
            let t = fx.target("t").await;
            let mut s = fx.session(SessionOptions::default()).await;
            let full = typed_rows(&mut s, &browse_sql(&t, &browse).unwrap(), None).await;
            let read = paged_or_reread(&mut s, &t, &browse, cap).await;
            (full, read)
        });
        prop_assert_eq!(&read.rows, &full, "{:?} by {}", browse, cap);
        prop_assert!(
            read.refusals.iter().all(|e| *e == BrowseError::Keyset),
            "{:?}",
            read.refusals
        );
    }
}
