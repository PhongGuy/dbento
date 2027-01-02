//! On MySQL and MariaDB a script tells whether its rows print under the settings their table was
//! described under, and asks the server only when those may have moved.
use crate::support::{MyFixture, my_fixtures, run};
use dbento_core::{
    Engine, ExecuteError, ExplainMode, Limits, PrintSettings, Session, SessionOptions,
    explain_request,
};
use std::time::{Duration, Instant};

const TABLE: &str = "SELECT * FROM t WHERE n > 0";
/// What a function may set so that it lasts, and the value it sets.
const SETS: [(&str, &str); 2] = [
    ("time_zone", "'+01:00'"),
    ("character_set_results", "'latin1'"),
];

/// A table, and per setting a function `sets_<setting>` and a view `v_<setting>` that calls it.
async fn set_up(fx: &MyFixture) {
    fx.exec("CREATE TABLE t(id int PRIMARY KEY, n int); INSERT INTO t VALUES (1, 1), (2, 2)")
        .await;
    for (name, value) in SETS {
        fx.exec(&format!(
            "CREATE FUNCTION sets_{name}(x int) RETURNS int DETERMINISTIC \
             BEGIN SET SESSION {name} = {value}; RETURN 1; END"
        ))
        .await;
        fx.exec(&format!(
            "CREATE VIEW v_{name} AS SELECT * FROM t WHERE sets_{name}(n) = 1"
        ))
        .await;
    }
}
async fn described(fx: &MyFixture, s: &mut Session) -> PrintSettings {
    let target = s.edit_target(&fx.rel("t")).await.unwrap();
    target.print_settings()
}
/// Runs `sql` and returns whether it was known to print otherwise, and whether it printed alike.
async fn looked(s: &mut Session, like: &PrintSettings, sql: &str) -> (bool, bool) {
    let check = s.check_print(like.clone()).unwrap();
    run(s, sql, Limits::default()).await;
    let _ = s.settle().await;
    let differs = check.differs();
    (differs, s.printed_alike(check).await)
}

#[tokio::test]
async fn a_setting_a_function_changes_is_found_before_and_during_the_read() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        for (name, _) in SETS {
            for changes in [
                format!("SELECT * FROM t WHERE sets_{name}(n) = 1"),
                format!("SELECT * FROM t WHERE n IN (SELECT n FROM v_{name})"),
            ] {
                let mut s = fx.session(SessionOptions::default()).await;
                let like = described(&fx, &mut s).await;
                assert!(!like.is_empty(), "{what}");
                assert_eq!(looked(&mut s, &like, TABLE).await, (false, true), "{what}");
                // The statement that changes it starts alike and ends otherwise.
                assert_eq!(
                    looked(&mut s, &like, &changes).await,
                    (false, false),
                    "{what}: {changes}"
                );
                assert_eq!(
                    looked(&mut s, &like, TABLE).await,
                    (true, false),
                    "{what}: {changes}"
                );
                let like = described(&fx, &mut s).await;
                assert_eq!(looked(&mut s, &like, TABLE).await, (false, true), "{what}");

                // Changed by a statement nobody asked about, which leaves nothing remembered.
                let mut s = fx.session(SessionOptions::default()).await;
                let like = described(&fx, &mut s).await;
                run(&mut s, &changes, Limits::default()).await;
                assert_eq!(
                    looked(&mut s, &like, TABLE).await,
                    (true, false),
                    "{what}: {changes}"
                );
            }
            // A view named directly is no table a save could reach, so its read is never asked about.
            let mut s = fx.session(SessionOptions::default()).await;
            let like = described(&fx, &mut s).await;
            let view = format!("SELECT * FROM v_{name}");
            run(&mut s, &view, Limits::default()).await;
            assert_eq!(
                looked(&mut s, &like, TABLE).await,
                (true, false),
                "{what}: {view}"
            );
        }
        // Set by hand, for the one setting that no function can leave behind.
        let mut s = fx.session(SessionOptions::default()).await;
        let like = described(&fx, &mut s).await;
        run(&mut s, "SET sql_mode = 'ANSI_QUOTES'", Limits::default()).await;
        assert_eq!(looked(&mut s, &like, TABLE).await, (true, false), "{what}");
    }
}

/// An EXPLAIN that runs its statement changes what that changes.
#[tokio::test(flavor = "multi_thread")]
async fn an_explain_leaves_nothing_remembered() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let like = described(&fx, &mut s).await;
        let sql = "SELECT * FROM t WHERE sets_time_zone(n) = 1";
        let request = explain_request(Engine::Mysql, sql, ExplainMode::Analyze).unwrap();
        s.explain(&request).await.unwrap();
        assert_eq!(looked(&mut s, &like, TABLE).await, (true, false), "{what}");
    }
}

/// How many statements the session has sent, this question included.
async fn sent(s: &mut Session) -> u64 {
    let sql = "SHOW SESSION STATUS LIKE 'Questions'";
    let ran = run(s, sql, Limits::default()).await;
    let crate::support::Cell::Text(n) = &ran[0].as_ref().unwrap().rows[0][1] else {
        panic!("no count");
    };
    n.parse().unwrap()
}

/// The server is asked only when something may have moved a setting.
#[tokio::test]
async fn a_steady_read_after_a_describe_asks_nothing() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let like = described(&fx, &mut s).await;
        for (sql, looks) in [
            (TABLE, [1, 0]),
            ("SELECT * FROM t WHERE abs(n) > 0", [2, 1]),
        ] {
            // The count itself is a statement of the user's, so the first read after it looks.
            let before = sent(&mut s).await;
            for _ in 0..3 {
                assert_eq!(looked(&mut s, &like, sql).await, (false, true), "{what}");
            }
            let more = sent(&mut s).await - before - 4;
            assert_eq!(more, looks[0] + 2 * looks[1], "{what}: {sql}");
        }
    }
}

/// Rows of an open block never take a save, and one that sends none leaves nothing to tell.
#[tokio::test]
async fn a_block_is_not_looked_at_and_a_failure_is_its_own() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let like = described(&fx, &mut s).await;
        run(&mut s, "START TRANSACTION", Limits::default()).await;
        let sets = "SELECT * FROM t WHERE sets_time_zone(n) = 1";
        assert_eq!(looked(&mut s, &like, sets).await, (false, true), "{what}");
        run(&mut s, "COMMIT", Limits::default()).await;
        // The change outlives the block, and the next read outside one meets it.
        assert_eq!(looked(&mut s, &like, TABLE).await, (true, false), "{what}");
        let like = described(&fx, &mut s).await;
        let check = s.check_print(like.clone()).unwrap();
        let ran = run(&mut s, "SELECT * FROM missing", Limits::default()).await;
        assert!(
            matches!(&ran[0], Err(ExecuteError::Database { code, .. }) if code == "1146"),
            "{what}"
        );
        assert!(s.printed_alike(check).await, "{what}");
    }
}

/// A cancel at any point near the first look stops the run as it would without one.
#[tokio::test]
async fn a_cancel_around_the_first_look_is_the_only_error() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let like = described(&fx, &mut s).await;
        for micros in (0..6000).step_by(150) {
            // Forgets the settings, so that the next statement looks first.
            run(&mut s, "DO 1", Limits::default()).await;
            let check = s.check_print(like.clone()).unwrap();
            let cancel = s.cancel_handle();
            let started = Instant::now();
            let mut script = s.script("SELECT id, SLEEP(20) FROM t");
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
                "{what}, {micros}: {ran:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(10), "{what}");
            s.settle().await.unwrap();
            assert!(s.printed_alike(check).await, "{what}, {micros}");
        }
        assert_eq!(looked(&mut s, &like, TABLE).await, (false, true), "{what}");
    }
}

/// A cancelled statement keeps what its function set, so the look behind it tells the truth.
#[tokio::test]
async fn a_change_survives_the_cancel_of_its_statement() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        fx.exec(
            "CREATE FUNCTION dawdles(x int) RETURNS int DETERMINISTIC BEGIN DECLARE s int; \
             IF x = 2 THEN SET SESSION time_zone = '+01:00'; SET s = SLEEP(20); END IF; \
             RETURN 1; END",
        )
        .await;
        for (sql, alike) in [
            ("SELECT * FROM t WHERE dawdles(n) = 1", false),
            ("SELECT * FROM t WHERE SLEEP(20) = 0", true),
        ] {
            let mut s = fx.session(SessionOptions::default()).await;
            let like = described(&fx, &mut s).await;
            let check = s.check_print(like).unwrap();
            let cancel = s.cancel_handle();
            tokio::join!(run(&mut s, sql, Limits::default()), async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                cancel.cancel();
            });
            let _ = s.settle().await;
            assert!(!check.differs(), "{what}: {sql}");
            assert_eq!(s.printed_alike(check).await, alike, "{what}: {sql}");
        }
    }
}

/// Rows wide enough for the server to send each before it makes the next, and a function that is
/// slow from the third on for `wait` seconds and may set the time zone before that.
const WIDE: &str = "CREATE TABLE w(id int PRIMARY KEY, n int, pad mediumtext); \
    INSERT INTO w SELECT 1, 1, REPEAT('x', 100000) UNION ALL \
        SELECT 2, 2, REPEAT('x', 100000) UNION ALL SELECT 3, 3, 'x'; \
    CREATE FUNCTION late(x int, wait int, sets int) RETURNS int DETERMINISTIC \
    BEGIN DECLARE s int; \
    IF x > 2 THEN SET s = SLEEP(wait); \
    ELSEIF sets THEN SET SESSION time_zone = '+01:00'; END IF; \
    RETURN 1; END; \
    CREATE VIEW big AS SELECT * FROM w WHERE late(n, 30, 0) = 1";

/// A cut read that drains is asked about behind its rest. One that outlasts the drain loses its
/// session, and only a steady text then still answers for its rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_read_is_judged_by_its_end_or_else_by_its_text() {
    for (what, fx) in my_fixtures("").await {
        set_up(&fx).await;
        fx.exec(WIDE).await;
        for (sql, drains, alike) in [
            ("SELECT * FROM w WHERE late(n, 0, 0) = 1", true, true),
            ("SELECT * FROM w WHERE late(n, 0, 1) = 1", true, false),
            ("SELECT * FROM w WHERE late(n, 30, 0) = 1", false, false),
            ("SELECT * FROM w WHERE late(n, 30, 1) = 1", false, false),
            // The view stands in for a table too big to drain, whose text is as steady.
            ("SELECT * FROM big", false, true),
        ] {
            let mut s = fx.session(SessionOptions::default()).await;
            let like = described(&fx, &mut s).await;
            let mut limits = Limits::default();
            limits.max_rows = Some(1);
            let check = s.check_print(like).unwrap();
            // The helper asks for a next statement, which is where the cut read settles.
            let ran = run(&mut s, sql, limits).await;
            let end = ran.last().and_then(|r| r.as_ref().err());
            let stopped = matches!(end, Some(ExecuteError::StoppedAtDrainCap));
            assert_eq!(
                (stopped, end.is_none()),
                (!drains, drains),
                "{what}, {sql}: {end:?}"
            );
            assert_eq!(s.printed_alike(check).await, alike, "{what}: {sql}");
        }
    }
}
