//! The policy's writer: what it refuses, and that it changes one leaf of the file's own JSON.
use super::*;
use serde_json::{Value, json};

const WS: &str = "/work/shop";
const NAME: &str = "ai_policy.json";

struct Fx {
    dir: tempfile::TempDir,
}

impl Fx {
    fn new() -> Fx {
        Fx {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    /// A file whose entry for `WS` is `entry`.
    fn with(entry: Value) -> Fx {
        let f = Fx::new();
        f.put(&json!({"v": 1, "workspaces": {WS: entry}}).to_string());
        f
    }
    fn path(&self) -> PathBuf {
        self.dir.path().join(NAME)
    }
    fn put(&self, text: &str) {
        std::fs::write(self.path(), text).unwrap();
    }
    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
    fn raw(&self) -> Value {
        serde_json::from_str(&self.text()).unwrap()
    }
    fn now(&self) -> WorkspacePolicy {
        AiTuningPolicy::read(&self.path())
            .unwrap()
            .workspace(Path::new(WS))
    }
    fn edit(
        &self,
        seen: &WorkspacePolicy,
        edit: PolicyEdit,
    ) -> Result<WorkspacePolicy, EditPolicyError> {
        edit_ai_policy(&self.path(), Path::new(WS), seen, edit)
    }
    /// Asserts that `edit` is refused as changed and that no byte of the file is.
    fn refused(&self, seen: &WorkspacePolicy, edit: PolicyEdit) {
        let before = self.text();
        let got = self.edit(seen, edit);
        assert!(
            matches!(got, Err(EditPolicyError::Changed)),
            "{edit:?}: {got:?}"
        );
        assert_eq!(self.text(), before, "{edit:?}");
    }
}

fn seen(edits: &[PolicyEdit]) -> WorkspacePolicy {
    (edits.iter()).fold(WorkspacePolicy::default(), |w, &e| w.with(e))
}

fn max_rows(n: u64) -> PolicyEdit {
    PolicyEdit::Ceiling(Limit::MaxRows, n)
}

#[test]
fn an_edit_changes_one_leaf_and_every_other_field_survives() {
    let entry = json!({
        "later": {"a": [1]}, "reset_at": 7, "export": {"enabled": "odd", "x": 1},
        "limits": {"new_limit": {"locked": true},
            "max_rows": {"why": "y", "ceiling": 1500},
            "byte_budget": {"ceiling": 9_999_999}}});
    let file = json!({"future": {"deny": true}, "v": 1, "workspaces": {
        "/other": {"enabled": true, "note": "n", "limits": {"cell_cut": {"locked": true}}},
        WS: entry}});
    for (edit, at, value) in [
        (PolicyEdit::Enabled(true), "/enabled", json!(true)),
        (max_rows(2000), "/limits/max_rows/ceiling", json!(2000)),
        (
            PolicyEdit::Locked(Limit::MaxRows, true),
            "/limits/max_rows/locked",
            json!(true),
        ),
        (PolicyEdit::ResetAt(9), "/reset_at", json!(9)),
    ] {
        let f = Fx::new();
        f.put(&file.to_string());
        let saved = f.edit(&f.now(), edit).expect("saves");
        assert_eq!(saved, f.now(), "{edit:?}: returns what the file says");
        // Taking the one leaf back out leaves the file as it was.
        let mut raw = f.raw();
        let mine = &mut raw["workspaces"][WS];
        assert_eq!(mine.pointer(at), Some(&value), "{edit:?}");
        let (parent, leaf) = at.rsplit_once('/').unwrap();
        let parent = mine.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        match entry.pointer(at) {
            Some(old) => parent.insert(leaf.to_owned(), old.clone()),
            None => parent.shift_remove(leaf),
        };
        assert_eq!(raw, file, "{edit:?}");
    }
}

#[test]
fn an_edit_of_a_missing_file_or_entry_writes_only_its_leaf() {
    let f = Fx::new();
    let path = f.dir.path().join("config/dbento").join(NAME);
    let edit = PolicyEdit::Locked(Limit::Timeout, true);
    let saved = edit_ai_policy(&path, Path::new(WS), &WorkspacePolicy::default(), edit).unwrap();
    assert!(saved.locked(Limit::Timeout) && !saved.enabled());
    let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mine = json!({"limits": {"timeout": {"locked": true}}});
    assert_eq!(raw, json!({"v": 1, "workspaces": {WS: mine}}));
    let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, [NAME], "no temporary file left");
    // A `null` limit reads as a missing one, and nothing it held is lost.
    let f = Fx::with(json!({"limits": {"max_rows": null}}));
    f.edit(&f.now(), PolicyEdit::Locked(Limit::MaxRows, true))
        .unwrap();
    assert_eq!(
        f.raw()["workspaces"][WS],
        json!({"limits": {"max_rows": {"locked": true}}})
    );
}

#[test]
fn a_loosening_is_refused_when_that_field_is_not_what_was_seen() {
    let f = Fx::with(json!({"limits": {"max_rows": {"ceiling": 1000}}}));
    f.refused(&seen(&[max_rows(3000)]), max_rows(2000));
    // Even when the page showed something tighter than the file holds now.
    let f = Fx::with(json!({"limits": {"max_rows": {"ceiling": 2000}}}));
    f.refused(&seen(&[max_rows(1500)]), max_rows(3000));
    let f = Fx::with(json!({"limits": {"cell_cut": {"locked": true}}}));
    f.refused(&seen(&[]), PolicyEdit::Locked(Limit::CellCut, false));
}

#[test]
fn a_loosening_is_refused_when_another_field_is_looser_than_seen() {
    let on = PolicyEdit::Enabled(true);
    let lock = PolicyEdit::Locked(Limit::CellCut, true);
    for (entry, saw) in [
        (json!({"limits": {"max_rows": {"ceiling": 5000}}}), vec![]),
        (json!({}), vec![lock]),
        (json!({"reset_at": 5}), vec![PolicyEdit::ResetAt(6)]),
    ] {
        let f = Fx::with(entry);
        f.refused(&seen(&saw), on);
    }
    // Tuning was turned on elsewhere, and this page still shows it off.
    let f = Fx::with(json!({"enabled": true}));
    f.refused(&seen(&[]), max_rows(2000));
}

#[test]
fn a_loosening_lands_when_the_rest_only_got_tighter() {
    let f = Fx::with(json!({"reset_at": 9, "limits": {"cell_cut": {"locked": true}}}));
    let saved = f.edit(&seen(&[]), PolicyEdit::Enabled(true)).unwrap();
    assert!(saved.enabled() && saved.locked(Limit::CellCut));
    assert_eq!(saved.reset_at(), 9);
}

#[test]
fn a_tightening_always_lands() {
    let f = Fx::with(json!({"enabled": true, "limits": {
        "max_rows": {"ceiling": 5000}, "cell_cut": {"ceiling": 9000}}}));
    let stale = seen(&[]);
    f.edit(&stale, max_rows(2000)).unwrap();
    f.edit(&stale, PolicyEdit::Locked(Limit::CellCut, true))
        .unwrap();
    let saved = f.edit(&stale, PolicyEdit::Enabled(false)).unwrap();
    assert!(!saved.enabled() && saved.locked(Limit::CellCut));
    assert_eq!(saved.ceiling(Limit::MaxRows), Some(2000));
    assert_eq!(saved.ceiling(Limit::CellCut), Some(9000));
}

#[test]
fn an_edit_to_what_the_file_already_says_writes_nothing() {
    let f = Fx::with(json!({"enabled": true, "limits": {"max_rows": {"ceiling": 99_999}}}));
    let before = f.text();
    let stale = seen(&[]);
    for edit in [
        PolicyEdit::Enabled(true),
        max_rows(5000),
        max_rows(6000),
        PolicyEdit::Locked(Limit::CellCut, false),
        PolicyEdit::Ceiling(Limit::Timeout, 5),
        PolicyEdit::ResetAt(0),
    ] {
        assert_eq!(f.edit(&stale, edit).unwrap(), f.now(), "{edit:?}");
        assert_eq!(f.text(), before, "{edit:?}");
    }
    let f = Fx::new();
    f.edit(&stale, max_rows(1000)).unwrap();
    assert!(!f.path().exists(), "today's value needs no file");
}

#[test]
fn a_reset_never_goes_back() {
    let f = Fx::with(json!({"reset_at": 500}));
    let before = f.text();
    let saved = f.edit(&seen(&[]), PolicyEdit::ResetAt(400)).unwrap();
    assert_eq!(saved.reset_at(), 500);
    assert_eq!(f.text(), before);
    let saved = f.edit(&seen(&[]), PolicyEdit::ResetAt(600)).unwrap();
    assert_eq!(saved.reset_at(), 600);
}

#[test]
fn a_deleted_file_can_be_tightened_but_not_loosened_past_what_was_seen() {
    let f = Fx::new();
    let saw = seen(&[
        PolicyEdit::Locked(Limit::MaxRows, true),
        PolicyEdit::ResetAt(5),
    ]);
    let got = f.edit(&saw, PolicyEdit::Enabled(true));
    assert!(matches!(got, Err(EditPolicyError::Changed)), "{got:?}");
    assert!(!f.path().exists());
    let saved = f
        .edit(&saw, PolicyEdit::Locked(Limit::CellCut, true))
        .unwrap();
    assert!(saved.locked(Limit::CellCut));
}

#[test]
fn a_file_that_cannot_be_read_refuses_every_edit() {
    let on = json!({"enabled": true});
    let mistyped = json!({"limits": {"max_rows": {"locked": "no"}}});
    for text in [
        "{\"v\":1,".to_owned(),
        json!({"v": 2, "workspaces": {WS: on}}).to_string(),
        json!({"workspaces": {WS: on}}).to_string(),
        json!({"v": 1, "workspaces": {WS: mistyped}}).to_string(),
        json!({"v": 1, "workspaces": {WS: {"limits": 3}}}).to_string(),
        json!({"v": 1, "workspaces": {"/other": {"enabled": "yes"}, WS: on}}).to_string(),
    ] {
        refused_unread(&text, &[max_rows(1000), PolicyEdit::ResetAt(9)]);
    }
}

// Lists read as the same settings by position, but have no place for a named leaf.
#[test]
fn a_list_where_the_leaf_belongs_is_refused_and_not_replaced() {
    let edits = [
        PolicyEdit::Locked(Limit::MaxRows, false),
        PolicyEdit::Ceiling(Limit::MaxRows, 1200),
    ];
    let on = json!({"limits": {"max_rows": {"ceiling": 1500, "locked": true}}});
    refused_unread(&json!([1, {WS: on}]).to_string(), &edits);
    let limits = on["limits"].clone();
    for entry in [
        json!([true, 0, limits, null]),
        json!({"limits": [null, {"ceiling": 1500, "locked": true}, null, null, null]}),
        json!({"limits": {"max_rows": [1500, true]}}),
    ] {
        let text = json!({"v": 1, "workspaces": {WS: entry}}).to_string();
        refused_unread(&text, &edits);
    }
}

/// Asserts that each edit of a file holding `text` is refused, whatever was seen, and that the
/// file keeps its bytes.
fn refused_unread(text: &str, edits: &[PolicyEdit]) {
    let f = Fx::new();
    f.put(text);
    let seen = AiTuningPolicy::load(&f.path()).workspace(Path::new(WS));
    for &edit in edits {
        let got = f.edit(&seen, edit);
        assert!(
            matches!(got, Err(EditPolicyError::Read(_))),
            "{text} {edit:?}: {got:?}"
        );
        assert_eq!(f.text(), text, "{edit:?}");
    }
}

#[test]
fn a_file_the_reader_would_refuse_is_never_written() {
    // Small enough to read as it is, but over the limit once it is written out indented.
    let list = vec![0; 300_000];
    let f = Fx::with(json!({"enabled": true, "later": list}));
    let before = f.text();
    let got = f.edit(&f.now(), PolicyEdit::Locked(Limit::MaxRows, true));
    assert!(
        matches!(
            got,
            Err(EditPolicyError::Read(ReadPolicyError::TooLarge { .. }))
        ),
        "{got:?}"
    );
    assert!(f.text() == before, "not a byte written");
}

#[test]
fn a_save_lands_while_a_reader_has_the_file_open() {
    let f = Fx::with(json!({}));
    // As the MCP server opens it for each call.
    let reader = open_no_block(&f.path(), true).unwrap().expect("a file");
    let edit = PolicyEdit::Locked(Limit::MaxRows, true);
    f.edit(&f.now(), edit).expect("saves over an open file");
    assert!(f.now().locked(Limit::MaxRows));
    drop(reader);
    assert!(f.now().locked(Limit::MaxRows));
}

#[test]
fn a_save_that_cannot_make_its_folder_names_the_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let path = dir.path().join("sub").join("gone").join(NAME);
    let edit = PolicyEdit::Locked(Limit::MaxRows, true);
    std::fs::write(dir.path().join("sub/gone"), "").unwrap();
    let got = edit_ai_policy(&path, Path::new(WS), &WorkspacePolicy::default(), edit);
    // Opening under a file is an error on Unix and a missing file on Windows.
    match got {
        Err(
            EditPolicyError::Save { path: p, .. }
            | EditPolicyError::Read(ReadPolicyError::Io { path: p, .. }),
        ) => {
            assert_eq!(p, path)
        }
        other => panic!("{other:?}"),
    }
}
