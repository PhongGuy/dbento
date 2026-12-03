//! SurrealDB and SQL Server through an HTTP CONNECT proxy, and how a broken proxy is reported.
use crate::proxy_support::{PROXY_PW, http_proxy_table, ip_of, proxied};
use crate::support::run;
use dbento_core::{ConnectError, Limits, Secret};
use dbento_testkit::ConnectProxy;

#[tokio::test]
async fn surrealdb_answers_through_the_proxy_with_its_name_resolved_there() {
    let db = dbento_testkit::surreal_db().await;
    let ip = ip_of(db.host(), db.port()).await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[("surreal.invalid", ip)]).await;
    // Only the database table is renamed: the proxy also listens on 127.0.0.1.
    let database = db
        .connection_toml("sr", Some(("root", "root")), "")
        .replace(
            &format!("host = \"{}\"", db.host()),
            "host = \"surreal.invalid\"",
        );
    let table = format!("{database}{}", http_proxy_table("sr", proxy.port()));
    let (_dir, s) = proxied(&table, "sr", Some(Secret::new(db.password())), true, &[]).await;
    let mut s = s.unwrap();
    let ran = run(&mut s, "RETURN 1", Limits::default()).await;
    assert!(ran[0].is_ok(), "{:?}", ran[0].as_ref().err());
    assert!(
        proxy
            .targets()
            .iter()
            .all(|t| *t == format!("surreal.invalid:{}", db.port())),
        "{:?}",
        proxy.targets()
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_proxy_wanting_a_password_that_is_not_held_is_proxy_auth() {
    let db = dbento_testkit::surreal_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[]).await;
    let table = db.connection_toml(
        "sr",
        Some(("root", "root")),
        &http_proxy_table("sr", proxy.port()),
    );
    let (_dir, s) = proxied(&table, "sr", Some(Secret::new(db.password())), false, &[]).await;
    match s {
        Err(ConnectError::ProxyAuth { address }) => {
            assert_eq!(address, format!("127.0.0.1:{}", proxy.port()))
        }
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn a_proxy_that_is_down_is_named_and_the_database_never_dialled() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let table = format!(
        "[connections.sr]\nengine = \"surrealdb\"\nhost = \"surreal.invalid\"\nport = 8000\nnamespace = \"n\"\ndatabase = \"d\"\ntls = \"off\"\n{}",
        http_proxy_table("sr", port)
    );
    let (_dir, s) = proxied(&table, "sr", Some(Secret::new("x")), true, &[]).await;
    match s {
        Err(e @ ConnectError::ProxyConnect { .. }) => assert!(
            e.to_string().starts_with(&format!(
                "cannot reach the database through the proxy 127.0.0.1:{port}: "
            )),
            "{e}"
        ),
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn sql_server_answers_through_the_proxy() {
    dbento_testkit::skip_without_mssql!();
    let db = dbento_testkit::mssql_db().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[]).await;
    let table = db.connection_toml(
        "ms",
        &format!("tls = \"off\"\n{}", http_proxy_table("ms", proxy.port())),
    );
    let (_dir, s) = proxied(&table, "ms", Some(Secret::new(db.password())), true, &[]).await;
    let mut s = s.unwrap();
    let ran = run(&mut s, "SELECT 1", Limits::default()).await;
    assert!(ran[0].is_ok(), "{:?}", ran[0].as_ref().err());
    let t = proxy.targets();
    assert!(
        !t.is_empty() && t.iter().all(|t| t.ends_with(&format!(":{}", db.port()))),
        "{t:?}"
    );
}
