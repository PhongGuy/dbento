use std::path::Path;
use xtask::app_bench::{
    AppReport, CASES, TABS_CASES, TabsRow, Verdict, ceiling_line, evaluate, kwin_args,
    parse_core_median, tabs_lines,
};

fn report(case: &str) -> AppReport {
    serde_json::from_str(&format!(r#"{{"case":"{case}","rows":1000000,"heap_bytes":0,"hwm_before_kib":0,"hwm_loaded_kib":0,"hwm_end_kib":0,"first_paint_ms":null,"cancel_ms":null,"end":"Complete"}}"#)).unwrap()
}
fn passing() -> Vec<AppReport> {
    let mut big = report("load_big_pg");
    big.first_paint_ms = Some(40.0);
    let mut wide = report("load_wide_pg");
    wide.hwm_end_kib = 600 * 1024;
    let mut cancel = report("cancel_pg");
    cancel.cancel_ms = Some(300.0);
    vec![big, wide, cancel]
}
const CORE: [(&str, f64); 2] = [("wide_pg", 571.05), ("wide_sqlite", 470.64)];

fn measures(v: &[Verdict]) -> Vec<(&str, &str)> {
    v.iter().map(|x| (x.case.as_str(), x.measure)).collect()
}

#[test]
fn the_app_report_parses() {
    let r = report("load_wide_pg");
    assert_eq!((r.rows, r.end.as_str()), (1_000_000, "Complete"));
}
#[test]
fn kwin_hosts_the_app_on_a_private_virtual_output() {
    let a = kwin_args(Path::new("/x/dbento-app"), "dbento-bench-1");
    for want in [
        "--virtual",
        "--no-lockscreen",
        "--no-global-shortcuts",
        "--exit-with-session",
    ] {
        assert!(a.iter().any(|s| s == want), "{want} in {a:?}");
    }
    let pair = |k: &str| a.iter().position(|s| s == k).map(|i| a[i + 1].as_str());
    assert_eq!(pair("--socket"), Some("dbento-bench-1"));
    assert_eq!(
        (pair("--width"), pair("--height")),
        (Some("1280"), Some("800"))
    );
    assert_eq!(pair("--exit-with-session"), Some("/x/dbento-app"));
}
#[test]
fn core_medians_come_from_the_bench_report() {
    let out = "dbento bench (release; median of fresh processes)\n\
        wide_pg        median     571.05 MiB/1M min 568.64 max 572.79 runs 3 target < 600 ok\n\
        wide_sqlite    median     470.64 MiB/1M min 470.64 max 470.64 runs 3 target < 600 ok\n";
    assert_eq!(parse_core_median(out, "wide_pg"), Some(571.05));
    assert_eq!(parse_core_median(out, "wide_sqlite"), Some(470.64));
    assert_eq!(parse_core_median(out, "narrow_pg"), None);
}
#[test]
fn evaluate_passes_a_clean_run_with_no_frame_verdicts() {
    let v = evaluate(&passing(), &CORE).unwrap();
    assert!(v.iter().all(|x| x.ok), "{v:?}");
    assert_eq!(
        measures(&v),
        [
            ("load_big_pg", "complete"),
            ("load_big_pg", "first_paint_ms"),
            ("load_wide_pg", "complete"),
            ("load_wide_pg", "growth_mib"),
            ("cancel_pg", "cancel_ms"),
        ]
    );
    let growth = v.iter().find(|x| x.measure == "growth_mib").unwrap();
    assert_eq!(growth.value, 600.0);
    assert!((growth.limit - 628.155).abs() < 1e-9);
}
#[test]
fn evaluate_reports_each_miss() {
    let mut r = passing();
    r[0].first_paint_ms = Some(150.0);
    r[1].hwm_end_kib = 700 * 1024;
    r[1].end = "Stopped: memory budget".into();
    r[2].cancel_ms = Some(1200.0);
    let v = evaluate(&r, &CORE).unwrap();
    let missed: Vec<_> = v
        .iter()
        .filter(|x| !x.ok)
        .map(|x| (x.case.as_str(), x.measure))
        .collect();
    assert_eq!(
        missed,
        [
            ("load_big_pg", "first_paint_ms"),
            ("load_wide_pg", "complete"),
            ("load_wide_pg", "growth_mib"),
            ("cancel_pg", "cancel_ms"),
        ]
    );
}
#[test]
fn a_missing_first_paint_or_cancel_time_is_a_miss() {
    let mut r = passing();
    r[0].first_paint_ms = None;
    r[2].cancel_ms = None;
    let v = evaluate(&r, &CORE).unwrap();
    for (case, measure) in [
        ("load_big_pg", "first_paint_ms"),
        ("cancel_pg", "cancel_ms"),
    ] {
        let x = v
            .iter()
            .find(|x| x.case == case && x.measure == measure)
            .unwrap();
        assert!(x.value.is_nan() && !x.ok, "{x:?}");
    }
}
#[test]
fn a_load_with_no_rows_misses_its_growth() {
    let mut r = passing();
    r[1].rows = 0;
    let v = evaluate(&r, &CORE).unwrap();
    let growth = v.iter().find(|x| x.measure == "growth_mib").unwrap();
    assert!(growth.value.is_nan() && !growth.ok, "{growth:?}");
}
#[test]
fn a_wide_case_without_its_core_figure_is_an_error() {
    let err = evaluate(&passing(), &[]).unwrap_err().to_string();
    assert!(err.contains("wide_pg"), "{err}");
}
#[test]
fn a_big_case_alone_needs_no_baseline() {
    let r = passing();
    let v = evaluate(&r[..1], &[]).unwrap();
    assert!(v.iter().all(|x| x.ok), "{v:?}");
}
#[test]
fn every_case_is_listed_once_with_its_mode_and_connection() {
    let cases: Vec<_> = CASES
        .iter()
        .map(|c| (c.name, c.mode, c.connection))
        .collect();
    assert_eq!(
        cases,
        [
            ("load_big_pg", "load", "pg"),
            ("load_big_sqlite", "load", "lite"),
            ("load_wide_pg", "load", "pg"),
            ("load_wide_sqlite", "load", "lite"),
            ("cancel_pg", "cancel", "pg"),
            ("ceiling_wide_50k", "load", "pg"),
            ("ceiling_wide_100k", "load", "pg"),
            ("ceiling_wide_250k", "load", "pg"),
            ("ceiling_wide_500k", "load", "pg"),
        ]
    );
}
#[test]
fn the_ceiling_cases_load_n_wide_rows() {
    for (name, n) in [
        ("ceiling_wide_50k", 50_000),
        ("ceiling_wide_100k", 100_000),
        ("ceiling_wide_250k", 250_000),
        ("ceiling_wide_500k", 500_000),
    ] {
        let c = CASES
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("{name}"));
        assert_eq!(c.sql, format!("SELECT * FROM wide LIMIT {n}"));
    }
}
#[test]
fn a_ceiling_case_is_judged_only_on_completion() {
    let mut r = report("ceiling_wide_50k");
    r.rows = 50_000;
    let v = evaluate(&[r.clone()], &CORE).unwrap();
    assert_eq!(measures(&v), [("ceiling_wide_50k", "complete")]);
    assert!(v[0].ok, "{v:?}");
    r.end = "Stopped".into();
    assert!(!evaluate(&[r], &CORE).unwrap()[0].ok);
}
#[test]
fn a_ceiling_line_reports_heap_and_peak_growth() {
    let mut r = report("ceiling_wide_100k");
    r.rows = 100_000;
    r.heap_bytes = 56 << 20;
    r.hwm_before_kib = 200 * 1024;
    r.hwm_end_kib = 330 * 1024;
    assert_eq!(
        ceiling_line(&r),
        "ceiling_wide_100k    rows 100000 heap 56.0 MiB hwm_growth 130.0 MiB"
    );
}
#[test]
fn the_tabs_cases_are_named_only_and_cover_both_engines() {
    assert!(
        CASES.iter().all(|c| c.mode != "tabs"),
        "the default run is unchanged"
    );
    let names: Vec<_> = TABS_CASES
        .iter()
        .map(|c| (c.name, c.connection, c.tabs))
        .collect();
    for (shape, n) in [
        ("wide", 2),
        ("wide", 4),
        ("wide", 8),
        ("big", 2),
        ("big", 4),
        ("big", 8),
    ] {
        for (engine, conn) in [("pg", "pg"), ("sqlite", "lite")] {
            let name = format!("tabs_{shape}_{engine}_{n}");
            assert!(
                names
                    .iter()
                    .any(|(c, k, t)| *c == name && *k == conn && *t == n),
                "{name}"
            );
        }
    }
    let cap = TABS_CASES
        .iter()
        .find(|c| c.name == "tabs_cap_wide_pg")
        .unwrap();
    assert_eq!((cap.tabs, cap.cycles, cap.cap_mib), (8, 0, Some(128)));
    assert!(TABS_CASES.iter().all(|c| c.mode == "tabs"));
}
#[test]
fn a_tabs_report_prints_one_line_per_sample() {
    let r: AppReport = serde_json::from_str(r#"{"case":"tabs_wide_pg_2","rows":0,"heap_bytes":0,"hwm_before_kib":0,"hwm_loaded_kib":0,"hwm_end_kib":0,"first_paint_ms":null,"cancel_ms":null,"end":"Complete","samples":[{"phase":"fill","open":1,"rss_anon_kib":204800,"ledger_bytes":52428800}]}"#).unwrap();
    assert_eq!(
        tabs_lines(&r),
        ["tabs_wide_pg_2 fill open 1 rss_anon 200.0 MiB ledger 50.0 MiB"]
    );
    assert!(
        tabs_lines(&report("load_wide_pg")).is_empty(),
        "samples default to none"
    );
}
#[test]
fn a_tabs_line_shows_what_each_open_tab_holds() {
    let mut r = report("tabs_wide_pg_2");
    let sample = r#"{"phase":"fill","open":2,"rss_anon_kib":1024,"ledger_bytes":1048576,"tabs":["100000 rows Complete","42 rows paused"]}"#;
    r.samples = vec![serde_json::from_str(sample).unwrap()];
    assert_eq!(
        tabs_lines(&r),
        [
            "tabs_wide_pg_2 fill open 2 rss_anon 1.0 MiB ledger 1.0 MiB tabs [100000 rows Complete, 42 rows paused]"
        ]
    );
}

fn sample(phase: &str, open: usize, rss_mib: u64, ledger_mib: u64) -> TabsRow {
    TabsRow {
        phase: phase.into(),
        open,
        rss_anon_kib: rss_mib * 1024,
        ledger_bytes: ledger_mib << 20,
        tabs: Vec::new(),
    }
}
/// A tabs run from a 100 MiB empty baseline whose closed samples sit at `closed` MiB RssAnon
/// over a 100 MiB ledger.
fn tabs_run(case: &str, closed: [u64; 2]) -> AppReport {
    let mut r = report(case);
    r.samples = vec![
        sample("fill", 0, 120, 0),
        sample("fill", 1, 300, 200),
        sample("closed", 2, closed[0], 100),
        sample("reopen", 4, 500, 400),
        sample("closed", 2, closed[1], 100),
    ];
    r.samples[0].rss_anon_kib = 100 * 1024;
    r
}
#[test]
fn a_tabs_run_passes_when_its_worst_closed_sample_is_within_the_ratio() {
    let v = evaluate(&[tabs_run("tabs_big_pg_4", [220, 260])], &CORE).unwrap();
    assert_eq!(measures(&v), [("tabs_big_pg_4", "closed_ratio")]);
    assert!(v[0].ok, "{v:?}");
    assert!(
        (v[0].value - 1.6).abs() < 1e-9,
        "worst is (260 - 100) / 100: {v:?}"
    );
    assert!((v[0].limit - 1.6).abs() < 1e-9);
}
#[test]
fn a_tabs_run_misses_when_a_closed_sample_holds_freed_memory() {
    let v = evaluate(&[tabs_run("tabs_wide_sqlite_4", [200, 404])], &CORE).unwrap();
    assert_eq!(measures(&v), [("tabs_wide_sqlite_4", "closed_ratio")]);
    assert!(!v[0].ok, "{v:?}");
    assert!((v[0].value - 3.04).abs() < 1e-9, "{v:?}");
}
#[test]
fn a_tabs_case_without_close_cycles_has_no_closed_ratio() {
    let v = evaluate(&[tabs_run("tabs_cap_wide_pg", [900, 900])], &CORE).unwrap();
    assert!(v.is_empty(), "{v:?}");
}
