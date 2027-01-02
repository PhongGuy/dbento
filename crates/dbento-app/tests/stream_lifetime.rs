//! A paused stream closes once its lifetime has run out, however often it is pulled or fetched.
use crate::support::{MANY, fixture, here, next_event, spec, until_event};
use dbento_app::runner::{
    AppLimits, Command, DEFAULT_STREAM_LIFE, Event, ParkEnd, RunnerTuning, StatementEnd,
    spawn_tuned,
};
use std::time::{Duration, Instant};

const ENDLESS: &str =
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT x FROM r";

fn tuned(idle_ms: u64, park_ms: u64) -> RunnerTuning {
    RunnerTuning {
        first_rows: 200,
        idle_complete: Duration::from_millis(idle_ms),
        events_capacity: 64,
        park_at_cap: Duration::from_millis(park_ms),
        ..RunnerTuning::default()
    }
}
fn run_life(run_id: u64, sql: &str, max_rows: Option<u64>, life: Option<Duration>) -> Command {
    Command::Run {
        run_id,
        sql: sql.into(),
        limits: AppLimits {
            max_rows,
            stream_life: life,
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: false,
        printed_like: None,
    }
}
fn parked_at(e: &Event) -> bool {
    matches!(e, Event::ParkedAtCap { run_id: 1, .. })
}
fn expired_by(e: &Event) -> Option<ParkEnd> {
    if let Event::ParkExpired { run_id: 1, by } = e {
        Some(*by)
    } else {
        None
    }
}
fn run_done(e: &Event) -> bool {
    matches!(e, Event::RunDone { run_id: 1 })
}

#[test]
fn the_default_lifetime_is_two_minutes() {
    assert_eq!(DEFAULT_STREAM_LIFE, Duration::from_secs(120));
    assert_eq!(AppLimits::default().stream_life, Some(DEFAULT_STREAM_LIFE));
}

#[tokio::test(flavor = "multi_thread")]
async fn fetching_again_and_again_still_closes_at_the_lifetime() {
    let fx = fixture("", "");
    let life = Duration::from_millis(600);
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuned(5_000, 5_000));
    let ev = r.events();
    r.send(run_life(1, ENDLESS, Some(1000), Some(life)));
    let (mut parks, mut first) = (0, None);
    // Bounded, so a stream the Fetches keep open fails the test instead of hanging it.
    let closed = async {
        loop {
            let e = next_event(&ev).await;
            if parked_at(&e) {
                parks += 1;
                first.get_or_insert_with(Instant::now);
                tokio::time::sleep(Duration::from_millis(100)).await;
                r.send(Command::Fetch {
                    run_id: 1,
                    more: Some(1000),
                });
            } else if let Some(by) = expired_by(&e) {
                break (by, Instant::now());
            }
        }
    };
    let (by, at) = tokio::time::timeout(Duration::from_secs(10), closed)
        .await
        .expect("the lifetime closes the stream within 10 s");
    assert_eq!(by, ParkEnd::Lifetime(life));
    assert!(parks >= 3, "the Fetches kept it open first: {parks} parks");
    let open = at - first.unwrap();
    assert!(
        open + Duration::from_millis(50) >= life && open < Duration::from_secs(3),
        "closed by the lifetime, well before the 5 s park: {open:?}"
    );
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::StatementDone { run_id: 1, end: StatementEnd::Truncated(o), .. } if o.truncated)),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lifetime_that_ends_at_a_pause_reads_on_to_the_cap_and_closes_there() {
    let fx = fixture("", "");
    let life = Duration::from_millis(300);
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuned(60_000, 60_000));
    let ev = r.events();
    r.send(run_life(1, MANY, Some(3000), Some(life)));
    let (_, rows) = until_event(&ev, |e| matches!(e, Event::Paused { run_id: 1, stmt: 0 })).await;
    assert_eq!(rows, 2048);
    let wait = until_event(&ev, run_done);
    let (seen, rows) = tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("the lifetime ends the pause long before the 60 s idle wait");
    assert_eq!(rows, 952, "read on to the 3,000-row cap");
    let capped = seen.iter().position(parked_at);
    let expired = seen
        .iter()
        .position(|e| expired_by(e) == Some(ParkEnd::Lifetime(life)));
    let ended = seen.iter().position(|e| {
        matches!(e, Event::StatementDone { end: StatementEnd::Truncated(o), .. } if o.rows == 3000)
    });
    assert!(
        matches!((capped, expired, ended), (Some(a), Some(b), Some(c)) if b == a + 1 && c > b),
        "the cap park expires at once: {seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_all_runs_to_the_end_past_the_lifetime() {
    let fx = fixture("", "");
    let life = Duration::from_millis(200);
    // A one-slot event channel: while the test reads nothing, the runner blocks mid-read, so
    // the deadline passes during the Fetch all however fast the machine is.
    let tuning = RunnerTuning {
        events_capacity: 1,
        ..tuned(60_000, 60_000)
    };
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning);
    let ev = r.events();
    r.send(run_life(1, MANY, Some(1000), Some(life)));
    until_event(&ev, parked_at).await;
    r.send(Command::Fetch {
        run_id: 1,
        more: None,
    });
    tokio::time::sleep(life * 3).await;
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(rows, 4000);
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::ParkExpired { .. } | Event::ParkedAtCap { .. })),
        "Fetch all never parks again"
    );
    assert!(
        seen.iter().any(|e| matches!(e, Event::StatementDone { end: StatementEnd::Complete(o), .. } if o.rows == 5000)),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_lifetime_never_closes_a_fetched_stream() {
    let fx = fixture("", "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuned(400, 400));
    let ev = r.events();
    r.send(run_life(1, ENDLESS, Some(1000), None));
    until_event(&ev, parked_at).await;
    let until = Instant::now() + Duration::from_millis(1_200);
    let mut parks = 1;
    while Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
        r.send(Command::Fetch {
            run_id: 1,
            more: Some(1000),
        });
        let (seen, _) = until_event(&ev, |e| {
            parked_at(e) || matches!(e, Event::ParkExpired { .. })
        })
        .await;
        assert!(parked_at(seen.last().unwrap()), "{seen:?}");
        parks += 1;
    }
    assert!(parks >= 5, "{parks}");
    r.send(Command::Stop { run_id: 1 });
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(
        !seen.iter().any(|e| matches!(e, Event::ParkExpired { .. })),
        "{seen:?}"
    );
}
