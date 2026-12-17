//! Writing keymap.json for the recorder: order and unknown entries kept, broken files left
//! alone, links followed, permissions kept.
use dbento_app::user_keymap::{KeymapEdit, KeymapWriteError, edit_file};
use serde_json::{Value, json};
use std::path::Path;

fn set(id: &str, keys: &[&str]) -> KeymapEdit {
    KeymapEdit::Set {
        id: id.into(),
        keys: keys.iter().map(|k| k.to_string()).collect(),
    }
}
fn reset(id: &str) -> KeymapEdit {
    KeymapEdit::Reset { id: id.into() }
}
fn value(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}
fn order(p: &Path) -> Vec<String> {
    value(p).as_object().unwrap().keys().cloned().collect()
}

#[test]
fn a_missing_file_and_folder_are_created_pretty_with_a_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("keymap.json");
    edit_file(&path, &set("tabs.new", &["f9"])).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\n  \"tabs.new\": [\n    \"f9\"\n  ]\n}\n"
    );
}

#[test]
fn set_replaces_in_place_appends_new_and_keeps_unknown_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    std::fs::write(&path, r#"{"b.x": ["f1"], "tabs.new": ["f2"], "nope.z": 3}"#).unwrap();
    edit_file(&path, &set("tabs.new", &["f9"])).unwrap();
    assert_eq!(order(&path), ["b.x", "tabs.new", "nope.z"]);
    assert_eq!(
        value(&path),
        json!({"b.x": ["f1"], "tabs.new": ["f9"], "nope.z": 3})
    );
    edit_file(&path, &set("tabs.close", &[])).unwrap();
    assert_eq!(order(&path), ["b.x", "tabs.new", "nope.z", "tabs.close"]);
    assert_eq!(value(&path)["tabs.close"], json!([]), "empty keys unbind");
}

#[test]
fn reset_removes_the_entry_and_keeps_the_rest_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    std::fs::write(&path, r#"{"a.a": [], "b.b": [], "c.c": [], "d.d": []}"#).unwrap();
    edit_file(&path, &reset("b.b")).unwrap();
    assert_eq!(order(&path), ["a.a", "c.c", "d.d"]);
}

#[test]
fn a_repeated_key_collapses_to_its_last_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    std::fs::write(
        &path,
        r#"{"tabs.new": ["f1"], "a.b": [], "tabs.new": ["f2"]}"#,
    )
    .unwrap();
    edit_file(&path, &set("a.b", &["f3"])).unwrap();
    assert_eq!(value(&path), json!({"tabs.new": ["f2"], "a.b": ["f3"]}));
}

#[test]
fn broken_json_is_refused_and_left_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    let text = "{\"tabs.new\": [\"f9\"],, // secret-ish\n";
    std::fs::write(&path, text).unwrap();
    let err = edit_file(&path, &set("tabs.new", &["f1"])).unwrap_err();
    assert!(
        matches!(err, KeymapWriteError::Unparseable { .. }),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
    let says = err.to_string();
    assert!(
        says.contains("keymap.json") && !says.contains("secret"),
        "{says}"
    );
}

#[test]
fn a_non_object_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    std::fs::write(&path, "[1, 2]").unwrap();
    assert_eq!(
        edit_file(&path, &reset("x.y")),
        Err(KeymapWriteError::NotAnObject)
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[1, 2]");
}

#[cfg(unix)]
#[test]
fn a_symlink_is_written_through_and_stays_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("dots").join("keymap.json");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "{}").unwrap();
    let link = dir.path().join("keymap.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    edit_file(&link, &set("tabs.new", &["f9"])).unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(value(&real), json!({"tabs.new": ["f9"]}));
}

#[cfg(unix)]
#[test]
fn a_dangling_link_is_refused_and_nothing_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone.json");
    let link = dir.path().join("keymap.json");
    std::os::unix::fs::symlink(&gone, &link).unwrap();
    let err = edit_file(&link, &set("tabs.new", &["f9"])).unwrap_err();
    assert!(matches!(err, KeymapWriteError::Io(_)), "{err:?}");
    assert!(!gone.exists());
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn an_existing_file_keeps_its_permissions_and_a_new_one_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keymap.json");
    std::fs::write(&path, "{}").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    edit_file(&path, &set("tabs.new", &["f9"])).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o644);
    let fresh = dir.path().join("new").join("keymap.json");
    edit_file(&fresh, &set("tabs.new", &["f9"])).unwrap();
    assert_eq!(mode(&fresh), 0o600);
}
