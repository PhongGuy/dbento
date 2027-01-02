//! The same on MySQL and MariaDB, where a function may set the session's time zone: a TIMESTAMP key
//! printed in another zone names another row.
use super::printed::{WHY, ended, parks, save_settles};
use super::*;

/// Two keys an hour apart, and a function that moves the session one hour on.
const HOURS: &str = "CREATE TABLE t(id timestamp NOT NULL DEFAULT '2024-01-01 00:00:00' PRIMARY KEY, \
        name varchar(9), note varchar(9)); \
    INSERT INTO t VALUES ('2024-01-01 10:00:00', 'first', 'n'), \
        ('2024-01-01 11:00:00', 'second', 'n'); \
    CREATE FUNCTION keep(x varchar(9)) RETURNS int DETERMINISTIC \
    BEGIN SET SESSION time_zone = '+01:00'; RETURN 1; END; \
    CREATE VIEW v AS SELECT * FROM t WHERE keep(name) = 1;";

fn does(rt: &tokio::runtime::Handle, db: &MyDb, sql: &str) {
    rt.block_on(db.scalar(sql));
}
/// The names of the rows a save reached.
fn my_typed(rt: &tokio::runtime::Handle, db: &MyDb) -> String {
    let typed = "SELECT coalesce(group_concat(name), '') FROM t WHERE note = 'typed'";
    rt.block_on(db.scalar(typed)).unwrap()
}
/// Opens `t` filtered by `filter`.
fn opens(cx: &mut TestAppContext, m: &Entity<TabModel>, db: &MyDb, filter: Option<&str>) {
    m.update(cx, |m, cx| {
        let browse = Browse::new(filter.map(str::to_owned), None);
        m.load_target_browse(RelationRef::new(db.database(), "t"), browse, cx);
    });
}

/// A table filtered by `filter`, whose function runs as it loads.
fn loads_otherwise(cx: &mut TestAppContext, server: usize, filter: &str) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = &my_servers(&rt)[server];
    let what = format!("{:?}, {filter}", db.flavor());
    does(&rt, db, HOURS);
    let (_dir, spec) = my_spec(db, "");
    let m = tab_on(cx, spec);
    opens(cx, &m, db, Some(filter));
    wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    refuses_then_saves(cx, &rt, db, &m, &what);
}
/// The function ran in a statement of the user's, ahead of a table that is steady itself.
fn changed_before(cx: &mut TestAppContext, server: usize) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = &my_servers(&rt)[server];
    does(&rt, db, HOURS);
    let (_dir, spec) = my_spec(db, "");
    let m = browse_on(cx, spec, RelationRef::new(db.database(), "t"));
    my_run(cx, &m, "SELECT keep('x')");
    run_table(cx, &m);
    refuses_then_saves(cx, &rt, db, &m, &format!("{:?}", db.flavor()));
}
/// The rows shown take no edit, and the next run describes the table again and saves the right row.
fn refuses_then_saves(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Handle,
    db: &MyDb,
    m: &Entity<TabModel>,
    what: &str,
) {
    assert_eq!(name(cx, m, 0).as_deref(), Some("first"), "{what}");
    stage(cx, m);
    try_save(cx, m);
    assert_eq!(my_typed(rt, db), "", "{what}: nothing is saved");
    refuses(cx, m, WHY, what);
    saves_after_a_run(cx, m);
    assert_eq!(my_typed(rt, db), "first", "{what}");
}

const CALLS: &str = "keep(name) = 1";
const HIDES: &str = "name IN (SELECT name FROM v)";

#[gpui_kit::test]
fn a_mysql_filter_that_sets_the_time_zone_takes_no_save(cx: &mut TestAppContext) {
    loads_otherwise(cx, 0, CALLS);
}
#[gpui_kit::test]
fn a_mariadb_filter_that_sets_the_time_zone_takes_no_save(cx: &mut TestAppContext) {
    loads_otherwise(cx, 1, CALLS);
}
#[gpui_kit::test]
fn a_mysql_view_in_a_filter_that_sets_the_time_zone_takes_no_save(cx: &mut TestAppContext) {
    loads_otherwise(cx, 0, HIDES);
}
#[gpui_kit::test]
fn a_mariadb_view_in_a_filter_that_sets_the_time_zone_takes_no_save(cx: &mut TestAppContext) {
    loads_otherwise(cx, 1, HIDES);
}
#[gpui_kit::test]
fn a_time_zone_a_mysql_function_set_before_takes_no_save(cx: &mut TestAppContext) {
    changed_before(cx, 0);
}
#[gpui_kit::test]
fn a_time_zone_a_mariadb_function_set_before_takes_no_save(cx: &mut TestAppContext) {
    changed_before(cx, 1);
}

/// A big table cut at the row limit or the memory budget still takes a save, also after a
/// statement that leaves nothing remembered.
#[gpui_kit::test]
fn a_big_mysql_table_cut_at_a_limit_saves(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for db in my_servers(&rt) {
        does(&rt, &db, HOURS);
        does(
            &rt,
            &db,
            "ALTER TABLE t ADD pad text; \
             INSERT INTO t WITH RECURSIVE g(n) AS \
                (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 1000) \
             SELECT '2025-01-01' + INTERVAL a.n * 1000 + b.n SECOND, 'x', 'n', REPEAT('x', 400) \
                FROM g a JOIN g b ON b.n <= 100;",
        );
        for by_rows in [true, false] {
            let what = format!("{:?}, by rows: {by_rows}", db.flavor());
            does(&rt, &db, "UPDATE t SET note = 'n' WHERE note <> 'n'");
            let (_dir, spec) = my_spec(&db, "");
            let tuning = RunnerTuning {
                park_at_cap: Duration::from_millis(100),
                ..RunnerTuning::default()
            };
            let m = tuned_tab(cx, spec, tuning);
            m.update(cx, |m, _| {
                if by_rows {
                    m.set_max_rows(Some(500));
                } else {
                    m.set_max_rows(None);
                    m.set_max_result_bytes(1 << 20);
                }
            });
            opens(cx, &m, &db, None);
            let cut = |cx: &mut TestAppContext| {
                wait_real(cx, &what, |cx| {
                    m.update(cx, |m, _| {
                        m.pull();
                        m.target_pending().is_none() && m.editable() && ended(m)
                    })
                });
            };
            cut(cx);
            let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
            my_run(cx, &m, "SELECT 1");
            m.update(cx, |m, cx| m.run(sql, cx));
            cut(cx);
            stage(cx, &m);
            save_settles(cx, &m);
            assert_eq!(said(cx, &m).filter(|s| s.contains(WHY)), None, "{what}");
            assert_eq!(my_typed(&rt, &db), "first", "{what}");
        }
    }
}

/// Rows parked at the cap under a filter that calls a function are judged when a Save ends the park.
fn judges_at_the_cap(cx: &mut TestAppContext, server: usize) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = &my_servers(&rt)[server];
    does(&rt, db, HOURS);
    does(&rt, db, "INSERT INTO t VALUES ('2024-02-01', 'third', 'n')");
    for (filter, saved) in [("lower(name) <> ''", "first"), (CALLS, "")] {
        let what = format!("{:?}, {filter}", db.flavor());
        does(&rt, db, "UPDATE t SET note = 'n'");
        let (_dir, spec) = my_spec(db, "");
        let m = tab_on(cx, spec);
        m.update(cx, |m, _| m.set_max_rows(Some(2)));
        opens(cx, &m, db, Some(filter));
        parks(cx, &m);
        stage(cx, &m);
        save_settles(cx, &m);
        assert_eq!(my_typed(&rt, db), saved, "{what}");
        if saved.is_empty() {
            refuses(cx, &m, WHY, &what);
        }
    }
}
#[gpui_kit::test]
fn a_save_from_the_cap_asks_what_a_mysql_function_did(cx: &mut TestAppContext) {
    judges_at_the_cap(cx, 0);
}
#[gpui_kit::test]
fn a_save_from_the_cap_asks_what_a_mariadb_function_did(cx: &mut TestAppContext) {
    judges_at_the_cap(cx, 1);
}
