//! Shared by the proxy tests: proxy tables, and a session opened with the proxy password held
//! in a fake keychain the way the shells resolve it.
#![allow(dead_code)]

use dbento_core::{
    ConnectError, MemoryEnvTargets, MemoryStore, Secret, SecretStore, Session, SessionOptions,
    Workspace, connect, proxy_secret_for, read_ca,
};
use std::net::IpAddr;

pub const PROXY_PW: &str = "proxy-Pw-7";

/// `[connections.<name>.proxy]` naming an HTTP CONNECT proxy on 127.0.0.1 with user alice.
pub fn http_proxy_table(name: &str, port: u16) -> String {
    format!(
        "[connections.{name}.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"alice\"\n"
    )
}

/// The same with `type = "socks5"`.
pub fn socks_proxy_table(name: &str, port: u16) -> String {
    http_proxy_table(name, port).replace("\"http\"", "\"socks5\"")
}

/// The first address `host` resolves to here, for a proxy told to map a fake name onto it.
pub async fn ip_of(host: &str, port: u16) -> IpAddr {
    tokio::net::lookup_host((host, port))
        .await
        .unwrap()
        .next()
        .unwrap()
        .ip()
}

/// Opens `name` from `body` (connection tables, without the `dbento = 1` line) in a temporary
/// workspace holding `files`, its proxy password stored as `PROXY_PW` when `stored`.
pub async fn proxied(
    body: &str,
    name: &str,
    secret: Option<Secret>,
    stored: bool,
    files: &[(&str, &str)],
) -> (tempfile::TempDir, Result<Session, ConnectError>) {
    let dir = tempfile::tempdir().unwrap();
    for (file, text) in files {
        std::fs::write(dir.path().join(file), text).unwrap();
    }
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{body}"),
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let conn = ws.connection(name).unwrap();
    let store = MemoryStore::new();
    if stored && let Some(key) = ws.proxy_password_target(name) {
        store.set(&key, &Secret::new(PROXY_PW)).unwrap();
    }
    let mut opts = SessionOptions::default();
    opts.proxy_secret =
        proxy_secret_for(&ws, &conn, &store, &|_| None, &MemoryEnvTargets::new()).unwrap();
    opts.ca = read_ca(&conn).unwrap();
    let session = connect(&ws, &conn, secret, opts).await;
    (dir, session)
}
