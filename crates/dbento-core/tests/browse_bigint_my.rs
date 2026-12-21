//! Integer and decimal keys beyond 2^53 on MySQL and MariaDB: a browse continued by key, a key
//! filter and a staged edit each reach exactly the rows of that key, never a neighbour that
//! compares equal to it as a double. Keys that sort unlike their literal re-read instead.
use crate::support::paging::{Typed, cursor, page_all, paged_or_reread, typed_rows};
use crate::support::{Cell, MyFixture, my_fixtures, row_key, val};
use dbento_core::{
    Browse, BrowseError, Change, EditTarget, Engine, Keyset, SessionOptions, SortValue, browse_sql,
    key_filter,
};

/// Keys clustered just above 2^53, where neighbours share one double, and at the type's ends.
const SIGNED: &[&str] = &[
    "-9223372036854775808",
    "-9223372036854775807",
    "-9223372036854775806",
    "-9223372036854775805",
    "-1",
    "0",
    "9007199254740991",
    "9007199254740992",
    "9007199254740993",
    "9007199254740994",
    "9007199254740995",
    "9007199254740996",
    "9007199254740997",
    "9007199254740998",
    "9007199254740999",
    "9007199254741000",
    "9223372036854775804",
    "9223372036854775805",
    "9223372036854775806",
    "9223372036854775807",
];

const UNSIGNED: &[&str] = &[
    "0",
    "9007199254740992",
    "9007199254740993",
    "9007199254740994",
    "9007199254740995",
    "9223372036854775807",
    "9223372036854775808",
    "9223372036854775809",
    "18446744073709551612",
    "18446744073709551613",
    "18446744073709551614",
    "18446744073709551615",
];

const DECIMAL: &[&str] = &[
    "-99999999999999999999999999999",
    "-99999999999999999999999999998",
    "9007199254740992",
    "9007199254740993",
    "9007199254740994",
    "9007199254740995",
    "99999999999999999999999999997",
    "99999999999999999999999999998",
    "99999999999999999999999999999",
];

/// `CREATE TABLE name (id <ty> PRIMARY KEY, g, c, v)` holding `ids`, with `g` a tied sort
/// column and `c` an unindexed copy of the key.
fn keyed(name: &str, ty: &str, ids: &[&str]) -> String {
    let rows: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| format!("({id}, {}, {id}, 'r{i}')", i % 3))
        .collect();
    format!(
        "CREATE TABLE {name} (id {ty} PRIMARY KEY, g INT NOT NULL, c {ty} NOT NULL, v VARCHAR(8) NOT NULL) ENGINE=InnoDB;
INSERT INTO {name} VALUES {};",
        rows.join(", ")
    )
}

/// Composite keys: two BIGINTs both in the clustered range, and a VARCHAR then a BIGINT.
fn composite() -> String {
    let near = ["9007199254740992", "9007199254740993", "9007199254740994"];
    let mut pairs = Vec::new();
    let mut texts = Vec::new();
    for (i, a) in near.iter().enumerate() {
        for (j, b) in near.iter().enumerate() {
            pairs.push(format!("({a}, {b}, {})", (i + j) % 2));
        }
    }
    let low = ["-9223372036854775808", "-9223372036854775807"];
    for (i, a) in low.iter().enumerate() {
        for (j, b) in low.iter().enumerate() {
            pairs.push(format!("({a}, {b}, {})", (i + j) % 2));
        }
    }
    for (i, a) in ["x", "y"].iter().enumerate() {
        for (j, b) in SIGNED.iter().enumerate() {
            texts.push(format!("('{a}', {b}, {})", (i + j) % 2));
        }
    }
    format!(
        "CREATE TABLE bp (a BIGINT NOT NULL, b BIGINT NOT NULL, g INT NOT NULL, PRIMARY KEY (a, b)) ENGINE=InnoDB;
INSERT INTO bp VALUES {};
CREATE TABLE vb (a VARCHAR(5) NOT NULL, b BIGINT NOT NULL, g INT NOT NULL, PRIMARY KEY (a, b)) ENGINE=InnoDB;
INSERT INTO vb VALUES {};",
        pairs.join(", "),
        texts.join(", ")
    )
}

async fn setup(fx: &MyFixture) {
    fx.exec(&keyed("bi", "BIGINT", SIGNED)).await;
    fx.exec(&keyed("bu", "BIGINT UNSIGNED", UNSIGNED)).await;
    fx.exec(&keyed("dk", "DECIMAL(30,0)", DECIMAL)).await;
    fx.exec(&composite()).await;
}

fn text_of(t: &Typed) -> String {
    let Cell::Text(s) = &t.cell else {
        panic!("a key cell reads as text, not {:?}", t.cell);
    };
    s.clone()
}

/// Each row's identity, in the order the browse delivered it.
fn keys(target: &EditTarget, rows: &[Vec<Typed>]) -> Vec<Vec<String>> {
    let names: Vec<&str> = target.columns().iter().map(|c| c.name()).collect();
    rows.iter()
        .map(|r| {
            target
                .identity()
                .iter()
                .map(|k| text_of(&r[names.iter().position(|n| n == k).unwrap()]))
                .collect()
        })
        .collect()
}

/// Pages the unsorted browse of `target` `cap` rows at a time, each page after the previous
/// page's last key as the grid builds it; a mismatch with one full run's keys is described.
async fn unsorted_mismatch(
    s: &mut dbento_core::Session,
    target: &EditTarget,
    cap: u64,
    expected: usize,
    label: &str,
) -> Option<String> {
    let full = typed_rows(s, &browse_sql(target, &Browse::default()).unwrap(), None).await;
    let full = keys(target, &full);
    assert_eq!(full.len(), expected, "{label}: the full run");
    let mut read: Vec<Vec<String>> = Vec::new();
    let mut next = Browse::default();
    loop {
        let page = typed_rows(s, &browse_sql(target, &next).unwrap(), Some(cap)).await;
        let n = page.len() as u64;
        read.extend(keys(target, &page));
        if n < cap || read.len() > expected * 2 {
            break;
        }
        let after = cursor(target, page.last().unwrap(), None).expect("a key cursor");
        next = Browse::default().with_after(after);
    }
    (read != full).then(|| format!("{label}: paged {read:?}\n  full {full:?}"))
}

/// The keys a browse filtered by `key_filter` on `pairs` reads.
async fn filtered(
    s: &mut dbento_core::Session,
    target: &EditTarget,
    pairs: &[(&str, &str)],
) -> Vec<Vec<String>> {
    let pairs: Vec<(String, SortValue)> = pairs
        .iter()
        .map(|(c, v)| ((*c).to_owned(), SortValue::Text((*v).to_owned())))
        .collect();
    let filter = key_filter(Engine::Mysql, &pairs).expect("a key filter");
    let rows = typed_rows(
        s,
        &browse_sql(target, &Browse::new(Some(filter), None)).unwrap(),
        None,
    )
    .await;
    keys(target, &rows)
}

fn owned(k: &[&str]) -> Vec<Vec<String>> {
    vec![k.iter().map(|s| (*s).to_owned()).collect()]
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_unsorted_bigint_pages_read_every_row_once() {
    let mut failures = Vec::new();
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        for (table, n) in [
            ("bi", SIGNED.len()),
            ("bu", UNSIGNED.len()),
            ("dk", DECIMAL.len()),
        ] {
            let t = fx.target(table).await;
            let label = format!("{label} {table}");
            failures.extend(unsorted_mismatch(&mut s, &t, 2, n, &label).await);
        }
        s.close().await.unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_unsorted_composite_bigint_pages_read_every_row_once() {
    let mut failures = Vec::new();
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        for (table, n) in [("bp", 13), ("vb", 2 * SIGNED.len())] {
            let t = fx.target(table).await;
            let label = format!("{label} {table}");
            failures.extend(unsorted_mismatch(&mut s, &t, 2, n, &label).await);
        }
        s.close().await.unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_a_composite_bigint_continuation_walks_the_primary_key_in_order() {
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let t = fx.target("bp").await;
        let part = |c: &str| {
            let v = "9007199254740993".to_owned();
            (c.to_owned(), SortValue::Number(v))
        };
        let key = vec![part("a"), part("b")];
        let sql = browse_sql(&t, &Browse::default().with_after(Keyset::new(key))).unwrap();
        let plan = fx
            .db
            .scalar(&format!("EXPLAIN FORMAT=JSON {sql}"))
            .await
            .unwrap_or_default();
        let plan: String = plan.split_whitespace().collect();
        // The row comparison reads PRIMARY in key order (an index scan, not a range) either way
        // its literals are written; a filesort would mean the key no longer orders the pages.
        let sorts = plan.contains(r#""using_filesort":true"#) || plan.contains(r#""filesort":"#);
        assert!(
            plan.contains(r#""key":"PRIMARY""#) && !sorts,
            "{label}: {sql}\n{plan}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_sorted_bigint_pages_join_up_to_one_full_run() {
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        for table in ["bi", "bu", "dk"] {
            let t = fx.target(table).await;
            let label = format!("{label} {table}");
            page_all(&mut s, &t, &["g", "id"], "g <> 1", 2, &label).await;
        }
        for table in ["bp", "vb"] {
            let t = fx.target(table).await;
            let label = format!("{label} {table}");
            page_all(&mut s, &t, &["g", "a", "b"], "g <> 1", 2, &label).await;
        }
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_bigint_key_cells_are_delivered_as_numbers() {
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        for table in ["bi", "bu", "dk"] {
            let rows = typed_rows(&mut s, &format!("SELECT id FROM {table}"), None).await;
            assert!(rows.iter().all(|r| r[0].number), "{label} {table}");
        }
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_a_bigint_key_filter_reads_only_that_row() {
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let cases: &[(&str, &[&str])] = &[
            (
                "bi",
                &[
                    "9007199254740993",
                    "9007199254740996",
                    "-9223372036854775807",
                    "9223372036854775806",
                ],
            ),
            (
                "bu",
                &[
                    "9007199254740993",
                    "9223372036854775808",
                    "18446744073709551614",
                ],
            ),
        ];
        for (table, ids) in cases {
            let t = fx.target(table).await;
            for id in *ids {
                assert_eq!(
                    filtered(&mut s, &t, &[("id", id)]).await,
                    owned(&[*id]),
                    "{label} {table} {id}"
                );
            }
        }
        let bp = fx.target("bp").await;
        let k = ["9007199254740993", "9007199254740993"];
        assert_eq!(
            filtered(&mut s, &bp, &[("a", k[0]), ("b", k[1])]).await,
            owned(&k),
            "{label} bp"
        );
        let vb = fx.target("vb").await;
        assert_eq!(
            filtered(&mut s, &vb, &[("a", "y"), ("b", "9007199254740994")]).await,
            owned(&["y", "9007199254740994"]),
            "{label} vb"
        );
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_a_decimal_key_filter_reads_only_that_row() {
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let t = fx.target("dk").await;
        for id in [
            "9007199254740993",
            "99999999999999999999999999998",
            "-99999999999999999999999999998",
        ] {
            assert_eq!(
                filtered(&mut s, &t, &[("id", id)]).await,
                owned(&[id]),
                "{label} dk {id}"
            );
        }
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_a_staged_edit_on_a_bigint_key_touches_only_its_row() {
    for (label, fx) in my_fixtures("").await {
        setup(&fx).await;
        for (table, id) in [
            ("bi", "9007199254740993"),
            ("bu", "18446744073709551614"),
            ("dk", "9007199254740993"),
        ] {
            let t = fx.target(table).await;
            let label = format!("{label} {table}");
            let update = Change::Update {
                key: row_key(&[("id", val(id))]),
                set: vec![("v".to_owned(), val("X"))],
                expected: vec![],
            };
            let applied = fx.apply_changes(&t, vec![update]).await.unwrap();
            assert_eq!(applied.affected(), 1, "{label}: update");
            applied.commit().await.unwrap();
            let changed = fx
                .db
                .scalar(&format!(
                    "SELECT GROUP_CONCAT(CAST(id AS CHAR) ORDER BY id) FROM {table} WHERE v = 'X'"
                ))
                .await;
            assert_eq!(changed.as_deref(), Some(id), "{label}: updated rows");
            let delete = Change::Delete {
                key: row_key(&[("id", val(id))]),
                expected: vec![],
            };
            let applied = fx.apply_changes(&t, vec![delete]).await.unwrap();
            assert_eq!(applied.affected(), 1, "{label}: delete");
            applied.commit().await.unwrap();
            let left = fx
                .db
                .scalar(&format!("SELECT CAST(COUNT(*) AS CHAR) FROM {table}"))
                .await;
            let n = match table {
                "bi" => SIGNED.len(),
                "bu" => UNSIGNED.len(),
                _ => DECIMAL.len(),
            };
            assert_eq!(left, Some((n - 1).to_string()), "{label}: rows left");
        }
    }
}

/// Keys whose order is not the order of their literal as text: an ENUM and a SET sort by
/// position, a FLOAT widens to a double that misses its shortest text form. A FLOAT key is
/// never an identity, so its table has no key to continue by at all.
const UNORDERED: &str = "CREATE TABLE en (e ENUM('b','a','c') NOT NULL PRIMARY KEY, v VARCHAR(8) NOT NULL) ENGINE=InnoDB;
INSERT INTO en VALUES ('b', 'r0'), ('a', 'r1'), ('c', 'r2');
CREATE TABLE st (s SET('b','a') NOT NULL PRIMARY KEY, v VARCHAR(8) NOT NULL) ENGINE=InnoDB;
INSERT INTO st VALUES ('b', 'r0'), ('a', 'r1'), ('b,a', 'r2');
CREATE TABLE fl (f FLOAT NOT NULL PRIMARY KEY, v VARCHAR(8) NOT NULL) ENGINE=InnoDB;
INSERT INTO fl VALUES (0.1, 'r0'), (0.2, 'r1'), (1.5, 'r2');";

#[tokio::test(flavor = "multi_thread")]
async fn mysql_unsorted_keys_unlike_their_literal_reread_instead_of_continuing() {
    let mut failures = Vec::new();
    for (label, fx) in my_fixtures("").await {
        fx.exec(UNORDERED).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let unkeyable = |column: &str| BrowseError::Unkeyable {
            column: column.to_owned(),
        };
        for (table, refused) in [
            ("en", unkeyable("e")),
            ("st", unkeyable("s")),
            ("fl", BrowseError::Keyset),
        ] {
            let t = fx.target(table).await;
            let label = format!("{label} {table}");
            let browse = Browse::default();
            let full = typed_rows(&mut s, &browse_sql(&t, &browse).unwrap(), None).await;
            assert_eq!(full.len(), 3, "{label}: the full run");
            let paged = paged_or_reread(&mut s, &t, &browse, 1).await;
            if keys(&t, &paged.rows) != keys(&t, &full) {
                failures.push(format!(
                    "{label}: paged {:?}\n  full {:?}",
                    keys(&t, &paged.rows),
                    keys(&t, &full)
                ));
            }
            if paged.refusals.is_empty() || paged.refusals.iter().any(|e| *e != refused) {
                failures.push(format!("{label}: refusals {:?}", paged.refusals));
            }
        }
        s.close().await.unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
