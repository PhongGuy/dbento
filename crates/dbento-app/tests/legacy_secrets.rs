//! A password a development build saved without a pin stays where it is until a person moves it,
//! whatever the session in the state file says.
use crate::support::{self, fixture, label_of, present, wait_real};
use dbento_app::app::AppPaths;
use dbento_app::launch::Target;
use dbento_app::persist::save_json;
use dbento_core::{MemoryStore, Secret, SecretError, SecretKey, SecretStore, seen_text};
use gpui_kit::{AnyWindowHandle, TestAppContext};
use serde_json::{Value, json};
use std::sync::Arc;

struct Up {
    fx: support::Fx,
    files: tempfile::TempDir,
    win: AnyWindowHandle,
    store: Arc<dyn SecretStore>,
}

impl Up {
    /// The state file as it stands on disk, unread by the app's own types.
    fn saved(&self) -> Value {
        let text = std::fs::read_to_string(AppPaths::in_dir(self.files.path()).state);
        text.ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }
    /// The session on disk once a save of the open tabs reached it.
    fn session_with_tabs(&self) -> Option<Value> {
        let session = self.saved()["sessions"][0].clone();
        let tabs = session["tabs"].as_array().is_some_and(|t| !t.is_empty());
        tabs.then_some(session)
    }
    fn holds(&self, k: &SecretKey) -> bool {
        self.store.get(k).is_ok_and(|s| s.is_some())
    }
    fn legacy(&self, name: &str) -> SecretKey {
        SecretKey::legacy_password(self.fx.ws.dir(), name)
    }
    /// The pinned key for `name` as the file declares it now.
    fn pinned(&self, name: &str) -> SecretKey {
        let dir = self.fx.ws.dir();
        SecretKey::password(dir, name, &support::pin_of(dir, name))
    }
}

/// A memory keychain holding a legacy password for `name`.
fn with_legacy(fx: &support::Fx, name: &str) -> Arc<dyn SecretStore> {
    let store = MemoryStore::new();
    let legacy = SecretKey::legacy_password(fx.ws.dir(), name);
    store.set(&legacy, &Secret::new("x")).unwrap();
    Arc::new(store)
}

/// A session without a `pin_epoch`, its `seen` from the fixture's file.
fn old_session(fx: &support::Fx, tabs: Value) -> Value {
    let active = if tabs.as_array().is_some_and(|t| !t.is_empty()) {
        json!(0)
    } else {
        Value::Null
    };
    json!({
        "workspace": fx.ws.dir(),
        "tabs": tabs,
        "active": active,
        "collapsed": [],
        "seen": seen_text(&fx.ws).unwrap(),
    })
}

/// Every call fails as a missing keychain does.
struct NoKeychain;
fn gone() -> SecretError {
    SecretError::Unavailable {
        message: "no keychain".into(),
    }
}
impl SecretStore for NoKeychain {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        Err(gone())
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(gone())
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Err(gone())
    }
}

/// The app started on `fx` over `store`, with `session` as the state file's only session.
fn up(
    cx: &mut TestAppContext,
    fx: support::Fx,
    session: Option<Value>,
    store: Arc<dyn SecretStore>,
) -> Up {
    support::init(cx);
    support::init_tokio(cx);
    let files = tempfile::tempdir().unwrap();
    if let Some(session) = session {
        let state = json!({ "sessions": [session] });
        save_json(&AppPaths::in_dir(files.path()).state, &state).unwrap();
    }
    let mut services = support::services(files.path());
    services.store = Arc::clone(&store);
    let (win, _shell) =
        support::start(cx, services, Some(Target::Workspace(fx.dir.path().into()))).unwrap();
    present(cx, win, "connection-list");
    Up {
        fx,
        files,
        win,
        store,
    }
}

#[gpui_kit::test]
fn a_filled_baseline_is_gone_after_the_next_save(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let mut session = old_session(&fx, json!([]));
    session["pin_epoch"] = json!(1);
    session["legacy_baseline"] = session["seen"].clone();
    let u = up(cx, fx, Some(session), Arc::new(NoKeychain));
    support::open_connection_row(cx, u.win, "lite");
    wait_real(cx, "the session's save", |_| {
        u.session_with_tabs().is_some()
    });
    let saved = u.session_with_tabs().unwrap();
    assert_eq!(saved.get("legacy_baseline"), None);
}

#[gpui_kit::test]
fn a_session_of_epoch_zero_moves_no_password(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let store = with_legacy(&fx, "nopg");
    let session = old_session(&fx, json!([{ "connection": "nopg", "draft": "d0" }]));
    let u = up(cx, fx, Some(session), store);
    // The restored tab has read the keychain by the time it says why it cannot connect.
    wait_real(cx, "the restored tab's connect", |cx| {
        label_of(cx, u.win, "connect-error-message").is_some()
    });
    assert!(u.holds(&u.legacy("nopg")), "the legacy entry stays");
    assert!(!u.holds(&u.pinned("nopg")), "nothing was pinned");
}

#[gpui_kit::test]
fn a_session_the_new_app_wrote_never_migrates(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let store = with_legacy(&fx, "nopg");
    let mut session = old_session(&fx, json!([]));
    session["pin_epoch"] = json!(1);
    let u = up(cx, fx, Some(session), store);
    wait_real(cx, "the open's state write", |_| {
        !u.saved()["last_workspace"].is_null()
    });
    assert!(
        u.holds(&u.legacy("nopg")),
        "no pre-upgrade evidence, so the legacy entry stays"
    );
    assert!(!u.holds(&u.pinned("nopg")), "nothing was pinned");
}

#[gpui_kit::test]
fn every_save_writes_pin_epoch_one(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let session = old_session(&fx, json!([]));
    let u = up(cx, fx, Some(session), Arc::new(MemoryStore::new()));
    support::open_connection_row(cx, u.win, "lite");
    wait_real(cx, "the session's save", |_| {
        u.session_with_tabs().is_some()
    });
    assert_eq!(u.session_with_tabs().unwrap()["pin_epoch"], json!(1));
}
