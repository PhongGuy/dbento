//! The reach check must not copy the parse tree: walking a wide statement stays within a fixed
//! memory budget. VmHWM only grows, so the measurement runs in a fresh child process.

use std::{hint::black_box, process::Command};

use super::{PgReach, pg_tree_reach};
use crate::parse_stack::with_pg_tree;

const CHILD_VAR: &str = "DBENTO_REACH_MEMORY_CHILD";
const REPORT: &str = "DBENTO_REACH_GROWTH_KIB=";
const TERMS: usize = 50_000;
/// About 2.5 times the streaming walk's measured growth; the JSON copy grew about 300 MiB.
const GROWTH_BUDGET_KIB: u64 = 16 << 10;

fn status_kib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    status
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|rest| rest.trim().strip_suffix("kB"))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("{field} in /proc/self/status"))
}

/// Resets the peak to what the parse left resident, walks once, and returns the growth.
fn walk_growth(parsed: &pg_query::ParseResult) -> (u64, Option<PgReach>) {
    let resident = status_kib("VmRSS:");
    std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak RSS");
    let reach = black_box(pg_tree_reach(parsed));
    let peak = status_kib("VmHWM:");
    (peak.saturating_sub(resident), reach)
}

#[test]
#[ignore = "run by the_reach_walk_of_a_wide_where_stays_within_its_budget in a child process"]
fn reach_memory_child() {
    if std::env::var_os(CHILD_VAR).is_none() {
        return;
    }
    let sql = format!(
        "SELECT 1 FROM t WHERE a = 1{}",
        " AND a = 1".repeat(TERMS - 1)
    );
    let (growth, reach) = with_pg_tree(&sql, walk_growth).expect("the wide WHERE parses");
    let reach = reach.expect("the wide WHERE is read");
    assert_eq!(reach.ops.len(), TERMS);
    assert_eq!(reach.rels, [(String::new(), "t".to_owned())]);
    println!("{REPORT}{growth}");
}

#[test]
fn the_reach_walk_of_a_wide_where_stays_within_its_budget() {
    let module = module_path!().split_once("::").map_or("", |(_, m)| m);
    let out = Command::new(std::env::current_exe().expect("find the test binary"))
        .args([
            "--exact",
            &format!("{module}::reach_memory_child"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_VAR, "1")
        .output()
        .expect("start the child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    // libtest may print the report mid-line.
    let growth: u64 = stdout
        .lines()
        .find_map(|l| l.split_once(REPORT))
        .and_then(|(_, n)| n.trim().parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "the child reported no growth ({}):\n{stdout}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        });
    println!("the reach walk grew {growth} KiB");
    assert!(
        growth <= GROWTH_BUDGET_KIB,
        "the reach walk grew {growth} KiB, budget {GROWTH_BUDGET_KIB} KiB"
    );
}
