//! A script tells whether its rows print under the settings their table was described under.
use crate::support::{Cell, PgFixture, my_fixtures, pg_fixture, run, sqlite_fixture};
use dbento_core::{ExecuteError, Limits, PrintSettings, Session, SessionOptions};
use std::time::Duration;

const SETUP: &str = "CREATE TABLE t(id int PRIMARY KEY); INSERT INTO t VALUES (1), (2);";

async fn described() -> (PgFixture, Session, PrintSettings) {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let s = fx.session(SessionOptions::default()).await;
    let like = fx.target("public", "t").await.print_settings();
    (fx, s, like)
}
/// Runs `sql` and returns whether it was known to print otherwise, and whether it printed alike.
async fn looked(s: &mut Session, like: &PrintSettings, sql: &str) -> (bool, bool) {
    let check = s.check_print(like.clone()).unwrap();
    run(s, sql, Limits::default()).await;
    let _ = s.settle().await;
    (check.differs(), check.alike().await)
}

async fn text(s: &mut Session, sql: &str) -> String {
    let ran = run(s, sql, Limits::default()).await;
    match &ran[0].as_ref().unwrap().rows[0][0] {
        Cell::Text(t) => t.clone(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn each_setting_that_shapes_a_key_is_looked_at_before_and_after() {
    let (_fx, mut s, like) = described().await;
    assert!(!like.is_empty());
    let table = "SELECT * FROM t";
    assert_eq!(looked(&mut s, &like, table).await, (false, true));
    for (name, value) in [
        ("DateStyle", "SQL, DMY"),
        ("IntervalStyle", "iso_8601"),
        ("TimeZone", "Asia/Kolkata"),
        ("extra_float_digits", "0"),
        ("lc_monetary", "POSIX"),
        ("bytea_output", "escape"),
    ] {
        let set = format!("SELECT set_config('{name}', '{value}', false) FROM t");
        let read = format!("SELECT current_setting('{name}')");
        let was = text(&mut s, &read).await;
        if was == value {
            continue;
        }
        // The statement that changes it starts alike and ends otherwise.
        assert_eq!(looked(&mut s, &like, &set).await, (false, false), "{name}");
        assert_eq!(looked(&mut s, &like, table).await, (true, false), "{name}");
        let back = format!("SELECT set_config('{name}', '{was}', false)");
        run(&mut s, &back, Limits::default()).await;
        assert_eq!(looked(&mut s, &like, table).await, (false, true), "{name}");
    }
}

/// A statement that sends no rows leaves nothing to tell, and a look adds no failure to a block.
#[tokio::test]
async fn a_statement_without_rows_is_not_otherwise() {
    let (_fx, mut s, like) = described().await;
    let fails = "SELECT 1 / (id - id) FROM t";
    assert_eq!(looked(&mut s, &like, fails).await, (false, true));
    run(&mut s, "BEGIN", Limits::default()).await;
    assert_eq!(looked(&mut s, &like, fails).await, (false, true));
    assert_eq!(s.transaction_state(), dbento_core::TxnState::Failed);
    run(&mut s, "ROLLBACK", Limits::default()).await;
    assert_eq!(
        looked(&mut s, &like, "SELECT * FROM t").await,
        (false, true)
    );
}

/// The looks go out right around the statement, and a cancel at any point near the first of them
/// stops the statement as it would without one.
#[tokio::test]
async fn a_cancel_around_the_first_look_still_stops_the_statement() {
    let (_fx, mut s, like) = described().await;
    let slow = "SELECT id, pg_sleep(20) FROM t";
    for micros in (0..4000).step_by(100) {
        let check = s.check_print(like.clone()).unwrap();
        let cancel = s.cancel_handle();
        let started = std::time::Instant::now();
        let mut script = s.script(slow);
        let pending = script.next().await.unwrap().unwrap();
        let (ran, ()) = tokio::join!(
            async {
                let mut stream = pending.execute(Limits::default()).await?;
                while stream.next_batch().await?.is_some() {}
                Ok::<_, ExecuteError>(())
            },
            async {
                tokio::time::sleep(Duration::from_micros(micros)).await;
                cancel.cancel();
            }
        );
        drop(script);
        assert!(
            matches!(ran, Err(ExecuteError::Cancelled)),
            "{micros}: {ran:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10), "{micros}");
        let _ = s.settle().await;
        drop(check);
    }
    assert_eq!(
        looked(&mut s, &like, "SELECT * FROM t").await,
        (false, true)
    );
}

/// A cancel that lands around the end of a read stops the read, comes too late, or meets the look
/// behind it; whichever it is, unchanged settings read as alike.
#[tokio::test]
async fn a_cancel_swept_over_the_end_of_a_read_leaves_its_rows_alike() {
    const STEPS: u32 = 400;
    let (fx, mut s, like) = described().await;
    let big = "CREATE TABLE big AS SELECT g AS id, repeat('x', 200) AS pad \
        FROM generate_series(1, 5000) g";
    fx.db.admin().await.batch_execute(big).await.unwrap();
    let mut took = Duration::ZERO;
    for _ in 0..5 {
        let started = std::time::Instant::now();
        run(&mut s, "SELECT * FROM big", Limits::default()).await;
        took = took.max(started.elapsed());
    }
    let mut otherwise = Vec::new();
    for step in 0..STEPS {
        let check = s.check_print(like.clone()).unwrap();
        let cancel = s.cancel_handle();
        tokio::join!(run(&mut s, "SELECT * FROM big", Limits::default()), async {
            tokio::time::sleep(took * step / STEPS).await;
            cancel.cancel();
        });
        let _ = s.settle().await;
        if !check.alike().await {
            otherwise.push(step);
        }
    }
    assert!(otherwise.is_empty(), "{otherwise:?}");
}

/// An operator class over a VOLATILE function, which is how extensions in C leave theirs, and
/// functions that a filter may name.
const LOOSE: &str = "CREATE FUNCTION loose(int, int) RETURNS int LANGUAGE internal VOLATILE \
        AS 'btint4cmp'; \
    CREATE OPERATOR CLASS loose_ops FOR TYPE int USING btree AS \
        OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, \
        FUNCTION 1 loose(int, int); \
    CREATE FUNCTION calm(int) RETURNS boolean STABLE LANGUAGE sql AS 'SELECT true'; \
    CREATE FUNCTION wild(int) RETURNS boolean VOLATILE LANGUAGE sql AS 'SELECT true';";

/// A cut read whose rest outlasts the drain loses its session to Dbento itself: then only what was
/// known to print alike from the start did.
#[tokio::test]
async fn a_session_closed_on_the_unread_rest_leaves_only_steady_rows_alike() {
    for extension in [false, true] {
        let fx = pg_fixture("").await;
        let setup = "CREATE TABLE t(id int PRIMARY KEY, pad text); \
            INSERT INTO t SELECT g, repeat('x', 400) FROM generate_series(1, 200000) g;";
        let admin = fx.db.admin().await;
        admin.batch_execute(setup).await.unwrap();
        admin.batch_execute(LOOSE).await.unwrap();
        if !extension {
            let drop = "DROP OPERATOR FAMILY loose_ops USING btree";
            admin.batch_execute(drop).await.unwrap();
        }
        let like = fx.target("public", "t").await.print_settings();
        for (sql, alike) in [
            ("SELECT * FROM t", true),
            ("SELECT * FROM t WHERE calm(id) AND lower(pad) <> ''", true),
            ("SELECT * FROM t WHERE wild(id)", false),
        ] {
            let mut options = SessionOptions::default();
            options.bounds.drain = Some(Duration::from_millis(1));
            let mut s = fx.session(options).await;
            let mut limits = Limits::default();
            limits.max_rows = Some(5);
            let check = s.check_print(like.clone()).unwrap();
            run(&mut s, sql, limits).await;
            let end = s.settle().await;
            assert!(end.is_err(), "{sql}: the session is closed");
            assert_eq!(check.alike().await, alike, "{sql}, extension: {extension}");
        }
    }
}

/// Only a statement that reaches nothing able to change a setting is vouched for before it runs. A
/// view or a row security policy hides what it calls, however that is marked.
#[tokio::test]
async fn only_a_statement_that_reaches_nothing_volatile_is_steady() {
    let (fx, mut s, like) = described().await;
    let admin = fx.db.admin().await;
    admin.batch_execute(LOOSE).await.unwrap();
    let setup = "CREATE VIEW v AS SELECT * FROM t WHERE calm(id); \
        CREATE TABLE p(id int PRIMARY KEY); INSERT INTO p VALUES (1); \
        ALTER TABLE p ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON p USING (calm(id));";
    admin.batch_execute(setup).await.unwrap();
    let plain = "SELECT * FROM t WHERE id > 0 ORDER BY id";
    for (sql, steady) in [
        (plain, true),
        ("SELECT * FROM t WHERE calm(id)", true),
        ("SELECT * FROM t WHERE wild(id)", false),
        ("SELECT * FROM v", false),
        ("SELECT * FROM t WHERE id IN (SELECT id FROM v)", false),
        ("SELECT * FROM p", false),
    ] {
        steadies(&mut s, &like, sql, steady).await;
    }
    // A cast in a language that can set a setting counts, and so does a CHECK that sets one.
    for (makes, drops) in [
        (
            "CREATE TYPE pair AS (a int); CREATE FUNCTION pairs(int) RETURNS pair VOLATILE \
                LANGUAGE sql AS 'SELECT ROW($1)::pair'; \
             CREATE CAST (int AS pair) WITH FUNCTION pairs(int) AS IMPLICIT",
            "DROP CAST (int AS pair)",
        ),
        (
            "CREATE DOMAIN sets AS text \
                CHECK (set_config('DateStyle', 'SQL, DMY', false) <> VALUE)",
            "DROP DOMAIN sets",
        ),
    ] {
        admin.batch_execute(makes).await.unwrap();
        steadies(&mut s, &like, plain, false).await;
        admin.batch_execute(drops).await.unwrap();
        steadies(&mut s, &like, plain, true).await;
    }
}
async fn steadies(s: &mut Session, like: &PrintSettings, sql: &str, steady: bool) {
    let check = s.check_print(like.clone()).unwrap();
    run(s, sql, Limits::default()).await;
    assert_eq!(check.steady(), steady, "{sql}");
    assert!(check.alike().await, "{sql}");
}

/// A script that asks for no look is not looked at, and neither is an engine without one.
#[tokio::test]
async fn only_postgres_looks_and_only_when_asked() {
    let (_fx, mut s, like) = described().await;
    let check = s.check_print(like.clone()).unwrap();
    run(&mut s, "SELECT * FROM t", Limits::default()).await;
    let set = "SELECT set_config('DateStyle', 'SQL, DMY', false)";
    run(&mut s, set, Limits::default()).await;
    assert!(!check.differs() && check.alike().await, "the first's own");

    let lite = sqlite_fixture("CREATE TABLE t(id INTEGER PRIMARY KEY);", "");
    assert!(lite.target("t").await.print_settings().is_empty());
    let mut s = lite.session(SessionOptions::default()).await;
    assert!(s.check_print(like).is_none());
    for (what, my) in my_fixtures("").await {
        my.exec("CREATE TABLE t(id int PRIMARY KEY)").await;
        let like = my.target("t").await.print_settings();
        assert!(like.is_empty(), "{what}");
    }
}
