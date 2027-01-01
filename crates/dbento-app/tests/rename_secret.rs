//! An outside rename carries a connection's saved keychain secrets to its new name.
use crate::support::{self, click_id, label_of, present, wait_real};
use dbento_app::app::{AppPaths, EnvLookup, SavedState};
use dbento_app::launch::Target;
use dbento_app::persist::{load_json, save_json};
use dbento_app::rename_secret::not_moved_text;
use dbento_app::rename_secret::{
    Held, Probe, Probed, RenameKeys, adopt_held, bind_rename_keys, env_lines, env_notice,
    left_behind_text, move_ask, probe, probe_all, rename_keys, stays_line, still_renamed,
    waits_ask, withheld_keys,
};
use dbento_app::shell::Shell;
use dbento_core::{
    Edit, MemoryStore, RenameMatch, Secret, SecretError, SecretKey, SecretRename, SecretStore,
    SshHome, Workspace, closed_renames, secret_renames,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Entity, TestAppContext, Window};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LITE: &str = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/app.db\"\n";
const KEY: &str = "tls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\n";
const SECRET: &str = "Qz7vK9xW";

/// Postgres `name` as `user` on the closed port 127.0.0.1:9 reading `db`, with `extra` lines.
pub(crate) fn pg(name: &str, user: &str, db: &str, extra: &str) -> String {
    format!(
        "\n[connections.{name}]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"{db}\"\nuser = \"{user}\"\n{extra}"
    )
}

/// A workspace at /w holding `lite` and `body`, parsed without touching the disk.
pub(crate) fn at_w(body: &str) -> Workspace {
    let dir = PathBuf::from("/w");
    Workspace::from_text(
        dir.clone(),
        &dir.join("dbento.toml"),
        &format!("{LITE}{body}"),
    )
    .unwrap()
}

/// A store whose reads and writes fail with `get` and `set` while those are set, and which
/// counts its reads.
#[derive(Default)]
pub(crate) struct Broken {
    inner: MemoryStore,
    get: std::sync::Mutex<Option<SecretError>>,
    set: std::sync::Mutex<Option<SecretError>>,
    reads: std::sync::atomic::AtomicUsize,
}
impl Broken {
    fn reading(get: Option<SecretError>) -> Broken {
        Broken {
            get: std::sync::Mutex::new(get),
            ..Broken::default()
        }
    }
    pub(crate) fn set_get(&self, e: Option<SecretError>) {
        *self.get.lock().unwrap() = e;
    }
    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl SecretStore for Broken {
    fn get(&self, k: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match &*self.get.lock().unwrap() {
            Some(e) => Err(e.clone()),
            None => self.inner.get(k),
        }
    }
    fn set(&self, k: &SecretKey, s: &Secret) -> Result<(), SecretError> {
        match &*self.set.lock().unwrap() {
            Some(e) => Err(e.clone()),
            None => self.inner.set(k, s),
        }
    }
    fn delete(&self, k: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(k)
    }
}
fn locked() -> SecretError {
    SecretError::Failed {
        message: "locked".into(),
    }
}
pub(crate) fn unavailable() -> SecretError {
    SecretError::Unavailable {
        message: "no keychain".into(),
    }
}

fn keys_ab(extra: &str) -> dbento_app::rename_secret::RenameKeys {
    let (old, new) = (
        at_w(&pg("a", "x", "x", extra)),
        at_w(&pg("b", "x", "x", extra)),
    );
    rename_keys(&old, &new, &secret_renames(&old, &new)[0], None)
}

/// The password keys `keys_ab(extra)` pairs: `a` pinned in the old file, `b` in the new.
fn passwords_ab(extra: &str) -> (SecretKey, SecretKey) {
    let (old, new) = (
        at_w(&pg("a", "x", "x", extra)),
        at_w(&pg("b", "x", "x", extra)),
    );
    (
        old.secret_target("a").unwrap(),
        new.secret_target("b").unwrap(),
    )
}

#[test]
fn rename_keys_name_each_slot_both_sides_use() {
    let keys = keys_ab(KEY);
    assert_eq!(keys.password, Some(passwords_ab(KEY)));
    assert_eq!(
        keys.passphrase,
        Some((
            SecretKey::key_passphrase("/w", "a"),
            SecretKey::key_passphrase("/w", "b")
        ))
    );
    assert_eq!(keys_ab("").passphrase, None);
}

#[test]
fn probe_sees_which_slots_hold_and_adopt_moves_only_those() {
    let keys = keys_ab(KEY);
    let (pw_a, pw_b) = passwords_ab(KEY);
    let store = MemoryStore::new();
    store.set(&pw_a, &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert_eq!(
        held,
        Held {
            password: true,
            ..Held::default()
        }
    );
    assert!(held.movable());
    adopt_held(&store, &keys, held).unwrap();
    assert!(store.get(&pw_b).unwrap().is_some());
    assert!(store.get(&pw_a).unwrap().is_none());
    assert!(
        store
            .get(&SecretKey::key_passphrase("/w", "b"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_slot_already_filled_under_the_new_name_is_not_movable() {
    let keys = keys_ab("");
    let (pw_a, pw_b) = passwords_ab("");
    let store = MemoryStore::new();
    store.set(&pw_a, &Secret::new(SECRET)).unwrap();
    store.set(&pw_b, &Secret::new("typed")).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert_eq!(
        held,
        Held {
            password: true,
            password_taken: true,
            ..Held::default()
        }
    );
    assert!(!held.movable());
}

#[test]
fn an_unavailable_keychain_and_a_failing_one_are_errors() {
    let keys = keys_ab(KEY);
    let gone = Broken::reading(Some(unavailable()));
    assert!(matches!(
        probe(&gone, &keys),
        Err(SecretError::Unavailable { .. })
    ));
    let failing = Broken::reading(Some(locked()));
    assert!(probe(&failing, &keys).is_err());
}

pub(crate) fn memory() -> Arc<dyn SecretStore> {
    Arc::new(MemoryStore::new())
}

pub(crate) fn no_env() -> EnvLookup {
    Arc::new(|_| None)
}

/// An exact rename of `zw` (sorted after every name under test) rides along in an edit, so
/// its move is the positive sign that the reload's renames were all handled.
fn zw(name: &str) -> String {
    pg(name, "w", "x", "")
}

pub(crate) struct App {
    dir: PathBuf,
    _fx: support::Fx,
    _files: tempfile::TempDir,
    pub(crate) win: AnyWindowHandle,
    pub(crate) shell: Entity<dbento_app::shell::Shell>,
    store: Arc<dyn SecretStore>,
    pins: std::cell::RefCell<std::collections::HashMap<String, dbento_core::SecretPin>>,
}

impl App {
    /// The password key for `name`: pinned to `name`'s config while the file declares it,
    /// else to the pin last seen for it, so an old name keeps the pin it was saved under.
    pub(crate) fn password(&self, name: &str) -> SecretKey {
        let declared = dbento_core::Workspace::open(&self.dir)
            .ok()
            .and_then(|ws| ws.declared(name).map(|c| c.secret_pin()));
        let pin = match declared {
            Some(pin) => {
                self.pins.borrow_mut().insert(name.to_owned(), pin.clone());
                pin
            }
            None => self.pins.borrow().get(name).cloned().unwrap_or_else(|| {
                panic!("{name} was never declared; use password_as(name, pin_from)")
            }),
        };
        SecretKey::password(&self.dir, name, &pin)
    }
    /// The password key for `name` pinned to `pin_from`'s current config, for a name the
    /// file does not declare yet (a secret seeded ahead of an outside rename).
    fn password_as(&self, name: &str, pin_from: &str) -> SecretKey {
        SecretKey::password(&self.dir, name, &support::pin_of(&self.dir, pin_from))
    }
    fn passphrase(&self, name: &str) -> SecretKey {
        SecretKey::key_passphrase(&self.dir, name)
    }
    pub(crate) fn holds(&self, k: &SecretKey) -> bool {
        self.store.get(k).unwrap().is_some()
    }
    pub(crate) fn save(&self, k: &SecretKey) {
        self.store.set(k, &Secret::new(SECRET)).unwrap();
    }
    /// Runs the reload a watcher event would, and lets it finish.
    fn reload(&self, cx: &mut TestAppContext) {
        let shell = self.shell.clone();
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.workspace_files_changed(w, cx))
        })
        .unwrap();
        support::settle_reload(cx, &self.shell);
    }
    /// Rewrites dbento.toml as `lite` then `body` from outside the app, then reloads.
    pub(crate) fn outside(&self, cx: &mut TestAppContext, body: &str) {
        std::fs::write(self.dir.join("dbento.toml"), format!("{LITE}{body}")).unwrap();
        self.reload(cx);
    }
    /// Waits for the ride-along `zw` -> `zw2` move.
    fn witnessed(&self, cx: &mut TestAppContext) {
        wait_real(cx, "the ride-along move", |_| {
            self.holds(&self.password("zw2"))
        });
    }
}

/// The app on a workspace of `lite` and `body` over `store` and `env`, with no tab open; a
/// `zw` in `body` gets a saved password.
pub(crate) fn app(
    cx: &mut TestAppContext,
    body: &str,
    store: Arc<dyn SecretStore>,
    env: EnvLookup,
) -> App {
    app_in(cx, body, store, env, false)
}

/// [`app`], with secrets kept in memory for lack of a keychain when `in_memory`.
fn app_in(
    cx: &mut TestAppContext,
    body: &str,
    store: Arc<dyn SecretStore>,
    env: EnvLookup,
    in_memory: bool,
) -> App {
    support::init(cx);
    support::init_tokio(cx);
    let fx = support::fixture("", "");
    let dir = fx.ws.dir().to_path_buf();
    std::fs::write(dir.join("dbento.toml"), format!("{LITE}{body}")).unwrap();
    let files = tempfile::tempdir().unwrap();
    let mut services = support::services(files.path());
    services.store = Arc::clone(&store);
    services.env = env;
    services.secrets_in_memory = in_memory;
    let (win, shell) = support::start(cx, services, Some(Target::Workspace(dir.clone()))).unwrap();
    present(cx, win, "connection-list");
    let a = App {
        dir,
        _fx: fx,
        _files: files,
        win,
        shell,
        store,
        pins: std::cell::RefCell::default(),
    };
    if body.contains("[connections.zw]") {
        a.save(&a.password("zw"));
    }
    a
}

#[gpui_kit::test]
fn an_exact_outside_rename_moves_both_slots_without_asking(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "x", "x", KEY), memory(), no_env());
    a.save(&a.password("nopg"));
    a.save(&a.passphrase("nopg"));
    a.outside(cx, &pg("pg2", "x", "x", KEY));
    wait_real(cx, "the moved secrets", |_| {
        a.holds(&a.password("pg2")) && a.holds(&a.passphrase("pg2"))
    });
    assert!(!a.holds(&a.password("nopg")) && !a.holds(&a.passphrase("nopg")));
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "an exact rename asks nothing"
    );
}

#[gpui_kit::test]
fn a_secret_already_under_the_new_name_wins(cx: &mut TestAppContext) {
    let a = app(
        cx,
        &format!("{}{}", pg("nopg", "x", "x", ""), zw("zw")),
        memory(),
        no_env(),
    );
    a.save(&a.password("nopg"));
    a.store
        .set(&a.password_as("pg2", "nopg"), &Secret::new("typed"))
        .unwrap();
    a.outside(cx, &format!("{}{}", pg("pg2", "x", "x", ""), zw("zw2")));
    a.witnessed(cx);
    assert_eq!(
        a.store.get(&a.password("pg2")).unwrap().unwrap().expose(),
        "typed"
    );
    assert!(a.holds(&a.password("nopg")), "the old entry stays");
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "a taken name is silent"
    );
}

#[gpui_kit::test]
fn another_login_moves_nothing_and_asks_nothing(cx: &mut TestAppContext) {
    let a = app(
        cx,
        &format!("{}{}", pg("nopg", "x", "x", ""), zw("zw")),
        memory(),
        no_env(),
    );
    a.save(&a.password("nopg"));
    a.outside(cx, &format!("{}{}", pg("pg2", "y", "x", ""), zw("zw2")));
    a.witnessed(cx);
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn the_apps_own_rename_is_not_taken_for_an_outside_one(cx: &mut TestAppContext) {
    let a = app(
        cx,
        &format!("{}{}", pg("nopg", "x", "x", ""), zw("zw")),
        memory(),
        no_env(),
    );
    a.save(&a.password("nopg"));
    let spec = a.shell.read_with(cx, |s, _| {
        s.workspace().unwrap().connection_spec("nopg").unwrap()
    });
    let edit = Edit::PutConnection {
        previous: Some("nopg".into()),
        name: "pg2".into(),
        spec,
    };
    let shell = a.shell.clone();
    cx.update_window(a.win, |_, w, cx| {
        shell.update(cx, |s, cx| assert!(s.apply_edit(edit, w, cx), "written"))
    })
    .unwrap();
    // The outside edit keeps the app's pg2 and renames only zw.
    a.outside(cx, &format!("{}{}", pg("pg2", "x", "x", ""), zw("zw2")));
    a.witnessed(cx);
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(
        a.holds(&a.password("nopg")),
        "the app's own rename was not reread as outside"
    );
}

fn says_not_moved(cx: &mut TestAppContext, a: &App) {
    wait_real(cx, "the error", |cx| present(cx, a.win, "save-error-ok"));
    let detail = label_of(cx, a.win, "confirm-detail").unwrap();
    assert!(
        detail.ends_with("Enter the password again for pg2."),
        "{detail}"
    );
    assert!(
        !detail.contains(SECRET),
        "the dialog never shows the secret"
    );
}

#[gpui_kit::test]
fn a_failed_move_says_so_and_keeps_the_old_entry(cx: &mut TestAppContext) {
    let store = Arc::new(Broken {
        set: std::sync::Mutex::new(Some(locked())),
        ..Broken::default()
    });
    let a = app(
        cx,
        &pg("nopg", "x", "x", ""),
        Arc::clone(&store) as Arc<dyn SecretStore>,
        no_env(),
    );
    store
        .inner
        .set(&a.password("nopg"), &Secret::new(SECRET))
        .unwrap();
    a.outside(cx, &pg("pg2", "x", "x", ""));
    says_not_moved(cx, &a);
    assert!(store.inner.get(&a.password("nopg")).unwrap().is_some());
}

#[gpui_kit::test]
fn a_failed_probe_says_so(cx: &mut TestAppContext) {
    let store = Arc::new(Broken::reading(Some(locked())));
    let a = app(cx, &pg("nopg", "x", "x", ""), store, no_env());
    a.outside(cx, &pg("pg2", "x", "x", ""));
    says_not_moved(cx, &a);
}

#[test]
fn the_question_names_both_targets_and_the_changed_keys() {
    let (old, new) = (at_w(&pg("a", "x", "x", KEY)), at_w(&pg("b", "x", "y", KEY)));
    let r = secret_renames(&old, &new).remove(0);
    let ask = move_ask(
        &r,
        Held {
            password: true,
            ..Held::default()
        },
    );
    assert_eq!(ask.title.to_string(), "Move the saved secret to b?");
    assert_eq!(
        ask.detail.as_ref().map(|d| d.to_string()).as_deref(),
        Some(
            "a was renamed to b in dbento.toml, and these settings changed too: database. Saved password for: x@127.0.0.1:9/x. Now: x@127.0.0.1:9/y. Move it only if this is the same login."
        )
    );
    let ids: Vec<_> = ask.choices.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec!["rename-secret-keep", "rename-secret-move"]);
    assert_eq!(ask.choices[0].label.to_string(), "Keep under a");
    assert_eq!((ask.default, ask.cancel), (0, 0));
    let both = move_ask(
        &r,
        Held {
            password: true,
            passphrase: true,
            ..Held::default()
        },
    );
    assert!(
        both.detail
            .unwrap()
            .contains("Saved password and key passphrase for:")
    );
    let phrase = move_ask(
        &r,
        Held {
            password: true,
            passphrase: true,
            password_taken: true,
            ..Held::default()
        },
    );
    assert!(phrase.detail.unwrap().contains("Saved key passphrase for:"));
}

#[test]
fn a_move_holds_only_while_the_file_still_says_what_was_asked() {
    let (old, new) = (at_w(&pg("a", "x", "x", "")), at_w(&pg("b", "x", "y", "")));
    let r = secret_renames(&old, &new).remove(0);
    let asked = new.declared("b").unwrap();
    let w = Path::new("/w");
    assert!(still_renamed(&new, w, &r, asked));
    assert!(
        !still_renamed(&at_w(&pg("b", "x", "z", "")), w, &r, asked),
        "changed again"
    );
    let back = format!("{}{}", pg("a", "x", "x", ""), pg("b", "x", "y", ""));
    assert!(
        !still_renamed(&at_w(&back), w, &r, asked),
        "the old name is back"
    );
    assert!(
        !still_renamed(&at_w(""), w, &r, asked),
        "the new name is gone"
    );
    assert!(
        !still_renamed(&new, Path::new("/v"), &r, asked),
        "another workspace"
    );
}

pub(crate) fn asked(cx: &mut TestAppContext, a: &App, from: &str) {
    let lead = format!("{from} was renamed");
    wait_real(cx, "the question", |cx| {
        label_of(cx, a.win, "confirm-detail").is_some_and(|d| d.starts_with(&lead))
    });
    assert!(
        !label_of(cx, a.win, "confirm-detail")
            .unwrap()
            .contains(SECRET),
        "the question never shows the secret"
    );
}

fn renamed_to_y(a: &App, cx: &mut TestAppContext) {
    a.outside(cx, &format!("{}{}", pg("pg2", "x", "y", ""), zw("zw2")));
}

fn with_zw(body: &str) -> String {
    format!("{body}{}", zw("zw"))
}

#[gpui_kit::test]
fn keep_leaves_the_secret_under_the_old_name(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    renamed_to_y(&a, cx);
    asked(cx, &a, "nopg");
    click_id(cx, a.win, "rename-secret-keep");
    a.witnessed(cx);
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn move_moves_it(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "x", "x", ""), memory(), no_env());
    a.save(&a.password("nopg"));
    a.outside(cx, &pg("pg2", "x", "y", ""));
    asked(cx, &a, "nopg");
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the moved secret", |_| a.holds(&a.password("pg2")));
    assert!(!a.holds(&a.password("nopg")));
}

#[gpui_kit::test]
fn a_file_change_while_asking_drops_the_move(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    renamed_to_y(&a, cx);
    asked(cx, &a, "nopg");
    a.outside(cx, &format!("{}{}", pg("pg2", "x", "z", ""), zw("zw2")));
    click_id(cx, a.win, "rename-secret-move");
    a.witnessed(cx);
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn a_new_name_that_already_has_every_secret_asks_nothing(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    a.store
        .set(&a.password_as("pg2", "nopg"), &Secret::new("typed"))
        .unwrap();
    renamed_to_y(&a, cx);
    a.witnessed(cx);
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert_eq!(
        a.store.get(&a.password("pg2")).unwrap().unwrap().expose(),
        "typed"
    );
}

#[gpui_kit::test]
fn two_questions_come_one_at_a_time_in_name_order(cx: &mut TestAppContext) {
    let before = format!("{}{}", pg("pa", "x", "x", ""), pg("pb", "z", "x", ""));
    let a = app(cx, &before, memory(), no_env());
    a.save(&a.password("pa"));
    a.save(&a.password("pb"));
    a.outside(
        cx,
        &format!("{}{}", pg("pa2", "x", "y", ""), pg("pb2", "z", "y", "")),
    );
    asked(cx, &a, "pa");
    click_id(cx, a.win, "rename-secret-keep");
    asked(cx, &a, "pb");
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the second move", |_| a.holds(&a.password("pb2")));
    assert!(a.holds(&a.password("pa")) && !a.holds(&a.password("pa2")));
}

fn env_with(vars: &'static [&'static str]) -> EnvLookup {
    Arc::new(move |v: &str| vars.contains(&v).then(|| SECRET.to_owned()))
}

#[test]
fn env_lines_name_the_variables_to_rename() {
    let (old, new) = (at_w(&pg("a", "x", "x", KEY)), at_w(&pg("b", "x", "x", KEY)));
    let r = secret_renames(&old, &new).remove(0);
    let none = Held::default();
    let a = env_with(&["DBENTO_SECRET_A"]);
    assert_eq!(
        env_lines(&r, none, &a),
        vec!["DBENTO_SECRET_A -> DBENTO_SECRET_B".to_owned()]
    );
    assert!(
        env_lines(
            &r,
            Held {
                password: true,
                ..none
            },
            &a
        )
        .is_empty(),
        "the keychain has it"
    );
    assert!(
        env_lines(
            &r,
            Held {
                password_taken: true,
                ..none
            },
            &a
        )
        .is_empty(),
        "the new name has one"
    );
    assert!(env_lines(&r, none, &env_with(&["DBENTO_SECRET_A", "DBENTO_SECRET_B"])).is_empty());
    assert_eq!(
        env_lines(&r, none, &env_with(&["DBENTO_KEY_PASSPHRASE_A"])),
        vec!["DBENTO_KEY_PASSPHRASE_A -> DBENTO_KEY_PASSPHRASE_B".to_owned()]
    );
    let (old, new) = (at_w(&pg("a", "x", "x", "")), at_w(&pg("b", "x", "y", "")));
    let r = secret_renames(&old, &new).remove(0);
    assert_eq!(
        env_lines(&r, none, &a),
        vec!["DBENTO_SECRET_A -> DBENTO_SECRET_B: saved for x@127.0.0.1:9/x, now x@127.0.0.1:9/y (database changed); rename it only if this is the same login".to_owned()]
    );
}

#[test]
fn the_notice_lists_every_line_after_the_reason() {
    let ask = env_notice(&["L1".to_owned(), "L2".to_owned()]);
    assert_eq!(ask.title.to_string(), "Rename the environment variables");
    assert_eq!(
        ask.detail.map(|d| d.to_string()).as_deref(),
        Some(
            "These secrets come from environment variables, which Dbento cannot rename. Rename them and restart Dbento.\nL1\nL2"
        )
    );
    let ids: Vec<_> = ask.choices.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec!["rename-env-ok"]);
}

fn shows_env_notice(cx: &mut TestAppContext, a: &App) {
    wait_real(cx, "the notice", |cx| present(cx, a.win, "rename-env-ok"));
    let detail = label_of(cx, a.win, "confirm-detail").unwrap();
    assert!(
        detail.contains("DBENTO_SECRET_NOPG -> DBENTO_SECRET_PG2"),
        "{detail}"
    );
    assert!(
        !detail.contains(SECRET),
        "a variable's value is never shown"
    );
}

#[gpui_kit::test]
fn an_env_only_secret_shows_the_notice(cx: &mut TestAppContext) {
    let a = app(
        cx,
        &pg("nopg", "x", "x", ""),
        memory(),
        env_with(&["DBENTO_SECRET_NOPG"]),
    );
    a.outside(cx, &pg("pg2", "x", "x", ""));
    shows_env_notice(cx, &a);
    click_id(cx, a.win, "rename-env-ok");
    assert!(!a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn without_a_keychain_the_notice_shows_and_no_error(cx: &mut TestAppContext) {
    let a = app_in(
        cx,
        &pg("nopg", "x", "x", ""),
        memory(),
        env_with(&["DBENTO_SECRET_NOPG"]),
        true,
    );
    a.outside(cx, &pg("pg2", "x", "x", ""));
    shows_env_notice(cx, &a);
    assert!(
        !present(cx, a.win, "save-error-ok"),
        "an absent keychain is no error"
    );
}

#[gpui_kit::test]
fn the_notice_comes_after_the_questions(cx: &mut TestAppContext) {
    let before = format!("{}{}", pg("pa", "x", "x", ""), pg("pb", "z", "x", ""));
    let a = app(cx, &before, memory(), env_with(&["DBENTO_SECRET_PB"]));
    a.save(&a.password("pa"));
    a.outside(
        cx,
        &format!("{}{}", pg("pa2", "x", "y", ""), pg("pb2", "z", "x", "")),
    );
    asked(cx, &a, "pa");
    assert!(!present(cx, a.win, "rename-env-ok"));
    click_id(cx, a.win, "rename-secret-keep");
    wait_real(cx, "the notice", |cx| present(cx, a.win, "rename-env-ok"));
}

#[gpui_kit::test]
fn an_exact_rename_waiting_behind_a_question_rechecks_the_file(cx: &mut TestAppContext) {
    let before = format!("{}{}", pg("a", "x", "x", ""), pg("b", "v", "x", ""));
    let a = app(cx, &with_zw(&before), memory(), no_env());
    a.save(&a.password("a"));
    a.save(&a.password("b"));
    let y = pg("y", "v", "x", "");
    a.outside(cx, &format!("{}{y}{}", pg("a2", "x", "y", ""), zw("zw2")));
    asked(cx, &a, "a");
    // While the question is open, y moves to another host.
    let elsewhere = y.replace("127.0.0.1", "127.0.0.2");
    a.outside(
        cx,
        &format!("{}{elsewhere}{}", pg("a2", "x", "y", ""), zw("zw2")),
    );
    click_id(cx, a.win, "rename-secret-keep");
    a.witnessed(cx);
    assert!(
        !a.holds(&a.password("y")) && !a.holds(&a.password("b").renamed("y")),
        "b's password never reaches the new host"
    );
    assert!(a.holds(&a.password("b")), "b's entry stays");
}

/// A dbento.toml that does not parse.
const BROKEN: &str = "dbento = 1\n[connections.\n";

impl App {
    /// Opens `dir` in this window through the path every start, switch and recent takes.
    fn open(&self, cx: &mut TestAppContext, dir: &Path) {
        let (shell, dir) = (self.shell.clone(), dir.to_path_buf());
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_workspace(dir, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    }
    /// Opens another workspace, so this one's file changes with nothing watching it, and
    /// waits until state.json holds the other workspace's session first and this one's
    /// snapshot: every write the switch queued has landed and this shell has nothing pending.
    fn away(&self, cx: &mut TestAppContext) -> support::Fx {
        let other = support::fixture("", "");
        self.open(cx, other.dir.path());
        let there = other.ws.dir().to_path_buf();
        wait_real(cx, "the switch's state write", |_| {
            let saved = load_json::<SavedState>(&self.state()).value;
            saved.sessions.first().is_some_and(|s| s.workspace == there)
                && saved.session(&self.dir).is_some_and(|s| s.seen.is_some())
        });
        other
    }
    /// Rewrites dbento.toml as `lite` then `body` while another workspace is open, then
    /// opens this one again.
    fn while_closed(&self, cx: &mut TestAppContext, body: &str) {
        let _other = self.away(cx);
        std::fs::write(self.dir.join("dbento.toml"), format!("{LITE}{body}")).unwrap();
        self.open(cx, &self.dir);
    }
    fn state(&self) -> PathBuf {
        AppPaths::in_dir(self._files.path()).state
    }
    /// The snapshot state.json holds for this workspace.
    fn seen_on_disk(&self) -> Option<String> {
        load_json::<SavedState>(&self.state())
            .value
            .session(&self.dir)
            .and_then(|s| s.seen.clone())
    }
    /// Replaces this workspace's snapshot in state.json, as an older app or damage would.
    fn put_seen_on_disk(&self, seen: Option<&str>) {
        let mut saved = load_json::<SavedState>(&self.state()).value;
        saved
            .sessions
            .iter_mut()
            .find(|s| s.workspace == self.dir)
            .expect("the first open saved a session")
            .seen = seen.map(str::to_owned);
        save_json(&self.state(), &saved).unwrap();
    }
    /// A second start on the same files, keychain and workspace: the next launch.
    fn restart(&self, cx: &mut TestAppContext) -> AnyWindowHandle {
        let mut services = support::services(self._files.path());
        services.store = Arc::clone(&self.store);
        let (win, _shell) =
            support::start(cx, services, Some(Target::Workspace(self.dir.clone()))).unwrap();
        present(cx, win, "connection-list");
        win
    }
}

#[gpui_kit::test]
fn closed_an_exact_rename_moves_both_slots_on_the_next_open(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "x", "x", KEY), memory(), no_env());
    a.save(&a.password("nopg"));
    a.save(&a.passphrase("nopg"));
    a.while_closed(cx, &pg("pg2", "x", "x", KEY));
    wait_real(cx, "the moved secrets", |_| {
        a.holds(&a.password("pg2")) && a.holds(&a.passphrase("pg2"))
    });
    assert!(!a.holds(&a.password("nopg")) && !a.holds(&a.passphrase("nopg")));
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "an exact rename asks nothing"
    );
}

#[gpui_kit::test]
fn closed_a_same_login_rename_asks_and_a_reopen_asks_nothing(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "x", "x", ""), memory(), no_env());
    a.save(&a.password("nopg"));
    a.while_closed(cx, &pg("pg2", "x", "y", ""));
    asked(cx, &a, "nopg");
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the moved secret", |_| a.holds(&a.password("pg2")));
    assert!(!a.holds(&a.password("nopg")));
    a.while_closed(cx, &pg("pg2", "x", "y", ""));
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn closed_a_kept_secret_is_not_asked_about_again(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    a.while_closed(cx, &with_zw(&pg("pg2", "x", "y", "")));
    asked(cx, &a, "nopg");
    click_id(cx, a.win, "rename-secret-keep");
    // The open already remembered pg2, so only the zw rename is found this time.
    a.while_closed(cx, &format!("{}{}", pg("pg2", "x", "y", ""), zw("zw2")));
    a.witnessed(cx);
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn closed_another_host_moves_nothing(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    let elsewhere = pg("pg2", "x", "x", "").replace("127.0.0.1", "127.0.0.2");
    a.while_closed(cx, &format!("{elsewhere}{}", zw("zw2")));
    a.witnessed(cx);
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

/// Leaves this workspace, sets its stored snapshot to `seen`, rewrites dbento.toml as `lite` then
/// `body`, and starts the app again on it; answers the new window and the workspace
/// the first window moved to, which must outlive the test. The first window stays open but
/// quiescent: `away` waited for its last state write, and nothing after it changes its state,
/// so no queued change can replay over the edited snapshot.
fn restarted_with(
    cx: &mut TestAppContext,
    a: &App,
    seen: Option<&str>,
    body: &str,
) -> (AnyWindowHandle, support::Fx) {
    let other = a.away(cx);
    a.put_seen_on_disk(seen);
    std::fs::write(a.dir.join("dbento.toml"), format!("{LITE}{body}")).unwrap();
    (a.restart(cx), other)
}

/// nopg renamed to pg2 and zw to zw2, nothing else changed.
fn both_renamed() -> String {
    format!("{}{}", pg("pg2", "x", "x", ""), zw("zw2"))
}

fn nothing_moved_and_snapshot_rewritten(cx: &mut TestAppContext, a: &App, win: AnyWindowHandle) {
    wait_real(cx, "the new snapshot", |_| {
        a.seen_on_disk()
            .is_some_and(|s| s.contains("[connections.pg2]"))
    });
    assert!(!present(cx, win, "confirm-dialog"), "nothing is asked");
    assert!(
        a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")),
        "nopg's password stays"
    );
    assert!(
        a.holds(&a.password("zw")) && !a.holds(&a.password("zw2")),
        "no compare ran"
    );
}

#[gpui_kit::test]
fn closed_without_a_snapshot_nothing_moves_and_one_is_written(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    let (win, _other) = restarted_with(cx, &a, None, &both_renamed());
    nothing_moved_and_snapshot_rewritten(cx, &a, win);
}

#[gpui_kit::test]
fn closed_a_corrupt_snapshot_moves_nothing_and_is_rewritten(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    let (win, _other) = restarted_with(cx, &a, Some(BROKEN), &both_renamed());
    nothing_moved_and_snapshot_rewritten(cx, &a, win);
}

#[gpui_kit::test]
fn closed_an_invalid_file_at_open_keeps_the_old_snapshot(cx: &mut TestAppContext) {
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), memory(), no_env());
    a.save(&a.password("nopg"));
    let _other = a.away(cx);
    let before = a.seen_on_disk().expect("away waited for the snapshot");
    std::fs::write(a.dir.join("dbento.toml"), BROKEN).unwrap();
    a.open(cx, &a.dir);
    assert!(
        a.shell.read_with(cx, |s, _| s.workspace().is_none()),
        "the open failed"
    );
    // A failed open saves no session; any last_workspace write it queues replays onto the
    // file and leaves the sessions as they are, and writes are atomic renames.
    cx.run_until_parked();
    assert_eq!(a.seen_on_disk(), Some(before));
    a.while_closed(cx, &format!("{}{}", pg("pg2", "x", "x", ""), zw("zw2")));
    wait_real(cx, "the moved secret", |_| a.holds(&a.password("pg2")));
    assert!(!a.holds(&a.password("nopg")));
}

#[gpui_kit::test]
fn closed_a_folder_opened_by_another_path_still_finds_its_snapshot(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "x", "x", ""), memory(), no_env());
    a.save(&a.password("nopg"));
    let _other = a.away(cx);
    std::fs::write(
        a.dir.join("dbento.toml"),
        format!("{LITE}{}", pg("pg2", "x", "x", "")),
    )
    .unwrap();
    // The fixture's data folder exists, so this path canonicalizes to the workspace.
    a.open(cx, &a.dir.join("data").join(".."));
    wait_real(cx, "the moved secret", |_| a.holds(&a.password("pg2")));
}

fn tun(name: &str, ssh_user: &str) -> String {
    format!(
        "{}[connections.{name}.ssh]\nhost = \"jump\"\nuser = \"{ssh_user}\"\n",
        pg(name, "x", "x", "")
    )
}

fn ssh_keys(a_user: &str, b_user: &str, home: Option<&SshHome>) -> (SecretRename, RenameKeys) {
    let (old, new) = (at_w(&tun("a", a_user)), at_w(&tun("b", b_user)));
    let r = secret_renames(&old, &new).remove(0);
    let keys = rename_keys(&old, &new, &r, home);
    (r, keys)
}

fn temp_home() -> (tempfile::TempDir, SshHome) {
    let dir = tempfile::tempdir().unwrap();
    let home = SshHome::new(dir.path(), "tester");
    (dir, home)
}

#[test]
fn rename_keys_pair_the_ssh_slots_on_one_login() {
    let (_d, home) = temp_home();
    let (_, keys) = ssh_keys("ops", "ops", Some(&home));
    assert_eq!(
        keys.ssh_password,
        Some((
            SecretKey::ssh_password("/w", "a", "ops@jump:22"),
            SecretKey::ssh_password("/w", "b", "ops@jump:22")
        ))
    );
    assert_eq!(
        keys.ssh_passphrase,
        Some((
            SecretKey::ssh_key_passphrase("/w", "a"),
            SecretKey::ssh_key_passphrase("/w", "b")
        ))
    );
    assert_eq!(keys.ssh_password_stays, None);
}

#[test]
fn another_ssh_user_leaves_the_password_with_the_reason() {
    let (_d, home) = temp_home();
    let (_, keys) = ssh_keys("ops", "dev", Some(&home));
    assert_eq!(keys.ssh_password, None);
    let (key, why) = keys.ssh_password_stays.clone().unwrap();
    assert_eq!(key, SecretKey::ssh_password("/w", "a", "ops@jump:22"));
    assert!(
        why.contains("ops@jump:22") && why.contains("dev@jump:22"),
        "{why}"
    );
    assert!(
        keys.ssh_passphrase.is_some(),
        "the passphrase is not pinned"
    );
}

#[test]
fn without_a_home_only_the_passphrase_pairs() {
    let (_, keys) = ssh_keys("ops", "ops", None);
    assert_eq!((keys.ssh_password, keys.ssh_password_stays), (None, None));
    assert!(keys.ssh_passphrase.is_some(), "passphrase");
}

#[test]
fn probe_and_adopt_carry_the_ssh_slots() {
    let (_d, home) = temp_home();
    let (_, keys) = ssh_keys("ops", "ops", Some(&home));
    let store = MemoryStore::new();
    let (pw_a, pw_b) = keys.ssh_password.clone().unwrap();
    let (pp_a, pp_b) = keys.ssh_passphrase.clone().unwrap();
    store.set(&pw_a, &Secret::new(SECRET)).unwrap();
    store.set(&pp_a, &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert!(
        held.ssh_password && held.ssh_passphrase && held.movable(),
        "{held:?}"
    );
    adopt_held(&store, &keys, held).unwrap();
    assert!(store.get(&pw_b).unwrap().is_some() && store.get(&pp_b).unwrap().is_some());
    assert!(store.get(&pw_a).unwrap().is_none() && store.get(&pp_a).unwrap().is_none());
}

#[test]
fn a_password_left_behind_is_said_once() {
    let (_d, home) = temp_home();
    let (r, keys) = ssh_keys("ops", "dev", Some(&home));
    let store = MemoryStore::new();
    let (old, _) = keys.ssh_password_stays.clone().unwrap();
    store.set(&old, &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert!(held.ssh_password_left, "{held:?}");
    let line = stays_line(&r, &keys, held).unwrap();
    assert!(
        line.starts_with("The SSH password saved for a stays under its old entry")
            && line.ends_with("Enter it again for b in Edit connection."),
        "{line}"
    );
    assert!(!line.contains(SECRET), "never the secret");
    assert!(
        stays_line(&r, &keys, Held::default()).is_none(),
        "nothing saved, nothing said"
    );
}

#[test]
fn the_question_names_the_ssh_slots_it_moves() {
    let (old, new) = (at_w(&pg("a", "x", "x", KEY)), at_w(&pg("b", "x", "y", KEY)));
    let r = secret_renames(&old, &new).remove(0);
    let says = |held: Held| move_ask(&r, held).detail.unwrap().to_string();
    assert!(
        says(Held {
            ssh_password: true,
            ..Held::default()
        })
        .contains("Saved SSH password for:")
    );
    assert!(
        says(Held {
            password: true,
            ssh_passphrase: true,
            ..Held::default()
        })
        .contains("Saved password and SSH key passphrase for:")
    );
    assert!(
        says(Held {
            password: true,
            passphrase: true,
            ssh_password: true,
            ..Held::default()
        })
        .contains("Saved password, key passphrase and SSH password for:")
    );
}

#[test]
fn env_lines_name_the_ssh_variables() {
    let (r, _) = ssh_keys("ops", "ops", None);
    let env = env_with(&["DBENTO_SSH_PASSWORD_A", "DBENTO_SSH_KEY_PASSPHRASE_A"]);
    assert_eq!(
        env_lines(&r, Held::default(), &env),
        vec![
            "DBENTO_SSH_PASSWORD_A -> DBENTO_SSH_PASSWORD_B".to_owned(),
            "DBENTO_SSH_KEY_PASSPHRASE_A -> DBENTO_SSH_KEY_PASSPHRASE_B".to_owned(),
        ]
    );
}

#[gpui_kit::test]
fn an_exact_outside_rename_moves_the_ssh_secrets_too(cx: &mut TestAppContext) {
    let a = app(cx, &tun("nopg", "ops"), memory(), no_env());
    let dir = a.dir.clone();
    let pw = |n: &str| SecretKey::ssh_password(&dir, n, "ops@jump:22");
    let pp = |n: &str| SecretKey::ssh_key_passphrase(&dir, n);
    a.save(&pw("nopg"));
    a.save(&pp("nopg"));
    a.outside(cx, &tun("pg2", "ops"));
    wait_real(cx, "the moved SSH secrets", |_| {
        a.holds(&pw("pg2")) && a.holds(&pp("pg2"))
    });
    assert!(
        !a.holds(&pw("nopg")) && !a.holds(&pp("nopg")),
        "the old entries are gone"
    );
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "an exact rename asks nothing"
    );
}

#[gpui_kit::test]
fn another_ssh_user_leaves_the_ssh_password_and_says_so(cx: &mut TestAppContext) {
    let a = app(cx, &tun("nopg", "ops"), memory(), no_env());
    let old = SecretKey::ssh_password(&a.dir, "nopg", "ops@jump:22");
    a.save(&old);
    a.outside(cx, &tun("pg2", "dev"));
    wait_real(cx, "the notice", |cx| present(cx, a.win, "save-error-ok"));
    let detail = label_of(cx, a.win, "confirm-detail").unwrap();
    assert!(
        detail.contains("SSH password") && detail.contains("pg2"),
        "{detail}"
    );
    assert!(
        !detail.contains(SECRET),
        "the dialog never shows the secret"
    );
    assert!(a.holds(&old), "the old entry stays");
}

#[test]
fn a_failed_move_names_the_ssh_secrets_it_carried() {
    let ssh = Held {
        ssh_password: true,
        ..Held::default()
    };
    let text = not_moved_text(&locked(), "pg2", Some(ssh));
    assert!(
        text.ends_with("Enter the SSH password for pg2 again in Edit connection."),
        "{text}"
    );
    let both = Held {
        password: true,
        ssh_passphrase: true,
        ..Held::default()
    };
    let text = not_moved_text(&locked(), "pg2", Some(both));
    assert!(
        text.ends_with(
            "Enter the password and SSH key passphrase for pg2 again in Edit connection."
        ),
        "{text}"
    );
    let plain = Held {
        password: true,
        ..Held::default()
    };
    let text = not_moved_text(&locked(), "pg2", Some(plain));
    assert!(
        text.ends_with("Enter the password again for pg2."),
        "{text}"
    );
    assert!(not_moved_text(&locked(), "pg2", None).ends_with("Enter the password again for pg2."));
}

fn tunj(name: &str, jumps: &[&str]) -> String {
    let list: Vec<String> = jumps.iter().map(|j| format!("\"{j}\"")).collect();
    format!("{}jump = [{}]\n", tun(name, "ops"), list.join(", "))
}
fn hop_keys(a: &[&str], b: &[&str], home: Option<&SshHome>) -> (SecretRename, RenameKeys) {
    let (old, new) = (at_w(&tunj("a", a)), at_w(&tunj("b", b)));
    let r = secret_renames(&old, &new).remove(0);
    let keys = rename_keys(&old, &new, &r, home);
    (r, keys)
}
fn hpw(name: &str, login: &str) -> SecretKey {
    SecretKey::ssh_jump_password("/w", name, login)
}
fn hpp(name: &str, login: &str) -> SecretKey {
    SecretKey::ssh_jump_key_passphrase("/w", name, login)
}
const HB: &str = "ops@bastion:22";
const HI: &str = "ops@inner:22";

#[test]
fn rename_keys_pair_each_hop_still_on_the_route() {
    let (_d, home) = temp_home();
    let (_, keys) = hop_keys(&["ops@bastion", "ops@inner"], &["ops@bastion"], Some(&home));
    assert_eq!(
        keys.ssh_jump,
        vec![(hpw("a", HB), hpw("b", HB)), (hpp("a", HB), hpp("b", HB))],
        "only the hop on both routes pairs"
    );
    let (_, none) = hop_keys(&["ops@bastion"], &["ops@bastion"], None);
    assert!(none.ssh_jump.is_empty(), "no home, no hop pairs");
}

#[test]
fn probe_and_adopt_carry_the_hop_entries() {
    let (_d, home) = temp_home();
    let (_, keys) = hop_keys(
        &["ops@bastion", "ops@inner"],
        &["ops@bastion", "ops@inner"],
        Some(&home),
    );
    let store = MemoryStore::new();
    store.set(&hpw("a", HB), &Secret::new(SECRET)).unwrap();
    store.set(&hpp("a", HI), &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert!(
        held.ssh_jump && !held.ssh_jump_taken && held.movable(),
        "{held:?}"
    );
    adopt_held(&store, &keys, held).unwrap();
    assert!(
        store.get(&hpw("b", HB)).unwrap().is_some() && store.get(&hpp("b", HI)).unwrap().is_some(),
        "both moved"
    );
    assert!(
        store.get(&hpw("a", HB)).unwrap().is_none() && store.get(&hpp("a", HI)).unwrap().is_none(),
        "old entries gone"
    );
}

#[test]
fn a_hop_entry_already_under_the_new_name_is_kept_and_the_free_one_moves() {
    let (_d, home) = temp_home();
    let (_, keys) = hop_keys(
        &["ops@bastion", "ops@inner"],
        &["ops@bastion", "ops@inner"],
        Some(&home),
    );
    let store = MemoryStore::new();
    store.set(&hpw("a", HB), &Secret::new(SECRET)).unwrap();
    store.set(&hpw("b", HB), &Secret::new("newer")).unwrap();
    let all_taken = probe(&store, &keys).unwrap();
    assert!(
        all_taken.ssh_jump && all_taken.ssh_jump_taken && !all_taken.movable(),
        "every held entry is taken: {all_taken:?}"
    );
    store.set(&hpw("a", HI), &Secret::new(SECRET)).unwrap();
    let mixed = probe(&store, &keys).unwrap();
    assert!(
        !mixed.ssh_jump_taken && mixed.movable(),
        "one is free: {mixed:?}"
    );
    adopt_held(&store, &keys, mixed).unwrap();
    assert_eq!(
        store.get(&hpw("b", HB)).unwrap().unwrap().expose(),
        "newer",
        "a taken entry is never overwritten"
    );
    assert!(
        store.get(&hpw("b", HI)).unwrap().is_some(),
        "the free one moved"
    );
}

#[test]
fn the_question_names_the_jump_host_secrets() {
    let (old, new) = (at_w(&pg("a", "x", "x", KEY)), at_w(&pg("b", "x", "y", KEY)));
    let r = secret_renames(&old, &new).remove(0);
    let detail = move_ask(
        &r,
        Held {
            ssh_jump: true,
            ..Held::default()
        },
    )
    .detail
    .unwrap()
    .to_string();
    assert!(detail.contains("Saved jump host secrets for:"), "{detail}");
}

#[gpui_kit::test]
fn an_exact_outside_rename_moves_the_hop_entries_too(cx: &mut TestAppContext) {
    let a = app(cx, &tunj("nopg", &["ops@bastion"]), memory(), no_env());
    let dir = a.dir.clone();
    let hop = |n: &str| SecretKey::ssh_jump_password(&dir, n, HB);
    a.save(&hop("nopg"));
    a.outside(cx, &tunj("pg2", &["ops@bastion"]));
    wait_real(cx, "the moved hop entry", |_| a.holds(&hop("pg2")));
    assert!(!a.holds(&hop("nopg")), "the old entry is gone");
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "an exact rename asks nothing"
    );
}

#[test]
fn an_outside_rename_carries_the_proxy_password() {
    let proxy = |name: &str| {
        pg(
            name,
            "u",
            "d",
            &format!(
                "secret = \"none\"\n[connections.{name}.proxy]\ntype = \"socks5\"\nhost = \"p\"\nport = 1080\nuser = \"alice\"\n"
            ),
        )
    };
    let (old, new) = (at_w(&proxy("a")), at_w(&proxy("b")));
    let r = secret_renames(&old, &new);
    let keys = rename_keys(&old, &new, &r[0], None);
    let (from, to) = keys.proxy_password.clone().expect("a proxy password pair");
    let store = MemoryStore::new();
    store.set(&from, &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert!(
        held.proxy_password && !held.proxy_password_taken,
        "the old name holds it, the new is free"
    );
    adopt_held(&store, &keys, held).unwrap();
    assert_eq!(
        store.get(&to).unwrap().unwrap().expose(),
        SECRET,
        "moved to the new name"
    );
    assert!(store.get(&from).unwrap().is_none(), "the old entry is gone");
}

#[test]
fn env_lines_name_the_proxy_variable() {
    let proxy = |name: &str| {
        pg(
            name,
            "u",
            "d",
            &format!(
                "secret = \"none\"\n[connections.{name}.proxy]\ntype = \"socks5\"\nhost = \"p\"\nport = 1080\nuser = \"alice\"\n"
            ),
        )
    };
    let (old, new) = (at_w(&proxy("a")), at_w(&proxy("b")));
    let r = secret_renames(&old, &new).remove(0);
    let env = env_with(&["DBENTO_PROXY_PASSWORD_A"]);
    assert_eq!(
        env_lines(&r, Held::default(), &env),
        vec!["DBENTO_PROXY_PASSWORD_A -> DBENTO_PROXY_PASSWORD_B".to_owned()],
        "an env-only proxy password names its variable"
    );
    let held = Held {
        proxy_password: true,
        ..Held::default()
    };
    assert!(
        env_lines(&r, held, &env).is_empty(),
        "a keychain proxy password moves, so no variable is named"
    );
}

#[test]
fn an_outside_rename_carries_the_ai_password() {
    let ai = |name: &str| {
        pg(
            name,
            "u",
            "d",
            &format!("[connections.{name}.ai]\nuser = \"dbento_ai\"\n"),
        )
    };
    let (old, new) = (at_w(&ai("a")), at_w(&ai("b")));
    let r = secret_renames(&old, &new);
    let keys = rename_keys(&old, &new, &r[0], None);
    let (from, to) = keys.ai_password.clone().expect("an AI password pair");
    let store = MemoryStore::new();
    store.set(&from, &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    assert!(held.ai_password && !held.ai_password_taken);
    adopt_held(&store, &keys, held).unwrap();
    assert_eq!(store.get(&to).unwrap().unwrap().expose(), SECRET);
    assert!(store.get(&from).unwrap().is_none());
    let env = env_with(&["DBENTO_AI_PASSWORD_A"]);
    assert_eq!(
        env_lines(&r[0], Held::default(), &env),
        vec!["DBENTO_AI_PASSWORD_A -> DBENTO_AI_PASSWORD_B".to_owned()]
    );
}

#[test]
fn a_tls_ca_rename_binds_both_keys_and_moves_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ca.pem"), "A").unwrap();
    let open = |body: &str| {
        Workspace::from_text(
            dir.path().to_path_buf(),
            &dir.path().join("dbento.toml"),
            &format!("{LITE}{body}"),
        )
        .unwrap()
    };
    let ca = "tls_ca = \"ca.pem\"\n";
    let (old, new) = (open(&pg("a", "x", "x", ca)), open(&pg("b", "x", "x", ca)));
    let unbound = rename_keys(&old, &new, &secret_renames(&old, &new)[0], None);
    let store = MemoryStore::new();
    assert!(matches!(
        probe(&store, &unbound),
        Err(SecretError::CaUnbound { .. })
    ));
    let keys = bind_rename_keys(unbound).unwrap();
    let (from, _) = keys.password.clone().unwrap();
    store.set(&from, &Secret::new(SECRET)).unwrap();
    let held = probe(&store, &keys).unwrap();
    adopt_held(&store, &keys, held).unwrap();
    let target = dbento_core::bound_secret_target(&new, "b")
        .unwrap()
        .unwrap();
    assert_eq!(store.get(&target).unwrap().unwrap().expose(), SECRET);
    assert!(store.get(&from).unwrap().is_none());
}

#[test]
fn a_tls_ca_rename_with_a_missing_ca_file_moves_nothing_and_names_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("ca.pem");
    std::fs::write(&ca_path, "A").unwrap();
    let open = |body: &str| {
        Workspace::from_text(
            dir.path().to_path_buf(),
            &dir.path().join("dbento.toml"),
            &format!("{LITE}{body}"),
        )
        .unwrap()
    };
    let ca = "tls_ca = \"ca.pem\"\n";
    let (old, new) = (open(&pg("a", "x", "x", ca)), open(&pg("b", "x", "x", ca)));
    let unbound = rename_keys(&old, &new, &secret_renames(&old, &new)[0], None);
    // Save the password while the CA reads, then lose the file before the rename binds.
    let saved = dbento_core::bound_secret_target(&old, "a")
        .unwrap()
        .unwrap();
    let store = MemoryStore::new();
    store.set(&saved, &Secret::new(SECRET)).unwrap();
    std::fs::remove_file(&ca_path).unwrap();
    let got = bind_rename_keys(unbound);
    match got {
        Err(SecretError::TlsCaUnreadable {
            connection, path, ..
        }) => {
            assert_eq!(path, ca_path, "the error names the missing file");
            assert!(
                connection == "a" || connection == "b",
                "the error names a side of the rename: {connection}"
            );
        }
        other => panic!("a missing tls_ca must fail the bind, got {other:?}"),
    }
    assert_eq!(
        store.get(&saved).unwrap().unwrap().expose(),
        SECRET,
        "nothing moves: the old entry still holds the password"
    );
}

#[test]
fn a_failed_move_over_an_unreadable_tls_ca_names_the_file_not_a_retype() {
    let e = SecretError::TlsCaUnreadable {
        connection: "pg2".into(),
        path: PathBuf::from("/w/ca.pem"),
        reason: "missing".into(),
    };
    let plain = Held {
        password: true,
        ..Held::default()
    };
    for held in [Some(plain), None] {
        let text = not_moved_text(&e, "pg2", held);
        assert!(text.contains("/w/ca.pem"), "{text}");
        assert!(
            text.ends_with("Make the tls_ca file readable, then enter the password for pg2 again in Edit connection."),
            "{text}"
        );
    }
}

/// The logins `full` types into its four user fields.
struct Users {
    db: &'static str,
    ssh: &'static str,
    hop: &'static str,
    ai: &'static str,
}

/// Four users with a `:`, each its own.
const COLON: Users = Users {
    db: "u:1",
    ssh: "s:2",
    hop: "h:3",
    ai: "b:4",
};
/// The same fields as the state file keeps them.
const MASKED: Users = Users {
    db: "(withheld)",
    ssh: "(withheld)",
    hop: "(withheld)",
    ai: "(withheld)",
};

/// Postgres `name` reading `db` through an SSH server, two jump hosts and a proxy, with `extra`
/// lines of its own.
fn tunnelled(name: &str, users: &Users, db: &str, extra: &str) -> String {
    format!(
        "{}[connections.{name}.ssh]\nhost = \"jump\"\nuser = \"{}\"\njump = [\"{}@bastion\", \"ops@inner\"]\n{}",
        pg(name, users.db, db, extra),
        users.ssh,
        users.hop,
        proxied(name),
    )
}

/// The AI login of `name`, which no connection with a client key may have.
fn ai(name: &str, users: &Users) -> String {
    format!("[connections.{name}.ai]\nuser = \"{}\"\n", users.ai)
}

/// Every slot but the client key's passphrase.
fn full(name: &str, users: &Users) -> String {
    format!("{}{}", tunnelled(name, users, "d", ""), ai(name, users))
}

/// The proxy table of `name`, the same login for every connection.
fn proxied(name: &str) -> String {
    format!(
        "[connections.{name}.proxy]\ntype = \"socks5\"\nhost = \"p\"\nport = 1080\nuser = \"alice\"\n"
    )
}

/// The pairs found between the stored list of `old` and `new`, with the keys the shell gives them.
fn stored(old: &Workspace, new: &Workspace, home: &SshHome) -> Vec<(SecretRename, RenameKeys)> {
    let closed = closed_renames(old.source_text(), new).unwrap();
    closed
        .renames
        .into_iter()
        .map(|r| {
            assert!(matches!(r.matched, RenameMatch::Withheld { .. }), "{r:?}");
            let keys = withheld_keys(new, &r, Some(home));
            (r, keys)
        })
        .collect()
}

fn save(store: &MemoryStore, key: &SecretKey) {
    store.set(key, &Secret::new(SECRET)).unwrap();
}

/// The (from, to) names of what `probe_all` kept.
fn kept(probed: &[Probed]) -> Vec<(&str, &str)> {
    let names = probed
        .iter()
        .map(|p| (p.rename.from.as_str(), p.rename.to.as_str()));
    names.collect()
}

#[test]
fn withheld_keys_equal_todays_keys_in_every_slot() {
    let (_d, home) = temp_home();
    let keyed = |name: &str| tunnelled(name, &COLON, "d", KEY);
    for (a, b, client_key) in [
        (full("a", &COLON), full("b", &COLON), false),
        (keyed("a"), keyed("b"), true),
    ] {
        let (old, new) = (at_w(&a), at_w(&b));
        let today = rename_keys(&old, &new, &secret_renames(&old, &new)[0], Some(&home));
        let slots = [
            &today.password,
            &today.ssh_password,
            &today.ssh_passphrase,
            &today.proxy_password,
        ];
        assert!(slots.iter().all(|s| s.is_some()), "{today:?}");
        assert_eq!(today.passphrase.is_some(), client_key);
        assert_eq!(today.ai_password.is_some(), !client_key);
        assert_eq!(today.ssh_jump.len(), 4, "two hops, two secrets each");
        let pairs = stored(&old, &new, &home);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].1, today);
    }
}

#[test]
fn withheld_keys_bind_to_the_same_ca() {
    let (_d, home) = temp_home();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ca.pem"), "A").unwrap();
    let open = |name: &str| {
        let body = pg(name, "u:1", "d", "tls_ca = \"ca.pem\"\n");
        Workspace::from_text(
            dir.path().to_path_buf(),
            &dir.path().join("dbento.toml"),
            &format!("{LITE}{body}"),
        )
        .unwrap()
    };
    let (old, new) = (open("a"), open("b"));
    let today = rename_keys(&old, &new, &secret_renames(&old, &new)[0], None);
    let today = bind_rename_keys(today).unwrap();
    let store = MemoryStore::new();
    save(&store, &today.password.as_ref().unwrap().0);
    let probed = probe_all(&store, stored(&old, &new, &home)).moves;
    assert_eq!(probed[0].keys, today);
    assert!(probed[0].held.as_ref().unwrap().silent.password);
}

#[test]
fn two_look_alikes_are_told_apart_by_the_keychain() {
    let (_d, home) = temp_home();
    let two = |a: &str, b: &str| {
        at_w(&format!(
            "{}{}",
            pg(a, "alice:x", "d", ""),
            pg(b, "bob:y", "d", "")
        ))
    };
    let (old, new) = (two("a", "b"), two("d", "c"));
    let store = MemoryStore::new();
    save(&store, &old.secret_target("a").unwrap());
    save(&store, &old.secret_target("b").unwrap());
    let probed = probe_all(&store, stored(&old, &new, &home)).moves;
    assert_eq!(kept(&probed), [("a", "d"), ("b", "c")]);
    for p in &probed {
        let held = p.held.as_ref().unwrap();
        assert!(held.silent.password && !held.ask.movable(), "{held:?}");
    }
    // With one password saved, only that one's pair is known.
    store.delete(&old.secret_target("b").unwrap()).unwrap();
    let probed = probe_all(&store, stored(&old, &new, &home)).moves;
    assert_eq!(kept(&probed), [("a", "d")]);
}

#[test]
fn equal_pins_move_neither() {
    let (_d, home) = temp_home();
    let two = |a: &str, b: &str| {
        at_w(&format!(
            "{}{}",
            pg(a, "alice:x", "d", ""),
            pg(b, "alice:x", "d", "")
        ))
    };
    let (old, new) = (two("a", "b"), two("c", "d"));
    let store = MemoryStore::new();
    save(&store, &old.secret_target("a").unwrap());
    assert!(
        probe_all(&store, stored(&old, &new, &home))
            .moves
            .is_empty(),
        "two new names have the held key"
    );
    let one = at_w(&pg("c", "alice:x", "d", ""));
    assert_eq!(
        kept(&probe_all(&store, stored(&old, &one, &home)).moves),
        [("a", "c")]
    );
    save(&store, &old.secret_target("b").unwrap());
    assert!(
        probe_all(&store, stored(&old, &one, &home))
            .moves
            .is_empty(),
        "two old names hold it"
    );
}

/// A setting that holds a login, which no secret is pinned to.
const FLAGGED: &str = "settings = { application_name = \"password=p\" }\n";

#[test]
fn a_shared_proxy_password_proves_nothing() {
    let (_d, home) = temp_home();
    let one = |name: &str| format!("{}{}", pg(name, "u", "d", FLAGGED), proxied(name));
    let (old, new) = (at_w(&format!("{}{}", one("a"), one("b"))), at_w(&one("c")));
    let store = MemoryStore::new();
    save(&store, &old.proxy_password_target("a").unwrap());
    assert_eq!(
        kept(&probe_all(&store, stored(&old, &new, &home)).moves),
        [("a", "c")],
        "held once, it tells"
    );
    save(&store, &old.proxy_password_target("b").unwrap());
    assert!(
        probe_all(&store, stored(&old, &new, &home))
            .moves
            .is_empty()
    );
}

#[test]
fn a_shared_proxy_password_is_no_proof_of_a_withheld_login() {
    let (_d, home) = temp_home();
    let one = |name: &str, user: &str| format!("{}{}", pg(name, user, "d", ""), proxied(name));
    let old = at_w(&format!("{}{}", one("a", "alice:x"), one("b", "bob:y")));
    let new = at_w(&one("c", "bob:y"));
    let store = MemoryStore::new();
    save(&store, &old.proxy_password_target("a").unwrap());
    assert!(
        probe_all(&store, stored(&old, &new, &home))
            .moves
            .is_empty()
    );
}

#[test]
fn one_old_name_proven_for_two_new_ones_moves_nothing() {
    let (_d, home) = temp_home();
    let old = at_w(&pg("a", "alice:x", "d", ""));
    let new = at_w(&format!(
        "{}{}",
        pg("c", "alice:x", "d", ""),
        pg("d", "bob:y", "d", "")
    ));
    let store = MemoryStore::new();
    for name in ["c", "d"] {
        save(&store, &new.secret_target(name).unwrap().renamed("a"));
    }
    assert!(
        probe_all(&store, stored(&old, &new, &home))
            .moves
            .is_empty()
    );
}

/// Counts the reads of each key, which all fail with `fails` when that is set.
struct Counting {
    inner: MemoryStore,
    fails: Option<SecretError>,
    reads: std::sync::Mutex<Vec<SecretKey>>,
}
impl SecretStore for Counting {
    fn get(&self, k: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.reads.lock().unwrap().push(k.clone());
        match &self.fails {
            Some(e) => Err(e.clone()),
            None => self.inner.get(k),
        }
    }
    fn set(&self, k: &SecretKey, s: &Secret) -> Result<(), SecretError> {
        self.inner.set(k, s)
    }
    fn delete(&self, k: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(k)
    }
}

/// `name` for `user` on `db` through the bastion that every such connection shares.
fn bastioned(name: &str, user: &str, db: &str) -> String {
    format!(
        "{}[connections.{name}.ssh]\nhost = \"jump\"\nuser = \"ops\"\n",
        pg(name, user, db, "")
    )
}

#[test]
fn a_check_reads_each_key_once() {
    let (_d, home) = temp_home();
    let four = |names: [&str; 4]| {
        let one = |(i, name): (usize, &&str)| bastioned(name, &format!("u{i}:p"), "d");
        at_w(&names.iter().enumerate().map(one).collect::<String>())
    };
    let (old, new) = (four(["a", "b", "c", "d"]), four(["e", "f", "g", "h"]));
    for fails in [None, Some(locked())] {
        let store = Counting {
            inner: MemoryStore::new(),
            fails,
            reads: std::sync::Mutex::default(),
        };
        save(&store.inner, &old.secret_target("a").unwrap());
        probe_all(&store, stored(&old, &new, &home));
        let reads = store.reads.into_inner().unwrap();
        assert!(!reads.is_empty());
        for (i, key) in reads.iter().enumerate() {
            assert!(!reads[..i].contains(key), "{key:?} was read again");
        }
    }
}

#[test]
fn look_alikes_that_stay_behind_are_named() {
    let (_d, home) = temp_home();
    let two = |a: &str, b: &str| {
        at_w(&format!(
            "{}{}",
            bastioned(a, "alice:x", "d1"),
            bastioned(b, "bob:y", "d2")
        ))
    };
    let (old, new) = (two("a", "b"), two("c", "e"));
    let ssh = |name: &str| old.ssh_password_target(name, "ops@jump:22").unwrap();
    let left = |store: &MemoryStore| probe_all(store, stored(&old, &new, &home)).left;
    let store = MemoryStore::new();
    assert!(left(&store).is_empty(), "nothing is saved");
    save(&store, &ssh("a"));
    save(&store, &ssh("b"));
    assert_eq!(left(&store), ["a", "b"]);
    // One known pair leaves the other name's connection as the only one still in doubt.
    save(&store, &old.secret_target("a").unwrap());
    assert_eq!(left(&store), ["b"]);
    save(&store, &old.secret_target("b").unwrap());
    assert!(left(&store).is_empty(), "both are known");
}

#[test]
fn an_old_name_whose_only_candidate_went_to_another_is_not_named() {
    let (_d, home) = temp_home();
    let old = at_w(&format!(
        "{}{}",
        bastioned("a", "alice:x", "d"),
        bastioned("b", "bob:y", "d")
    ));
    let new = at_w(&bastioned("c", "alice:x", "d"));
    let store = MemoryStore::new();
    save(&store, &old.secret_target("a").unwrap());
    save(
        &store,
        &old.ssh_password_target("b", "ops@jump:22").unwrap(),
    );
    let all = probe_all(&store, stored(&old, &new, &home));
    assert_eq!(kept(&all.moves), [("a", "c")]);
    assert!(all.left.is_empty(), "{:?}", all.left);
}

#[test]
fn look_alikes_that_cannot_be_read_are_named_with_the_reason() {
    let (_d, home) = temp_home();
    let two = |a: &str, b: &str| {
        at_w(&format!(
            "{}{}",
            bastioned(a, "alice:x", "d"),
            bastioned(b, "bob:y", "d")
        ))
    };
    let (old, new) = (two("a", "b"), two("c", "e"));
    let said = |fails: SecretError| {
        let store = Broken::reading(Some(fails));
        let all = probe_all(&store, stored(&old, &new, &home));
        assert!(all.moves.is_empty() && all.left.is_empty(), "{all:?}");
        left_behind_text(&all.left, all.unchecked.as_ref(), &[])
    };
    assert_eq!(
        said(locked()).unwrap(),
        format!(
            "Dbento couldn't check the secrets saved for a and b: {}. If there were any, save them again for the new connections in Edit connection.",
            locked()
        )
    );
    assert_eq!(said(unavailable()), None, "no keychain is no error");
    let ca = SecretError::TlsCaUnreadable {
        connection: "c".into(),
        path: "/w/ca.pem".into(),
        reason: "gone".into(),
    };
    assert!(
        said(ca)
            .unwrap()
            .contains("gone. Make the tls_ca file readable first. If")
    );
}

#[test]
fn the_left_behind_notice_names_at_most_ten() {
    let names = |n: usize| (0..n).map(|i| format!("c{i:02}")).collect::<Vec<_>>();
    assert_eq!(left_behind_text(&[], None, &[]), None);
    assert_eq!(
        left_behind_text(&["a".into(), "b".into()], None, &[]).unwrap(),
        "Secrets saved for a and b stay under the old names: with their logins withheld, the old and new connections look alike, so Dbento can't tell which is which. Save the passwords again for the new connections in Edit connection."
    );
    let crowded = left_behind_text(&[], None, &names(12)).unwrap();
    assert!(
        crowded.starts_with("Dbento didn't look for secrets saved for c00, ")
            && crowded.contains("c09 and 2 more: too many connections look alike."),
        "{crowded}"
    );
    let both = left_behind_text(&["a".into()], None, &names(1)).unwrap();
    assert!(
        both.contains("for a stay") && both.contains("for c00:"),
        "{both}"
    );
}

/// What `probe_all` finds for `a` renamed to `b`, with the slots `saved` picks held under `a`.
fn split(
    old: &str,
    new: &str,
    saved: impl Fn(&RenameKeys) -> Vec<&Option<(SecretKey, SecretKey)>>,
) -> Probe {
    let (_d, home) = temp_home();
    let pairs = stored(&at_w(old), &at_w(new), &home);
    let store = MemoryStore::new();
    for slot in saved(&pairs[0].1) {
        save(&store, &slot.as_ref().expect("the slot has a key").0);
    }
    let mut probed = probe_all(&store, pairs).moves;
    assert_eq!(probed.len(), 1, "one rename");
    probed.remove(0).held.unwrap()
}

#[test]
fn each_proof_counts_only_for_its_own_passphrase() {
    let colon = |name: &str| tunnelled(name, &COLON, "d", KEY);
    // Only the settings are withheld here, so the account is known to be the same.
    let known = Users {
        db: "u",
        ssh: "s",
        hop: "h",
        ai: "b",
    };
    let plain = |name: &str| tunnelled(name, &known, "d", &format!("{KEY}{FLAGGED}"));
    let with_ai = |name: &str| {
        format!(
            "{}{}",
            tunnelled(name, &known, "d", FLAGGED),
            ai(name, &known)
        )
    };
    let none = Held::default();

    let all = split(&colon("a"), &colon("b"), |k| {
        vec![
            &k.password,
            &k.passphrase,
            &k.ssh_password,
            &k.ssh_passphrase,
            &k.proxy_password,
        ]
    });
    assert_eq!((all.silent, all.ask), (all.found, none), "all is proven");

    let changed = split(&colon("a"), &tunnelled("b", &COLON, "e", KEY), |k| {
        vec![&k.password, &k.ssh_password]
    });
    assert_eq!(
        (changed.silent, changed.ask),
        (none, changed.found),
        "a visible change asks"
    );

    let unproven = split(&colon("a"), &colon("b"), |k| {
        vec![&k.ssh_password, &k.ssh_passphrase, &k.proxy_password]
    });
    assert_eq!(
        (unproven.silent, unproven.ask),
        (none, unproven.found),
        "nothing shows that it is the same account"
    );

    let logins = split(&with_ai("a"), &with_ai("b"), |k| {
        vec![&k.ssh_password, &k.proxy_password, &k.ai_password]
    });
    assert_eq!((logins.silent, logins.ask), (logins.found, none));

    let phrases = Held {
        passphrase: true,
        ssh_passphrase: true,
        ..none
    };
    let alone = split(&plain("a"), &plain("b"), |k| {
        vec![&k.passphrase, &k.ssh_passphrase, &k.proxy_password]
    });
    assert_eq!(alone.ask, phrases, "a proxy password proves neither");
    assert!(alone.silent.proxy_password, "but moves itself");

    let by_password = split(&plain("a"), &plain("b"), |k| {
        vec![&k.password, &k.passphrase, &k.ssh_passphrase]
    });
    assert!(by_password.silent.password && by_password.silent.passphrase);
    assert_eq!(
        by_password.ask,
        Held {
            ssh_passphrase: true,
            ..none
        }
    );

    let by_ssh = split(&plain("a"), &plain("b"), |k| {
        vec![&k.ssh_password, &k.passphrase, &k.ssh_passphrase]
    });
    assert!(by_ssh.silent.ssh_password && by_ssh.silent.ssh_passphrase);
    assert_eq!(
        by_ssh.ask,
        Held {
            passphrase: true,
            ..none
        }
    );

    let empty = split(&colon("a"), &colon("b"), |_| Vec::new());
    assert!(!empty.silent.movable() && !empty.ask.movable());
}

#[test]
fn a_jump_host_secret_is_its_own_proof() {
    let (_d, home) = temp_home();
    let known = Users { db: "u", ..COLON };
    let old = at_w(&full("a", &known));
    let pairs = stored(&old, &at_w(&full("b", &known)), &home);
    let store = MemoryStore::new();
    save(&store, &hpp("a", "h:3@bastion:22"));
    let held = probe_all(&store, pairs).moves.remove(0).held.unwrap();
    assert!(held.silent.ssh_jump && !held.ask.movable(), "{held:?}");
}

#[test]
fn an_exact_pair_is_silent_and_a_same_login_pair_asks() {
    for (db, silent) in [("x", true), ("y", false)] {
        let (old, new) = (at_w(&pg("a", "x", "x", "")), at_w(&pg("b", "x", db, "")));
        let r = secret_renames(&old, &new).remove(0);
        let keys = rename_keys(&old, &new, &r, None);
        let store = MemoryStore::new();
        save(&store, &old.secret_target("a").unwrap());
        let held = probe_all(&store, vec![(r, keys)])
            .moves
            .remove(0)
            .held
            .unwrap();
        assert_eq!(
            (held.silent.movable(), held.ask.movable()),
            (silent, !silent)
        );
    }
}

#[test]
fn an_unreadable_ca_is_an_error_and_proves_nothing() {
    let (_d, home) = temp_home();
    let ca = |name: &str| pg(name, "u:1", "d", "tls_ca = \"gone.pem\"\n");
    let one = stored(&at_w(&ca("a")), &at_w(&ca("b")), &home);
    let probed = probe_all(&MemoryStore::new(), one).moves;
    assert!(
        matches!(probed[0].held, Err(SecretError::TlsCaUnreadable { .. })),
        "{:?}",
        probed[0].held.as_ref().err()
    );
    let old = at_w(&format!("{}{}", ca("a"), ca("b")));
    let many = stored(&old, &at_w(&ca("c")), &home);
    assert_eq!(many.len(), 2);
    assert!(probe_all(&MemoryStore::new(), many).moves.is_empty());
}

#[test]
fn the_withheld_question_says_what_it_cannot_tell() {
    let (_d, home) = temp_home();
    let says = |db: &str| {
        let (old, new) = (
            at_w(&pg("a", "x:1", "x", "")),
            at_w(&pg("b", "x:1", db, "")),
        );
        let (r, _) = stored(&old, &new, &home).remove(0);
        let held = Held {
            password: true,
            ..Held::default()
        };
        let ask = move_ask(&r, held);
        assert_eq!(ask.title.to_string(), "Move the saved secret to b?");
        assert_eq!(ask.choices[0].label.to_string(), "Keep under a");
        ask.detail.unwrap().to_string()
    };
    assert_eq!(
        says("x"),
        "a looks renamed to b in dbento.toml, but part of its login is withheld, so Dbento can't tell whether it is the same one. Saved password for: (withheld)@127.0.0.1:9/x. Now: (withheld)@127.0.0.1:9/x. Move it only if this is the same login."
    );
    assert_eq!(
        says("y"),
        "a was renamed to b in dbento.toml, and these settings changed too: database. Saved password for: (withheld)@127.0.0.1:9/x. Now: (withheld)@127.0.0.1:9/y. Part of the login is withheld and may differ too. Move it only if this is the same login."
    );
}

#[test]
fn the_withheld_variable_hint_says_the_login_may_differ() {
    let (_d, home) = temp_home();
    let (old, new) = (
        at_w(&pg("a", "x:1", "x", "")),
        at_w(&pg("b", "y:2", "x", "")),
    );
    let (r, _) = stored(&old, &new, &home).remove(0);
    assert_eq!(
        env_lines(&r, Held::default(), &env_with(&["DBENTO_SECRET_A"])),
        [
            "DBENTO_SECRET_A -> DBENTO_SECRET_B: part of the login is withheld and may differ; rename it only if this is the same login"
        ]
    );
}

/// The keys `name` has in the file at `dir` now, in every slot.
fn keys_of(dir: &Path, name: &str, hop: &str, ssh: &str) -> Vec<SecretKey> {
    let ws = Workspace::open(dir).unwrap();
    vec![
        ws.secret_target(name).unwrap(),
        ws.ssh_password_target(name, ssh).unwrap(),
        ws.ssh_jump_password_target(name, hop).unwrap(),
        ws.proxy_password_target(name).unwrap(),
        ws.ai_password_target(name).unwrap(),
    ]
}

#[gpui_kit::test]
fn closed_a_colon_user_renamed_keeps_every_secret(cx: &mut TestAppContext) {
    let a = app(cx, &full("nopg", &COLON), memory(), no_env());
    let old = keys_of(&a.dir, "nopg", "h:3@bastion:22", "s:2@jump:22");
    old.iter().for_each(|k| a.save(k));
    let seen = format!("{LITE}{}", full("nopg", &MASKED));
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &full("pg2", &COLON));
    let new = keys_of(&a.dir, "pg2", "h:3@bastion:22", "s:2@jump:22");
    wait_real(cx, "the moved secrets", |_| new.iter().all(|k| a.holds(k)));
    wait_real(cx, "the old entries gone", |_| {
        !old.iter().any(|k| a.holds(k))
    });
    assert!(!present(cx, win, "confirm-dialog"), "all of it is proven");
}

#[gpui_kit::test]
fn closed_a_different_colon_user_takes_nothing_and_hears_nothing(cx: &mut TestAppContext) {
    let a = app(
        cx,
        &with_zw(&pg("nopg", "alice:x", "x", "")),
        memory(),
        no_env(),
    );
    a.save(&a.password("nopg"));
    let seen = format!("{LITE}{}", with_zw(&pg("nopg", "(withheld)", "x", "")));
    let body = format!("{}{}", pg("pg2", "bob:y", "x", ""), zw("zw2"));
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &body);
    a.witnessed(cx);
    assert!(!present(cx, win, "confirm-dialog"));
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

/// Waits until `win` asks about a login it cannot see.
fn asked_blind(cx: &mut TestAppContext, win: AnyWindowHandle) -> String {
    wait_real(cx, "the question", |cx| {
        label_of(cx, win, "confirm-detail").is_some_and(|d| d.contains("looks renamed to"))
    });
    let detail = label_of(cx, win, "confirm-detail").unwrap();
    assert!(!detail.contains(SECRET), "the question shows no secret");
    detail
}

#[gpui_kit::test]
fn closed_a_passphrase_without_proof_asks(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "alice:x", "x", KEY), memory(), no_env());
    a.save(&a.passphrase("nopg"));
    let seen = format!("{LITE}{}", pg("nopg", "(withheld)", "x", KEY));
    let body = pg("pg2", "alice:x", "x", KEY);
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &body);
    let detail = asked_blind(cx, win);
    assert!(detail.contains("Saved key passphrase for:"), "{detail}");
    assert!(!a.holds(&a.passphrase("pg2")), "nothing moves unasked");
    click_id(cx, win, "rename-secret-move");
    wait_real(cx, "the moved passphrase", |_| {
        a.holds(&a.passphrase("pg2")) && !a.holds(&a.passphrase("nopg"))
    });
}

#[gpui_kit::test]
fn closed_a_passphrase_moves_with_a_proven_password(cx: &mut TestAppContext) {
    let a = app(cx, &pg("nopg", "alice:x", "x", KEY), memory(), no_env());
    a.save(&a.password("nopg"));
    a.save(&a.passphrase("nopg"));
    let seen = format!("{LITE}{}", pg("nopg", "(withheld)", "x", KEY));
    let body = pg("pg2", "alice:x", "x", KEY);
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &body);
    wait_real(cx, "the moved secrets", |_| {
        a.holds(&a.password("pg2")) && a.holds(&a.passphrase("pg2"))
    });
    assert!(!present(cx, win, "confirm-dialog"));
}

#[gpui_kit::test]
fn closed_another_account_on_the_same_bastion_gets_nothing_unasked(cx: &mut TestAppContext) {
    let tunnel = |name: &str, user: &str| {
        format!(
            "{}[connections.{name}.ssh]\nhost = \"jump\"\nuser = \"ops\"\n",
            pg(name, user, "x", "")
        )
    };
    let a = app(cx, &tunnel("a", "alice:x"), memory(), no_env());
    let dir = a.dir.clone();
    let ssh = |name: &str| {
        [
            SecretKey::ssh_password(&dir, name, "ops@jump:22"),
            SecretKey::ssh_key_passphrase(&dir, name),
        ]
    };
    a.save(&a.password("a"));
    ssh("a").iter().for_each(|k| a.save(k));
    let seen = format!("{LITE}{}", tunnel("a", "(withheld)"));
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &tunnel("b", "bob:y"));
    let none_moved = || !ssh("b").iter().any(|k| a.holds(k)) && !a.holds(&a.password("b"));
    let detail = asked_blind(cx, win);
    assert!(
        detail.contains("Saved SSH password and SSH key passphrase for:"),
        "{detail}"
    );
    assert!(none_moved(), "nothing moves before the answer");
    click_id(cx, win, "rename-secret-keep");
    cx.run_until_parked();
    assert!(!present(cx, win, "confirm-dialog"), "one question");
    assert!(none_moved(), "nor after Keep");
    assert!(a.holds(&a.password("a")) && ssh("a").iter().all(|k| a.holds(k)));
}

#[gpui_kit::test]
fn closed_the_proven_secrets_move_before_the_question_about_the_rest(cx: &mut TestAppContext) {
    let tunnel = |name: &str, settings: &str| {
        format!(
            "{}[connections.{name}.ssh]\nhost = \"jump\"\nuser = \"ops\"\n",
            pg(name, "x", "x", settings)
        )
    };
    let a = app(cx, &tunnel("nopg", FLAGGED), memory(), no_env());
    let phrase = |name: &str| SecretKey::ssh_key_passphrase(&a.dir, name);
    a.save(&a.password("nopg"));
    a.save(&phrase("nopg"));
    let masked = "settings = { application_name = \"(withheld)\" }\n";
    let seen = format!("{LITE}{}", tunnel("nopg", masked));
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &tunnel("pg2", FLAGGED));
    let detail = asked_blind(cx, win);
    assert!(detail.contains("Saved SSH key passphrase for:"), "{detail}");
    assert!(a.holds(&a.password("pg2")), "the password is proven");
    assert!(!a.holds(&phrase("pg2")));
    click_id(cx, win, "rename-secret-keep");
    cx.run_until_parked();
    assert!(a.holds(&phrase("nopg")) && !a.holds(&phrase("pg2")));
}

#[gpui_kit::test]
fn open_two_colon_users_are_compared_by_their_real_values(cx: &mut TestAppContext) {
    let three = |a: &str, b: &str, c: String| {
        format!(
            "{}{}{c}",
            pg(a, "alice:x", "x", ""),
            pg(b, "bob:y", "x", "")
        )
    };
    let before = three("a", "b", pg("c", "carol:z", "x", ""));
    let a = app(cx, &before, memory(), no_env());
    for name in ["a", "b", "c"] {
        a.save(&a.password(name));
    }
    a.outside(cx, &three("a2", "b2", pg("c2", "dave:z", "x", "")));
    wait_real(cx, "both moves", |_| {
        a.holds(&a.password("a2")) && a.holds(&a.password("b2"))
    });
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(a.holds(&a.password("c")) && !a.holds(&a.password("c2")));
}

#[gpui_kit::test]
fn closed_look_alikes_that_stay_behind_are_said_once(cx: &mut TestAppContext) {
    let two = |a: &str, b: &str| {
        format!(
            "{}{}",
            bastioned(a, "alice:x", "d1"),
            bastioned(b, "bob:y", "d2")
        )
    };
    let a = app(cx, &with_zw(&two("a", "b")), memory(), no_env());
    let ssh = |name: &str| SecretKey::ssh_password(&a.dir, name, "ops@jump:22");
    a.save(&ssh("a"));
    a.save(&ssh("b"));
    let masked = two("a", "b")
        .replace("alice:x", "(withheld)")
        .replace("bob:y", "(withheld)");
    let seen = format!("{LITE}{}", with_zw(&masked));
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &with_zw(&two("c", "e")));
    wait_real(cx, "the notice", |cx| present(cx, win, "save-error-ok"));
    let detail = label_of(cx, win, "confirm-detail").unwrap();
    assert!(
        detail.contains("Secrets saved for a and b stay") && !detail.contains(SECRET),
        "{detail}"
    );
    click_id(cx, win, "save-error-ok");
    cx.run_until_parked();
    assert!(!present(cx, win, "confirm-dialog"), "one notice for both");
    let saved = ["a", "b"].map(|name| a.holds(&ssh(name)));
    let moved = ["c", "e"].map(|name| a.holds(&ssh(name)));
    assert_eq!((saved, moved), ([true; 2], [false; 2]));
    // The next start finds only the ride-along rename.
    wait_real(cx, "the new snapshot", |_| {
        a.seen_on_disk()
            .is_some_and(|s| s.contains("[connections.e]"))
    });
    let body = format!("{LITE}{}{}", two("c", "e"), zw("zw2"));
    std::fs::write(a.dir.join("dbento.toml"), body).unwrap();
    let win = a.restart(cx);
    a.witnessed(cx);
    assert!(!present(cx, win, "confirm-dialog"));
}

#[gpui_kit::test]
fn closed_a_withheld_rename_with_a_locked_keychain_waits(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::reading(Some(unavailable())));
    let a = app(cx, &pg("nopg", "alice:x", "x", ""), shared, no_env());
    let old = a.password("nopg");
    a.save(&old);
    let seen = format!("{LITE}{}", pg("nopg", "(withheld)", "x", ""));
    let (win, _other) = restarted_with(cx, &a, Some(&seen), &pg("pg2", "alice:x", "x", ""));
    let detail = waiting(cx, win);
    assert!(!detail.contains("alice"), "{detail}");
    assert!(store.inner.get(&old).unwrap().is_some());
    assert!(store.inner.get(&a.password("pg2")).unwrap().is_none());
    a.remembers(cx, "nopg");
    store.set_get(None);
    click_id(cx, win, "rename-waits-retry");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("pg2")));
}

/// `store` twice: to switch, and as the app takes it.
pub(crate) fn shared(store: Broken) -> (Arc<Broken>, Arc<dyn SecretStore>) {
    let store = Arc::new(store);
    (Arc::clone(&store), store)
}

/// Waits for the question about passwords that could not be moved yet; its text.
pub(crate) fn waiting(cx: &mut TestAppContext, win: AnyWindowHandle) -> String {
    wait_real(cx, "the waiting question", |cx| {
        present(cx, win, "rename-waits-retry")
    });
    let detail = label_of(cx, win, "confirm-detail").unwrap();
    assert!(!detail.contains(SECRET), "the question shows no secret");
    detail
}

impl App {
    /// Waits until this workspace is the one state.json saved last, then checks that its list
    /// still has `name`.
    pub(crate) fn remembers(&self, cx: &mut TestAppContext, name: &str) {
        wait_real(cx, "the state write", |_| {
            let saved = load_json::<SavedState>(&self.state()).value;
            saved
                .sessions
                .first()
                .is_some_and(|s| s.workspace == self.dir)
        });
        let seen = self.seen_on_disk().unwrap();
        assert!(seen.contains(&format!("[connections.{name}]")), "{seen}");
    }
    /// Waits until state.json has `name` in this workspace's list, so the rename to it is done.
    fn settled_on(&self, cx: &mut TestAppContext, name: &str) {
        let header = format!("[connections.{name}]");
        wait_real(cx, "the new snapshot", |_| {
            self.seen_on_disk().is_some_and(|s| s.contains(&header))
        });
    }
    fn write(&self, body: &str) {
        std::fs::write(self.dir.join("dbento.toml"), format!("{LITE}{body}")).unwrap();
    }
}

#[gpui_kit::test]
fn closed_a_rename_met_by_a_locked_keychain_moves_at_the_next_start(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("nopg", "x", "x", ""), shared, no_env());
    a.save(&a.password("nopg"));
    let _other = a.away(cx);
    a.write(&pg("pg2", "x", "x", ""));
    store.set_get(Some(unavailable()));
    let win = a.restart(cx);
    waiting(cx, win);
    a.remembers(cx, "nopg");
    store.set_get(None);
    let win = a.restart(cx);
    wait_real(cx, "the moved password", |_| a.holds(&a.password("pg2")));
    assert!(!a.holds(&a.password("nopg")));
    a.settled_on(cx, "pg2");
    assert!(!present(cx, win, "confirm-dialog"));
}

#[gpui_kit::test]
fn a_locked_keychain_is_named_once_for_every_rename(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let before = format!("{}{}", pg("a", "x", "x", ""), pg("b", "y", "x", ""));
    let a = app(cx, &before, shared, no_env());
    store.set_get(Some(unavailable()));
    let read = store.reads();
    a.while_closed(
        cx,
        &format!("{}{}", pg("a2", "x", "x", ""), pg("b2", "y", "x", "")),
    );
    let detail = waiting(cx, a.win);
    assert!(
        detail.starts_with("a was renamed to a2 and b to b2 in dbento.toml, but"),
        "{detail}"
    );
    assert_eq!(store.reads(), read + 1, "one unlock prompt");
    a.remembers(cx, "a");
    a.remembers(cx, "b");
    click_id(cx, a.win, "rename-waits-later");
    cx.run_until_parked();
    assert!(!present(cx, a.win, "confirm-dialog"), "one dialog");
}

#[gpui_kit::test]
fn try_again_asks_once_more_while_the_keychain_stays_locked(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("nopg", "x", "x", ""), shared, no_env());
    a.save(&a.password("nopg"));
    store.set_get(Some(unavailable()));
    a.outside(cx, &pg("pg2", "x", "x", ""));
    waiting(cx, a.win);
    let read = store.reads();
    click_id(cx, a.win, "rename-waits-retry");
    wait_real(cx, "the second check", |_| store.reads() > read);
    waiting(cx, a.win);
    assert_eq!(store.reads(), read + 1);
    store.set_get(None);
    click_id(cx, a.win, "rename-waits-retry");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("pg2")));
    assert!(!a.holds(&a.password("nopg")));
    a.settled_on(cx, "pg2");
    assert!(!present(cx, a.win, "confirm-dialog"));
}

#[gpui_kit::test]
fn after_not_now_no_reload_reads_the_keychain_but_a_new_rename_is_said(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let two = |a: &str, b: &str| format!("{}{}", pg(a, "x", "x", ""), pg(b, "y", "x", ""));
    let a = app(cx, &two("a", "b"), shared, no_env());
    a.save(&a.password("a"));
    a.save(&a.password("b"));
    store.set_get(Some(unavailable()));
    a.outside(cx, &two("a2", "b"));
    waiting(cx, a.win);
    click_id(cx, a.win, "rename-waits-later");
    let read = store.reads();
    a.outside(cx, &format!("{}{}", two("a2", "b"), pg("c", "z", "x", "")));
    cx.run_until_parked();
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "nothing was renamed this time"
    );
    // Another rename is said without a prompt, and waits like the first one.
    a.outside(cx, &format!("{}{}", two("a2", "b2"), pg("c", "z", "x", "")));
    let detail = waiting(cx, a.win);
    assert!(
        detail.starts_with("a was renamed to a2 and b to b2 "),
        "{detail}"
    );
    assert_eq!(store.reads(), read, "no unlock prompt");
    store.set_get(None);
    click_id(cx, a.win, "rename-waits-retry");
    wait_real(cx, "both moves", |_| {
        a.holds(&a.password("a2")) && a.holds(&a.password("b2"))
    });
}

#[gpui_kit::test]
fn a_name_that_came_after_the_wait_and_went_again_is_said(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let two = |a: &str, b: &str| format!("{}{}", pg(a, "x", "x", ""), pg(b, "y", "x", ""));
    let a = app(cx, &pg("a", "x", "x", ""), shared, no_env());
    store.set_get(Some(unavailable()));
    a.outside(cx, &pg("a2", "x", "x", ""));
    waiting(cx, a.win);
    click_id(cx, a.win, "rename-waits-later");
    a.outside(cx, &two("a2", "late"));
    a.outside(cx, &two("a2", "later"));
    let detail = waiting(cx, a.win);
    assert!(
        detail.starts_with("a was renamed to a2 in")
            && detail.contains("Try again does not look under late (now later): enter"),
        "{detail}"
    );
}

#[gpui_kit::test]
fn a_second_rename_while_the_question_is_open_moves_to_the_last_name(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("a", "x", "x", ""), shared, no_env());
    a.save(&a.password("a"));
    store.set_get(Some(unavailable()));
    a.outside(cx, &pg("b", "x", "x", ""));
    let detail = waiting(cx, a.win);
    assert!(detail.starts_with("a was renamed to b in"), "{detail}");
    a.outside(cx, &pg("c", "x", "x", ""));
    wait_real(cx, "the question to name c", |cx| {
        label_of(cx, a.win, "confirm-detail")
            .is_some_and(|d| d.starts_with("a was renamed to c in"))
    });
    let detail = waiting(cx, a.win);
    assert!(
        detail.contains(
            " opens. A password saved under b since then stays there: enter it again for c.\n"
        ) && !detail.contains("does not look under"),
        "{detail}"
    );
    a.remembers(cx, "a");
    store.set_get(None);
    click_id(cx, a.win, "rename-waits-retry");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("c")));
    assert!(!a.holds(&a.password("a")));
    cx.run_until_parked();
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "one question at most"
    );
}

/// Renames `nopg` to `pg2` behind a locked keychain, makes `body` the file before the user
/// unlocks and tries again, and checks that nopg's password went nowhere.
fn retried_without_a_move(cx: &mut TestAppContext, body: &str, prepare: impl FnOnce(&App)) -> App {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &with_zw(&pg("nopg", "x", "x", "")), shared, no_env());
    a.save(&a.password("nopg"));
    prepare(&a);
    store.set_get(Some(unavailable()));
    a.outside(cx, &format!("{}{}", pg("pg2", "x", "x", ""), zw("zw2")));
    waiting(cx, a.win);
    a.outside(cx, &format!("{body}{}", zw("zw2")));
    let old = a.password("nopg");
    store.set_get(None);
    click_id(cx, a.win, "rename-waits-retry");
    a.witnessed(cx);
    a.settled_on(cx, "zw2");
    assert!(a.holds(&old), "nopg's password stays");
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "nothing to ask about"
    );
    a
}

#[gpui_kit::test]
fn a_waiting_password_never_follows_to_another_host(cx: &mut TestAppContext) {
    let elsewhere = pg("pg2", "x", "x", "").replace("127.0.0.1", "127.0.0.2");
    let a = retried_without_a_move(cx, &elsewhere, |_| ());
    assert!(!a.holds(&a.password("pg2")) && !a.holds(&a.password("nopg").renamed("pg2")));
}

#[gpui_kit::test]
fn a_waiting_password_never_follows_to_another_user(cx: &mut TestAppContext) {
    let a = retried_without_a_move(cx, &pg("pg2", "y", "x", ""), |_| ());
    assert!(!a.holds(&a.password("pg2")) && !a.holds(&a.password("nopg").renamed("pg2")));
}

#[gpui_kit::test]
fn a_waiting_password_never_replaces_the_new_names_own(cx: &mut TestAppContext) {
    let a = retried_without_a_move(cx, &pg("pg2", "x", "x", ""), |a| {
        let own = a.password_as("pg2", "nopg");
        a.store.set(&own, &Secret::new("typed")).unwrap();
    });
    assert_eq!(
        a.store.get(&a.password("pg2")).unwrap().unwrap().expose(),
        "typed"
    );
}

#[gpui_kit::test]
fn a_waiting_password_stays_when_its_name_is_used_again(cx: &mut TestAppContext) {
    let both = format!("{}{}", pg("nopg", "x", "x", ""), pg("pg2", "x", "x", ""));
    let a = retried_without_a_move(cx, &both, |_| ());
    assert!(!a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn a_waiting_password_moves_to_neither_of_two_look_alikes(cx: &mut TestAppContext) {
    let both = format!("{}{}", pg("pg2", "x", "x", ""), pg("pg3", "x", "x", ""));
    let a = retried_without_a_move(cx, &both, |_| ());
    assert!(!a.holds(&a.password("pg2")) && !a.holds(&a.password("pg3")));
}

#[gpui_kit::test]
fn leave_it_there_forgets_the_rename(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("nopg", "x", "x", ""), shared, no_env());
    a.save(&a.password("nopg"));
    store.set_get(Some(unavailable()));
    a.outside(cx, &pg("pg2", "x", "x", ""));
    waiting(cx, a.win);
    click_id(cx, a.win, "rename-waits-leave");
    a.settled_on(cx, "pg2");
    store.set_get(None);
    a.while_closed(cx, &pg("pg2", "x", "x", ""));
    assert!(!present(cx, a.win, "confirm-dialog"));
    assert!(a.holds(&a.password("nopg")) && !a.holds(&a.password("pg2")));
}

#[gpui_kit::test]
fn a_keychain_that_locks_during_the_move_waits_too(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let two = |a: &str, b: &str| format!("{}{}", pg(a, "x", "x", ""), pg(b, "y", "x", ""));
    let a = app(cx, &two("a", "b"), shared, no_env());
    a.save(&a.password("a"));
    a.save(&a.password("b"));
    *store.set.lock().unwrap() = Some(unavailable());
    a.outside(cx, &two("a2", "b2"));
    let detail = waiting(cx, a.win);
    assert!(
        detail.starts_with("a was renamed to a2 and b to b2 "),
        "{detail}"
    );
    assert!(!present(cx, a.win, "save-error-ok"));
    *store.set.lock().unwrap() = None;
    click_id(cx, a.win, "rename-waits-retry");
    wait_real(cx, "both moves", |_| {
        a.holds(&a.password("a2")) && a.holds(&a.password("b2"))
    });
}

#[gpui_kit::test]
fn closed_without_a_keychain_the_rename_waits_without_a_question(cx: &mut TestAppContext) {
    let a = app_in(
        cx,
        &with_zw(&pg("nopg", "x", "x", "")),
        memory(),
        no_env(),
        true,
    );
    let old = a.password("nopg");
    a.while_closed(cx, &both_renamed());
    a.witnessed(cx);
    assert!(!present(cx, a.win, "confirm-dialog"));
    a.remembers(cx, "nopg");
    // The next start reaches the keychain, where the password still is.
    a.save(&old);
    a.restart(cx);
    wait_real(cx, "the moved password", |_| a.holds(&a.password("pg2")));
    a.settled_on(cx, "pg2");
}

#[test]
fn a_check_stops_at_the_first_unavailable_read() {
    let (_d, home) = temp_home();
    let two = |a: &str, b: &str| {
        at_w(&format!(
            "{}{}",
            bastioned(a, "alice", "d1"),
            bastioned(b, "bob", "d2")
        ))
    };
    let (old, new) = (two("a", "b"), two("c", "e"));
    let renames = secret_renames(&old, &new).into_iter();
    let pairs = renames.map(|r| {
        let keys = rename_keys(&old, &new, &r, Some(&home));
        (r, keys)
    });
    let store = Broken::reading(Some(unavailable()));
    let all = probe_all(&store, pairs.collect());
    assert_eq!(store.reads(), 1);
    let waits = all.waits.unwrap();
    let names: Vec<_> = (waits.renames.iter())
        .map(|r| (r.from.as_str(), r.to.as_str()))
        .collect();
    assert_eq!(names, [("a", "c"), ("b", "e")]);
    assert!(matches!(waits.why, SecretError::Unavailable { .. }));
}

#[test]
fn the_waiting_question_says_what_was_renamed_and_what_each_answer_does() {
    let list = |names: &[(&str, &str)]| {
        let one = |(from, to): &(&str, &str)| {
            let side = |name: &str| at_w(&pg(name, "x", "x", ""));
            secret_renames(&side(from), &side(to)).remove(0)
        };
        names.iter().map(one).collect::<Vec<_>>()
    };
    let detail = |renames: &[(&str, &str)], late: &[(&str, &str)]| {
        waits_ask(&list(renames), &list(late), &unavailable())
            .detail
            .unwrap()
            .to_string()
    };
    let ask = waits_ask(&list(&[("staging", "prod")]), &[], &unavailable());
    assert_eq!(ask.title.to_string(), "Saved passwords not moved yet");
    assert_eq!(
        ask.detail.unwrap().to_string(),
        "staging was renamed to prod in dbento.toml, but the keychain could not be read, so anything saved for it is still under staging. Unlock the keychain, then choose Try again. Not now checks again the next time this workspace opens.
the keychain is unavailable: no keychain"
    );
    let buttons: Vec<_> = (ask.choices.iter())
        .map(|c| (c.id, c.label.to_string(), c.danger))
        .collect();
    assert_eq!(
        buttons,
        [
            ("rename-waits-later", "Not now".to_owned(), false),
            ("rename-waits-retry", "Try again".to_owned(), false),
            ("rename-waits-leave", "Leave it there".to_owned(), false),
        ]
    );
    assert_eq!((ask.default, ask.cancel), (0, 0));
    let three = detail(&[("a", "b"), ("c", "d"), ("e", "f")], &[]);
    assert!(
        three.starts_with("a was renamed to b, c to d and e to f in dbento.toml, but the keychain could not be read, so anything saved for them is still under the old names. "),
        "{three}"
    );
    // A look-alike may have gone to either.
    let either = detail(&[("a", "b"), ("a", "c")], &[]);
    assert!(
        either.starts_with("a was renamed to another name in"),
        "{either}"
    );
    let late = detail(&[("a", "b")], &[("c", "d")]);
    assert!(
        late.contains(" opens. Try again does not look under c (now d): enter anything saved there again in Edit connection.
"),
        "{late}"
    );
    let on = detail(&[("a", "c"), ("d", "f")], &[("b", "c"), ("e", "f")]);
    assert!(
        on.contains(" opens. A password saved under b (now c) and e (now f) since then stays there: enter it again for the new name.\n"),
        "{on}"
    );
    let names: Vec<String> = (0..12).map(|i| format!("c{i:02}")).collect();
    let many: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "z")).collect();
    let many = detail(&many, &[]);
    assert!(
        many.contains("c09 to z and 2 more in dbento.toml") && !many.contains("c10"),
        "{many}"
    );
}

/// `a` saved for user x and `b` for user v, renamed with `a` moved to another database as well,
/// which asks.
fn asking_behind(cx: &mut TestAppContext, store: Arc<dyn SecretStore>) -> App {
    let before = format!("{}{}", pg("a", "x", "x", ""), pg("b", "v", "x", ""));
    let a = app(cx, &before, store, no_env());
    a.save(&a.password("a"));
    a.save(&a.password("b"));
    a.outside(cx, &a2_and(&pg("y", "v", "x", "")));
    asked(cx, &a, "a");
    a
}

fn a2_and(rest: &str) -> String {
    format!("{}{rest}", pg("a2", "x", "y", ""))
}

#[gpui_kit::test]
fn a_name_changed_again_while_move_is_asked_is_asked_about_anew(cx: &mut TestAppContext) {
    let a = app(cx, &pg("a", "x", "x", ""), memory(), no_env());
    a.save(&a.password("a"));
    a.outside(cx, &pg("b", "x", "y", ""));
    asked(cx, &a, "a");
    a.outside(cx, &pg("c", "x", "y", ""));
    a.remembers(cx, "a");
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the question about c", |cx| {
        label_of(cx, a.win, "confirm-detail").is_some_and(|d| d.starts_with("a was renamed to c "))
    });
    assert!(!a.holds(&a.password("c")), "nothing moves unasked");
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("c")));
    assert!(!a.holds(&a.password("a")));
    a.settled_on(cx, "c");
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "two questions, not more"
    );
}

#[gpui_kit::test]
fn an_exact_rename_renamed_on_behind_a_question_still_moves(cx: &mut TestAppContext) {
    let a = asking_behind(cx, memory());
    a.outside(cx, &a2_and(&pg("z", "v", "x", "")));
    click_id(cx, a.win, "rename-secret-keep");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("z")));
    assert!(!a.holds(&a.password("b")) && !a.holds(&a.password("b").renamed("y")));
    a.settled_on(cx, "z");
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "Keep is not asked about again"
    );
    assert!(a.holds(&a.password("a")), "a was kept");
}

#[gpui_kit::test]
fn a_connection_added_and_renamed_behind_a_question_moves_too(cx: &mut TestAppContext) {
    let a = app(cx, &pg("a", "x", "x", ""), memory(), no_env());
    a.save(&a.password("a"));
    a.outside(cx, &a2_and(&pg("new", "v", "x", "")));
    asked(cx, &a, "a");
    a.save(&a.password("new"));
    a.outside(cx, &a2_and(&pg("newer", "v", "x", "")));
    click_id(cx, a.win, "rename-secret-keep");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("newer")));
    a.settled_on(cx, "newer");
}

#[gpui_kit::test]
fn one_check_runs_at_a_time(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = asking_behind(cx, shared);
    store.set_get(Some(unavailable()));
    let read = store.reads();
    a.outside(cx, &a2_and(&pg("z", "v", "x", "")));
    cx.run_until_parked();
    assert_eq!(store.reads(), read, "no second check beside the first");
    click_id(cx, a.win, "rename-secret-keep");
    let detail = waiting(cx, a.win);
    assert!(detail.starts_with("b was renamed to z in"), "{detail}");
    assert_eq!(store.reads(), read + 1, "one unlock prompt");
    cx.run_until_parked();
    assert_eq!(store.reads(), read + 1, "and no check after it");
}

#[gpui_kit::test]
fn a_rename_taken_back_while_asked_ends_the_check(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("a", "x", "x", ""), shared, no_env());
    a.save(&a.password("a"));
    a.outside(cx, &pg("b", "x", "y", ""));
    asked(cx, &a, "a");
    a.outside(cx, &pg("a", "x", "x", ""));
    click_id(cx, a.win, "rename-secret-move");
    cx.run_until_parked();
    let read = store.reads();
    cx.run_until_parked();
    assert_eq!(store.reads(), read, "it does not go on checking");
    assert!(!present(cx, a.win, "confirm-dialog"), "nothing is left");
    assert!(a.holds(&a.password("a")), "a kept its password");
}

#[gpui_kit::test]
fn a_question_goes_with_its_workspace_and_comes_back_with_it(cx: &mut TestAppContext) {
    let a = app(cx, &pg("a", "x", "x", ""), memory(), no_env());
    a.save(&a.password("a"));
    a.outside(cx, &pg("a2", "x", "y", ""));
    asked(cx, &a, "a");
    let _other = a.away(cx);
    assert!(
        !present(cx, a.win, "confirm-dialog"),
        "the other workspace shows no question of this one"
    );
    a.open(cx, &a.dir);
    asked(cx, &a, "a");
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("a2")));
    a.settled_on(cx, "a2");
    assert!(!present(cx, a.win, "confirm-dialog"), "asked once");
}

/// Answers `id` for one folder in the moment the window goes to a second one, whose connections
/// are the same and whose own rename waits. The answer must change neither of them.
fn answered_while_leaving(cx: &mut TestAppContext, id: &'static str) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("a", "x", "x", ""), shared, no_env());
    a.save(&a.password("a"));
    let two = support::fixture("", "");
    let dir = two.ws.dir().to_path_buf();
    let write = |body: &str| {
        std::fs::write(dir.join("dbento.toml"), format!("{LITE}{body}")).unwrap();
    };
    write(&pg("a", "x", "x", ""));
    let theirs = SecretKey::password(&dir, "a", &support::pin_of(&dir, "a"));
    a.save(&theirs);
    a.open(cx, &dir);
    a.open(cx, &a.dir);
    let waits = id.starts_with("rename-waits");
    if waits {
        store.set_get(Some(unavailable()));
    }
    a.outside(cx, &pg("a2", "x", "y", ""));
    wait_real(cx, "the question", |cx| present(cx, a.win, id));
    write(&pg("a2", "x", "y", ""));
    store.set_get(Some(unavailable()));
    let (shell, to) = (a.shell.clone(), dir.clone());
    cx.update_window(a.win, |_, w, cx| {
        w.click(id, cx);
        shell.update(cx, |s, cx| s.open_workspace(to, w, cx));
    })
    .unwrap();
    waiting(cx, a.win);
    store.set_get(None);
    click_id(cx, a.win, "rename-waits-retry");
    asked(cx, &a, "a");
    assert!(
        a.holds(&theirs) && a.holds(&a.password("a")),
        "{id}: nothing moved in either"
    );
    click_id(cx, a.win, "rename-secret-move");
    wait_real(cx, "the second folder's move", |_| !a.holds(&theirs));
    a.open(cx, &a.dir);
    asked(cx, &a, "a");
}

#[gpui_kit::test]
fn keep_is_no_answer_for_another_workspace(cx: &mut TestAppContext) {
    answered_while_leaving(cx, "rename-secret-keep");
}

#[gpui_kit::test]
fn move_is_no_answer_for_another_workspace(cx: &mut TestAppContext) {
    answered_while_leaving(cx, "rename-secret-move");
}

#[gpui_kit::test]
fn not_now_is_no_answer_for_another_workspace(cx: &mut TestAppContext) {
    answered_while_leaving(cx, "rename-waits-later");
}

#[gpui_kit::test]
fn try_again_is_no_answer_for_another_workspace(cx: &mut TestAppContext) {
    answered_while_leaving(cx, "rename-waits-retry");
}

#[gpui_kit::test]
fn leave_it_there_is_no_answer_for_another_workspace(cx: &mut TestAppContext) {
    answered_while_leaving(cx, "rename-waits-leave");
}

/// Runs `first`, then closes the window in the same moment, with text typed late that can't be
/// written, and answers Keep open.
fn kept_open(
    cx: &mut TestAppContext,
    a: &App,
    first: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let drafts = AppPaths::in_dir(a._files.path()).drafts;
    let shell = a.shell.clone();
    cx.update_window(a.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            first(s, w, cx);
            assert!(!s.request_close(w, cx), "the open tab holds the window");
            let tab = s.tab().unwrap().clone();
            tab.update(cx, |t, cx| t.set_sql("SELECT 'late'", w, cx));
        });
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(&drafts);
    std::fs::write(&drafts, "").unwrap();
    wait_real(cx, "Keep open", |cx| present(cx, a.win, "discard-keep"));
    click_id(cx, a.win, "discard-keep");
}

#[gpui_kit::test]
fn a_check_that_ends_while_the_window_closes_runs_again_after_keep_open(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("a", "x", "x", ""), shared, no_env());
    a.save(&a.password("a"));
    support::open_connection_row(cx, a.win, "lite");
    store.set_get(Some(unavailable()));
    a.write(&pg("b", "x", "x", ""));
    kept_open(cx, &a, |s, w, cx| s.workspace_files_changed(w, cx));
    waiting(cx, a.win);
    store.set_get(None);
    click_id(cx, a.win, "rename-waits-retry");
    wait_real(cx, "the moved password", |_| a.holds(&a.password("b")));
}

#[gpui_kit::test]
fn try_again_while_the_window_closes_is_done_after_keep_open(cx: &mut TestAppContext) {
    let (store, shared) = shared(Broken::default());
    let a = app(cx, &pg("a", "x", "x", ""), shared, no_env());
    a.save(&a.password("a"));
    support::open_connection_row(cx, a.win, "lite");
    store.set_get(Some(unavailable()));
    a.outside(cx, &pg("b", "x", "x", ""));
    waiting(cx, a.win);
    store.set_get(None);
    cx.update_window(a.win, |_, w, cx| w.click("rename-waits-retry", cx))
        .unwrap();
    kept_open(cx, &a, |_, _, _| ());
    wait_real(cx, "the moved password", |_| a.holds(&a.password("b")));
}
