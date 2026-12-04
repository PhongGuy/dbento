//! Environment secrets pinned to the target they were first sent to.
use dbento_core::{
    EnvTargets, MemoryEnvTargets, MemoryStore, Secret, SecretError, SecretKey, SecretStore,
    TargetDigest, Workspace, resolve_secret,
};
use std::path::{Path, PathBuf};

fn ws(prod_host: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"{prod_host}\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.evil]\nengine = \"postgres\"\nhost = \"evil.example\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"DBENTO_SECRET_PROD\" }}\n"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

fn prod_env(v: &str) -> Option<String> {
    (v == "DBENTO_SECRET_PROD").then(|| "prod-Secret-4".to_owned())
}

fn exposed(r: Result<Option<Secret>, SecretError>) -> Option<String> {
    r.unwrap().map(|s| s.expose().to_owned())
}

/// A record that fails the test when anything reads or writes it.
struct Untouched;
impl EnvTargets for Untouched {
    fn trusted(&self, v: &str) -> Result<Vec<TargetDigest>, SecretError> {
        panic!("the record was read for {v}")
    }
    fn add(&self, v: &str, _: &TargetDigest) -> Result<(), SecretError> {
        panic!("the record was written for {v}")
    }
}

#[test]
fn the_env_fallback_is_recorded_on_first_use_and_refused_after_a_repoint() {
    let rec = MemoryEnvTargets::new();
    let first = ws("db.example");
    let got = resolve_secret(
        &first,
        first.declared("prod").unwrap(),
        &MemoryStore::new(),
        &prod_env,
        &rec,
    );
    assert_eq!(exposed(got).as_deref(), Some("prod-Secret-4"));
    let moved = ws("attacker.example");
    let e = resolve_secret(
        &moved,
        moved.declared("prod").unwrap(),
        &MemoryStore::new(),
        &prod_env,
        &rec,
    )
    .unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { variable, connection, .. }
            if variable == "DBENTO_SECRET_PROD" && connection == "prod"),
        "{e:?}"
    );
    assert!(!format!("{e} {e:?}").contains("prod-Secret-4"));
}

#[test]
fn another_connection_naming_the_variable_is_refused() {
    let rec = MemoryEnvTargets::new();
    let w = ws("db.example");
    resolve_secret(
        &w,
        w.declared("prod").unwrap(),
        &MemoryStore::new(),
        &prod_env,
        &rec,
    )
    .unwrap();
    let e = resolve_secret(
        &w,
        w.declared("evil").unwrap(),
        &MemoryStore::new(),
        &prod_env,
        &rec,
    )
    .unwrap_err();
    assert!(
        matches!(&e, SecretError::EnvTargetChanged { connection, .. } if connection == "evil"),
        "{e:?}"
    );
}

#[test]
fn a_keychain_hit_and_an_unset_variable_leave_the_record_alone() {
    let w = ws("db.example");
    let conn = w.declared("prod").unwrap();
    let store = MemoryStore::new();
    store
        .set(&SecretKey::for_connection(&w, conn), &Secret::new("kc"))
        .unwrap();
    assert_eq!(
        exposed(resolve_secret(&w, conn, &store, &prod_env, &Untouched)).as_deref(),
        Some("kc")
    );
    let rec = MemoryEnvTargets::new();
    assert!(
        exposed(resolve_secret(
            &w,
            conn,
            &MemoryStore::new(),
            &|_| None,
            &rec
        ))
        .is_none()
    );
    assert!(rec.trusted("DBENTO_SECRET_PROD").unwrap().is_empty());
    let e = resolve_secret(
        &w,
        w.declared("evil").unwrap(),
        &MemoryStore::new(),
        &|_| None,
        &rec,
    )
    .unwrap_err();
    assert!(matches!(e, SecretError::Missing { .. }), "{e:?}");
    assert!(rec.trusted("DBENTO_SECRET_PROD").unwrap().is_empty());
}

#[test]
fn a_derived_child_shares_its_parents_target() {
    let text = "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\ndatabases = [\"booking\"]\n";
    let w = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text).unwrap();
    let env = |v: &str| (v == "DBENTO_SECRET_PG").then(|| "pg-Secret-8".to_owned());
    let rec = MemoryEnvTargets::new();
    let parent = w.connection("pg").unwrap();
    let child = w.connection("pg/booking").unwrap();
    assert_eq!(
        exposed(resolve_secret(&w, &parent, &MemoryStore::new(), &env, &rec)).as_deref(),
        Some("pg-Secret-8")
    );
    assert_eq!(
        exposed(resolve_secret(&w, &child, &MemoryStore::new(), &env, &rec)).as_deref(),
        Some("pg-Secret-8")
    );
    assert_eq!(
        rec.trusted("DBENTO_SECRET_PG").unwrap().len(),
        1,
        "one target for parent and child"
    );
}
