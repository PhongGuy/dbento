use super::*;
use serde_json::{Value, json};

const WS: &str = "/work/shop";
const OTHER: &str = "/work/other";

fn line(at: u64, ws: &str, conn: Value, requested: Value, outcome: &str, code: Value) -> String {
    let mut l = json!({"at": at, "workspace": ws, "connection": conn,
        "requested": requested, "outcome": outcome, "code": code})
    .to_string();
    l.push('\n');
    l
}
fn ok(at: u64) -> String {
    line(
        at,
        WS,
        json!("lite"),
        json!({"max_rows": 1500}),
        "applied",
        Value::Null,
    )
}
fn read(path: &Path) -> Vec<TuningLogEntry> {
    read_tuning_log(path, Path::new(WS)).expect("reads")
}

#[test]
fn entries_written_by_the_audit_come_back_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let first = TuningAudit::new(
        5,
        Path::new(WS),
        Some("lite"),
        vec![(Limit::Timeout, 2000), (Limit::MaxRows, 1500)],
        AuditOutcome::Applied,
    );
    let second = TuningAudit::new(
        6,
        Path::new(WS),
        None,
        vec![(Limit::CellCut, 9)],
        AuditOutcome::Refused {
            code: "locked".to_owned(),
        },
    );
    append_tuning_audit(&path, &first).unwrap();
    append_tuning_audit(&path, &second).unwrap();
    let got = read(&path);
    assert_eq!(got.len(), 2);
    assert_eq!((got[0].at_ms, got[0].connection.as_deref()), (6, None));
    assert_eq!(got[0].changes, vec![(Limit::CellCut, 9)]);
    assert_eq!(
        got[0].outcome,
        LogOutcome::Refused {
            code: "locked".to_owned()
        }
    );
    assert_eq!(
        (got[1].at_ms, got[1].connection.as_deref()),
        (5, Some("lite"))
    );
    assert_eq!(
        got[1].changes,
        vec![(Limit::MaxRows, 1500), (Limit::Timeout, 2000)]
    );
    assert_eq!(got[1].outcome, LogOutcome::Applied);
}

#[test]
fn a_missing_log_is_empty_and_a_folder_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read(&dir.path().join("nope.jsonl")).is_empty());
    let e = read_tuning_log(dir.path(), Path::new(WS)).expect_err("a folder");
    assert!(matches!(e, ReadLogError::NotAFile { .. }), "{e:?}");
}

#[test]
fn bad_lines_and_foreign_workspaces_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let text = [
        ok(1),
        "not json\n".to_owned(),
        "[1,2]\n".to_owned(),
        line(2, OTHER, json!("lite"), json!({}), "applied", Value::Null),
        line(3, WS, json!("lite"), json!({}), "maybe", Value::Null),
        "{\"workspace\":\"/work/shop\",\"outcome\":\"applied\"}\n".to_owned(),
        line(4, WS, json!(7), json!({}), "applied", Value::Null),
        ok(5),
        // A line a concurrent append has only half written.
        "{\"at\":6,\"workspace\":\"/work/shop\",\"outc".to_owned(),
    ]
    .concat();
    std::fs::write(&path, text).unwrap();
    let ats: Vec<u64> = read(&path).iter().map(|e| e.at_ms).collect();
    assert_eq!(ats, [5, 1]);
}

#[test]
fn only_known_limits_with_whole_values_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let requested = json!({"enabled": true, "max_rows": "9", "rows": 5,
        "cell_cut": -1, "byte_budget": 2048, "timeout_ms": 1.5, "default_rows": 50});
    std::fs::write(
        &path,
        line(1, WS, Value::Null, requested, "applied", Value::Null),
    )
    .unwrap();
    let got = read(&path);
    assert_eq!(
        got[0].changes,
        vec![(Limit::DefaultRows, 50), (Limit::ByteBudget, 2048)]
    );
}

#[test]
fn refusal_codes_outside_the_pattern_become_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let codes = [
        json!("row_cap"),
        json!("Locked!"),
        json!("a".repeat(41)),
        json!(""),
        Value::Null,
        json!(3),
        json!("x\u{202e}y"),
    ];
    let text: String = codes
        .iter()
        .enumerate()
        .map(|(i, c)| line(i as u64, WS, Value::Null, json!({}), "refused", c.clone()))
        .collect();
    std::fs::write(&path, text).unwrap();
    let mut got: Vec<(u64, LogOutcome)> = read(&path)
        .into_iter()
        .map(|e| (e.at_ms, e.outcome))
        .collect();
    got.sort_by_key(|(at, _)| *at);
    let codes: Vec<String> = got
        .into_iter()
        .map(|(_, o)| match o {
            LogOutcome::Refused { code } => code,
            LogOutcome::Applied => panic!("a refusal read back as applied"),
        })
        .collect();
    assert_eq!(
        codes,
        [
            "row_cap", "unknown", "unknown", "unknown", "unknown", "unknown", "unknown"
        ]
    );
}

#[test]
fn connection_names_lose_hidden_characters_and_are_capped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let hostile = "\u{202e}pg\u{0007}/a\u{200b}pp\u{2066}\n";
    let long = "x".repeat(100);
    let text = [
        line(1, WS, json!(hostile), json!({}), "applied", Value::Null),
        line(2, WS, json!(long), json!({}), "applied", Value::Null),
    ]
    .concat();
    std::fs::write(&path, text).unwrap();
    let got = read(&path);
    let capped = got[0].connection.clone().unwrap();
    assert_eq!(capped.chars().count(), 64);
    assert!(
        capped.ends_with('…') && capped.starts_with(&"x".repeat(63)),
        "{capped}"
    );
    assert_eq!(got[1].connection.as_deref(), Some("pg/app"));
}

#[test]
fn at_most_200_entries_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let text: String = (0..300).map(ok).collect();
    std::fs::write(&path, text).unwrap();
    let ats: Vec<u64> = read(&path).iter().map(|e| e.at_ms).collect();
    assert_eq!(ats.len(), LOG_MAX_ENTRIES);
    assert_eq!((ats[0], ats[199]), (299, 100));
}

#[test]
fn a_10_mb_log_is_read_only_from_its_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(ok(1).as_bytes()).unwrap();
    let filler = line(
        0,
        OTHER,
        json!("x".repeat(200)),
        json!({}),
        "applied",
        Value::Null,
    );
    let mut written = 0;
    while written < 10 << 20 {
        f.write_all(filler.as_bytes()).unwrap();
        written += filler.len();
    }
    f.write_all(ok(2).as_bytes()).unwrap();
    f.write_all(ok(3).as_bytes()).unwrap();
    drop(f);
    let ats: Vec<u64> = read(&path).iter().map(|e| e.at_ms).collect();
    assert_eq!(ats, [3, 2], "the line at the head is past the tail");
}

#[test]
fn a_1_mb_line_is_cut_away_with_the_partial_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_tuning.jsonl");
    let huge = line(
        1,
        WS,
        json!("y".repeat(1 << 20)),
        json!({}),
        "applied",
        Value::Null,
    );
    std::fs::write(&path, [ok(0), huge, ok(2)].concat()).unwrap();
    let got = read(&path);
    assert_eq!(got.iter().map(|e| e.at_ms).collect::<Vec<_>>(), [2]);
}

#[test]
fn reading_the_log_leaves_the_policy_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("ai_policy.json");
    let text = json!({"v": 1, "workspaces": {WS: {"enabled": true}}}).to_string();
    std::fs::write(&policy, &text).unwrap();
    let log = dir.path().join("ai_tuning.jsonl");
    std::fs::write(&log, ok(1)).unwrap();
    let _ = read(&log);
    assert_eq!(std::fs::read(&policy).unwrap(), text.as_bytes());
}

#[cfg(unix)]
#[test]
fn a_symlinked_log_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.jsonl");
    std::fs::write(&real, ok(1)).unwrap();
    let link = dir.path().join("ai_tuning.jsonl");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(read_tuning_log(&link, Path::new(WS)).is_err());
}

#[cfg(unix)]
#[test]
fn a_fifo_log_is_refused_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("ai_tuning.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&p)
            .status()
            .unwrap()
            .success()
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_tuning_log(&p, Path::new(WS)).map(|v| v.len()));
    });
    let got = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("returned instead of blocking");
    assert!(matches!(got, Err(ReadLogError::NotAFile { .. })), "{got:?}");
}
