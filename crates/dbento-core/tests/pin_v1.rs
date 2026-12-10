//! Secrets saved under the v1 pin: carried to v2 only where TLS cannot have been weakened.
use dbento_core::{
    EnvTarget, MemoryEnvTargets, MemoryStore, Secret, SecretError, SecretKey, SecretStore,
    Workspace, ai_secret_for, pin_env_target, read_ca, refused_env_uses, resolve_secret,
};
use std::path::{Path, PathBuf};

fn ws(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn pg(host: &str, extra: &str) -> String {
    format!(
        "[connections.prod]\nengine = \"postgres\"\nhost = \"{host}\"\ndatabase = \"d\"\nuser = \"u\"\n{extra}"
    )
}

fn no_env(_: &str) -> Option<String> {
    None
}

/// A store holding "pw" under `prod`'s v1 key, and that key.
fn saved_v1(w: &Workspace) -> (MemoryStore, SecretKey) {
    let store = MemoryStore::new();
    let v1 = SecretKey::password_v1_for(w, w.declared("prod").unwrap()).unwrap();
    store.set(&v1, &Secret::new("pw")).unwrap();
    (store, v1)
}

fn resolved(w: &Workspace, store: &MemoryStore) -> Option<String> {
    resolve_secret(
        w,
        w.declared("prod").unwrap(),
        None,
        store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap()
    .map(|s| s.expose().to_owned())
}

#[test]
fn a_v1_entry_moves_to_v2_when_tls_verifies_or_the_host_is_loopback() {
    for body in [
        pg("db.example", ""),
        pg("db.example", "tls = \"verify\"\n"),
        pg("localhost", ""),
        pg("127.0.0.1", "tls = \"off\"\n"),
    ] {
        let w = ws(&body);
        let (store, v1) = saved_v1(&w);
        assert_eq!(resolved(&w, &store).as_deref(), Some("pw"), "{body}");
        assert!(store.get(&v1).unwrap().is_none(), "v1 removed: {body}");
        let v2 = w.secret_target("prod").unwrap();
        assert_eq!(store.get(&v2).unwrap().unwrap().expose(), "pw", "{body}");
    }
}

#[test]
fn a_v1_entry_waits_when_tls_is_off_remotely_or_behind_a_proxy() {
    let proxy = "[connections.prod.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\n";
    for body in [
        pg("db.example", "tls = \"off\"\n"),
        format!("{}{proxy}", pg("localhost", "")),
    ] {
        let w = ws(&body);
        let (store, v1) = saved_v1(&w);
        assert_eq!(resolved(&w, &store), None, "{body}");
        assert!(store.get(&v1).unwrap().is_some(), "v1 kept: {body}");
    }
}

#[test]
fn any_tls_ca_keeps_the_v1_entry_for_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", pg("db.example", "tls_ca = \"ca.pem\"\n")),
    )
    .unwrap();
    std::fs::write(dir.path().join("ca.pem"), "A").unwrap();
    let w = Workspace::open(dir.path()).unwrap();
    let conn = w.declared("prod").unwrap();
    let (store, v1) = saved_v1(&w);
    let ca = read_ca(conn).unwrap();
    let got = resolve_secret(
        &w,
        conn,
        ca.as_ref(),
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert!(got.is_none());
    assert!(store.get(&v1).unwrap().is_some());
}

#[test]
fn the_ai_logins_v1_entry_moves_too() {
    let w = ws(&format!(
        "{}[connections.prod.ai]\nuser = \"dbento_ai\"\n",
        pg("db.example", "")
    ));
    let conn = w.declared("prod").unwrap();
    let store = MemoryStore::new();
    let v1 = SecretKey::ai_password_v1_for(&w, conn).unwrap();
    store.set(&v1, &Secret::new("ai-pw")).unwrap();
    let got = ai_secret_for(&w, conn, None, &store, &no_env, &MemoryEnvTargets::new()).unwrap();
    assert_eq!(got.unwrap().expose(), "ai-pw");
    assert!(store.get(&v1).unwrap().is_none());
}

#[test]
fn a_v1_env_record_carries_over_only_when_v1_migrates() {
    const VAR: &str = "DBENTO_SECRET_PROD";
    let env = |v: &str| (v == VAR).then(|| "from-env".to_owned());
    for (extra, ok) in [("", true), ("tls = \"off\"\n", false)] {
        let w = ws(&pg("db.example", extra));
        let conn = w.declared("prod").unwrap();
        let targets = MemoryEnvTargets::new();
        pin_env_target(&targets, VAR, &EnvTarget::database_v1(conn).unwrap()).unwrap();
        let got = resolve_secret(&w, conn, None, &MemoryStore::new(), &env, &targets);
        if ok {
            assert_eq!(got.unwrap().unwrap().expose(), "from-env");
        } else {
            assert!(
                matches!(got, Err(SecretError::EnvTargetChanged { .. })),
                "{got:?}"
            );
        }
    }
}

#[test]
fn a_v1_env_record_that_carries_over_is_not_listed_as_refused() {
    const VAR: &str = "DBENTO_SECRET_PROD";
    let env = |v: &str| (v == VAR).then(|| "from-env".to_owned());
    for (extra, refused) in [("", 0), ("tls = \"off\"\n", 1)] {
        let w = ws(&pg("db.example", extra));
        let conn = w.declared("prod").unwrap();
        let targets = MemoryEnvTargets::new();
        pin_env_target(&targets, VAR, &EnvTarget::database_v1(conn).unwrap()).unwrap();
        let got = refused_env_uses(conn, None, &env, &targets).unwrap();
        assert_eq!(got.len(), refused, "{extra}: {got:?}");
    }
}

/// A store whose writes fail, as a locked keychain's would.
struct FailingSet(MemoryStore);
impl SecretStore for FailingSet {
    fn get(&self, k: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.0.get(k)
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Failed {
            message: "locked".into(),
        })
    }
    fn delete(&self, k: &SecretKey) -> Result<(), SecretError> {
        self.0.delete(k)
    }
}

#[test]
fn a_failed_move_keeps_the_v1_entry_and_reports_the_error() {
    let w = ws(&pg("db.example", ""));
    let (inner, v1) = saved_v1(&w);
    let store = FailingSet(inner);
    let got = resolve_secret(
        &w,
        w.declared("prod").unwrap(),
        None,
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    );
    assert!(matches!(got, Err(SecretError::Failed { .. })), "{got:?}");
    assert_eq!(store.get(&v1).unwrap().unwrap().expose(), "pw");
}

/// A store whose deletes fail, so a moved secret's old entry stays behind.
struct FailingDelete(MemoryStore);
impl SecretStore for FailingDelete {
    fn get(&self, k: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.0.get(k)
    }
    fn set(&self, k: &SecretKey, s: &Secret) -> Result<(), SecretError> {
        self.0.set(k, s)
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::Failed {
            message: "locked".into(),
        })
    }
}

#[test]
fn a_failed_v1_delete_still_releases_the_moved_secret() {
    let w = ws(&pg("db.example", ""));
    let (inner, v1) = saved_v1(&w);
    let store = FailingDelete(inner);
    let conn = w.declared("prod").unwrap();
    let got = resolve_secret(&w, conn, None, &store, &no_env, &MemoryEnvTargets::new());
    let got = got.unwrap().unwrap();
    assert_eq!(got.expose(), "pw", "the moved secret is released");
    let v2 = SecretKey::for_connection(&w, conn);
    assert_eq!(
        store.get(&v2).unwrap().unwrap().expose(),
        "pw",
        "the secret now sits under the current key"
    );
    assert!(
        store.get(&v1).unwrap().is_some(),
        "the undeletable v1 entry is left in place"
    );
}
