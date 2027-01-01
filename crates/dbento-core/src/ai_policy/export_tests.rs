//! The `export` section of a workspace's AI policy: defaults, clamps, a lenient parse that
//! never switches tuning off, and an edit that keeps the user's text.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::path::Path;

use serde_json::{Value, json};

use super::{AiTuningPolicy, Limit, PolicyEdit, WorkspacePolicy, edit_ai_policy};

const WS: &str = "/srv/ws";

fn load(entry: Value) -> (tempfile::TempDir, AiTuningPolicy) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ai_policy.json");
    std::fs::write(
        &path,
        json!({"v": 1, "workspaces": {WS: entry}}).to_string(),
    )
    .unwrap();
    let policy = AiTuningPolicy::load(&path);
    (dir, policy)
}

fn ws(p: &AiTuningPolicy) -> WorkspacePolicy {
    p.workspace(Path::new(WS))
}

#[test]
fn an_absent_section_is_off_with_the_default_caps() {
    let (_d, p) = load(json!({"enabled": true}));
    let e = ws(&p).export().clone();
    assert!(!e.enabled() && !e.production());
    assert_eq!(
        (e.max_rows(), e.max_bytes(), e.quota_bytes(), e.keep_hours()),
        (1_000_000, 256 << 20, 1 << 30, 24)
    );
    assert_eq!(e.dir(), None);
}

#[test]
fn every_field_reads_and_unknown_ones_are_ignored() {
    let (_d, p) = load(
        json!({"export": {"enabled": true, "production": true, "max_rows": 5, "max_bytes": 2097152,
        "quota_bytes": 4194304, "keep_hours": 2, "dir": "/srv/x", "later": 1}}),
    );
    let e = ws(&p).export().clone();
    assert!(e.enabled() && e.production());
    assert_eq!(
        (e.max_rows(), e.max_bytes(), e.quota_bytes(), e.keep_hours()),
        (5, 2 << 20, 4 << 20, 2)
    );
    assert_eq!(e.dir(), Some(Path::new("/srv/x")));
}

#[test]
fn values_clamp_into_the_floor_and_the_hard_maximum() {
    let (_d, p) =
        load(json!({"export": {"max_rows": 0, "max_bytes": 1, "quota_bytes": 1, "keep_hours": 0}}));
    let e = ws(&p).export().clone();
    assert_eq!(
        (e.max_rows(), e.max_bytes(), e.quota_bytes(), e.keep_hours()),
        (1, 1 << 20, 1 << 20, 1)
    );
    let (_d, p) = load(
        json!({"export": {"max_rows": 99_999_999_999u64, "max_bytes": 1u64 << 40,
        "quota_bytes": 1u64 << 40, "keep_hours": 1000}}),
    );
    let e = ws(&p).export().clone();
    assert_eq!(
        (e.max_rows(), e.max_bytes(), e.quota_bytes(), e.keep_hours()),
        (10_000_000, 1 << 30, 10 << 30, 168)
    );
    let (_d, p) = load(json!({"export": {"max_bytes": 512 << 20, "quota_bytes": 300 << 20}}));
    assert_eq!(
        ws(&p).export().quota_bytes(),
        512 << 20,
        "the quota is never below max_bytes"
    );
}

#[test]
fn a_malformed_section_turns_export_off_and_leaves_tuning_as_it_reads() {
    for bad in [
        json!({"enabled": "yes", "max_rows": 5}),
        json!(7),
        json!({"dir": 3, "enabled": true}),
    ] {
        let (_d, p) = load(
            json!({"enabled": true, "export": bad, "limits": {"max_rows": {"ceiling": 2000}}}),
        );
        let w = ws(&p);
        assert!(!w.export().enabled(), "{bad}");
        assert_eq!(w.export().max_rows(), 1_000_000, "{bad}");
        assert!(w.enabled(), "tuning stays on: {bad}");
        assert_eq!(w.ceiling(Limit::MaxRows), Some(2000), "{bad}");
    }
}

#[test]
fn an_edit_leaves_the_section_as_the_file_has_it() {
    let edit = |dir: &tempfile::TempDir, seen: &WorkspacePolicy, edit| -> Value {
        let path = dir.path().join("ai_policy.json");
        edit_ai_policy(&path, Path::new(WS), seen, edit).unwrap();
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
    };
    let odd = json!({"enabled": "yes", "later": [1, 2]});
    let (dir, p) = load(json!({"enabled": true, "export": odd.clone()}));
    let saved = edit(&dir, &ws(&p), PolicyEdit::Enabled(false));
    assert_eq!(saved["workspaces"][WS]["export"], odd);
    // A settings change elsewhere in the workspace keeps a good section too.
    let good = json!({"enabled": true, "max_rows": 7});
    let (dir, p) = load(json!({"export": good.clone()}));
    let saved = edit(&dir, &ws(&p), PolicyEdit::Enabled(true));
    assert_eq!(saved["workspaces"][WS]["export"], good);
    // No section read, none written.
    let (dir, p) = load(json!({}));
    let saved = edit(&dir, &ws(&p), PolicyEdit::Enabled(true));
    assert!(saved["workspaces"][WS].get("export").is_none(), "{saved}");
}

#[test]
fn only_a_section_that_does_not_parse_is_malformed() {
    let malformed = |entry: Value| ws(&load(entry).1).export().is_malformed();
    for bad in [
        json!({"keep_hours": "168"}),
        json!({"keep_hours": -1}),
        json!({"keep_hours": 1.5}),
        json!({"enabled": "yes", "keep_hours": 168}),
        json!({"dir": 3}),
        json!(7),
        json!([]),
    ] {
        assert!(malformed(json!({"export": bad})), "{bad}");
    }
    for good in [
        Value::Null,
        json!({}),
        json!({"keep_hours": null, "later": 1}),
        json!({"keep_hours": 1000}),
        json!({"enabled": true, "keep_hours": 2}),
    ] {
        assert!(!malformed(json!({"export": good})), "{good}");
    }
    assert!(!malformed(json!({"enabled": true})), "no section");
    assert!(!WorkspacePolicy::default().export().is_malformed());
}

#[test]
fn a_list_in_place_of_the_section_turns_nothing_on() {
    let (_d, p) = load(json!({"export": [true, true]}));
    assert!(!ws(&p).export().enabled());
}
