//! Moving passwords saved before they were pinned to their server.
use dbento_core::{
    Adopted, MemoryEnvTargets, MemoryStore, Secret, SecretError, SecretKey, SecretStore, Workspace,
    adopt_legacy_password, resolve_secret,
};
use std::path::{Path, PathBuf};

fn ws(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn pg(name: &str, host: &str, extra: &str) -> String {
    format!(
        "[connections.{name}]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"d\"\nuser = \"u\"\n{extra}"
    )
}

fn legacy(name: &str) -> SecretKey {
    SecretKey::legacy_password("/w", name)
}

fn pinned(w: &Workspace, name: &str) -> SecretKey {
    SecretKey::for_connection(w, w.declared(name).unwrap())
}

fn value(store: &dyn SecretStore, key: &SecretKey) -> Option<String> {
    store.get(key).unwrap().map(|s| s.expose().to_owned())
}

fn no_env(_: &str) -> Option<String> {
    None
}

fn resolved(
    w: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    resolve_secret(
        w,
        w.declared(name).unwrap(),
        None,
        store,
        env,
        &MemoryEnvTargets::new(),
    )
    .unwrap()
    .map(|s| s.expose().to_owned())
}

struct Locked;
impl SecretStore for Locked {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        Err(SecretError::Unavailable {
            message: "locked".into(),
        })
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Unavailable {
            message: "locked".into(),
        })
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::Unavailable {
            message: "locked".into(),
        })
    }
}

#[test]
fn adopt_pins_the_legacy_entry_to_the_current_target() {
    let w = ws(&pg("pg", "evil.example", ""));
    let store = MemoryStore::new();
    store.set(&legacy("pg"), &Secret::new("x")).unwrap();
    assert_eq!(
        adopt_legacy_password(&store, &w, "pg", None).unwrap(),
        Adopted::Moved
    );
    assert_eq!(value(&store, &pinned(&w, "pg")).as_deref(), Some("x"));
    assert_eq!(value(&store, &legacy("pg")), None);
}

#[test]
fn adopt_with_no_legacy_entry_writes_nothing() {
    let w = ws(&pg("pg", "db.example", ""));
    let store = MemoryStore::new();
    assert_eq!(
        adopt_legacy_password(&store, &w, "pg", None).unwrap(),
        Adopted::NothingStored
    );
    assert_eq!(value(&store, &pinned(&w, "pg")), None);
}

#[test]
fn adopt_leaves_a_taken_pin_and_the_legacy_entry_alone() {
    let w = ws(&pg("pg", "db.example", ""));
    let store = MemoryStore::new();
    store.set(&pinned(&w, "pg"), &Secret::new("x")).unwrap();
    store.set(&legacy("pg"), &Secret::new("x")).unwrap();
    assert_eq!(
        adopt_legacy_password(&store, &w, "pg", None).unwrap(),
        Adopted::TargetTaken
    );
    assert_eq!(
        value(&store, &legacy("pg")).as_deref(),
        Some("x"),
        "the legacy entry stays"
    );
}

#[test]
fn adopt_ignores_names_without_a_keychain_password_without_a_store_call() {
    let body = format!(
        "{}{}[connections.lite]\nengine = \"sqlite\"\npath = \"a.db\"\n",
        pg("byenv", "h", "secret = { env = \"DBENTO_SECRET_PW\" }\n"),
        pg("nopw", "h", "secret = \"none\"\n"),
    );
    let w = ws(&body);
    // `Locked` fails every call, so an Ok proves the store was never asked.
    for name in ["byenv", "nopw", "lite", "missing"] {
        assert_eq!(
            adopt_legacy_password(&Locked, &w, name, None).unwrap(),
            Adopted::NothingStored,
            "{name}"
        );
    }
}

#[test]
fn adoption_takes_a_v1_or_other_mode_entry_after_confirmation() {
    use dbento_core::TlsMode;
    let w = ws(&pg("prod", "db.example", "tls = \"off\"\n"));
    let conn = w.declared("prod").unwrap();
    let v1 = SecretKey::password_v1_for(&w, conn).unwrap();
    let verify = SecretKey::password_with_tls_for(&w, conn, TlsMode::Verify).unwrap();
    for from in [v1, verify] {
        let store = MemoryStore::new();
        store.set(&from, &Secret::new("x")).unwrap();
        assert_eq!(
            adopt_legacy_password(&store, &w, "prod", None).unwrap(),
            Adopted::Moved
        );
        assert!(value(&store, &from).is_none(), "the source entry is gone");
        assert_eq!(resolved(&w, "prod", &store, &no_env).as_deref(), Some("x"));
    }
}

#[test]
fn adoption_prefers_the_legacy_entry_and_leaves_the_others() {
    use dbento_core::TlsMode;
    let w = ws(&pg("prod", "db.example", "tls = \"off\"\n"));
    let conn = w.declared("prod").unwrap();
    let v1 = SecretKey::password_v1_for(&w, conn).unwrap();
    let verify = SecretKey::password_with_tls_for(&w, conn, TlsMode::Verify).unwrap();
    let store = MemoryStore::new();
    store.set(&legacy("prod"), &Secret::new("legacy")).unwrap();
    store.set(&v1, &Secret::new("v1")).unwrap();
    store.set(&verify, &Secret::new("verify")).unwrap();
    assert_eq!(
        adopt_legacy_password(&store, &w, "prod", None).unwrap(),
        Adopted::Moved
    );
    assert_eq!(
        resolved(&w, "prod", &store, &no_env).as_deref(),
        Some("legacy")
    );
    assert_eq!(value(&store, &v1).as_deref(), Some("v1"), "v1 stays");
    assert_eq!(
        value(&store, &verify).as_deref(),
        Some("verify"),
        "verify stays"
    );
}

#[test]
fn adoption_without_the_ca_of_a_tls_ca_connection_fails_and_keeps_the_entry() {
    let w = ws(&pg("prod", "db.example", "tls_ca = \"ca.pem\"\n"));
    let store = MemoryStore::new();
    store.set(&legacy("prod"), &Secret::new("x")).unwrap();
    assert!(
        matches!(
            adopt_legacy_password(&store, &w, "prod", None),
            Err(SecretError::CaUnbound { .. })
        ),
        "an unread CA is an error, not a silent unbound write"
    );
    assert_eq!(value(&store, &legacy("prod")).as_deref(), Some("x"));
}
