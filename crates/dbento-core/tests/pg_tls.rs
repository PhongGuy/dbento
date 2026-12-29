//! Postgres over TLS: a verified connection with an extra CA, cancel over the same connector,
//! and the failures that must never fall back to plaintext.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::support::pg_proxy::HeldCancels;
use crate::support::{Cell, pg_fixture, run, text};
use dbento_core::{
    ConnectError, ConnectionConfig, ExecuteError, Limits, Secret, SecretError, SessionOptions,
    TlsSetting, Workspace, connect, read_ca,
};

async fn tls_workspace(
    ca_file: Option<&str>,
) -> (dbento_testkit::PgDb, tempfile::TempDir, Workspace) {
    let (db, ca_pem) = dbento_testkit::pg_tls().await;
    let dir = tempfile::tempdir().unwrap();
    let mut extra = String::from("tls = \"verify\"\n");
    if let Some(name) = ca_file {
        std::fs::write(dir.path().join(name), &ca_pem).unwrap();
        extra.push_str(&format!("tls_ca = \"{name}\"\n"));
    }
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("pg", &extra)),
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (db, dir, ws)
}

/// Options carrying `conn`'s `tls_ca` bytes, read the way a shell reads them before connecting.
fn with_ca(conn: &ConnectionConfig) -> SessionOptions {
    let mut opts = SessionOptions::default();
    opts.ca = read_ca(conn).unwrap();
    opts
}

#[tokio::test]
async fn verify_with_tls_ca_connects_and_cancels_over_tls() {
    let (db, _dir, ws) = tls_workspace(Some("ca.pem")).await;
    let conn = ws.declared("pg").unwrap();
    let mut s = connect(&ws, conn, Some(Secret::new(db.password())), with_ca(conn))
        .await
        .unwrap();
    let r = run(
        &mut s,
        "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        Limits::default(),
    )
    .await;
    assert_eq!(r[0].as_ref().unwrap().rows, vec![vec![text("t")]]);
    let cancel = s.cancel_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        cancel.cancel();
    });
    // Bounded: a cancel that never arrives must fail the test, not hang it.
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run(&mut s, "SELECT pg_sleep(30)", Limits::default()),
    )
    .await
    .expect("cancel over TLS did not stop pg_sleep");
    t.join().unwrap();
    assert!(
        matches!(r[0], Err(ExecuteError::Cancelled)),
        "{:?}",
        r[0].as_ref().err()
    );
}

/// The first eight bytes of an SSLRequest: length 8, then code 80877103.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

/// A loopback proxy to `upstream` that records the first eight bytes of every connection, so a
/// test can see how each one opened: an SSLRequest, or a plaintext CancelRequest.
async fn recording_proxy(upstream: u16) -> (u16, Arc<Mutex<Vec<[u8; 8]>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let mut head = [0u8; 8];
                if client.read_exact(&mut head).await.is_err() {
                    return;
                }
                record.lock().unwrap().push(head);
                let Ok(mut server) = tokio::net::TcpStream::connect(("127.0.0.1", upstream)).await
                else {
                    return;
                };
                if server.write_all(&head).await.is_ok() {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });
    (port, seen)
}

/// A workspace whose connection `pg` reaches `db` over TLS through the proxy on local `port`.
fn tls_through(
    db: &dbento_testkit::PgDb,
    ca_pem: &str,
    port: u16,
) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ca.pem"), ca_pem).unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!(
            "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {port}\n\
             database = \"{}\"\nuser = \"{}\"\nsecret = \"none\"\ntls = \"verify\"\n\
             tls_ca = \"ca.pem\"\n",
            db.host(),
            db.database(),
            db.user()
        ),
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

// The request is only written once TLS is agreed, so giving it up before that recalls it.
#[tokio::test]
async fn a_cancel_stuck_in_its_tls_handshake_was_never_sent() {
    let (db, ca_pem) = dbento_testkit::pg_tls().await;
    let proxy = HeldCancels::start(db.host().to_owned(), db.port()).await;
    let (_dir, ws) = tls_through(&db, &ca_pem, proxy.port);
    let conn = ws.declared("pg").unwrap();
    let mut opts = with_ca(conn);
    opts.bounds.cancel = Some(Duration::from_millis(500));
    // Were it taken for sent, this would soon make its end unknown.
    opts.bounds.cancel_watch = Some(Duration::from_millis(200));
    let mut s = connect(&ws, conn, Some(Secret::new(db.password())), opts)
        .await
        .unwrap();
    s.begin().await.unwrap();
    let pid = run(&mut s, "SELECT pg_backend_pid()::text", Limits::default()).await;
    let Cell::Text(pid) = &pid[0].as_ref().unwrap().rows[0][0] else {
        panic!("the backend id is no text");
    };
    // Blocked by a lock of its own number until the stop is held, so the stop is for this statement
    // and comes too late to end it.
    let (_direct, ws) = tls_through(&db, &ca_pem, db.port());
    let conn = ws.declared("pg").unwrap();
    let mut holder = connect(&ws, conn, Some(Secret::new(db.password())), with_ca(conn))
        .await
        .unwrap();
    let lock = format!("SELECT pg_advisory_lock({pid})::text");
    assert!(
        run(&mut holder, &lock, Limits::default()).await[0].is_ok(),
        "no lock"
    );
    let cancel = s.cancel_handle();
    let sql = format!("SELECT pg_advisory_xact_lock({pid})::text");
    let (ran, ()) = tokio::join!(run(&mut s, &sql, Limits::default()), async {
        let waiting =
            format!("SELECT (count(*) > 0)::text FROM pg_locks WHERE pid = {pid} AND NOT granted");
        loop {
            let seen = run(&mut holder, &waiting, Limits::default()).await;
            if seen[0].as_ref().unwrap().rows == vec![vec![text("true")]] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
        proxy.held(1).await;
        let unlock = format!("SELECT pg_advisory_unlock({pid})::text");
        assert!(
            run(&mut holder, &unlock, Limits::default()).await[0].is_ok(),
            "still locked"
        );
    });
    assert!(ran[0].is_ok(), "{:?}", ran[0].as_ref().err());
    proxy.given_up(1).await;
    let next = run(&mut s, "SELECT 1::text", Limits::default()).await;
    assert_eq!(next[0].as_ref().unwrap().rows, vec![vec![text("1")]]);
    s.commit().await.unwrap();
    s.close().await.unwrap();
    holder.close().await.unwrap();
}

#[tokio::test]
async fn a_cancel_on_a_tls_session_opens_with_an_ssl_request() {
    let (db, ca_pem) = dbento_testkit::pg_tls().await;
    let (port, seen) = recording_proxy(db.port()).await;
    let (_dir, ws) = tls_through(&db, &ca_pem, port);
    let conn = ws.declared("pg").unwrap();
    let mut s = connect(&ws, conn, Some(Secret::new(db.password())), with_ca(conn))
        .await
        .unwrap();
    let cancel = s.cancel_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        cancel.cancel();
    });
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run(&mut s, "SELECT pg_sleep(30)", Limits::default()),
    )
    .await
    .expect("cancel through the proxy did not stop pg_sleep");
    t.join().unwrap();
    assert!(
        matches!(r[0], Err(ExecuteError::Cancelled)),
        "{:?}",
        r[0].as_ref().err()
    );
    // The session's own connection plus the cancel request's, both opened with TLS.
    let seen = seen.lock().unwrap().clone();
    assert!(seen.len() >= 2, "connections seen: {seen:?}");
    assert!(seen.iter().all(|h| *h == SSL_REQUEST), "openings: {seen:?}");
}

#[tokio::test]
async fn an_unknown_issuer_is_a_tls_error_naming_the_host() {
    let (db, _dir, ws) = tls_workspace(None).await;
    let err = connect(
        &ws,
        ws.declared("pg").unwrap(),
        Some(Secret::new(db.password())),
        SessionOptions::default(),
    )
    .await
    .err()
    .expect("unverifiable");
    assert!(
        matches!(&err, ConnectError::Tls { host, .. } if host == "localhost"),
        "{err:?}"
    );
    assert!(err.to_string().contains("UnknownIssuer"), "{err}");
}

#[tokio::test]
async fn verify_against_a_server_without_tls_fails() {
    let fx = pg_fixture("tls = \"verify\"").await;
    let err = connect(
        &fx.ws,
        fx.conn(),
        Some(fx.secret()),
        SessionOptions::default(),
    )
    .await
    .err()
    .expect("no plaintext fallback");
    assert!(matches!(err, ConnectError::Tls { .. }), "{err:?}");
}

#[tokio::test]
async fn an_unreadable_tls_ca_is_refused_by_the_read_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db.invalid\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\ntls_ca = \"nope.pem\"\n",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    // The file is read before any connect, so the read names it; the connect never starts.
    let err = read_ca(ws.declared("pg").unwrap()).expect_err("no CA file");
    assert!(
        matches!(&err, SecretError::TlsCaUnreadable { path, .. } if path.ends_with("nope.pem"))
            && err.to_string().contains("nope.pem"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_tls_ca_file_without_certificates_is_a_tls_error() {
    // No server is needed: the connector is built before any socket opens.
    for (name, body) in [("empty.pem", ""), ("garbage.pem", "not a certificate\n")] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), body).unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            format!(
                "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\n\
                 port = 1\ndatabase = \"d\"\nuser = \"u\"\ntls = \"verify\"\ntls_ca = \"{name}\"\n"
            ),
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let conn = ws.declared("pg").unwrap();
        let err = tokio::time::timeout(
            Duration::from_secs(20),
            connect(&ws, conn, Some(Secret::new("p")), with_ca(conn)),
        )
        .await
        .expect("bounded")
        .err()
        .expect("no certificates");
        assert!(
            matches!(&err, ConnectError::TlsFile { setting: TlsSetting::Ca, path, reason, .. } if reason == "no certificates" && path.ends_with(name)),
            "{name}: {err:?}"
        );
    }
}
