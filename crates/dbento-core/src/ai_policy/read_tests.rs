use super::*;
use serde_json::json;

const WS: &str = "/work/shop";
const OTHER: &str = "/work/other";

fn put(dir: &Path, name: &str, text: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, text).expect("write");
    p
}

#[test]
fn a_missing_file_reads_as_the_empty_policy() {
    let dir = tempfile::tempdir().unwrap();
    let got = AiTuningPolicy::read(&dir.path().join("nope.json")).expect("missing is fine");
    assert_eq!(got, AiTuningPolicy::default());
}

#[test]
fn a_file_with_no_workspace_is_told_from_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let read = |name: &str| AiTuningPolicy::read_if_present(&dir.path().join(name));
    assert_eq!(read("nope.json").expect("missing is fine"), None);
    put(dir.path(), "empty.json", "{\"v\": 1}");
    let empty = Some(AiTuningPolicy::default());
    assert_eq!(read("empty.json").expect("reads"), empty);
    put(dir.path(), "bad.json", "{");
    assert!(read("bad.json").is_err());
}

#[test]
fn a_good_file_reads_the_same_as_load() {
    let dir = tempfile::tempdir().unwrap();
    let text = json!({"v": 1, "workspaces": {WS: {"enabled": true,
        "limits": {"max_rows": {"ceiling": 1500, "locked": true}}}}})
    .to_string();
    let p = put(dir.path(), "p.json", &text);
    let got = AiTuningPolicy::read(&p).expect("reads");
    assert_eq!(got, AiTuningPolicy::load(&p));
    let w = got.workspace(Path::new(WS));
    assert!(w.enabled());
    assert_eq!(w.ceiling(Limit::MaxRows), Some(1500));
    assert!(w.locked(Limit::MaxRows));
}

#[test]
fn every_unusable_file_is_an_error_naming_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let on = |v: u64| json!({"v": v, "workspaces": {WS: {"enabled": true}}}).to_string();
    let malformed = put(dir.path(), "malformed.json", "{\"v\":1,");
    let mistyped = put(
        dir.path(),
        "mistyped.json",
        &json!({"v": 1, "workspaces": {WS: {"enabled": "yes"}}}).to_string(),
    );
    let unversioned = put(
        dir.path(),
        "unversioned.json",
        &json!({"workspaces": {}}).to_string(),
    );
    let v2 = put(dir.path(), "v2.json", &on(2));
    let big = put(
        dir.path(),
        "big.json",
        &format!("{}{}", on(1), " ".repeat(1 << 20)),
    );
    for p in [&malformed, &mistyped, &unversioned] {
        let e = AiTuningPolicy::read(p).expect_err("unusable");
        assert!(
            matches!(e, ReadPolicyError::Malformed { .. }),
            "{p:?}: {e:?}"
        );
        assert!(e.to_string().contains(&*p.to_string_lossy()), "{e}");
    }
    let e = AiTuningPolicy::read(&v2).expect_err("v2");
    assert!(
        matches!(e, ReadPolicyError::Version { found: 2, .. }),
        "{e:?}"
    );
    let e = AiTuningPolicy::read(&big).expect_err("oversize");
    assert!(matches!(e, ReadPolicyError::TooLarge { .. }), "{e:?}");
    let e = AiTuningPolicy::read(dir.path()).expect_err("a folder");
    assert!(matches!(e, ReadPolicyError::NotAFile { .. }), "{e:?}");
    for p in [&malformed, &mistyped, &unversioned, &v2, &big] {
        assert_eq!(AiTuningPolicy::load(p), AiTuningPolicy::default(), "{p:?}");
    }
}

#[test]
fn an_edit_keeps_other_workspaces_and_the_raw_export() {
    let dir = tempfile::tempdir().unwrap();
    let export = json!({"enabled": true, "max_rows": 5, "future_key": "kept"});
    let text = json!({"v": 1, "workspaces": {
        WS: {"enabled": false, "export": export},
        OTHER: {"enabled": true, "limits": {"cell_cut": {"locked": true}}}}})
    .to_string();
    let p = put(dir.path(), "ai_policy.json", &text);
    let seen = AiTuningPolicy::read(&p)
        .expect("reads")
        .workspace(Path::new(WS));
    edit_ai_policy(&p, Path::new(WS), &seen, PolicyEdit::Enabled(true)).expect("saves");
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(raw["workspaces"][WS]["enabled"], true);
    assert_eq!(
        raw["workspaces"][WS]["export"], export,
        "the export section stays raw"
    );
    assert_eq!(raw["workspaces"][OTHER]["enabled"], true);
    assert_eq!(
        raw["workspaces"][OTHER]["limits"]["cell_cut"]["locked"],
        true
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_policy_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let real = put(
        dir.path(),
        "real.json",
        &json!({"v": 1, "workspaces": {WS: {"enabled": true}}}).to_string(),
    );
    let link = dir.path().join("ai_policy.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let got = AiTuningPolicy::read(&link).expect("a symlink to a file reads");
    assert!(got.workspace(Path::new(WS)).enabled());
}

#[cfg(unix)]
#[test]
fn a_fifo_is_refused_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("ai_policy.json");
    let made = std::process::Command::new("mkfifo")
        .arg(&p)
        .status()
        .expect("mkfifo runs");
    assert!(made.success());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let strict = AiTuningPolicy::read(&p).map(|_| ());
        let lenient = AiTuningPolicy::load(&p);
        let _ = tx.send((strict, lenient));
    });
    let (strict, lenient) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the reads returned instead of blocking on the FIFO");
    assert!(
        matches!(strict, Err(ReadPolicyError::NotAFile { .. })),
        "{strict:?}"
    );
    assert_eq!(lenient, AiTuningPolicy::default());
}
