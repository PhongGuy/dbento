//! A run that is told how its rows must print looks at the session's settings on its way, and says
//! before it ends when they are others.
use crate::support::{Relay, here, pg_spec, slow_my_spec, slow_pg_spec, until_event};
use dbento_app::runner::{AppLimits, Command, Event, Runner, RunnerTuning, StatementEnd, spawn_on};
use dbento_core::{PrintSettings, RelationRef};
use std::time::{Duration, Instant};

const SETUP: &str = "CREATE TABLE t(id int PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3); \
    CREATE TABLE big AS SELECT g AS id, repeat('x', 200) AS pad FROM generate_series(1, 20000) g;";
const TABLE: &str = "SELECT * FROM t";

fn told(run_id: u64, sql: &str, max_rows: u64, printed_like: Option<PrintSettings>) -> Command {
    Command::Run {
        run_id,
        sql: sql.into(),
        limits: AppLimits {
            max_rows: Some(max_rows),
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: false,
        printed_like,
    }
}
fn done(e: &Event) -> bool {
    matches!(e, Event::RunDone { .. })
}
fn otherwise(e: &Event) -> bool {
    matches!(e, Event::PrintedOtherwise { .. })
}
/// The settings `t` is described under now.
async fn described(r: &Runner) -> PrintSettings {
    described_as(r, RelationRef::new("public", "t")).await
}
async fn described_as(r: &Runner, rel: RelationRef) -> PrintSettings {
    r.send(Command::Target { rel });
    let (seen, _) = until_event(&r.events(), |e| matches!(e, Event::Target { .. })).await;
    match seen.into_iter().last() {
        Some(Event::Target { result, .. }) => result.unwrap().print_settings(),
        other => panic!("{other:?}"),
    }
}
/// Where `is` first holds among `seen`, and how often it does.
fn place(seen: &[Event], is: impl Fn(&Event) -> bool) -> (Option<usize>, usize) {
    let at = seen.iter().position(&is);
    (at, seen.iter().filter(|e| is(e)).count())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_under_other_settings_says_so_once_before_its_end() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin().await.batch_execute(SETUP).await.unwrap();
    let r = spawn_on(&here(), spec);
    let like = described(&r).await;
    assert!(!like.is_empty());

    r.send(told(1, TABLE, 10, Some(like.clone())));
    let (seen, rows) = until_event(&r.events(), done).await;
    assert_eq!((place(&seen, otherwise).1, rows), (0, 3), "{seen:?}");

    // Changed before the run: told ahead of its rows.
    let set = "SELECT set_config('DateStyle', 'SQL, DMY', false)";
    r.send(told(2, set, 10, None));
    until_event(&r.events(), done).await;
    r.send(told(3, TABLE, 10, Some(like.clone())));
    let (seen, rows) = until_event(&r.events(), done).await;
    assert_eq!((place(&seen, otherwise).1, rows), (1, 3), "{seen:?}");
    let starts = place(&seen, |e| matches!(e, Event::StatementStarted { .. })).0;
    assert!(place(&seen, otherwise).0 < starts, "{seen:?}");

    // Nobody asked: nothing is told.
    r.send(told(4, TABLE, 10, None));
    let (seen, _) = until_event(&r.events(), done).await;
    assert_eq!(place(&seen, otherwise).1, 0, "{seen:?}");

    // Changed by the statement itself: told after its rows and before the run's end.
    let like = described(&r).await;
    let sets = "SELECT id, set_config('DateStyle', 'ISO, YMD', false) FROM t";
    r.send(told(5, sets, 10, Some(like)));
    let (seen, _) = until_event(&r.events(), done).await;
    assert_eq!(place(&seen, otherwise).1, 1, "{seen:?}");
    let ends = place(&seen, |e| matches!(e, Event::StatementDone { .. })).0;
    assert!(place(&seen, otherwise).0 > ends, "{seen:?}");
}

/// Rows of an open block never take a save, so nothing is looked at there: not behind the BEGIN
/// that Manual mode sends, nor behind the user's. The block stays as the run left it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_in_an_open_block_is_not_looked_at() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin().await.batch_execute(SETUP).await.unwrap();
    let r = spawn_on(&here(), spec);
    let like = described(&r).await;
    let manual = |run_id, sql| {
        let mut command = told(run_id, sql, 10, Some(like.clone()));
        if let Command::Run { manual, .. } = &mut command {
            *manual = true;
        }
        command
    };
    let sets = "SELECT id, set_config('DateStyle', 'SQL, DMY', false) FROM t";
    for (run_id, sql) in [(1, TABLE), (2, sets), (3, TABLE)] {
        r.send(manual(run_id, sql));
        let (seen, rows) = until_event(&r.events(), done).await;
        assert_eq!((place(&seen, otherwise).1, rows), (0, 3), "{sql}: {seen:?}");
        let steady = place(&seen, |e| matches!(e, Event::PrintsSteadily { .. })).1;
        assert_eq!(steady, 0, "{sql}: {seen:?}");
    }
    r.send(Command::Commit);
    until_event(&r.events(), |e| matches!(e, Event::Transaction { .. })).await;
    // The COMMIT kept the change, which the next run outside a block meets.
    r.send(told(4, TABLE, 10, Some(like.clone())));
    let (seen, _) = until_event(&r.events(), done).await;
    assert_eq!(place(&seen, otherwise).1, 1, "{seen:?}");
}

/// What cannot be read adds no event, and no error beside the statement's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_look_that_fails_adds_no_error() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin().await.batch_execute(SETUP).await.unwrap();
    let r = spawn_on(&here(), spec);
    let like = described(&r).await;
    for (run_id, sql) in [(1, "BEGIN"), (2, "SELECT 1 / (id - 1) FROM t")] {
        r.send(told(run_id, sql, 10, (run_id == 2).then(|| like.clone())));
        let (seen, _) = until_event(&r.events(), done).await;
        let errors: Vec<_> = seen
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Event::SettleFailed { .. }
                        | Event::TransactionFailed { .. }
                        | Event::StatementDone {
                            end: StatementEnd::Failed(_),
                            ..
                        }
                )
            })
            .collect();
        assert_eq!(errors.len(), usize::from(run_id == 2), "{errors:?}");
        assert_eq!(place(&seen, otherwise).1, 0, "no rows, so nothing to say");
    }
    // The block is the user's still, failed by the statement and by nothing else.
    r.send(told(3, "ROLLBACK", 10, None));
    let (seen, _) = until_event(&r.events(), done).await;
    let failed = |e: &Event| {
        matches!(
            e,
            Event::StatementDone {
                end: StatementEnd::Failed(_),
                ..
            }
        )
    };
    assert_eq!(place(&seen, failed).1, 0, "{seen:?}");
}

/// Times to the first rows and to the end of a run of `sql`, whose park a Stop ends. As a tab does,
/// it pulls again after each batch once the run has paused, since the pause is told only once.
async fn timed(
    r: &Runner,
    run_id: u64,
    sql: &str,
    like: Option<PrintSettings>,
) -> (Duration, Duration) {
    let (start, mut first, mut paused) = (Instant::now(), None, false);
    r.send(told(run_id, sql, 500, like));
    loop {
        let e = crate::support::next_event(&r.events()).await;
        assert!(!otherwise(&e), "the settings are unchanged");
        if matches!(e, Event::Batch { .. }) {
            first.get_or_insert_with(|| start.elapsed());
            if paused {
                r.send(Command::Pull { run_id });
            }
        } else if let Event::Paused { run_id, .. } = e {
            paused = true;
            r.send(Command::Pull { run_id });
        } else if let Event::ParkedAtCap { run_id, .. } = e {
            r.send(Command::Stop { run_id });
        } else if done(&e) {
            return (first.expect("rows"), start.elapsed());
        }
    }
}

/// Rows that come in small pieces fill several batches past the pause, and each takes a pull of its
/// own: `timed` must not sit out the wait after which a run reads on by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_timed_run_pulls_every_batch_up_to_its_cap() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin().await.batch_execute(SETUP).await.unwrap();
    let r = spawn_on(&here(), spec);
    // The server sends about 35 rows at once, and sleeps before the next ones.
    let pieces = "SELECT * FROM big WHERE id % 35 > 0 OR pg_sleep(0.01) IS NOT NULL";
    let (_, end) = timed(&r, 1, pieces, None).await;
    assert!(end < RunnerTuning::default().idle_complete, "{end:?}");
}

/// The look travels with what a run sends anyway, so on a slow link it costs no wait of its own.
#[tokio::test(flavor = "multi_thread")]
async fn the_look_costs_no_round_trip() {
    const TRIP: Duration = Duration::from_millis(50);
    let (db, _dir, spec, _relay): (_, _, _, Relay) = slow_pg_spec(TRIP / 2).await;
    db.admin().await.batch_execute(SETUP).await.unwrap();
    let r = spawn_on(&here(), spec);
    let like = described(&r).await;
    let mut run_id = 0;
    for sql in [TABLE, "SELECT * FROM big"] {
        // The best of a few, in turns, so that a busy machine slows both alike.
        let mut best = [(Duration::MAX, Duration::MAX); 2];
        for _ in 0..4 {
            for (looks, best) in best.iter_mut().enumerate() {
                run_id += 1;
                let took = timed(&r, run_id, sql, (looks == 1).then(|| like.clone())).await;
                *best = (best.0.min(took.0), best.1.min(took.1));
            }
        }
        let [without, with] = best;
        println!("{sql}: first row and end, without {without:?}, with {with:?}");
        assert!(with.0 < without.0 + TRIP / 2, "{sql}: the first row waits");
        assert!(with.1 < without.1 + TRIP / 2, "{sql}: the end waits");
    }
}

/// On MySQL a look is a request of its own, so a table that cannot change a setting is not looked
/// at once it was described: not as it opens, nor on a refresh, nor for its next page.
#[tokio::test(flavor = "multi_thread")]
async fn a_steady_mysql_table_costs_no_round_trip() {
    const TRIP: Duration = Duration::from_millis(50);
    let big = "CREATE TABLE t(id int PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3); \
        CREATE TABLE big(id int PRIMARY KEY, pad varchar(200)); \
        INSERT INTO big WITH RECURSIVE g(n) AS \
            (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 1000) \
        SELECT a.n * 1000 + b.n, repeat('x', 200) FROM g a JOIN g b ON b.n <= 20;";
    for db in [
        dbento_testkit::mysql_db().await,
        dbento_testkit::mariadb_db().await,
    ] {
        db.scalar(big).await;
        let (_dir, spec, _relay) = slow_my_spec(&db, TRIP / 2).await;
        let r = spawn_on(&here(), spec);
        let rel = RelationRef::new(db.database(), "t");
        let mut run_id = 0;
        for sql in [
            TABLE,
            "SELECT * FROM big ORDER BY id",
            "SELECT * FROM big WHERE (id) > ('1500') ORDER BY id",
        ] {
            let mut best = [(Duration::MAX, Duration::MAX); 2];
            for (looks, best) in best.iter_mut().enumerate() {
                let like = described_as(&r, rel.clone()).await;
                for _ in 0..4 {
                    run_id += 1;
                    let like = (looks == 1).then(|| like.clone());
                    let took = timed(&r, run_id, sql, like).await;
                    *best = (best.0.min(took.0), best.1.min(took.1));
                }
            }
            let [without, with] = best;
            let what = format!("{:?}, {sql}", db.flavor());
            println!("{what}: first row and end, without {without:?}, with {with:?}");
            assert!(with.0 < without.0 + TRIP / 2, "{what}: the first row waits");
            assert!(with.1 < without.1 + TRIP / 2, "{what}: the end waits");
        }
    }
}
