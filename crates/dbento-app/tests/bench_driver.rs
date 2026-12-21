use dbento_app::bench_driver::{
    BenchConfig, BenchMode, BenchReport, CancelDriver, CancelStep, Driver, SETTLE_FRAMES, Step,
    TabsDriver, TabsSample, TabsStep, WARM_FRAMES, Warmup, bench_connection, closing, end_label,
    tab_failure, tab_state,
};
use dbento_app::runner::{StatementEnd, StopReason};
use std::time::{Duration, Instant};

fn at(t0: Instant, ms: u64) -> Instant {
    t0 + Duration::from_millis(ms)
}

#[test]
fn loading_pulls_while_more_waits_otherwise_and_stamps_the_first_paint() {
    let t0 = Instant::now();
    let mut d = Driver::new();
    assert_eq!(d.on_frame(at(t0, 10), 0, false, false), Step::Wait);
    assert_eq!(d.on_frame(at(t0, 26), 200, true, false), Step::Pull);
    assert_eq!(
        d.first_paint(t0),
        None,
        "rows drawn this frame show at the next"
    );
    assert_eq!(d.on_frame(at(t0, 43), 1224, true, false), Step::Pull);
    assert_eq!(d.first_paint(t0), Some(Duration::from_millis(43)));
    assert_eq!(d.on_frame(at(t0, 60), 1500, false, false), Step::Wait);
    assert_eq!(
        d.first_paint(t0),
        Some(Duration::from_millis(43)),
        "stamped once"
    );
}

#[test]
fn loading_finishes_at_the_end_without_scrolling() {
    let t0 = Instant::now();
    let mut d = Driver::new();
    assert_eq!(d.on_frame(at(t0, 10), 200, true, false), Step::Pull);
    assert_eq!(d.on_frame(at(t0, 26), 1224, true, false), Step::Pull);
    assert_eq!(d.on_frame(at(t0, 43), 2248, false, true), Step::Finish);
    assert_eq!(d.first_paint(t0), Some(Duration::from_millis(26)));
    assert_eq!(
        d.on_frame(at(t0, 60), 2248, false, true),
        Step::Finish,
        "finished stays finished"
    );
}

#[test]
fn a_result_ending_with_its_first_rows_waits_one_frame_for_the_paint() {
    let t0 = Instant::now();
    let mut d = Driver::new();
    assert_eq!(d.on_frame(at(t0, 10), 0, false, false), Step::Wait);
    assert_eq!(d.on_frame(at(t0, 26), 500, false, true), Step::Wait);
    assert_eq!(d.first_paint(t0), None);
    assert_eq!(d.on_frame(at(t0, 43), 500, false, true), Step::Finish);
    assert_eq!(d.first_paint(t0), Some(Duration::from_millis(43)));
}

#[test]
fn an_empty_or_failed_run_finishes_at_once() {
    let mut d = Driver::default();
    assert_eq!(d.on_frame(Instant::now(), 0, false, true), Step::Finish);
    assert_eq!(d.first_paint(Instant::now()), None);
}

#[test]
fn the_report_reads_the_wire_form() {
    let wire = r#"{"case":"load_wide_pg","rows":1000000,"heap_bytes":7,"hwm_before_kib":1,"hwm_loaded_kib":2,"hwm_end_kib":3,"first_paint_ms":null,"cancel_ms":12.5,"end":"Complete"}"#;
    let r: BenchReport = serde_json::from_str(wire).unwrap();
    assert_eq!(
        (r.rows, r.cancel_ms, r.hwm_loaded_kib),
        (1_000_000, Some(12.5), 2)
    );
    let json = serde_json::to_string(&r).unwrap();
    for gone in ["intervals_ms", "page_rows"] {
        assert!(!json.contains(gone), "{gone} in {json}");
    }
    let back: BenchReport = serde_json::from_str(&json).unwrap();
    assert_eq!(back, r);
}

#[test]
fn the_config_accepts_load_and_cancel_only() {
    let job = |mode: &str| {
        format!(
            r#"{{"case":"c","mode":"{mode}","connection":"pg","sql":"SELECT 1","out":"/tmp/c.json","max_frames":null}}"#
        )
    };
    let load: BenchConfig = serde_json::from_str(&job("load")).unwrap();
    assert_eq!(load.mode, BenchMode::Load);
    let cancel: BenchConfig = serde_json::from_str(&job("cancel")).unwrap();
    assert_eq!(cancel.mode, BenchMode::Cancel);
    for gone in ["scroll", "calibrate"] {
        assert!(
            serde_json::from_str::<BenchConfig>(&job(gone)).is_err(),
            "{gone} still parses"
        );
    }
}

#[test]
fn ends_read_as_labels() {
    assert_eq!(end_label(&StatementEnd::Skipped), "Skipped");
    let stopped = StatementEnd::Stopped {
        rows: 3,
        reason: StopReason::User,
    };
    assert_eq!(end_label(&stopped), "Stopped: user");
}

#[test]
fn a_cancel_is_timed_from_when_it_was_sent_to_the_running_statement() {
    let t0 = Instant::now();
    let mut c = CancelDriver::new(t0);
    assert_eq!(c.on_frame(at(t0, 10), false, false), CancelStep::Wait);
    assert_eq!(c.on_frame(at(t0, 20), true, false), CancelStep::Wait);
    assert_eq!(c.on_frame(at(t0, 400), true, false), CancelStep::Wait);
    assert_eq!(c.on_frame(at(t0, 520), true, false), CancelStep::Cancel);
    assert_eq!(
        c.on_frame(at(t0, 540), true, false),
        CancelStep::Wait,
        "cancels once"
    );
    assert_eq!(
        c.on_frame(at(t0, 600), true, true),
        CancelStep::Finish(Some(Duration::from_millis(80)))
    );
}

#[test]
fn a_statement_that_ends_before_the_cancel_never_counts_as_cancelled() {
    let t0 = Instant::now();
    let mut c = CancelDriver::new(t0);
    assert_eq!(c.on_frame(at(t0, 20), true, false), CancelStep::Wait);
    assert_eq!(
        c.on_frame(at(t0, 100), true, true),
        CancelStep::Finish(None)
    );
    let mut late = CancelDriver::new(t0);
    assert_eq!(late.on_frame(at(t0, 20), true, false), CancelStep::Wait);
    assert_eq!(
        late.on_frame(at(t0, 700), true, true),
        CancelStep::Finish(None),
        "ended while due"
    );
}

#[test]
fn no_end_within_the_cap_finishes_without_a_cancel_time() {
    let t0 = Instant::now();
    let mut never = CancelDriver::new(t0);
    assert_eq!(
        never.on_frame(at(t0, 10_001), false, false),
        CancelStep::Finish(None)
    );
    let mut stuck = CancelDriver::new(t0);
    assert_eq!(stuck.on_frame(at(t0, 0), true, false), CancelStep::Wait);
    assert_eq!(stuck.on_frame(at(t0, 500), true, false), CancelStep::Cancel);
    assert_eq!(
        stuck.on_frame(at(t0, 10_400), true, false),
        CancelStep::Wait
    );
    assert_eq!(
        stuck.on_frame(at(t0, 10_501), true, false),
        CancelStep::Finish(None)
    );
}

// Feeds `n` warm frames 16 ms apart from `t0` and returns whether any of them fired Run.
fn warm(w: &mut Warmup, t0: Instant, n: usize) -> Vec<bool> {
    (1..=n).map(|i| w.on_frame(at(t0, 16 * i as u64))).collect()
}

#[test]
fn no_run_fires_before_the_warm_frames() {
    let t0 = Instant::now();
    let mut w = Warmup::new(WARM_FRAMES);
    assert!(warm(&mut w, t0, WARM_FRAMES - 1).iter().all(|f| !f));
    assert_eq!(w.run_start(), None);
}

#[test]
fn run_fires_on_exactly_the_warm_up_frame_and_once() {
    let t0 = Instant::now();
    let mut w = Warmup::new(WARM_FRAMES);
    let fired = warm(&mut w, t0, WARM_FRAMES + 5);
    assert_eq!(fired.iter().position(|f| *f), Some(WARM_FRAMES - 1));
    assert_eq!(fired.iter().filter(|f| **f).count(), 1);
    assert_eq!(w.run_start(), Some(at(t0, 16 * WARM_FRAMES as u64)));
}

#[test]
fn first_paint_counts_from_the_run_not_from_window_open() {
    let open = Instant::now();
    let mut w = Warmup::new(WARM_FRAMES);
    warm(&mut w, open, WARM_FRAMES);
    let run = w.run_start().expect("run fired");
    let mut d = Driver::new();
    assert_eq!(
        d.on_frame(run + Duration::from_millis(16), 0, true, false),
        Step::Pull
    );
    assert_eq!(
        d.on_frame(run + Duration::from_millis(33), 50, true, false),
        Step::Pull
    );
    assert_eq!(
        d.on_frame(run + Duration::from_millis(50), 50, true, false),
        Step::Pull
    );
    assert_eq!(d.first_paint(run), Some(Duration::from_millis(50)));
}

#[test]
fn the_cancel_cap_counts_from_the_run() {
    let open = Instant::now();
    let mut w = Warmup::new(WARM_FRAMES);
    warm(&mut w, open, WARM_FRAMES);
    let run = w.run_start().expect("run fired");
    let mut c = CancelDriver::new(run);
    // Past ten seconds from window open but not from Run, the bench still waits.
    let ten = open + Duration::from_secs(10) + Duration::from_millis(100);
    assert!(ten < run + Duration::from_secs(10));
    assert_eq!(c.on_frame(ten, false, false), CancelStep::Wait);
    let past = run + Duration::from_secs(10) + Duration::from_millis(1);
    assert_eq!(c.on_frame(past, false, false), CancelStep::Finish(None));
}

#[test]
fn an_unreported_bench_says_why_it_exits_2() {
    use dbento_app::bench_driver::BenchExit;
    assert_eq!(BenchExit::default(), BenchExit::Unreported);
    assert_eq!(BenchExit::Unreported.code(), 2);
    assert_eq!(
        BenchExit::Unreported.message(),
        Some("event loop ended before the report")
    );
    assert_eq!(
        (BenchExit::Failed.code(), BenchExit::Failed.message()),
        (2, None)
    );
    assert_eq!(
        (BenchExit::Reported.code(), BenchExit::Reported.message()),
        (0, None)
    );
}

#[test]
fn a_log_line_names_the_level_and_target() {
    use dbento_app::bench_driver::log_line;
    assert_eq!(
        log_line(log::Level::Error, "gpui::platform", "broken pipe"),
        "dbento-app bench: ERROR gpui::platform: broken pipe"
    );
}

#[test]
fn a_bench_names_a_declared_or_child_connection() {
    let dir = tempfile::tempdir().unwrap();
    let pg =
        "engine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n";
    let toml = format!(
        "dbento = 1\n[connections.pg]\n{pg}databases = [\"app\"]\n[connections.srv]\n{pg}databases = \"all\"\n"
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = dbento_core::Workspace::open(dir.path()).unwrap();
    assert_eq!(bench_connection(&ws, "pg").as_deref(), Ok("pg"));
    assert_eq!(bench_connection(&ws, "pg/app").as_deref(), Ok("pg/app"));
    assert_eq!(
        bench_connection(&ws, "srv/stress").as_deref(),
        Ok("srv/stress")
    );
    let missing = bench_connection(&ws, "lite").unwrap_err();
    assert!(missing.contains("target variable"), "{missing}");
    let unlisted = bench_connection(&ws, "pg/other").unwrap_err();
    assert!(unlisted.contains("databases"), "{unlisted}");
}

#[test]
fn the_tabs_driver_fills_samples_closes_half_and_reopens() {
    let mut d = TabsDriver::new(2, 1);
    assert_eq!(
        d.on_frame(0, true),
        TabsStep::Sample("fill"),
        "the baseline"
    );
    assert_eq!(d.on_frame(0, true), TabsStep::Open);
    assert_eq!(d.on_frame(1, false), TabsStep::Pump);
    assert_eq!(d.on_frame(1, true), TabsStep::Sample("fill"));
    assert_eq!(d.on_frame(1, true), TabsStep::Open);
    assert_eq!(d.on_frame(2, false), TabsStep::Pump);
    assert_eq!(d.on_frame(2, true), TabsStep::Sample("fill"));
    assert_eq!(d.on_frame(2, true), TabsStep::CloseHalf);
    for _ in 1..SETTLE_FRAMES {
        assert_eq!(d.on_frame(1, true), TabsStep::Wait);
    }
    assert_eq!(d.on_frame(1, true), TabsStep::Sample("closed"));
    assert_eq!(d.on_frame(1, true), TabsStep::Open);
    assert_eq!(d.on_frame(2, false), TabsStep::Pump);
    assert_eq!(d.on_frame(2, true), TabsStep::Sample("reopen"));
    assert_eq!(d.on_frame(2, true), TabsStep::Finish);
    assert_eq!(d.on_frame(2, true), TabsStep::Finish);
}

#[test]
fn the_tabs_driver_runs_eight_tabs_through_three_cycles() {
    let mut d = TabsDriver::new(8, 3);
    let (mut open, mut loading, mut frames) = (0usize, false, 0);
    let mut samples = Vec::new();
    loop {
        frames += 1;
        assert!(frames < 100_000, "the driver never finished");
        match d.on_frame(open, !loading) {
            TabsStep::Open => {
                open += 1;
                loading = true;
            }
            TabsStep::Pump => loading = false,
            TabsStep::Sample(phase) => samples.push((phase, open)),
            TabsStep::CloseHalf => open -= closing(open).len(),
            TabsStep::Wait => {}
            TabsStep::Finish => break,
        }
    }
    let mut want: Vec<(&str, usize)> = (0..=8).map(|n| ("fill", n)).collect();
    for _ in 0..3 {
        want.push(("closed", 4));
        want.extend((5..=8).map(|n| ("reopen", n)));
    }
    assert_eq!(samples, want);
    assert_eq!(d.on_frame(open, true), TabsStep::Finish);
}

#[test]
fn the_closed_sample_waits_for_a_pending_memory_trim() {
    let mut d = TabsDriver::new(2, 1);
    for (open, idle) in [(0, true), (0, true), (1, true), (1, true), (2, true)] {
        d.on_frame(open, idle);
    }
    assert_eq!(d.on_frame(2, true), TabsStep::CloseHalf);
    d.set_trim_pending(true);
    for _ in 1..SETTLE_FRAMES * 3 {
        assert_eq!(
            d.on_frame(1, true),
            TabsStep::Wait,
            "a trim is still pending"
        );
    }
    d.set_trim_pending(false);
    assert_eq!(d.on_frame(1, true), TabsStep::Sample("closed"));
}

#[test]
fn the_tabs_driver_with_no_cycles_finishes_once_full() {
    let mut d = TabsDriver::new(1, 0);
    assert_eq!(d.on_frame(0, true), TabsStep::Sample("fill"));
    assert_eq!(d.on_frame(0, true), TabsStep::Open);
    assert_eq!(d.on_frame(1, true), TabsStep::Sample("fill"));
    assert_eq!(d.on_frame(1, true), TabsStep::Finish);
}

#[test]
fn close_half_takes_the_newest_half() {
    assert_eq!(closing(8), 4..8);
    assert_eq!(closing(3), 2..3);
    assert_eq!(closing(1), 1..1);
    assert_eq!(closing(0), 0..0);
}

#[test]
fn a_tabs_job_parses_and_old_jobs_still_do() {
    let job = r#"{"case":"t","mode":"tabs","connection":"pg","sql":"SELECT 1","out":"/tmp/t.json","tabs":8,"cycles":3,"total_cap_bytes":134217728}"#;
    let c: BenchConfig = serde_json::from_str(job).unwrap();
    assert_eq!(
        (c.mode, c.tabs, c.cycles, c.total_cap_bytes),
        (BenchMode::Tabs, 8, 3, Some(128 << 20))
    );
    let old =
        r#"{"case":"c","mode":"load","connection":"pg","sql":"SELECT 1","out":"/tmp/c.json"}"#;
    let c: BenchConfig = serde_json::from_str(old).unwrap();
    assert_eq!((c.tabs, c.cycles, c.total_cap_bytes), (0, 0, None));
    let r = BenchReport {
        samples: vec![TabsSample {
            phase: "fill".into(),
            open: 2,
            rss_anon_kib: 4096,
            ledger_bytes: 1 << 20,
            tabs: vec!["100000 rows Complete".into()],
        }],
        trim_ms: vec![12.5],
        ..BenchReport::default()
    };
    let back: BenchReport = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    assert_eq!((back.samples, back.trim_ms), (r.samples, r.trim_ms));
}

#[test]
fn a_tab_fails_on_a_session_error_a_failed_statement_or_a_stop() {
    let failed = StatementEnd::Failed(dbento_core::ExecuteError::database("42P01", "no wide"));
    let lost = StatementEnd::Stopped {
        rows: 3,
        reason: StopReason::Lost,
    };
    assert_eq!(
        tab_failure(Some("refused"), None).as_deref(),
        Some("refused")
    );
    assert_eq!(
        tab_failure(None, Some(&failed)).as_deref(),
        Some("Failed: no wide (42P01)")
    );
    assert_eq!(
        tab_failure(None, Some(&lost)).as_deref(),
        Some("Stopped: lost")
    );
    assert_eq!(tab_failure(None, None), None, "still loading or paused");
    assert_eq!(tab_failure(None, Some(&StatementEnd::Skipped)), None);
}

#[test]
fn a_tab_state_names_its_rows_and_end() {
    assert_eq!(tab_state(42, None), "42 rows paused");
    assert_eq!(tab_state(0, Some(&StatementEnd::Skipped)), "0 rows Skipped");
}
