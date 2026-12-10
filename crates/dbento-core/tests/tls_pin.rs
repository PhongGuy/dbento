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
// Kept for the connect tests that count how often a password is read.
#[allow(dead_code)]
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
