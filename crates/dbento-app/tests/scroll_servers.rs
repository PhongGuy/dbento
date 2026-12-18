//! Scrolling a result to its end on real servers: an expired table browse continues by key
//! with rows written between pages, and a parked query fetches on in its own execution.
use crate::support::{self, exec, fixture, wait_real};
use std::time::Duration;

use dbento_app::browse::BrowseEvent;
use dbento_app::runner::{RunnerSpec, RunnerTuning, StatementEnd};
use dbento_app::tab_model::{ScrollLoad, TabModel};
use dbento_core::{CellRef, RelationRef};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const PG_T: &str = "CREATE TABLE t(id int PRIMARY KEY, g int, v text); \
    INSERT INTO t SELECT x, x % 7, 'v' || x FROM generate_series(1, 2500) x;";
const MY_T: [&str; 3] = [
    dbento_testkit::NUMS_SQL,
    "CREATE TABLE t (id INT PRIMARY KEY, g INT, v VARCHAR(20))",
    "INSERT INTO t SELECT a.n * 1000 + b.n + 1, (a.n * 1000 + b.n + 1) % 7, \
     CONCAT('v', a.n * 1000 + b.n + 1) FROM nums a, nums b WHERE a.n * 1000 + b.n < 2500",
];
const LITE_T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, v TEXT); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO t SELECT x, x % 7, 'v' || x FROM r;";
/// Written after the first page: a row below the loaded keys and one above them.
const INSERTS: &str = "INSERT INTO t VALUES (0, 0, 'early'), (9999, 0, 'late')";
/// Written after the first page: a loaded row and one not yet loaded.
const DELETES: &str = "DELETE FROM t WHERE id IN (10, 1500)";
const QUICK: Duration = Duration::from_millis(300);

/// No first-rows pause below the cap; parks expire after `park`.
fn tuning(park: Duration) -> RunnerTuning {
    RunnerTuning {
        first_rows: 100_000,
        park_at_cap: park,
        ..RunnerTuning::default()
    }
}
fn runtime(cx: &mut TestAppContext) -> tokio::runtime::Handle {
    support::init_tokio(cx);
    cx.update(|cx| dbento_app::tokio_bridge::handle(cx))
}
/// A tab browsing `rel` on `spec` that runs every browse SQL it asks for.
fn browse_on(cx: &mut TestAppContext, spec: RunnerSpec, rel: RelationRef) -> Entity<TabModel> {
    let m = cx.new(|_| TabModel::with_tuning(spec, tuning(QUICK)));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| m.load_target(rel, cx));
    m
}
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "result 0 to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}
fn complete(cx: &mut TestAppContext, m: &Entity<TabModel>) -> bool {
    m.read_with(cx, |m, _| {
        matches!(m.results()[0].store.end(), Some(StatementEnd::Complete(_)))
    })
}
fn ids(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Vec<String> {
    m.read_with(cx, |m, _| {
        let s = &m.results()[0].store;
        (0..s.rows())
            .map(|r| match s.cell(r, 0) {
                Some(CellRef::Text(t)) => t.to_owned(),
                other => panic!("an id, got {other:?}"),
            })
            .collect()
    })
}
fn range(ids: impl Iterator<Item = i32>) -> Vec<String> {
    ids.map(|i| i.to_string()).collect()
}
/// Scrolls an expired browse to its end, one keyset page per scroll; returns the pages loaded.
fn scroll_to_end(cx: &mut TestAppContext, m: &Entity<TabModel>) -> usize {
    let mut pages = 0;
    loop {
        ended(cx, m);
        if complete(cx, m) {
            return pages;
        }
        m.update(cx, |m, cx| {
            assert_eq!(
                m.scroll_load(0),
                Some(ScrollLoad::Continue),
                "an expired page continues"
            );
            assert!(m.load_on_scroll(0, cx), "the scroll starts a continuation");
        });
        pages += 1;
        assert!(pages < 10, "the browse never completed");
    }
}
fn browse_across_writes(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    write: &mut dyn FnMut(&str),
) {
    ended(cx, m);
    assert_eq!(ids(cx, m), range(1..=1000), "the first page");
    write(INSERTS);
    write(DELETES);
    assert_eq!(scroll_to_end(cx, m), 2, "two keyset pages reach the end");
    // The first page stays as loaded, row 10 included. Later pages see the writes, except the
    // row inserted below the last loaded key, which keyset paging never reaches.
    let expected = range((1..=2500).filter(|&i| i != 1500).chain([9999]));
    let got = ids(cx, m);
    assert_eq!(got, expected, "every page as keyset paging sees it");
}
#[gpui_kit::test]
fn a_postgres_browse_scrolls_to_its_end_by_key_across_writes(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(PG_T).await.unwrap() });
    let m = browse_on(cx, spec, RelationRef::new("public", "t"));
    browse_across_writes(cx, &m, &mut |sql: &str| {
        rt.block_on(db.scalar(sql));
    });
}

#[gpui_kit::test]
fn a_mysql_browse_scrolls_to_its_end_by_key_across_writes(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mysql_db());
    for sql in MY_T {
        rt.block_on(db.scalar(sql));
    }
    let (_dir, spec) = support::my_spec(&db, "");
    let m = browse_on(cx, spec, RelationRef::new(db.database(), "t"));
    browse_across_writes(cx, &m, &mut |sql: &str| {
        rt.block_on(db.scalar(sql));
    });
}

#[gpui_kit::test]
fn a_mariadb_browse_scrolls_to_its_end_by_key_across_writes(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mariadb_db());
    for sql in MY_T {
        rt.block_on(db.scalar(sql));
    }
    let (_dir, spec) = support::my_spec(&db, "");
    let m = browse_on(cx, spec, RelationRef::new(db.database(), "t"));
    browse_across_writes(cx, &m, &mut |sql: &str| {
        rt.block_on(db.scalar(sql));
    });
}

#[gpui_kit::test]
fn a_sqlite_browse_scrolls_to_its_end_by_key_across_writes(cx: &mut TestAppContext) {
    let fx = fixture(LITE_T, "");
    let m = support::browsing(cx, &fx, "t", tuning(QUICK), "");
    browse_across_writes(cx, &m, &mut |sql: &str| exec(&fx, sql));
}

const LONG: Duration = Duration::from_secs(30);
const WRITE_CAP: Duration = Duration::from_secs(10);
const PG_W: &str = "CREATE TABLE w(id int PRIMARY KEY, pad text); \
    INSERT INTO w SELECT x, repeat('x', 200) FROM generate_series(1, 200000) x;";
const MY_W: [&str; 3] = [
    dbento_testkit::NUMS_SQL,
    "CREATE TABLE w (id INT PRIMARY KEY, pad VARCHAR(200))",
    "INSERT INTO w SELECT a.n * 1000 + b.n + 1, REPEAT('x', 200) FROM nums a, nums b WHERE a.n < 200",
];
/// Written while the query is parked at 1,000 rows: rows it has not read yet.
const W_WRITES: [&str; 2] = [
    "DELETE FROM w WHERE id = 1500",
    "UPDATE w SET pad = 'changed' WHERE id = 1600",
];

/// Runs a write made while the query is parked; a parked read must never block it, so a write
/// that waits fails the test well before the park's own expiry would free it.
fn unblocked<T>(rt: &tokio::runtime::Handle, write: impl std::future::Future<Output = T>) -> T {
    rt.block_on(tokio::time::timeout(WRITE_CAP, write))
        .expect("a write waited on the parked read")
}

/// Parks `SELECT id, pad FROM w ORDER BY id` at 1,000 rows, writes, then fetches two more
/// pages on scroll; the pages show `w` as the statement first saw it.
fn fetch_across_writes(cx: &mut TestAppContext, spec: RunnerSpec, write: &mut dyn FnMut(&str)) {
    let m = cx.new(|_| TabModel::with_tuning(spec, tuning(LONG)));
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    m.update(cx, |m, cx| {
        m.run("SELECT id, pad FROM w ORDER BY id".into(), cx)
    });
    wait_real(cx, "the first park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    for sql in W_WRITES {
        write(sql);
    }
    for rows in [2_000, 3_000] {
        m.update(cx, |m, cx| {
            assert_eq!(
                m.scroll_load(0),
                Some(ScrollLoad::Fetch),
                "a parked query fetches"
            );
            assert!(m.load_on_scroll(0, cx), "the scroll sends a Fetch");
        });
        wait_real(cx, "the next park", |cx| {
            m.read_with(cx, |m, _| {
                m.parked_at_cap().is_some() && m.results()[0].store.rows() == rows
            })
        });
    }
    assert_eq!(
        ids(cx, &m),
        range(1..=3000),
        "row 1500 deleted meanwhile is still read"
    );
    let pad = m.read_with(cx, |m, _| match m.results()[0].store.cell(1599, 1) {
        Some(CellRef::Text(t)) => t.to_owned(),
        other => panic!("a pad, got {other:?}"),
    });
    assert_eq!(
        pad,
        "x".repeat(200),
        "row 1600 updated meanwhile keeps its old value"
    );
}

#[gpui_kit::test]
fn a_parked_postgres_query_fetches_its_own_snapshot_on_scroll(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(PG_W).await.unwrap() });
    fetch_across_writes(cx, spec, &mut |sql: &str| {
        unblocked(&rt, db.scalar(sql));
    });
}

#[gpui_kit::test]
fn a_parked_mysql_query_fetches_its_own_snapshot_on_scroll(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mysql_db());
    for sql in MY_W {
        rt.block_on(db.scalar(sql));
    }
    let (_dir, spec) = support::my_spec(&db, "");
    fetch_across_writes(cx, spec, &mut |sql: &str| {
        unblocked(&rt, db.scalar(sql));
    });
}
