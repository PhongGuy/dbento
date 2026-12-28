//! What a stream parked at its row cap holds on the server while it waits, and that it lets
//! go once the park has expired and the tab has sent its next statement.
use crate::support::{self, wait_real};
use std::time::{Duration, Instant};

use dbento_app::runner::{PARK_AT_CAP, RunnerSpec, RunnerTuning, StatementEnd};
use dbento_app::tab_model::{CapView, Expiry, TabModel};
use dbento_testkit::{MyDb, PgDb};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

// probe_t is far larger than the socket buffers, so the server is still sending when it parks.
// Autovacuum stays off here: its lock gives way only after a second, as long as `pg_try` waits.
const PG_PROBE: &str = "CREATE TABLE probe_t(id int PRIMARY KEY, pad text) \
    WITH (autovacuum_enabled = off); \
    INSERT INTO probe_t SELECT x, repeat('x', 200) FROM generate_series(1, 200000) x; \
    CREATE TABLE probe_small(id int PRIMARY KEY, pad text) \
    WITH (autovacuum_enabled = off); \
    INSERT INTO probe_small SELECT x, 'x' FROM generate_series(1, 2500) x;";
const MY_PROBE: [&str; 3] = [
    dbento_testkit::NUMS_SQL,
    "CREATE TABLE probe_t (id INT PRIMARY KEY, pad VARCHAR(200))",
    "INSERT INTO probe_t SELECT a.n * 1000 + b.n + 1, REPEAT('x', 200) FROM nums a, nums b WHERE a.n < 200",
];
const GATE_PARK: Duration = Duration::from_secs(2);

fn runtime(cx: &mut TestAppContext) -> tokio::runtime::Handle {
    support::init_tokio(cx);
    cx.update(|cx| dbento_app::tokio_bridge::handle(cx))
}
/// A tab running `SELECT * FROM <table>` at a 1,000-row cap, once it has parked there.
fn parked(
    cx: &mut TestAppContext,
    spec: RunnerSpec,
    table: &str,
    park: Duration,
) -> Entity<TabModel> {
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: park,
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec, tuning));
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    m.update(cx, |m, cx| m.run(format!("SELECT * FROM {table}"), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m
}
/// Runs `SELECT 1` on the tab, the request that settles whatever its stream left; its end.
fn next_statement(cx: &mut TestAppContext, m: &Entity<TabModel>) -> String {
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the next statement", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    m.read_with(cx, |m, _| format!("{:?}", m.results()[0].store.end()))
}
fn expired(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the expiry", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.cap_view(0), Some(CapView::Ended { expired: Some(_) }))
        })
    });
}
/// Runs `sql` on its own connection under a one-second lock timeout.
async fn pg_try(db: &PgDb, sql: &str) -> Result<(), String> {
    db.admin()
        .await
        .batch_execute(&format!("SET lock_timeout = '1s'; {sql}"))
        .await
        .map_err(|e| {
            e.as_db_error()
                .map_or_else(|| e.to_string(), |d| d.message().to_owned())
        })
}
/// The other backends on the test database, as pg_stat_activity and pg_locks show them.
async fn pg_hold(db: &PgDb, table: &str) -> String {
    let sql = format!(
        "SELECT coalesce(string_agg(format('state=%s xact=%s xmin=%s locks=%s', a.state, \
         a.xact_start IS NOT NULL, coalesce(a.backend_xmin::text, '-'), \
         (SELECT count(*) FROM pg_locks l WHERE l.pid = a.pid AND l.relation = '{table}'::regclass)), \
         '; '), 'no backend') FROM pg_stat_activity a WHERE a.datname = current_database() \
         AND a.pid <> pg_backend_pid() AND a.backend_type = 'client backend'"
    );
    db.scalar(&sql).await.unwrap_or_default()
}
/// Runs `sql` on a fresh tab of `spec` with one-second lock waits; the first failure's text.
fn my_try(cx: &mut TestAppContext, spec: &RunnerSpec, sql: &str) -> Result<(), String> {
    let w = cx.new(|_| TabModel::new(spec.clone()));
    let script = format!(
        "SET SESSION lock_wait_timeout = 1;\nSET SESSION innodb_lock_wait_timeout = 1;\n{sql}"
    );
    w.update(cx, |w, cx| w.run(script, cx));
    wait_real(cx, "the write", |cx| {
        w.read_with(cx, |w, _| {
            !w.running() && w.results().last().is_some_and(|r| r.store.end().is_some())
        })
    });
    w.read_with(cx, |w, _| {
        let failed = w.results().iter().find_map(|r| match r.store.end() {
            Some(StatementEnd::Failed(e)) => Some(e.to_string()),
            _ => None,
        });
        failed.map_or(Ok(()), Err)
    })
}
/// probe_t's metadata locks (MySQL only; MariaDB ships performance_schema off) and the
/// statement reading it.
async fn my_hold(db: &MyDb) -> String {
    let mdl = if db.scalar("SELECT @@performance_schema").await.as_deref() == Some("1") {
        db.scalar(
            "SELECT COUNT(*) FROM performance_schema.metadata_locks \
             WHERE OBJECT_SCHEMA = DATABASE() AND OBJECT_NAME = 'probe_t'",
        )
        .await
        .unwrap_or_default()
    } else {
        "n/a (performance_schema off)".into()
    };
    let statement = db
        .scalar(
            "SELECT COALESCE(GROUP_CONCAT(CONCAT(COMMAND, '/', COALESCE(STATE, '-'), '/', TIME) \
             SEPARATOR '; '), 'none') FROM information_schema.PROCESSLIST \
             WHERE DB = DATABASE() AND ID <> CONNECTION_ID() AND INFO LIKE 'SELECT%probe_t%'",
        )
        .await
        .unwrap_or_default();
    format!("mdl={mdl} statement={statement}")
}
fn my_gate(cx: &mut TestAppContext, rt: &tokio::runtime::Handle, db: MyDb) {
    for sql in MY_PROBE {
        rt.block_on(db.scalar(sql));
    }
    let (_dir, spec) = support::my_spec(&db, "");
    let m = parked(cx, spec.clone(), "probe_t", GATE_PARK);
    println!("my parked: {}", rt.block_on(my_hold(&db)));
    assert_eq!(
        my_try(cx, &spec, "UPDATE probe_t SET pad = 'y' WHERE id = 200000"),
        Ok(()),
        "a row write never waits on a parked read"
    );
    assert!(
        m.read_with(cx, |m, _| m.parked_at_cap().is_some()),
        "the write ran while the read was still parked"
    );
    println!(
        "my ddl while parked: {:?}",
        my_try(cx, &spec, "ALTER TABLE probe_t ADD COLUMN z0 INT")
    );
    expired(cx, &m);
    println!("my expired: {}", rt.block_on(my_hold(&db)));
    println!("my next statement: {}", next_statement(cx, &m));
    assert_eq!(
        my_try(cx, &spec, "ALTER TABLE probe_t ADD COLUMN z1 INT"),
        Ok(()),
        "nothing is held once the tab has moved on"
    );
}

#[gpui_kit::test]
fn a_parked_postgres_read_lets_row_writes_through_and_lets_go_by_the_next_statement(
    cx: &mut TestAppContext,
) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(PG_PROBE).await.unwrap() });
    let m = parked(cx, spec, "probe_t", GATE_PARK);
    println!("pg parked: {}", rt.block_on(pg_hold(&db, "probe_t")));
    assert_eq!(
        rt.block_on(pg_try(
            &db,
            "UPDATE probe_t SET pad = 'y' WHERE id = 200000"
        )),
        Ok(()),
        "a row write never waits on a parked read"
    );
    assert!(
        m.read_with(cx, |m, _| m.parked_at_cap().is_some()),
        "the write ran while the read was still parked"
    );
    println!(
        "pg ddl while parked: {:?}",
        rt.block_on(pg_try(&db, "ALTER TABLE probe_t ADD COLUMN z0 int"))
    );
    expired(cx, &m);
    println!("pg expired: {}", rt.block_on(pg_hold(&db, "probe_t")));
    println!("pg next statement: {}", next_statement(cx, &m));
    assert_eq!(
        rt.block_on(pg_try(&db, "ALTER TABLE probe_t ADD COLUMN z1 int")),
        Ok(()),
        "nothing is held once the tab has moved on"
    );
}

#[gpui_kit::test]
fn a_parked_mysql_read_lets_row_writes_through_and_lets_go_by_the_next_statement(
    cx: &mut TestAppContext,
) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mysql_db());
    my_gate(cx, &rt, db);
}

#[gpui_kit::test]
fn a_parked_mariadb_read_lets_row_writes_through_and_lets_go_by_the_next_statement(
    cx: &mut TestAppContext,
) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mariadb_db());
    my_gate(cx, &rt, db);
}

/// Keeps the app running for `d`, so the tab applies its runner's events meanwhile.
fn idle_for(cx: &mut TestAppContext, d: Duration) {
    let until = Instant::now() + d;
    while Instant::now() < until {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Parks `SELECT * FROM <table>` for a whole default park and prints `probe` at 0, 15, 30, 45
/// and 58 s, after the expiry, `after_expiry` seconds past it, and after the tab's next statement.
fn sample_full_park(
    cx: &mut TestAppContext,
    spec: RunnerSpec,
    label: &str,
    table: &str,
    after_expiry: &[u64],
    probe: &mut dyn FnMut(&mut TestAppContext, usize) -> String,
) {
    let m = parked(cx, spec, table, PARK_AT_CAP);
    let at = Instant::now();
    let mut n = 0;
    let mut sample = |cx: &mut TestAppContext, when: &str, n: usize| {
        let line = probe(cx, n);
        println!(
            "{label} {table} {when} t={}s {line}",
            at.elapsed().as_secs()
        );
    };
    for s in [0, 15, 30, 45, 58] {
        idle_for(cx, Duration::from_secs(s).saturating_sub(at.elapsed()));
        n += 1;
        sample(cx, "parked", n);
    }
    idle_for(
        cx,
        (PARK_AT_CAP + Duration::from_secs(2)).saturating_sub(at.elapsed()),
    );
    let cap = m.read_with(cx, |m, _| m.cap_view(0));
    n += 1;
    sample(cx, &format!("cap={cap:?}"), n);
    for s in after_expiry {
        idle_for(
            cx,
            (PARK_AT_CAP + Duration::from_secs(*s)).saturating_sub(at.elapsed()),
        );
        n += 1;
        sample(cx, &format!("expired+{s}s"), n);
    }
    println!("{label} {table} next statement: {}", next_statement(cx, &m));
    n += 1;
    sample(cx, "after the next statement", n);
}

#[gpui_kit::test]
#[ignore = "measurement for the parked stream locks note"]
fn measure_what_a_full_park_holds(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (pg, _pg_dir, pg_spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { pg.admin().await.batch_execute(PG_PROBE).await.unwrap() });
    for table in ["probe_small", "probe_t"] {
        let mut probe = |_: &mut TestAppContext, n: usize| {
            let hold = rt.block_on(pg_hold(&pg, table));
            let write = rt.block_on(pg_try(
                &pg,
                &format!("UPDATE {table} SET pad = 'y' WHERE id = 2500"),
            ));
            let ddl = rt.block_on(pg_try(
                &pg,
                &format!("ALTER TABLE {table} ADD COLUMN m{n} int"),
            ));
            format!("{hold} write={write:?} ddl={ddl:?}")
        };
        sample_full_park(cx, pg_spec.clone(), "pg", table, &[30], &mut probe);
    }
    for (label, db) in [
        ("mysql", rt.block_on(dbento_testkit::mysql_db())),
        ("mariadb", rt.block_on(dbento_testkit::mariadb_db())),
    ] {
        for sql in MY_PROBE {
            rt.block_on(db.scalar(sql));
        }
        println!(
            "{label} net_write_timeout={:?}",
            rt.block_on(db.scalar("SELECT @@net_write_timeout"))
        );
        let (_dir, spec) = support::my_spec(&db, "");
        let writer = spec.clone();
        let mut probe = |cx: &mut TestAppContext, n: usize| {
            let hold = rt.block_on(my_hold(&db));
            let write = my_try(cx, &writer, "UPDATE probe_t SET pad = 'y' WHERE id = 2500");
            let ddl = my_try(
                cx,
                &writer,
                &format!("ALTER TABLE probe_t ADD COLUMN m{n} INT"),
            );
            format!("{hold} write={write:?} ddl={ddl:?}")
        };
        sample_full_park(cx, spec, label, "probe_t", &[30, 65], &mut probe);
    }
}

// Wide margins: the DDL probe (up to 1 s, more through a MySQL tab) ends far inside LIFE,
// and LIFE_PARK outlasts it, so a loaded podman host cannot turn the close into an idle one.
const LIFE: Duration = Duration::from_secs(10);
const LIFE_PARK: Duration = Duration::from_secs(6);

/// Fetches the tab's parked stream every 200 ms for `d`, so it never sits idle at its cap.
fn fetch_for(cx: &mut TestAppContext, m: &Entity<TabModel>, d: Duration) {
    let until = Instant::now() + d;
    while Instant::now() < until {
        m.update(cx, |m, _| {
            if m.parked_at_cap().is_some() {
                m.fetch_next();
            }
        });
        idle_for(cx, Duration::from_millis(200));
    }
}

/// Keeps Fetching a parked `SELECT * FROM probe_t` until its lifetime closes it. `ddl` runs a
/// schema change under a one-second lock wait: it must wait while the stream is open, and
/// pass once the lifetime has closed it, with no next statement on the tab.
fn life_gate(
    cx: &mut TestAppContext,
    spec: RunnerSpec,
    label: &str,
    ddl: &mut dyn FnMut(&mut TestAppContext, &str) -> Result<(), String>,
) {
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: LIFE_PARK,
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec, tuning));
    m.update(cx, |m, _| {
        m.set_max_rows(Some(1_000));
        m.set_stream_lifetime(Some(LIFE));
    });
    m.update(cx, |m, cx| m.run("SELECT * FROM probe_t".into(), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    let at = Instant::now();
    fetch_for(cx, &m, Duration::from_secs(2));
    let blocked = ddl(cx, "ALTER TABLE probe_t ADD COLUMN l0 INT");
    assert!(
        blocked.is_err() && at.elapsed() < LIFE,
        "{label}: DDL waits while the stream is open: {blocked:?} at {:?}",
        at.elapsed()
    );
    let ended = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, _| {
            matches!(m.cap_view(0), Some(CapView::Ended { .. }))
        })
    };
    while !ended(cx) {
        assert!(
            at.elapsed() < LIFE + Duration::from_secs(15),
            "{label}: the lifetime closes the stream"
        );
        fetch_for(cx, &m, Duration::from_millis(100));
    }
    let closed = at.elapsed();
    assert_eq!(
        m.read_with(cx, |m, _| m.cap_view(0)),
        Some(CapView::Ended {
            expired: Some(Expiry::Lifetime(LIFE))
        }),
        "{label}"
    );
    assert!(
        closed + Duration::from_secs(1) >= LIFE,
        "{label}: not closed before its lifetime: {closed:?}"
    );
    let t = Instant::now();
    assert_eq!(
        ddl(cx, "ALTER TABLE probe_t ADD COLUMN l1 INT"),
        Ok(()),
        "{label}: nothing is held once the lifetime has closed the stream"
    );
    println!(
        "{label} lifetime closed at {closed:?}; DDL passed {:?} later",
        t.elapsed()
    );
}

#[gpui_kit::test]
fn a_postgres_stream_kept_fetching_lets_go_at_its_lifetime(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(PG_PROBE).await.unwrap() });
    life_gate(cx, spec, "pg", &mut |_, sql| rt.block_on(pg_try(&db, sql)));
}

fn my_life_gate(cx: &mut TestAppContext, rt: &tokio::runtime::Handle, db: MyDb, label: &str) {
    for sql in MY_PROBE {
        rt.block_on(db.scalar(sql));
    }
    let (_dir, spec) = support::my_spec(&db, "");
    let writer = spec.clone();
    life_gate(cx, spec, label, &mut |cx, sql| my_try(cx, &writer, sql));
}

#[gpui_kit::test]
fn a_mysql_stream_kept_fetching_lets_go_at_its_lifetime(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mysql_db());
    my_life_gate(cx, &rt, db, "mysql");
}

#[gpui_kit::test]
fn a_mariadb_stream_kept_fetching_lets_go_at_its_lifetime(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mariadb_db());
    my_life_gate(cx, &rt, db, "mariadb");
}
