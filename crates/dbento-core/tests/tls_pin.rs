//! A saved password bound to its tls_ca: read once, keyed by contents, refused unbound.
use dbento_core::{
    CaPem, ConnectionConfig, MemoryStore, Secret, SecretError, SecretKey, SecretStore, TimedStore,
    Workspace, bind_ca, move_secret, read_ca,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub(crate) const WITH_CA: &str = "tls_ca = \"ca.pem\"";

/// A temp workspace with Postgres connection `prod` at db.example plus `extra` lines.
pub(crate) fn tls_ws(extra: &str) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"db.example\"\ndatabase = \"d\"\nuser = \"u\"\n{extra}\n"
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

pub(crate) fn write_ca(dir: &tempfile::TempDir, contents: &str) {
    std::fs::write(dir.path().join("ca.pem"), contents).unwrap();
}

pub(crate) fn read(ws: &Workspace) -> CaPem {
    read_ca(ws.declared("prod").unwrap()).unwrap().unwrap()
}

/// Counts `get` calls and stores in memory.
#[derive(Default)]
pub(crate) struct Counting {
    pub(crate) gets: AtomicUsize,
    inner: MemoryStore,
}
impl SecretStore for Counting {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key)
    }
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.inner.set(key, secret)
    }
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

fn unbound(r: Result<impl Sized, SecretError>) -> bool {
    matches!(r, Err(SecretError::CaUnbound { .. }))
}

#[test]
fn an_unbound_key_is_refused_by_every_store_call() {
    let (dir, ws) = tls_ws(WITH_CA);
    write_ca(&dir, "A");
    let key = ws.secret_target("prod").unwrap();
    let pw = Secret::new("pw");
    let memory = MemoryStore::new();
    let timed = TimedStore::new(MemoryStore::new());
    for store in [&memory as &dyn SecretStore, &timed] {
        assert!(unbound(store.get(&key)));
        assert!(unbound(store.set(&key, &pw)));
        assert!(unbound(store.delete(&key)));
        assert!(unbound(move_secret(store, &key, &key.renamed("other"))));
    }
}

#[test]
fn equal_contents_bind_equal_ids_and_other_contents_differ() {
    let (dir, ws) = tls_ws(WITH_CA);
    let key = ws.secret_target("prod").unwrap();
    write_ca(&dir, "A");
    let a1 = bind_ca(&key, Some(&read(&ws))).unwrap();
    write_ca(&dir, "A");
    let a2 = bind_ca(&key, Some(&read(&ws))).unwrap();
    write_ca(&dir, "B");
    let b = bind_ca(&key, Some(&read(&ws))).unwrap();
    assert_eq!(a1.bound_id().unwrap(), a2.bound_id().unwrap());
    assert_ne!(a1.bound_id().unwrap(), b.bound_id().unwrap());
    let store = MemoryStore::new();
    store.set(&a1, &Secret::new("pw")).unwrap();
    assert_eq!(store.get(&a2).unwrap().unwrap().expose(), "pw");
    assert!(
        store.get(&b).unwrap().is_none(),
        "a rotated CA names another entry"
    );
}

#[test]
fn binding_needs_the_ca_read_from_the_keys_own_path() {
    let (dir, ws) = tls_ws(WITH_CA);
    write_ca(&dir, "A");
    let key = ws.secret_target("prod").unwrap();
    assert!(unbound(bind_ca(&key, None)));
    let (other_dir, other_ws) = tls_ws(WITH_CA);
    write_ca(&other_dir, "A");
    assert!(
        unbound(bind_ca(&key, Some(&read(&other_ws)))),
        "another workspace's file"
    );
}

#[test]
fn without_tls_ca_nothing_is_read_and_the_key_binds_as_is() {
    let (_dir, ws) = tls_ws("");
    assert!(read_ca(ws.declared("prod").unwrap()).unwrap().is_none());
    let key = ws.secret_target("prod").unwrap();
    assert_eq!(bind_ca(&key, None).unwrap(), key);
    let store = MemoryStore::new();
    store.set(&key, &Secret::new("pw")).unwrap();
    assert_eq!(store.get(&key).unwrap().unwrap().expose(), "pw");
}

#[test]
fn read_ca_refuses_a_missing_file_a_directory_and_an_oversize_file() {
    let (dir, ws) = tls_ws(WITH_CA);
    let conn = ws.declared("prod").unwrap();
    let refused = |c: &ConnectionConfig| matches!(read_ca(c), Err(SecretError::TlsCaUnreadable { path, .. }) if path.ends_with("ca.pem"));
    assert!(refused(conn), "missing");
    std::fs::create_dir(dir.path().join("ca.pem")).unwrap();
    assert!(refused(conn), "a directory");
    std::fs::remove_dir(dir.path().join("ca.pem")).unwrap();
    std::fs::write(dir.path().join("ca.pem"), vec![b'A'; (1 << 20) + 1]).unwrap();
    let started = Instant::now();
    assert!(refused(conn), "over 1 MiB");
    assert!(started.elapsed() < Duration::from_secs(5));
    std::fs::write(dir.path().join("ca.pem"), vec![b'A'; 1 << 20]).unwrap();
    assert_eq!(read(&ws).bytes().len(), 1 << 20, "exactly 1 MiB is read");
    let shown = format!("{:?}", read(&ws));
    assert!(
        !shown.contains("AAAA"),
        "Debug never prints the bytes: {shown}"
    );
}

#[cfg(unix)]
#[test]
fn read_ca_refuses_a_fifo_without_blocking() {
    let (dir, ws) = tls_ws(WITH_CA);
    let made = std::process::Command::new("mkfifo")
        .arg(dir.path().join("ca.pem"))
        .status()
        .unwrap();
    assert!(made.success());
    let conn = ws.declared("prod").unwrap().clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(matches!(
            read_ca(&conn),
            Err(SecretError::TlsCaUnreadable { .. })
        ));
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "a FIFO is refused"
    );
}

use dbento_core::{
    EnvTarget, MemoryEnvTargets, ai_session_secrets, release_secret, resolve_secret,
};

fn no_env(_: &str) -> Option<String> {
    None
}

#[test]
fn an_unreadable_ca_refuses_before_the_store_or_env_is_asked() {
    let (_dir, ws) = tls_ws(&format!(
        "{WITH_CA}\n[connections.prod.ai]\nuser = \"dbento_ai\""
    ));
    let conn = ws.declared("prod").unwrap();
    let store = Counting::default();
    let asked = AtomicUsize::new(0);
    let env = |_: &str| {
        asked.fetch_add(1, Ordering::SeqCst);
        Some("from-env".to_owned())
    };
    let e = release_secret(&ws, conn, &store, &env, &MemoryEnvTargets::new()).unwrap_err();
    assert!(
        matches!(&e, SecretError::TlsCaUnreadable { path, .. } if path.ends_with("ca.pem")),
        "{e}"
    );
    assert!(e.to_string().contains("ca.pem"), "{e}");
    let e = ai_session_secrets(&ws, conn, &store, &env, &MemoryEnvTargets::new()).unwrap_err();
    assert!(matches!(e, SecretError::TlsCaUnreadable { .. }), "{e}");
    assert_eq!(store.gets.load(Ordering::SeqCst), 0);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[test]
fn release_returns_the_bound_secret_and_the_bytes_it_was_bound_with() {
    let (dir, ws) = tls_ws(WITH_CA);
    write_ca(&dir, "A");
    let key = dbento_core::bound_secret_target(&ws, "prod")
        .unwrap()
        .unwrap();
    let store = MemoryStore::new();
    store.set(&key, &Secret::new("pw")).unwrap();
    let got = release_secret(
        &ws,
        ws.declared("prod").unwrap(),
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert_eq!(got.secret.as_ref().unwrap().expose(), "pw");
    let ca = got.ca.unwrap();
    assert_eq!(ca.bytes(), b"A");
    assert_eq!(
        got.secret.as_ref().unwrap().ca_digest(),
        Some(ca.digest()),
        "the secret remembers its CA"
    );
    assert_eq!(Secret::new("typed").ca_digest(), None);
    write_ca(&dir, "B");
    let rotated = release_secret(
        &ws,
        ws.declared("prod").unwrap(),
        &store,
        &no_env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    assert!(
        rotated.secret.is_none(),
        "new CA contents miss the old entry"
    );
}

#[test]
fn an_env_secret_is_pinned_to_the_ca_contents_it_was_first_sent_with() {
    let (dir, ws) = tls_ws(WITH_CA);
    let conn = ws.declared("prod").unwrap();
    let env = |v: &str| (v == "DBENTO_SECRET_PROD").then(|| "from-env".to_owned());
    let targets = MemoryEnvTargets::new();
    write_ca(&dir, "A");
    let a = read(&ws);
    assert_eq!(
        resolve_secret(&ws, conn, Some(&a), &MemoryStore::new(), &env, &targets)
            .unwrap()
            .unwrap()
            .expose(),
        "from-env"
    );
    write_ca(&dir, "B");
    let b = read(&ws);
    assert!(matches!(
        resolve_secret(&ws, conn, Some(&b), &MemoryStore::new(), &env, &targets),
        Err(SecretError::EnvTargetChanged { .. })
    ));
    assert!(matches!(
        EnvTarget::database(conn, None),
        Err(SecretError::CaUnbound { .. })
    ));
}

#[test]
fn the_readable_env_target_names_the_tls_mode_and_the_ca() {
    let (dir, ws) = tls_ws(&format!("tls = \"off\"\n{WITH_CA}"));
    write_ca(&dir, "A");
    let ca = read(&ws);
    let t = EnvTarget::database(ws.declared("prod").unwrap(), Some(&ca)).unwrap();
    assert!(t.readable().contains("tls off"), "{}", t.readable());
    assert!(t.readable().contains(&ca.fingerprint()), "{}", t.readable());
    let (_d, plain) = tls_ws("");
    let p = EnvTarget::database(plain.declared("prod").unwrap(), None).unwrap();
    assert!(p.readable().contains("tls verify"), "{}", p.readable());
}

use dbento_core::{ConnectError, SessionOptions, connect};

fn unreachable_ws(extra: &str) -> (tempfile::TempDir, Workspace) {
    // Port 1 on loopback refuses at once, so a passed check ends in Refused.
    let (dir, _) = tls_ws("");
    let toml = format!(
        "dbento = 1\n[connections.prod]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\ndatabase = \"d\"\nuser = \"u\"\ntls = \"verify\"\n{extra}\n"
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

/// A fresh CA's PEM: two calls give two unrelated CAs, each parsed by the driver, so only the
/// digest check can refuse a swap between them.
fn real_ca() -> String {
    dbento_testkit::named_tls(&["db.example"]).ca_pem
}

#[tokio::test]
async fn a_tls_ca_connection_without_its_ca_bytes_fails_before_dialling() {
    let (dir, ws) = unreachable_ws(WITH_CA);
    write_ca(&dir, &dbento_testkit::named_tls(&["db.example"]).ca_pem);
    let conn = ws.declared("prod").unwrap();
    for secret in [Some(Secret::new("typed")), None] {
        let e = connect(&ws, conn, secret, SessionOptions::default())
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&e, ConnectError::Tls { message, .. } if message.contains("tls_ca")),
            "{e:?}"
        );
    }
}

#[tokio::test]
async fn typed_and_passwordless_connects_with_the_ca_bytes_reach_the_server() {
    let (dir, ws) = unreachable_ws(WITH_CA);
    write_ca(&dir, &dbento_testkit::named_tls(&["db.example"]).ca_pem);
    let conn = ws.declared("prod").unwrap();
    for secret in [Some(Secret::new("typed")), None] {
        let mut opts = SessionOptions::default();
        opts.ca = read_ca(conn).unwrap();
        let e = connect(&ws, conn, secret, opts).await.err().unwrap();
        // Past the check the driver dials and is refused; the exact variant is the driver's.
        assert!(
            matches!(e, ConnectError::Refused { .. } | ConnectError::Open { .. }),
            "{e:?}"
        );
    }
}

#[tokio::test]
async fn ca_bytes_for_a_connection_without_tls_ca_are_refused() {
    let (dir, ws) = unreachable_ws("");
    let (other_dir, other) = tls_ws(WITH_CA);
    write_ca(&other_dir, "A");
    let mut opts = SessionOptions::default();
    opts.ca = Some(read(&other));
    let e = connect(&ws, ws.declared("prod").unwrap(), None, opts)
        .await
        .err()
        .unwrap();
    assert!(matches!(e, ConnectError::Tls { .. }), "{e:?}");
    drop(dir);
}

#[tokio::test]
async fn a_second_read_of_a_swapped_ca_is_refused() {
    let (dir, ws) = unreachable_ws(WITH_CA);
    write_ca(&dir, &real_ca());
    let conn = ws.declared("prod").unwrap();
    let key = dbento_core::bound_secret_target(&ws, "prod")
        .unwrap()
        .unwrap();
    let store = MemoryStore::new();
    store.set(&key, &Secret::new("pw")).unwrap();
    let released = release_secret(&ws, conn, &store, &no_env, &MemoryEnvTargets::new()).unwrap();
    write_ca(&dir, &real_ca());
    let mut opts = SessionOptions::default();
    opts.ca = read_ca(conn).unwrap();
    let e = connect(&ws, conn, released.secret, opts)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&e, ConnectError::Tls { message, .. } if message.contains("tls_ca")),
        "{e:?}"
    );
}

#[tokio::test]
async fn an_ai_login_released_under_one_ca_is_refused_with_a_fresh_read_of_another() {
    let (dir, ws) = unreachable_ws(&format!(
        "{WITH_CA}\n[connections.prod.ai]\nuser = \"dbento_ai\""
    ));
    write_ca(&dir, &real_ca());
    let conn = ws.declared("prod").unwrap();
    let variable = dbento_core::ai_password_env_var("prod");
    let env = |v: &str| (v == variable).then(|| "ai-pw".to_owned());
    let secrets = ai_session_secrets(
        &ws,
        conn,
        &MemoryStore::new(),
        &env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    write_ca(&dir, &real_ca());
    let mut opts = SessionOptions::default();
    opts.ai = Some(secrets.login);
    opts.ca = read_ca(conn).unwrap();
    // The main secret is unmarked; only the AI login's, swapped in, carries CA A's digest.
    let e = connect(&ws, conn, secrets.main, opts).await.err().unwrap();
    assert!(
        matches!(&e, ConnectError::Tls { message, .. } if message.contains("tls_ca")),
        "{e:?}"
    );
}

#[tokio::test]
async fn ca_bytes_read_from_another_connections_tls_ca_are_refused() {
    let (dir, ws) = unreachable_ws(WITH_CA);
    let (other_dir, other) = tls_ws(WITH_CA);
    write_ca(&dir, &real_ca());
    write_ca(&other_dir, &real_ca());
    let mut opts = SessionOptions::default();
    opts.ca = Some(read(&other));
    let e = connect(&ws, ws.declared("prod").unwrap(), None, opts)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&e, ConnectError::Tls { message, .. } if message.contains("tls_ca")),
        "{e:?}"
    );
}

#[tokio::test]
async fn an_env_secret_under_a_swapped_ca_is_not_called_a_saved_password() {
    let (dir, ws) = unreachable_ws(WITH_CA);
    write_ca(&dir, &real_ca());
    let conn = ws.declared("prod").unwrap();
    let env = |v: &str| (v == "DBENTO_SECRET_PROD").then(|| "from-env".to_owned());
    let released = release_secret(
        &ws,
        conn,
        &MemoryStore::new(),
        &env,
        &MemoryEnvTargets::new(),
    )
    .unwrap();
    write_ca(&dir, &real_ca());
    let mut opts = SessionOptions::default();
    opts.ca = read_ca(conn).unwrap();
    let e = connect(&ws, conn, released.secret, opts)
        .await
        .err()
        .unwrap();
    let ConnectError::Tls { message, .. } = &e else {
        panic!("{e:?}");
    };
    assert!(message.contains("tls_ca"), "{message}");
    assert!(
        !message.contains("saved"),
        "an env secret is not saved: {message}"
    );
    assert!(
        !message.contains("ca.pem"),
        "the message stays path-free: {message}"
    );
}

#[test]
fn every_live_test_that_sets_tls_ca_reads_it() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let quiet = [
        "tls_pin.rs",
        "pin_v1.rs",
        "dynamo_engine.rs",
        "mongo_engine.rs",
        "s3_engine.rs",
        "connection_form.rs",
        "ssh_tunnel.rs",
        "libsql_engine.rs",
        "redis_engine.rs",
    ];
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if quiet.contains(&name.as_str()) || path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        if text.contains("tls_ca") && text.contains("connect(") {
            assert!(
                text.contains("read_ca(") || text.contains("Released"),
                "{name} connects with tls_ca but never reads it"
            );
        }
    }
}

use dbento_core::{
    Adopted, adopt_legacy_password, ai_follow, apply_ai_follow, bound_secret_target,
};

#[test]
fn adoption_binds_the_ca_and_a_rename_moves_the_bound_entry() {
    let (dir, ws) = tls_ws(WITH_CA);
    write_ca(&dir, "A");
    let store = MemoryStore::new();
    store
        .set(
            &SecretKey::legacy_password(ws.dir(), "prod"),
            &Secret::new("x"),
        )
        .unwrap();
    let ca = read(&ws);
    assert_eq!(
        adopt_legacy_password(&store, &ws, "prod", Some(&ca)).unwrap(),
        Adopted::Moved
    );
    let from = bound_secret_target(&ws, "prod").unwrap().unwrap();
    assert_eq!(store.get(&from).unwrap().unwrap().expose(), "x");
    let text = std::fs::read_to_string(dir.path().join("dbento.toml")).unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        text.replace("connections.prod", "connections.prod2"),
    )
    .unwrap();
    let renamed = Workspace::open(dir.path()).unwrap();
    let to = bound_secret_target(&renamed, "prod2").unwrap().unwrap();
    assert!(move_secret(&store, &from, &to).unwrap());
    assert_eq!(store.get(&to).unwrap().unwrap().expose(), "x");
}

#[test]
fn a_renamed_tls_ca_connection_moves_its_bound_ai_password() {
    let (dir, ws) = tls_ws(&format!(
        "{WITH_CA}\n[connections.prod.ai]\nuser = \"dbento_ai\""
    ));
    write_ca(&dir, "A");
    let store = MemoryStore::new();
    let from = dbento_core::bound_ai_password_target(&ws, "prod")
        .unwrap()
        .unwrap();
    store.set(&from, &Secret::new("ai")).unwrap();
    let text = std::fs::read_to_string(dir.path().join("dbento.toml")).unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        text.replace("connections.prod", "connections.prod2"),
    )
    .unwrap();
    let renamed = Workspace::open(dir.path()).unwrap();
    apply_ai_follow(&store, &ai_follow(&ws, "prod", &renamed, "prod2")).unwrap();
    let to = dbento_core::bound_ai_password_target(&renamed, "prod2")
        .unwrap()
        .unwrap();
    assert_eq!(store.get(&to).unwrap().unwrap().expose(), "ai");
    assert!(store.get(&from).unwrap().is_none(), "the old entry is gone");
}
