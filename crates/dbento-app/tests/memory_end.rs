//! While the ledger is full, a result that would read on by itself ends there for memory.
use crate::support::{
    MANY, fixture, here, manual_cmd, next_event, pg_spec, quiet, run_cmd, spec, until_event,
};
use dbento_app::results::{OwnLimit, ResultLedger};
use dbento_app::runner::{
    AppLimits, Command, DEFAULT_MAX_RESULT_BYTES, Event, ParkEnd, Runner, RunnerSpec, RunnerTuning,
    StatementEnd, spawn_gated, spawn_on,
};
use dbento_app::tab_model::AUTO_LOAD_ROWS;
use dbento_core::{TruncatedBy, TxnState};
use std::time::Duration;

fn tuned(idle_ms: u64, events_capacity: usize) -> RunnerTuning {
    RunnerTuning {
        first_rows: 200,
        idle_complete: Duration::from_millis(idle_ms),
        events_capacity,
        park_at_cap: Duration::from_secs(30),
        ..RunnerTuning::default()
    }
}
/// A ledger that counts as full though it holds nothing.
fn full() -> ResultLedger {
    let ledger = ResultLedger::new();
    ledger.set_cap(Some(0));
    ledger
}
fn run_life(sql: &str, max_rows: Option<u64>, life: Duration) -> Command {
    Command::Run {
        run_id: 1,
        sql: sql.into(),
        limits: AppLimits {
            max_rows,
            stream_life: Some(life),
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: false,
        printed_like: None,
    }
}
fn paused(e: &Event) -> bool {
    matches!(e, Event::Paused { run_id: 1, .. })
}
fn capped(e: &Event) -> bool {
    matches!(e, Event::ParkedAtCap { run_id: 1, .. })
}
fn run_done(e: &Event) -> bool {
    matches!(e, Event::RunDone { run_id: 1 })
}

fn completed(seen: &[Event], rows: u64) -> bool {
    seen.iter().any(|e| {
        matches!(e, Event::StatementDone { end: StatementEnd::Complete(o), .. } if o.rows == rows)
    })
}
/// Asserts `seen` holds one held end at `rows` for `by`, its three events in order, and that no
/// statement is reported after it.
#[track_caller]
fn ended_held(seen: &[Event], rows: u64, by: ParkEnd, truncated_by: TruncatedBy) {
    let at = (seen.iter().position(capped)).unwrap_or_else(|| panic!("no memory end: {seen:?}"));
    assert!(
        matches!(&seen[at], Event::ParkedAtCap { outcome: o, .. }
            if o.rows == rows && o.truncated && o.truncated_by == Some(truncated_by)),
        "{seen:?}"
    );
    assert!(
        matches!(
            seen[at + 1],
            Event::ParkExpired { run_id: 1, by: b } if b == by
        ),
        "{seen:?}"
    );
    assert!(
        matches!(&seen[at + 2], Event::StatementDone { stmt: 0, end: StatementEnd::Truncated(o), .. }
            if o.rows == rows && o.truncated_by == Some(truncated_by)),
        "{seen:?}"
    );
    assert!(
        !seen[at + 3..].iter().any(|e| matches!(
            e,
            Event::Batch { .. } | Event::Executing { .. } | Event::StatementDone { .. }
        )),
        "the run ended with it: {seen:?}"
    );
}

#[track_caller]
fn ended_for_memory(seen: &[Event], rows: u64) {
    ended_held(seen, rows, ParkEnd::Memory, TruncatedBy::Bytes);
}
fn own(max_rows: Option<u64>, auto_load_rows: u64, max_result_bytes: u64) -> AppLimits {
    AppLimits {
        max_rows,
        auto_load_rows,
        max_result_bytes,
        ..AppLimits::default()
    }
}
fn run_with(sql: &str, limits: AppLimits, manual: bool) -> Command {
    Command::Run {
        run_id: 1,
        sql: sql.into(),
        limits,
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual,
        printed_like: None,
    }
}
/// Rows and heap of all batches in `seen`, then of the last one.
fn sent(seen: &[Event]) -> (u64, u64, u64, u64) {
    let mut out = (0, 0, 0, 0);
    for e in seen {
        if let Event::Batch { batch, .. } = e {
            let (r, h) = (batch.len() as u64, batch.heap_bytes() as u64);
            out = (out.0 + r, out.1 + h, r, h);
        }
    }
    out
}
/// The `lite` fixture with an empty table `t`; keep the `Fx` alive for the test.
fn lite_t() -> (crate::support::Fx, RunnerSpec) {
    let fx = fixture("CREATE TABLE t(x);", "");
    let spec = spec(&fx, "lite");
    (fx, spec)
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_at_a_full_ledger_ends_the_result_with_no_batch_sent() {
    let fx = fixture("", "");
    for limit in [Some(10_000), None] {
        let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(200, 64), full());
        let ev = r.events();
        r.send(run_cmd(1, MANY, limit));
        let (_, rows) = until_event(&ev, paused).await;
        assert_eq!(rows, 2048, "the first rows are sent whatever is held");
        let (seen, rows) = until_event(&ev, run_done).await;
        assert_eq!(rows, 0, "limit {limit:?}: the batch read ahead is dropped");
        ended_for_memory(&seen, 2048);
        // A writable session drains what is unread and takes the next run.
        r.send(run_cmd(2, "SELECT 1", limit));
        let (seen, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
        assert_eq!(rows, 1);
        assert!(completed(&seen, 1), "{seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spent_lifetime_at_a_full_ledger_reports_memory() {
    let fx = fixture("", "");
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(60_000, 64), full());
    let ev = r.events();
    r.send(run_life(MANY, Some(10_000), Duration::from_millis(200)));
    until_event(&ev, paused).await;
    let (seen, _) = until_event(&ev, run_done).await;
    ended_for_memory(&seen, 2048);
}

const ENDLESS: &str =
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT x FROM r";

fn expired(seen: &[Event]) -> Option<ParkEnd> {
    seen.iter().find_map(|e| {
        if let Event::ParkExpired { run_id: 1, by } = e {
            Some(*by)
        } else {
            None
        }
    })
}

/// Waits until the runner is blocked sending, with the one-slot event channel full.
async fn blocked(ev: &async_channel::Receiver<Event>) {
    while !ev.is_full() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cap_reached_during_a_completion_ends_it() {
    let fx = fixture("", "");
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(50, 1), ledger.clone());
    let ev = r.events();
    r.send(run_cmd(1, ENDLESS, None));
    until_event(&ev, paused).await;
    blocked(&ev).await;
    ledger.set_cap(Some(0));
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(
        rows, 2048,
        "the batch in the channel and the one being sent"
    );
    ended_for_memory(&seen, 4096);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_already_at_its_end_completes_at_a_full_ledger() {
    let fx = fixture("", "");
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(50, 1), ledger.clone());
    let ev = r.events();
    // 4,000 rows: the completion sends the third and the fourth batch, and the fourth is last.
    let sql = MANY.replace("5000", "4000");
    r.send(run_cmd(1, &sql, Some(10_000)));
    until_event(&ev, paused).await;
    blocked(&ev).await;
    ledger.set_cap(Some(0));
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(completed(&seen, 4000), "{seen:?}");
    assert_eq!(expired(&seen), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn room_freed_before_the_idle_wait_ends_completes() {
    let fx = fixture("", "");
    let ledger = full();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(1_000, 64), ledger.clone());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(10_000)));
    until_event(&ev, paused).await;
    ledger.set_cap(None);
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(completed(&seen, 5000), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_all_after_an_idle_completion_runs_on_at_a_full_ledger() {
    let fx = fixture("", "");
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(50, 64), ledger.clone());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(3_000)));
    let (_, rows) = until_event(&ev, capped).await;
    assert_eq!(rows, 3000, "idle completion filled it to its row cap");
    ledger.set_cap(Some(0));
    r.send(Command::Fetch {
        run_id: 1,
        more: None,
    });
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(completed(&seen, 5000), "{seen:?}");
    assert_eq!(expired(&seen), None);
}

const INSERT: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
     WHERE x < 5000) INSERT INTO t SELECT x FROM r RETURNING x";

#[tokio::test(flavor = "multi_thread")]
async fn a_write_and_a_read_in_an_open_transaction_complete_at_a_full_ledger() {
    let typed = format!("BEGIN; {MANY}");
    for sql in [INSERT, typed.as_str()] {
        completes_at_a_full_ledger(sql, false).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_in_manual_mode_completes_at_a_full_ledger() {
    completes_at_a_full_ledger(MANY, true).await;
}

/// Runs `sql` on a fresh `lite` at a full ledger and asserts it pauses, then completes.
async fn completes_at_a_full_ledger(sql: &str, manual: bool) {
    let fx = fixture("CREATE TABLE t(x);", "");
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(100, 64), full());
    let ev = r.events();
    r.send(run_with(
        sql,
        AppLimits {
            max_rows: Some(10_000),
            ..AppLimits::default()
        },
        manual,
    ));
    let (seen, rows) = until_event(&ev, run_done).await;
    assert!(seen.iter().any(paused), "{sql} paused first: {seen:?}");
    assert_eq!(rows, 5000, "{sql}");
    assert!(completed(&seen, 5000), "{sql}: {seen:?}");
    assert_eq!(expired(&seen), None, "{sql}");
}

// A store that tracks no transaction state reads as outside one, so its read stays gated.
#[cfg(feature = "mongodb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_read_with_no_tracked_transaction_ends_for_memory() {
    use dbento_testkit::{MG_SECRET_VAR, MgUser, mongo_db};
    use std::sync::Arc;
    let db = mongo_db().await;
    let dir = tempfile::tempdir().unwrap();
    let toml = db.connection_toml("mg", MgUser::Writer, "");
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    let password = db.password(MgUser::Writer).unwrap().to_owned();
    let spec = RunnerSpec {
        workspace: Arc::new(dbento_core::Workspace::open(dir.path()).unwrap()),
        connection: "mg".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == MG_SECRET_VAR).then(|| password.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    let r = spawn_gated(&here(), spec, tuned(200, 64), full());
    let ev = r.events();
    r.send(run_cmd(1, "db.many.find()", Some(20_000)));
    let (_, first) = until_event(&ev, paused).await;
    let (seen, rest) = until_event(&ev, run_done).await;
    assert!(!completed(&seen, 10_000), "{seen:?}");
    ended_for_memory(&seen, (first + rest) as u64);
}

/// Reads one batch of 1,024 rows.
async fn batch(ev: &async_channel::Receiver<Event>) {
    let e = next_event(ev).await;
    assert!(
        matches!(&e, Event::Batch { run_id: 1, batch, .. } if batch.len() == 1024),
        "{e:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_during_a_completion_at_a_full_ledger_fills_batch_by_batch() {
    let fx = fixture("", "");
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(1_000, 1), ledger.clone());
    let ev = r.events();
    r.send(run_cmd(1, ENDLESS, None));
    until_event(&ev, paused).await;
    blocked(&ev).await;
    ledger.set_cap(Some(0));
    r.send(Command::Pull { run_id: 1 });
    batch(&ev).await; // in the channel
    batch(&ev).await; // being sent
    batch(&ev).await; // the Pull's
    assert!(crate::support::quiet(&ev).await, "parked again, not ended");
    r.send(Command::Pull { run_id: 1 });
    batch(&ev).await;
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(rows, 0, "left alone, it ends after its idle wait");
    ended_for_memory(&seen, 6 * 1024);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_past_the_lifetime_does_not_park_a_full_result_again() {
    let fx = fixture("", "");
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(60_000, 1), ledger.clone());
    let ev = r.events();
    r.send(run_life(ENDLESS, None, Duration::from_millis(50)));
    until_event(&ev, paused).await;
    blocked(&ev).await;
    ledger.set_cap(Some(0));
    r.send(Command::Pull { run_id: 1 });
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(rows, 2048);
    ended_for_memory(&seen, 4096);
}

/// A second session on `fx`'s file that writes a row and asks to commit it, which asks every
/// parked read of that file to let go.
async fn committing(fx: &crate::support::Fx) -> Runner {
    let w = spawn_on(&here(), spec(fx, "lite"));
    let ev = w.events();
    w.send(manual_cmd(9, "INSERT INTO t VALUES (1)", false));
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 9 })).await;
    w.send(Command::Commit);
    w
}

/// Asserts the commit `committing` asked for went through.
async fn committed(w: &Runner) {
    let (seen, _) = until_event(&w.events(), |e| {
        matches!(
            e,
            Event::Transaction {
                state: TxnState::Idle,
                ..
            } | Event::TransactionFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(seen.last(), Some(Event::Transaction { .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_early_release_still_delivers_the_first_rows() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(60_000, 1), full());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(10_000)));
    until_event(&ev, |e| matches!(e, Event::StatementStarted { .. })).await;
    // Blocked on its second batch, so it is released before it could park.
    blocked(&ev).await;
    let w = committing(&fx).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(rows, 2048);
    ended_for_memory(&seen, 2048);
    committed(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_after_a_release_does_not_park_a_full_result_again() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(60_000, 1), ledger.clone());
    let ev = r.events();
    r.send(run_cmd(1, ENDLESS, None));
    until_event(&ev, paused).await;
    // Released, the stream reads on by itself and blocks on a send.
    let w = committing(&fx).await;
    blocked(&ev).await;
    ledger.set_cap(Some(0));
    r.send(Command::Pull { run_id: 1 });
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(
        rows, 2048,
        "the batch in the channel and the one being sent"
    );
    ended_for_memory(&seen, 4096);
    committed(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_never_cuts_a_running_fetch_all() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(60_000, 1), full());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(1_000)));
    until_event(&ev, capped).await;
    r.send(Command::Fetch {
        run_id: 1,
        more: None,
    });
    blocked(&ev).await;
    let w = committing(&fx).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(rows, 4000);
    assert!(completed(&seen, 5000), "{seen:?}");
    assert_eq!(expired(&seen), None);
    committed(&w).await;
}

/// 5,000 rows that stop before rows 3,000 and 3,001 until the test frees advisory lock x. The
/// notice flushes the rows before the stop, so the runner has them all while it waits.
const GATED: &str = "CREATE FUNCTION gate(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN \
    IF x IN (3000, 3001) THEN RAISE NOTICE 'gate %', x; PERFORM pg_advisory_lock(x); END IF; \
    RETURN x; END $$; CREATE VIEW gated AS SELECT gate(x) AS x FROM generate_series(1, 5000) x";

/// Reads events until `want` rows in all have come, and asserts no more did.
async fn rows_reach(ev: &async_channel::Receiver<Event>, got: &mut usize, want: usize) {
    while *got < want {
        if let Event::Batch { batch, .. } = next_event(ev).await {
            *got += batch.len();
        }
    }
    assert_eq!(*got, want, "the stream stops at exactly row {want}");
}

// A current-thread runtime moves the runner only while the test awaits, and each of its turns
// runs on until it waits: once a batch is seen, the runner already waits on its next read.
#[tokio::test]
async fn a_pull_during_the_read_ahead_at_a_full_ledger_parks_again() {
    let (db, _dir, spec) = pg_spec("").await;
    let holder = db.admin().await;
    holder.batch_execute(GATED).await.unwrap();
    let lock = "SELECT pg_advisory_lock(3000), pg_advisory_lock(3001)";
    holder.batch_execute(lock).await.unwrap();
    let ledger = ResultLedger::new();
    let r = spawn_gated(&here(), spec, tuned(50, 1024), ledger.clone());
    let ev = r.events();
    r.send(run_cmd(1, "SELECT x FROM gated", None));
    // Past the idle wait the completion sends all 2,999 rows, then waits on row 3,000.
    let mut got = 0;
    rows_reach(&ev, &mut got, 2999).await;
    ledger.set_cap(Some(0));
    let free = |x: u32| format!("SELECT pg_advisory_unlock({x})");
    holder.batch_execute(&free(3000)).await.unwrap();
    // Row 3,000 goes out alone; the read ahead before a memory end now waits on row 3,001.
    rows_reach(&ev, &mut got, 3000).await;
    r.send(Command::Pull { run_id: 1 });
    holder.batch_execute(&free(3001)).await.unwrap();
    let (seen, rows) = until_event(&ev, run_done).await;
    assert!(
        rows > 0,
        "the Pull parks it again and gets its batch: {seen:?}"
    );
    ended_for_memory(&seen, (3000 + rows) as u64);
}

async fn row_ceiling_ends(spec: RunnerSpec, exact: bool) {
    let r = spawn_gated(&here(), spec, tuned(200, 64), ResultLedger::new());
    let ev = r.events();
    r.send(run_with(
        MANY,
        own(Some(10_000), 3_000, DEFAULT_MAX_RESULT_BYTES),
        false,
    ));
    let (mut seen, _) = until_event(&ev, paused).await;
    seen.extend(until_event(&ev, run_done).await.0);
    let (rows, _, last, _) = sent(&seen);
    assert!(
        rows >= 3_000 && rows - last < 3_000,
        "ends at the batch reaching it: {rows}"
    );
    if exact {
        assert_eq!(rows, 3072, "three batches of 1,024");
    }
    ended_held(
        &seen,
        rows,
        ParkEnd::AutoLoad(OwnLimit::Rows(3_000)),
        TruncatedBy::Rows,
    );
}

async fn half_budget_ends(spec: RunnerSpec, exact: bool) {
    // A first run weighs the whole result; the second's budget is that weight, so half of
    // it falls past the first rows (at most two batches of 1,024) and before the end.
    let probe = spawn_gated(&here(), spec.clone(), tuned(200, 64), ResultLedger::new());
    let pev = probe.events();
    probe.send(run_cmd(1, MANY, None));
    let budget = sent(&until_event(&pev, run_done).await.0).1;
    let r = spawn_gated(&here(), spec, tuned(200, 64), ResultLedger::new());
    let ev = r.events();
    r.send(run_with(
        MANY,
        own(Some(10_000), AUTO_LOAD_ROWS, budget),
        false,
    ));
    let (mut seen, _) = until_event(&ev, paused).await;
    seen.extend(until_event(&ev, run_done).await.0);
    let (rows, heap, _, last) = sent(&seen);
    assert!(
        heap * 2 >= budget && rows < 5000,
        "held at half: {heap} of {budget}"
    );
    if exact {
        assert!((heap - last) * 2 < budget, "at the first batch reaching it");
        assert_eq!(rows, 3072, "three batches of 1,024");
    }
    ended_held(
        &seen,
        rows,
        ParkEnd::AutoLoad(OwnLimit::Memory),
        TruncatedBy::Bytes,
    );
}

async fn exempt_complete_past_the_ceiling(spec: RunnerSpec) {
    let typed = format!("BEGIN; {MANY}");
    for (sql, manual) in [(INSERT, false), (typed.as_str(), false), (MANY, true)] {
        let r = spawn_gated(&here(), spec.clone(), tuned(100, 64), ResultLedger::new());
        let ev = r.events();
        r.send(run_with(
            sql,
            own(Some(10_000), 1_000, DEFAULT_MAX_RESULT_BYTES),
            manual,
        ));
        let (seen, rows) = until_event(&ev, run_done).await;
        assert!(seen.iter().any(paused), "{sql} paused first");
        assert_eq!(rows, 5000, "{sql}");
        assert!(completed(&seen, 5000), "{sql}: {seen:?}");
        assert_eq!(expired(&seen), None, "{sql}");
    }
}

async fn at_its_end_completes(spec: RunnerSpec) {
    let r = spawn_gated(&here(), spec, tuned(50, 64), ResultLedger::new());
    let ev = r.events();
    let sql = MANY.replace("5000", "4000");
    r.send(run_with(
        &sql,
        own(Some(10_000), 4_000, DEFAULT_MAX_RESULT_BYTES),
        false,
    ));
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(
        completed(&seen, 4000),
        "the read ahead found the end: {seen:?}"
    );
    assert_eq!(expired(&seen), None, "no hold before the end");
}

async fn pg_t() -> (dbento_testkit::PgDb, tempfile::TempDir, RunnerSpec) {
    let (db, dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(x int)")
        .await
        .unwrap();
    (db, dir, spec)
}

/// A continued result that already holds 2,000 rows meets its 3,000-row ceiling after 1,000
/// more, so its first idle completion ends it.
async fn continued_ceiling_ends(spec: RunnerSpec, exact: bool) {
    let r = spawn_gated(&here(), spec, tuned(200, 64), ResultLedger::new());
    let ev = r.events();
    let limits = AppLimits {
        base_rows: 2_000,
        ..own(Some(10_000), 3_000, DEFAULT_MAX_RESULT_BYTES)
    };
    r.send(run_with(MANY, limits, false));
    let (mut seen, _) = until_event(&ev, paused).await;
    seen.extend(until_event(&ev, run_done).await.0);
    // The first rows always go out, so it may pass 1,000; it must stop short of 3,000 itself.
    let (rows, ..) = sent(&seen);
    assert!(
        (1_000..3_000).contains(&rows),
        "held by the rows it holds, not its own: {rows}"
    );
    if exact {
        assert_eq!(rows, 2048, "the first rows already pass it");
    }
    ended_held(
        &seen,
        rows,
        ParkEnd::AutoLoad(OwnLimit::Rows(3_000)),
        TruncatedBy::Rows,
    );
}

/// A continued result whose held bytes bring it to half its whole budget ends at its first
/// idle completion, though its own rows alone stay far below half of this run's budget.
async fn continued_half_budget_ends(spec: RunnerSpec, exact: bool) {
    let probe = spawn_gated(&here(), spec.clone(), tuned(200, 64), ResultLedger::new());
    let pev = probe.events();
    probe.send(run_cmd(1, MANY, None));
    let (probed, _) = until_event(&pev, run_done).await;
    let whole = sent(&probed).1;
    // The heap of the first 2,048 rows, which SQLite sends as two batches.
    let first: u64 = probed
        .iter()
        .filter_map(|e| {
            if let Event::Batch { batch, .. } = e {
                Some(batch.heap_bytes() as u64)
            } else {
                None
            }
        })
        .take(2)
        .sum();
    // Twice the whole result for this run, so on its own it never reaches half. The base puts
    // the whole result exactly at half once SQLite's first 2,048 rows are sent.
    let budget = 2 * whole;
    let base = if exact {
        2 * (whole - first)
    } else {
        3 * whole / 2
    };
    let r = spawn_gated(&here(), spec, tuned(200, 64), ResultLedger::new());
    let ev = r.events();
    let limits = AppLimits {
        base_bytes: base,
        ..own(Some(10_000), AUTO_LOAD_ROWS, budget)
    };
    r.send(run_with(MANY, limits, false));
    let (mut seen, _) = until_event(&ev, paused).await;
    seen.extend(until_event(&ev, run_done).await.0);
    let (rows, heap, _, _) = sent(&seen);
    assert!(
        (base + heap) * 2 >= base + budget && rows < 5000,
        "held at half the whole budget: {heap} on {base} of {budget}"
    );
    if exact {
        assert_eq!(rows, 2048, "at the first rows");
    }
    ended_held(
        &seen,
        rows,
        ParkEnd::AutoLoad(OwnLimit::Memory),
        TruncatedBy::Bytes,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continued_result_ends_at_its_ceiling_counting_rows_it_holds_lite() {
    let (_fx, spec) = lite_t();
    continued_ceiling_ends(spec, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continued_result_ends_at_its_ceiling_counting_rows_it_holds_pg() {
    let (_db, _dir, spec) = pg_t().await;
    continued_ceiling_ends(spec, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continued_result_ends_at_half_the_budget_counting_bytes_it_holds_lite() {
    let (_fx, spec) = lite_t();
    continued_half_budget_ends(spec, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continued_result_ends_at_half_the_budget_counting_bytes_it_holds_pg() {
    let (_db, _dir, spec) = pg_t().await;
    continued_half_budget_ends(spec, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_at_the_row_ceiling_ends_the_result_lite() {
    let (_fx, spec) = lite_t();
    row_ceiling_ends(spec, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_at_the_row_ceiling_ends_the_result_pg() {
    let (_db, _dir, spec) = pg_t().await;
    row_ceiling_ends(spec, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_at_half_the_budget_ends_the_result_lite() {
    let (_fx, spec) = lite_t();
    half_budget_ends(spec, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_at_half_the_budget_ends_the_result_pg() {
    let (_db, _dir, spec) = pg_t().await;
    half_budget_ends(spec, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_and_an_open_transaction_complete_past_the_ceiling_lite() {
    let (_fx, spec) = lite_t();
    exempt_complete_past_the_ceiling(spec).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_and_an_open_transaction_complete_past_the_ceiling_pg() {
    let (_db, _dir, spec) = pg_t().await;
    exempt_complete_past_the_ceiling(spec).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_at_its_end_completes_at_the_ceiling_lite() {
    let (_fx, spec) = lite_t();
    at_its_end_completes(spec).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_at_its_end_completes_at_the_ceiling_pg() {
    let (_db, _dir, spec) = pg_t().await;
    at_its_end_completes(spec).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_at_the_row_ceiling_parks_again() {
    let fx = fixture("", "");
    let r = spawn_gated(
        &here(),
        spec(&fx, "lite"),
        tuned(1_000, 1),
        ResultLedger::new(),
    );
    let ev = r.events();
    r.send(run_with(
        ENDLESS,
        own(None, 4_096, DEFAULT_MAX_RESULT_BYTES),
        false,
    ));
    until_event(&ev, paused).await;
    blocked(&ev).await;
    r.send(Command::Pull { run_id: 1 });
    batch(&ev).await; // in the channel: 3,072 rows
    batch(&ev).await; // being sent: 4,096, the ceiling
    batch(&ev).await; // the Pull's
    assert!(quiet(&ev).await, "parked again, not ended");
    r.send(Command::Pull { run_id: 1 });
    batch(&ev).await;
    let (seen, rows) = until_event(&ev, run_done).await;
    assert_eq!(rows, 0, "left alone, it ends after its idle wait");
    ended_held(
        &seen,
        6 * 1024,
        ParkEnd::AutoLoad(OwnLimit::Rows(4_096)),
        TruncatedBy::Rows,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ceiling_at_the_row_cap_parks_there_and_fetch_all_runs_past_it() {
    let fx = fixture("", "");
    let r = spawn_gated(
        &here(),
        spec(&fx, "lite"),
        tuned(50, 64),
        ResultLedger::new(),
    );
    let ev = r.events();
    r.send(run_with(
        MANY,
        own(Some(3_000), 3_000, DEFAULT_MAX_RESULT_BYTES),
        false,
    ));
    let (_, rows) = until_event(&ev, capped).await;
    assert_eq!(rows, 3000, "the read ahead met the cap, so it parks there");
    assert!(quiet(&ev).await, "waiting for a Fetch, not ended");
    r.send(Command::Fetch {
        run_id: 1,
        more: None,
    });
    let (seen, _) = until_event(&ev, run_done).await;
    assert!(completed(&seen, 5000), "{seen:?}");
    assert_eq!(expired(&seen), None);
}
