//! Postgres, MySQL and Redis through a proxy: queries, a cancel, remote DNS, SOCKS5 end to
//! end, and TLS checked against the database's name rather than the proxy's.
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use crate::proxy_support::{PROXY_PW, http_proxy_table, ip_of, proxied, socks_proxy_table};
use crate::support::run;
use dbento_core::{ConnectError, ExecuteError, Limits, Secret};
#[cfg(feature = "redis")]
use dbento_testkit::RdUser;
use dbento_testkit::{ConnectProxy, MyFlavor};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

async fn scalar(s: &mut dbento_core::Session, sql: &str) -> String {
    let ran = run(s, sql, Limits::default()).await;
    let ran = ran[0].as_ref().unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    format!("{:?}", ran.rows[0][0])
}

#[tokio::test]
async fn postgres_queries_and_cancels_through_the_proxy_with_its_name_resolved_there() {
    let db = dbento_testkit::pg_db().await;
    let ip = ip_of(db.host(), db.port()).await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[("pg.invalid", ip)]).await;
    // Only the database's host is renamed: the proxy table names 127.0.0.1 as well. A host
    // that is not loopback defaults to TLS, which the shared server does not offer.
    let table = db.connection_toml("pg", "tls = \"off\"").replace(
        &format!("host = \"{}\"", db.host()),
        "host = \"pg.invalid\"",
    ) + &http_proxy_table("pg", proxy.port());
    let (_dir, s) = proxied(&table, "pg", Some(Secret::new(db.password())), true, &[]).await;
    let mut s = s.unwrap();
    assert!(scalar(&mut s, "SELECT 41 + 1").await.contains("42"));
    let cancel = s.cancel_handle();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        cancel.cancel();
    });
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run(&mut s, "SELECT pg_sleep(30)", Limits::default()),
    )
    .await
    .expect("the cancel never reached the server through the proxy");
    canceller.join().unwrap();
    assert!(
        matches!(r[0], Err(ExecuteError::Cancelled)),
        "{:?}",
        r[0].as_ref().err()
    );
    let want = format!("pg.invalid:{}", db.port());
    // Exact on purpose: one CONNECT for the session and one for the cancel.
    assert_eq!(
        proxy.targets(),
        [want.clone(), want],
        "the session, then the cancel"
    );
}

#[tokio::test]
async fn postgres_answers_through_a_socks5_proxy() {
    use fast_socks5::server::{Config, DenyAuthentication, SimpleUserPassword, Socks5Socket};
    let db = dbento_testkit::pg_db().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Arc::new(Config::<DenyAuthentication>::default().with_authentication(
        SimpleUserPassword {
            username: "alice".into(),
            password: PROXY_PW.into(),
        },
    ));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                let _ = Socks5Socket::new(tcp, config).upgrade_to_socks5().await;
            });
        }
    });
    let table = db.connection_toml("pg", &socks_proxy_table("pg", port));
    let (_dir, s) = proxied(&table, "pg", Some(Secret::new(db.password())), true, &[]).await;
    let mut s = s.unwrap();
    assert!(scalar(&mut s, "SELECT 41 + 1").await.contains("42"));
}

#[tokio::test]
async fn postgres_tls_checks_the_database_name_not_the_proxy() {
    let (db, ca_pem) = dbento_testkit::pg_tls().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[("localhost", LOCAL)]).await;
    for (host, passes) in [("localhost", true), ("127.0.0.1", false)] {
        let table = format!(
            "[connections.pg]\nengine = \"postgres\"\nhost = \"{host}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = \"none\"\ntls = \"verify\"\ntls_ca = \"ca.pem\"\n{}",
            db.port(),
            db.database(),
            db.user(),
            http_proxy_table("pg", proxy.port())
        );
        let secret = Some(Secret::new(db.password()));
        let (_dir, s) = proxied(&table, "pg", secret, true, &[("ca.pem", ca_pem.as_str())]).await;
        match (passes, s) {
            (true, Ok(_)) => {}
            (false, Err(ConnectError::Tls { .. })) => {}
            (_, other) => panic!("{host}: {:?}", other.err()),
        }
    }
}

#[tokio::test]
async fn mysql_queries_through_the_proxy_and_tls_checks_the_database_name() {
    let db = dbento_testkit::mysql_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[("localhost", LOCAL)]).await;
    let table = db.connection_toml("my", &http_proxy_table("my", proxy.port()));
    let (_dir, s) = proxied(&table, "my", Some(Secret::new(db.password())), true, &[]).await;
    let mut s = s.unwrap();
    assert!(scalar(&mut s, "SELECT 41 + 1").await.contains("42"));
    let (tls_db, cert) = dbento_testkit::my_tls(MyFlavor::Mysql).await;
    for (host, passes) in [("localhost", true), ("127.0.0.1", false)] {
        let table = format!(
            "[connections.my]\nengine = \"mysql\"\nhost = \"{host}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = \"none\"\ntls = \"verify\"\ntls_ca = \"ca.pem\"\n{}",
            tls_db.port(),
            tls_db.database(),
            tls_db.user(),
            http_proxy_table("my", proxy.port())
        );
        let (_dir, s) = proxied(
            &table,
            "my",
            None,
            true,
            &[("ca.pem", cert.ca_pem.as_str())],
        )
        .await;
        match (passes, s) {
            (true, Ok(_)) => {}
            (false, Err(ConnectError::Tls { .. })) => {}
            (_, other) => panic!("{host}: {:?}", other.err()),
        }
    }
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_answers_through_the_proxy() {
    let db = dbento_testkit::redis_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[]).await;
    let table = db.connection_toml("rd", RdUser::Admin, &http_proxy_table("rd", proxy.port()));
    let secret = db.password(RdUser::Admin).map(Secret::new);
    let (_dir, s) = proxied(&table, "rd", secret, true, &[]).await;
    let mut s = s.unwrap();
    let ran = run(&mut s, "PING", Limits::default()).await;
    assert!(ran[0].is_ok(), "{:?}", ran[0].as_ref().err());
    let want = format!("{}:{}", db.host(), db.port());
    let t = proxy.targets();
    assert!(!t.is_empty() && t.iter().all(|t| *t == want), "{t:?}");
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_tls_through_the_proxy_names_the_database_host() {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};
    let tls = dbento_testkit::named_tls(&["localhost"]);
    let certs = CertificateDer::pem_slice_iter(tls.cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_slice(tls.key_pem.as_bytes()).unwrap();
    // ring is the crate's only provider, and rustls has no undeprecated constructor for it.
    #[expect(
        deprecated,
        reason = "rustls has no undeprecated way to build its ring provider"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sni = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&sni);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            if let Ok(s) = acceptor.accept(tcp).await {
                seen.lock()
                    .unwrap()
                    .push(s.get_ref().1.server_name().map(str::to_owned));
            }
        }
    });
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[("localhost", LOCAL)]).await;
    for host in ["localhost", "127.0.0.1"] {
        let table = format!(
            "[connections.rd]\nengine = \"redis\"\nhost = \"{host}\"\nport = {port}\nsecret = \"none\"\ntls = \"verify\"\ntls_ca = \"ca.pem\"\n{}",
            http_proxy_table("rd", proxy.port())
        );
        let (_dir, s) = proxied(&table, "rd", None, true, &[("ca.pem", tls.ca_pem.as_str())]).await;
        let e = s.err().expect("the fake server never speaks Redis");
        if host == "localhost" {
            assert!(
                !matches!(e, ConnectError::Tls { .. }),
                "the handshake passed: {e:?}"
            );
        } else {
            assert!(matches!(e, ConnectError::Tls { .. }), "{e:?}");
        }
    }
    assert_eq!(
        sni.lock().unwrap().first().cloned().flatten().as_deref(),
        Some("localhost")
    );
}

#[cfg(feature = "mongodb")]
#[tokio::test]
async fn mongodb_answers_through_the_proxy_and_a_refusal_is_a_proxy_error() {
    use dbento_testkit::MgUser;
    let db = dbento_testkit::mongo_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[]).await;
    let table = db.connection_toml("mg", MgUser::Root, &http_proxy_table("mg", proxy.port()));
    let secret = db.password(MgUser::Root).map(Secret::new);
    let (_dir, s) = proxied(&table, "mg", secret.clone(), true, &[]).await;
    let mut s = s.unwrap();
    let ran = run(&mut s, "db.proxy.find()", Limits::default()).await;
    assert!(ran[0].is_ok(), "{:?}", ran[0].as_ref().err());
    assert!(
        proxy
            .targets()
            .iter()
            .any(|t| t.ends_with(&format!(":{}", db.port()))),
        "{:?}",
        proxy.targets()
    );
    let (_dir, s) = proxied(&table, "mg", secret, false, &[]).await;
    assert!(
        matches!(s, Err(ConnectError::ProxyAuth { .. })),
        "{:?}",
        s.err()
    );
}
