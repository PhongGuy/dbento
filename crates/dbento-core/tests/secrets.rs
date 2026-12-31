use dbento_core::{
    MemoryEnvTargets, MemoryStore, OpenError, Secret, SecretError, SecretKey, SecretStore,
    TimedStore, Workspace, resolve_secret,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

fn workspace() -> (tempfile::TempDir, Workspace) {
    let pg = |name: &str, extra: &str| {
        format!(
            "[connections.{name}]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n{extra}\n"
        )
    };
    let toml = format!(
        "dbento = 1\n{}{}{}{}[connections.lite]\nengine = \"sqlite\"\npath = \"x.db\"\n",
        pg("kc", ""),
        pg("my-db", ""),
        pg("byenv", "secret = { env = \"DBENTO_SECRET_APP_PW\" }"),
        pg("nosecret", "secret = \"none\""),
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

fn exposed(r: Result<Option<Secret>, SecretError>) -> Option<String> {
    r.unwrap().map(|s| s.expose().to_owned())
}

/// A store that is locked (`Unavailable`), broken (`Failing`), never answers (`Hanging`) or panics.
enum Broken {
    Unavailable,
    Failing,
    Hanging,
    Panicking,
}
impl Broken {
    fn answer(&self) -> Result<(), SecretError> {
        match self {
            Broken::Hanging => std::thread::sleep(Duration::from_secs(60)),
            Broken::Panicking => panic!("store bug"),
            Broken::Failing => {
                return Err(SecretError::Failed {
                    message: "denied".into(),
                });
            }
            Broken::Unavailable => {}
        }
        Err(SecretError::Unavailable {
            message: "locked".into(),
        })
    }
}
impl SecretStore for Broken {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.answer().map(|()| None)
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        self.answer()
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        self.answer()
    }
}

#[test]
fn the_keychain_entry_wins_over_the_environment() {
    let (_d, ws) = workspace();
    let conn = ws.declared("kc").unwrap();
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::for_connection(&ws, conn),
            &Secret::new("from-keychain"),
        )
        .unwrap();
    let env = env_of(&[("DBENTO_SECRET_KC", "from-env")]);
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            conn,
            None,
            &store,
            &env,
            &MemoryEnvTargets::new()
        )),
        Some("from-keychain".into())
    );
}

#[test]
fn an_absent_or_unavailable_entry_falls_back_to_the_named_variable() {
    let (_d, ws) = workspace();
    let conn = ws.declared("my-db").unwrap();
    let env = env_of(&[("DBENTO_SECRET_MY_DB", "from-env")]);
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            conn,
            None,
            &MemoryStore::new(),
            &env,
            &MemoryEnvTargets::new()
        )),
        Some("from-env".into())
    );
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            conn,
            None,
            &Broken::Unavailable,
            &env,
            &MemoryEnvTargets::new()
        )),
        Some("from-env".into())
    );
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            conn,
            None,
            &MemoryStore::new(),
            &env_of(&[]),
            &MemoryEnvTargets::new()
        )),
        None
    );
}

#[test]
fn a_failing_keychain_is_an_error_not_a_fallback() {
    let (_d, ws) = workspace();
    let conn = ws.declared("my-db").unwrap();
    let env = env_of(&[("DBENTO_SECRET_MY_DB", "from-env")]);
    let err = resolve_secret(
        &ws,
        conn,
        None,
        &Broken::Failing,
        &env,
        &MemoryEnvTargets::new(),
    )
    .expect_err("Failed propagates");
    assert!(matches!(err, SecretError::Failed { .. }), "{err:?}");
}

#[test]
fn an_env_secret_reads_only_its_variable() {
    let (_d, ws) = workspace();
    let conn = ws.declared("byenv").unwrap();
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::for_connection(&ws, conn),
            &Secret::new("ignored"),
        )
        .unwrap();
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            conn,
            None,
            &store,
            &env_of(&[("DBENTO_SECRET_APP_PW", "pw")]),
            &MemoryEnvTargets::new()
        )),
        Some("pw".into())
    );
    let err = resolve_secret(
        &ws,
        conn,
        None,
        &store,
        &env_of(&[("DBENTO_SECRET_BYENV", "x")]),
        &MemoryEnvTargets::new(),
    )
    .expect_err("unset variable");
    assert!(
        matches!(err, SecretError::Missing { ref variable } if variable == "DBENTO_SECRET_APP_PW"),
        "{err:?}"
    );
}

#[test]
fn secret_none_and_sqlite_resolve_to_nothing() {
    let (_d, ws) = workspace();
    let store = MemoryStore::new();
    let env = env_of(&[("DBENTO_SECRET_NOSECRET", "x"), ("DBENTO_SECRET_LITE", "x")]);
    for name in ["nosecret", "lite"] {
        let conn = ws.declared(name).unwrap();
        store
            .set(&SecretKey::for_connection(&ws, conn), &Secret::new("x"))
            .unwrap();
        assert_eq!(
            exposed(resolve_secret(
                &ws,
                conn,
                None,
                &store,
                &env,
                &MemoryEnvTargets::new()
            )),
            None,
            "{name}"
        );
    }
}

#[test]
fn an_empty_env_variable_name_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let toml = "dbento = 1\n[connections.p]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = { env = \"\" }\n";
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let err = Workspace::open(dir.path()).expect_err("empty variable name");
    assert!(
        matches!(err, OpenError::Invalid { ref connection, .. } if connection == "p"),
        "{err:?}"
    );
}

#[test]
fn the_key_names_the_canonical_workspace_dir_and_connection() {
    let (_d, ws) = workspace();
    let key = SecretKey::for_connection(&ws, ws.declared("kc").unwrap());
    assert_eq!(key.workspace_dir(), ws.dir());
    assert_eq!(key.connection(), "kc");
}

#[test]
fn the_memory_store_round_trips_and_deletes() {
    let store = MemoryStore::new();
    let key = SecretKey::legacy_password("/w", "c");
    assert!(store.get(&key).unwrap().is_none());
    store.set(&key, &Secret::new("pw")).unwrap();
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "pw");
    assert!(
        store
            .get(&SecretKey::legacy_password("/other", "c"))
            .unwrap()
            .is_none()
    );
    store.delete(&key).unwrap();
    store.delete(&key).unwrap();
    assert!(store.get(&key).unwrap().is_none());
}

#[test]
fn a_timed_store_passes_a_healthy_store_through() {
    let store = TimedStore::new(MemoryStore::new());
    let key = SecretKey::legacy_password("/w", "c");
    store.set(&key, &Secret::new("pw")).unwrap();
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "pw");
    store.delete(&key).unwrap();
    assert!(store.get(&key).unwrap().is_none());
}

#[test]
fn a_hanging_store_times_out_then_fails_fast() {
    let store = TimedStore::with_timeout(Broken::Hanging, Duration::from_millis(100));
    let key = SecretKey::legacy_password("/w", "c");
    let started = Instant::now();
    assert!(matches!(
        store.get(&key),
        Err(SecretError::Unavailable { .. })
    ));
    assert!(started.elapsed() < Duration::from_secs(5));
    let again = Instant::now();
    assert!(matches!(
        store.set(&key, &Secret::new("x")),
        Err(SecretError::Unavailable { .. })
    ));
    assert!(
        again.elapsed() < Duration::from_millis(50),
        "a stuck store fails fast"
    );
}

/// Holds each write of a gated value back until its gate opens, as a keychain does that prompts
/// for every item; a gate that is dropped unopened makes its write panic.
#[derive(Default)]
struct Prompting {
    inner: MemoryStore,
    gates: std::sync::Mutex<Vec<(&'static str, std::sync::mpsc::Receiver<()>)>>,
}
impl Prompting {
    fn gate(&mut self, value: &'static str) -> std::sync::mpsc::Sender<()> {
        let (open, opened) = std::sync::mpsc::channel();
        self.gates.get_mut().unwrap().push((value, opened));
        open
    }
}
impl SecretStore for Prompting {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.inner.get(key)
    }
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            let at = gates.iter().position(|(v, _)| *v == secret.expose());
            at.map(|i| gates.remove(i).1)
        };
        if let Some(gate) = gate {
            gate.recv().expect("the prompt was answered");
        }
        self.inner.set(key, secret)
    }
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

/// Whether `store` takes a write of `value` within ten seconds.
fn recovers(store: &TimedStore<Prompting>, key: &SecretKey, value: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while store.set(key, &Secret::new(value)).is_err() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

#[test]
fn a_store_that_answers_late_works_again() {
    let mut inner = Prompting::default();
    let unlock = inner.gate("late");
    let store = TimedStore::with_timeout(inner, Duration::from_millis(500));
    let key = SecretKey::legacy_password("/w", "c");
    assert!(matches!(
        store.set(&key, &Secret::new("late")),
        Err(SecretError::Unavailable { .. })
    ));
    assert!(
        store.set(&key, &Secret::new("x")).is_err(),
        "the prompt is still open"
    );
    unlock.send(()).unwrap();
    assert!(recovers(&store, &key, "x"), "the store stayed stuck");
}

#[test]
fn a_store_whose_late_call_panics_works_again() {
    let mut inner = Prompting::default();
    let unlock = inner.gate("late");
    let store = TimedStore::with_timeout(inner, Duration::from_millis(500));
    let key = SecretKey::legacy_password("/w", "c");
    assert!(store.set(&key, &Secret::new("late")).is_err(), "it hangs");
    drop(unlock);
    assert!(recovers(&store, &key, "x"), "the store stayed stuck");
}

#[test]
fn a_late_old_write_never_replaces_a_newer_one() {
    let mut inner = Prompting::default();
    let (go_old, go_other) = (inner.gate("old"), inner.gate("other"));
    let store = TimedStore::with_timeout(inner, Duration::from_millis(500));
    let key = SecretKey::legacy_password("/w", "b");
    let other = SecretKey::legacy_password("/w", "z");
    std::thread::scope(|s| {
        let old = s.spawn(|| store.set(&key, &Secret::new("old")).is_err());
        let two = s.spawn(|| store.set(&other, &Secret::new("other")).is_err());
        assert!(old.join().unwrap() && two.join().unwrap(), "both hang");
    });
    go_other.send(()).unwrap();
    // Time for the first answer to land; the old write still hangs, so nothing newer is taken.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        store.set(&key, &Secret::new("newer")).is_err(),
        "a newer write was taken while the old one is still to land"
    );
    go_old.send(()).unwrap();
    assert!(recovers(&store, &key, "newer"), "the store stayed stuck");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "newer");
}

#[test]
fn a_panicking_store_is_a_failure_not_a_timeout() {
    let store = TimedStore::with_timeout(Broken::Panicking, Duration::from_secs(5));
    let started = Instant::now();
    assert!(matches!(
        store.get(&SecretKey::legacy_password("/w", "c")),
        Err(SecretError::Failed { .. })
    ));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a dead worker is not waited out"
    );
}

#[test]
fn a_secret_never_prints_itself() {
    let s = Secret::new("hunter2");
    assert_eq!(s.expose(), "hunter2");
    assert!(!format!("{s:?}").contains("hunter2"));
    assert!(!format!("{s}").contains("hunter2"));
}

fn with_env(conn: &str, var: &str) -> (tempfile::TempDir, Workspace) {
    let toml = format!(
        "dbento = 1\n[connections.{conn}]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"{var}\" }}\n[connections.other]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n"
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).expect("a refused name still loads");
    (dir, ws)
}

#[test]
fn an_env_secret_outside_dbento_secret_is_refused_unread() {
    let (_d, ws) = with_env("app-prod", "GITHUB_TOKEN");
    let conn = ws.declared("app-prod").unwrap();
    let asked = RefCell::new(Vec::<String>::new());
    let env = |v: &str| {
        asked.borrow_mut().push(v.to_owned());
        Some("ghp-leak-value".to_owned())
    };
    let err = resolve_secret(
        &ws,
        conn,
        None,
        &MemoryStore::new(),
        &env,
        &MemoryEnvTargets::new(),
    )
    .expect_err("refused");
    assert!(
        matches!(&err, SecretError::EnvNameRefused { connection, suggested }
            if connection == "app-prod" && suggested == "DBENTO_SECRET_APP_PROD"),
        "{err:?}"
    );
    assert!(asked.borrow().is_empty(), "read {:?}", asked.borrow());
    let text = err.to_string();
    assert!(
        !text.contains("GITHUB_TOKEN") && !text.contains("ghp-leak-value"),
        "{text}"
    );
    assert!(text.contains("DBENTO_SECRET_APP_PROD"), "{text}");
    let other = ws.declared("other").unwrap();
    let env = env_of(&[("DBENTO_SECRET_OTHER", "pw")]);
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            other,
            None,
            &MemoryStore::new(),
            &env,
            &MemoryEnvTargets::new()
        )),
        Some("pw".into())
    );
}

#[test]
fn a_refused_env_name_never_falls_back_to_the_keychain() {
    let (_d, ws) = with_env("app", "PGPASSWORD");
    let conn = ws.declared("app").unwrap();
    let store = MemoryStore::new();
    store
        .set(&SecretKey::for_connection(&ws, conn), &Secret::new("kc"))
        .unwrap();
    let env = env_of(&[("PGPASSWORD", "x"), ("DBENTO_SECRET_APP", "x")]);
    let err = resolve_secret(&ws, conn, None, &store, &env, &MemoryEnvTargets::new())
        .expect_err("refused");
    assert!(matches!(err, SecretError::EnvNameRefused { .. }), "{err:?}");
}

#[test]
fn an_accepted_env_name_is_read() {
    let (_d, ws) = with_env("app", "DBENTO_SECRET_SHARED");
    let conn = ws.declared("app").unwrap();
    let env = env_of(&[("DBENTO_SECRET_SHARED", "pw")]);
    assert_eq!(
        exposed(resolve_secret(
            &ws,
            conn,
            None,
            &MemoryStore::new(),
            &env,
            &MemoryEnvTargets::new()
        )),
        Some("pw".into())
    );
}
