//! A login an older app left in the state file is gone after one start, whatever is opened, and
//! nothing else in the file goes with it. Every check reads the file's bytes, since loading it as
//! the app does would clean them first.
use crate::support::{self, services, started};
use dbento_app::app::AppPaths;
use gpui_kit::TestAppContext;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The password typed after a user's `:`.
const TYPED: &str = "Hk4pQ9zr";

fn list(user: &str) -> String {
    format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"{user}\"\n"
    )
}

fn with_login() -> String {
    list(&format!("u:{TYPED}"))
}

/// A folder's session as an older app saved it, with `seen` as its connection list.
fn session(folder: &str, seen: impl Into<Value>) -> Value {
    json!({
        "workspace": folder,
        "tabs": [],
        "active": null,
        "collapsed": ["team"],
        "seen": seen.into(),
        "pin_epoch": 1,
    })
}

/// A folder of the app's own files, holding `state` as its state.json.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn with(state: &str) -> Files {
        let files = Files {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::write(files.state(), state).unwrap();
        files
    }
    fn state(&self) -> PathBuf {
        AppPaths::in_dir(self.dir.path()).state
    }
    fn bad(&self) -> PathBuf {
        self.state().with_file_name("state.json.bad")
    }
    /// Starts the app on the welcome screen and lets its writes land.
    fn start(&self, cx: &mut TestAppContext) {
        support::init(cx);
        support::init_tokio(cx);
        support::start(cx, services(self.dir.path()), None).unwrap();
        cx.run_until_parked();
    }
    fn text(&self) -> String {
        read(&self.state())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.text()).unwrap()
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[gpui_kit::test]
fn other_folders_sessions_are_cleaned_from_the_welcome_screen(cx: &mut TestAppContext) {
    let state = json!({
        "sidebar_width": 321.0,
        "sessions": [session("/w/a", with_login()), session("/w/b", with_login())],
        "file_sessions": [session("/w/c", with_login())],
    });
    let files = Files::with(&state.to_string());
    files.start(cx);
    let text = files.text();
    assert!(!text.contains(TYPED), "{text}");
    assert_eq!(text.matches("(withheld)").count(), 3, "{text}");
    let saved = files.json();
    assert_eq!(saved["sidebar_width"], json!(321.0));
    assert_eq!(saved["sessions"][1]["workspace"], json!("/w/b"));
}

#[gpui_kit::test]
fn a_filled_baseline_is_cleaned_from_the_welcome_screen(cx: &mut TestAppContext) {
    let mut old = session("/w/a", list("u"));
    old["legacy_baseline"] = json!(with_login());
    let files = Files::with(&json!({ "sessions": [old] }).to_string());
    files.start(cx);
    let text = files.text();
    assert!(
        !text.contains(TYPED) && !text.contains("legacy_baseline"),
        "{text}"
    );
    assert_eq!(files.json()["sessions"][0]["pin_epoch"], json!(1));
}

#[gpui_kit::test]
fn an_old_bad_file_goes_once_the_state_loads(cx: &mut TestAppContext) {
    let files = Files::with("{}");
    std::fs::write(files.bad(), with_login()).unwrap();
    files.start(cx);
    assert!(!files.bad().exists());
    assert!(files.state().exists());
}

#[gpui_kit::test]
fn a_bad_file_made_at_this_start_stays(cx: &mut TestAppContext) {
    let files = Files::with("not json");
    files.start(cx);
    assert_eq!(read(&files.bad()), "not json");
}

#[gpui_kit::test]
fn a_bad_file_the_start_write_makes_stays(cx: &mut TestAppContext) {
    let files = Files::with("{}");
    std::fs::write(files.bad(), "older").unwrap();
    support::init(cx);
    support::init_tokio(cx);
    let opening = cx.update(|cx| dbento_app::app::start(services(files.dir.path()), None, cx));
    // Damaged by another program between the start's read and its write.
    std::fs::write(files.state(), "not json").unwrap();
    cx.run_until_parked();
    drop(opening);
    assert_eq!(read(&files.bad()), "not json");
    assert!(files.json().is_object(), "the write went on with defaults");
}

#[gpui_kit::test]
fn a_first_start_writes_no_state_file(cx: &mut TestAppContext) {
    let files = Files {
        dir: tempfile::tempdir().unwrap(),
    };
    files.start(cx);
    assert!(!files.state().exists());
}

#[gpui_kit::test]
fn an_unreadable_list_leaves_the_rest_of_the_state(cx: &mut TestAppContext) {
    let not_toml = format!("dbento = 1\n[connections.\n# {TYPED}");
    let state = json!({
        "sidebar_width": 321.0,
        "sessions": [
            session("/w/a", not_toml),
            session("/w/b", 7),
            session("/w/c", json!({ "text": TYPED })),
            session("/w/d", list("u")),
        ],
    });
    let files = Files::with(&state.to_string());
    files.start(cx);
    assert!(!files.bad().exists(), "the file itself is fine");
    let saved = files.json();
    assert_eq!(saved["sidebar_width"], json!(321.0));
    let sessions = saved["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 4);
    for s in &sessions[..3] {
        assert_eq!(s.get("seen"), None, "{s}");
        assert_eq!(s["collapsed"], json!(["team"]));
    }
    assert!(sessions[3]["seen"].is_string());
}

#[gpui_kit::test]
fn a_login_an_older_app_wrote_back_goes_at_the_next_save(cx: &mut TestAppContext) {
    let s = started(cx, &list("u"));
    cx.run_until_parked();
    let state = AppPaths::in_dir(s.files.path()).state;
    let mut saved: Value = serde_json::from_str(&read(&state)).unwrap();
    saved["sessions"]
        .as_array_mut()
        .unwrap()
        .push(session("/w/other", with_login()));
    std::fs::write(&state, saved.to_string()).unwrap();
    s.shell.update(cx, |shell, cx| shell.toggle_history(cx));
    cx.run_until_parked();
    let text = read(&state);
    assert!(
        text.contains("/w/other") && text.contains("(withheld)") && !text.contains(TYPED),
        "{text}"
    );
}

#[gpui_kit::test]
fn a_list_saved_by_a_version_without_the_number_is_cleaned_again(cx: &mut TestAppContext) {
    let files = Files::with(&json!({ "sessions": [session("/w/a", list("u"))] }).to_string());
    files.start(cx);
    let mut saved = files.json();
    let kept = &mut saved["sessions"][0];
    assert_eq!(kept["seen_masked"], json!(1), "this version numbers it");
    // An older version drops the key it does not know and stores the list as it reads it.
    kept.as_object_mut().unwrap().remove("seen_masked");
    kept["seen"] = json!(with_login());
    std::fs::write(files.state(), saved.to_string()).unwrap();
    support::start(cx, services(files.dir.path()), None).unwrap();
    cx.run_until_parked();
    let text = files.text();
    assert!(
        text.contains("(withheld)") && !text.contains(TYPED),
        "{text}"
    );
    assert_eq!(files.json()["sessions"][0]["seen_masked"], json!(1));
}

#[gpui_kit::test]
fn a_list_with_an_unknown_number_is_cleaned_too(cx: &mut TestAppContext) {
    let numbers = [json!(2), json!(0), json!(-1), json!("1"), json!(1.5)];
    let numbered = |number: &Value| {
        let mut s = session("/w/a", with_login());
        s["seen_masked"] = number.clone();
        s
    };
    let sessions: Vec<Value> = numbers.iter().map(numbered).collect();
    let files = Files::with(&json!({ "sessions": sessions }).to_string());
    files.start(cx);
    let text = files.text();
    assert!(!text.contains(TYPED), "{text}");
    assert_eq!(text.matches("(withheld)").count(), numbers.len(), "{text}");
    assert!(!files.bad().exists(), "an odd number fails no file");
}

#[gpui_kit::test]
fn a_list_this_version_cleaned_is_not_read_again(cx: &mut TestAppContext) {
    // A comment would not survive another cleaning.
    let clean = format!("{}# kept\n", list("u"));
    let mut done = session("/w/a", clean.clone());
    done["seen_masked"] = json!(1);
    let files = Files::with(&json!({ "sessions": [done] }).to_string());
    files.start(cx);
    assert_eq!(files.json()["sessions"][0]["seen"], json!(clean));
}
