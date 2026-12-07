//! Where a proxy password comes from: the owner's keychain entry, then its env variable.
use dbento_core::{
    MemoryEnvTargets, MemoryStore, Secret, SecretError, SecretKey, SecretStore, Workspace,
    proxy_password_env_var, proxy_secret_for,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn ws(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

const PG: &str = "[connections.my-pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\ndatabases = [\"app\"]\n";
const PROXY: &str =
    "[connections.my-pg.proxy]\ntype = \"socks5\"\nhost = \"p\"\nport = 1080\nuser = \"alice\"\n";

/// A store that answers every read with `answer` and counts the reads.
struct Answering {
    answer: Result<Option<&'static str>, SecretError>,
    reads: AtomicUsize,
}

impl SecretStore for Answering {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.answer.clone().map(|a| a.map(Secret::new))
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        unreachable!()
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        unreachable!()
    }
}

fn answering(answer: Result<Option<&'static str>, SecretError>) -> Answering {
    Answering {
        answer,
        reads: AtomicUsize::new(0),
    }
}

fn env(name: &str) -> Option<String> {
    (name == "DBENTO_PROXY_PASSWORD_MY_PG").then(|| "from-env".to_owned())
}

#[test]
fn the_env_name_follows_the_other_secret_variables() {
    assert_eq!(
        proxy_password_env_var("my-pg"),
        "DBENTO_PROXY_PASSWORD_MY_PG"
    );
}

#[test]
fn the_keychain_entry_wins_over_the_env() {
    let w = ws(&format!("{PG}{PROXY}"));
    let store = MemoryStore::new();
    store
        .set(
            &w.proxy_password_target("my-pg").unwrap(),
            &Secret::new("kept"),
        )
        .unwrap();
    for name in ["my-pg", "my-pg/app"] {
        let conn = w.connection(name).unwrap();
        let got = proxy_secret_for(&w, &conn, &store, &env, &MemoryEnvTargets::new()).unwrap();
        assert_eq!(
            got.unwrap().expose(),
            "kept",
            "{name}: a child reads its parent's entry"
        );
    }
}

#[test]
fn a_missing_or_unavailable_keychain_falls_back_to_the_owners_env_variable() {
    let w = ws(&format!("{PG}{PROXY}"));
    let unavailable = Err(SecretError::Unavailable {
        message: "locked".into(),
    });
    for answer in [Ok(None), unavailable] {
        let store = answering(answer);
        let conn = w.connection("my-pg/app").unwrap();
        let got = proxy_secret_for(&w, &conn, &store, &env, &MemoryEnvTargets::new()).unwrap();
        assert_eq!(got.unwrap().expose(), "from-env");
    }
    let conn = w.connection("my-pg").unwrap();
    assert!(
        proxy_secret_for(
            &w,
            &conn,
            &answering(Ok(None)),
            &|_| None,
            &MemoryEnvTargets::new()
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn a_failing_keychain_is_an_error() {
    let w = ws(&format!("{PG}{PROXY}"));
    let store = answering(Err(SecretError::Failed {
        message: "boom".into(),
    }));
    let conn = w.connection("my-pg").unwrap();
    assert!(matches!(
        proxy_secret_for(&w, &conn, &store, &env, &MemoryEnvTargets::new()),
        Err(SecretError::Failed { .. })
    ));
}

#[test]
fn without_a_proxy_user_nothing_is_read() {
    for body in [
        PG.to_owned(),
        format!("{PG}{}", PROXY.replace("user = \"alice\"\n", "")),
    ] {
        let w = ws(&body);
        let store = answering(Ok(Some("x")));
        let conn = w.connection("my-pg").unwrap();
        assert!(
            proxy_secret_for(&w, &conn, &store, &env, &MemoryEnvTargets::new())
                .unwrap()
                .is_none()
        );
        assert_eq!(store.reads.load(Ordering::SeqCst), 0);
    }
}
