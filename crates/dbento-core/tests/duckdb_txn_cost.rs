#![cfg(all(feature = "duckdb", target_os = "linux"))]
//! Probe 3 and probe 5 for DuckDB's transaction probe, run by hand with `--ignored`: the
//! median wall time the probe pair adds per statement through `Session`, and whether it
//! overwrites `profiling_output`.
// Test helpers may panic on a broken fixture too; clippy's in-tests exemption covers only
// #[test] functions, not the helpers they call.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![warn(clippy::wildcard_enum_match_arm)]
mod support;

use std::time::{Duration, Instant};

use dbento_core::{Limits, Session, SessionOptions};
use support::{DuckFixture, duckdb_fixture, run};

const N: usize = 1_000;
const WARM: usize = 100;
/// The spec's go threshold for the added median per statement.
const GO: Duration = Duration::from_millis(1);

/// A statement text for run `i`.
type Sql = fn(usize) -> String;

fn insert(i: usize) -> String {
    format!("INSERT INTO t VALUES ({i})")
}

fn select(_: usize) -> String {
    "SELECT 1".to_owned()
}

/// The median and p99 of `N` timed runs of `sql(i)`, after `WARM` untimed ones.
async fn timed(s: &mut Session, sql: Sql) -> (Duration, Duration) {
    let mut times = Vec::with_capacity(N);
    for i in 0..WARM + N {
        let text = sql(i);
        let started = Instant::now();
        for r in run(s, &text, Limits::default()).await {
            r.unwrap();
        }
        if i >= WARM {
            times.push(started.elapsed());
        }
    }
    times.sort();
    (times[N / 2], times[N * 99 / 100])
}

async fn session(probing: bool) -> (DuckFixture, Session) {
    let fx = duckdb_fixture("CREATE TABLE t(id INTEGER)", "");
    let mut opts = SessionOptions::default();
    opts.bounds.no_txn_probe = !probing;
    let s = fx.session(opts).await;
    (fx, s)
}

fn peak_rss_mb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        / 1024
}

#[tokio::test]
#[ignore = "probe 3, a timing gate run by hand"]
async fn probe_3_the_probe_pair_adds_under_a_millisecond_per_statement() {
    let cases: [(&str, Sql); 2] = [("insert", insert), ("select", select)];
    let mut added = Vec::new();
    for (name, sql) in cases {
        let (_off_fx, mut off) = session(false).await;
        let (_on_fx, mut on) = session(true).await;
        let (base, base_p99) = timed(&mut off, sql).await;
        let (probed, probed_p99) = timed(&mut on, sql).await;
        let more = probed.saturating_sub(base);
        let more_p99 = probed_p99.saturating_sub(base_p99);
        println!(
            "probe 3 {name}: median off {base:?}, on {probed:?}, added {more:?}; \
             p99 off {base_p99:?}, on {probed_p99:?}, added {more_p99:?} per statement"
        );
        added.push((name, more));
        off.close().await.unwrap();
        on.close().await.unwrap();
    }
    let peak = peak_rss_mb();
    println!("probe 3 peak RSS {peak} MB");
    assert!(peak < 1024, "peak RSS {peak} MB");
    for (name, more) in added {
        assert!(more < GO, "{name}: the probe pair adds {more:?}");
    }
}

#[tokio::test]
#[ignore = "probe 5, informational, run by hand"]
async fn probe_5_whether_the_probe_overwrites_profiling_output() {
    let fx = duckdb_fixture("CREATE TABLE t(id INTEGER)", "");
    let out = fx.dir.path().join("profile.json");
    let mut s = fx.session(SessionOptions::default()).await;
    let setup = format!(
        "PRAGMA enable_profiling = 'json'; PRAGMA profiling_output = '{}'",
        out.display()
    );
    for r in run(&mut s, &setup, Limits::default()).await {
        r.unwrap();
    }
    let user = "SELECT count(*) AS probe_five_marker FROM t";
    for r in run(&mut s, user, Limits::default()).await {
        r.unwrap();
    }
    s.close().await.unwrap();
    let text = std::fs::read_to_string(&out).unwrap_or_default();
    println!(
        "probe 5: names the user's statement {}, names the probe {}",
        text.contains("probe_five_marker"),
        text.contains("current_transaction_id")
    );
}
