//! The secret pin: the canonical text of the fields that choose a connection's server and
//! account, so a saved password can be tied to the target it was saved for.

use crate::workspace::{AuthLevel, ConnectionConfig, Engine, TlsMode, is_local_host};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The canonical JSON text of the fields that pick a connection's server and account, with
/// defaults filled and host spellings of one socket merged. Two connections with equal pins
/// send a saved password to the same place.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretPin {
    text: String,
    tls_ca: Option<PathBuf>,
}

impl SecretPin {
    /// The pin text, a JSON object with a fixed key order.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The resolved `tls_ca` path the pin names, whose contents a saved password is bound to.
    #[doc(hidden)]
    pub fn tls_ca(&self) -> Option<&Path> {
        self.tls_ca.as_deref()
    }
}

// Which pin text to build: today's, optionally with another TLS mode, or the pre-TLS text a
// password was saved under before the TLS fields joined the pin.
#[derive(Clone, Copy)]
enum Version {
    V1,
    V2 { tls: Option<TlsMode> },
}

impl ConnectionConfig {
    /// The pin of the target this connection's password is sent to.
    pub fn secret_pin(&self) -> SecretPin {
        self.pin_as(self.user(), self.v2())
    }

    /// The pin of the target the AI login's password is sent to: the connection's own pin with
    /// `ai.user` as the account. `None` without `ai.user`, and on SQL Server, whose `ai.user` is
    /// a database user the main login impersonates, so it has no password.
    pub fn ai_secret_pin(&self) -> Option<SecretPin> {
        Some(self.pin_as(Some(self.ai_user()?), self.v2()))
    }

    /// The pin text this connection had before the TLS fields joined it; `None` for an engine
    /// whose pin did not change.
    #[doc(hidden)]
    pub fn secret_pin_v1(&self) -> Option<SecretPin> {
        pins_tls(self.engine()).then(|| self.pin_as(self.user(), Version::V1))
    }

    /// As `secret_pin_v1`, for the AI login.
    #[doc(hidden)]
    pub fn ai_secret_pin_v1(&self) -> Option<SecretPin> {
        let user = self.ai_user()?;
        pins_tls(self.engine()).then(|| self.pin_as(Some(user), Version::V1))
    }

    /// The pin this connection would have with TLS mode `mode`; `None` when it has no TLS mode.
    #[doc(hidden)]
    pub fn secret_pin_with_tls(&self, mode: TlsMode) -> Option<SecretPin> {
        self.tls()?;
        Some(self.pin_as(self.user(), Version::V2 { tls: Some(mode) }))
    }

    /// Whether a password saved under the pre-TLS pin may move to this connection's pin: only
    /// when the connection has no `tls_ca` and either verifies TLS or reaches a loopback host
    /// directly. The loopback `off` case covers SQL Server and SurrealDB too: SQL Server's `off`
    /// still encrypts the login but trusts any certificate, which on loopback reaches no other host.
    #[doc(hidden)]
    pub fn pin_migrates_from_v1(&self) -> bool {
        let local = self.host().is_some_and(is_local_host) && self.proxy().is_none();
        self.tls_ca().is_none() && (self.tls() != Some(TlsMode::Off) || local)
    }

    fn v2(&self) -> Version {
        Version::V2 { tls: self.tls() }
    }

    // SQL Server's `ai.user` is impersonated by the main login, so it has no password to pin.
    fn ai_user(&self) -> Option<&str> {
        if self.engine() == Engine::Mssql {
            return None;
        }
        self.ai()?.user()
    }

    // The one pin format, with `user` naming the account that logs in. Engines that take TLS
    // settings pin them after their own fields at v2; `Version::V1` leaves them out.
    fn pin_as(&self, user: Option<&str>, version: Version) -> SecretPin {
        // Keys are written in a fixed order by hand, so the text never depends on whether
        // serde_json's `preserve_order` happens to be on in the build.
        let engine = self.engine();
        let tls = match version {
            Version::V2 { tls } if pins_tls(engine) => Some(tls),
            Version::V2 { .. } | Version::V1 => None,
        };
        let v = if tls.is_some() { 2 } else { 1 };
        let mut fields = vec![("v", json(v)), ("engine", json(engine.name()))];
        let server = |fields: &mut Vec<(&str, String)>, default_port: u16| {
            fields.push(("user", opt(user)));
            fields.push(("host", opt(self.host().map(normal_host))));
            fields.push(("port", json(self.port().unwrap_or(default_port))));
        };
        match engine {
            Engine::Postgres => server(&mut fields, 5432),
            Engine::Mysql => server(&mut fields, 3306),
            Engine::Mssql => server(&mut fields, 1433),
            Engine::Redis => server(&mut fields, 6379),
            Engine::Surrealdb => {
                server(&mut fields, 8000);
                // Each level signs in to a different scope, so it pins only what it names.
                let (ns, db) = match self.auth_level() {
                    Some(AuthLevel::Database) => (true, true),
                    Some(AuthLevel::Namespace) => (true, false),
                    Some(AuthLevel::Root) | None => (false, false),
                };
                if ns {
                    fields.push(("namespace", opt(self.namespace())));
                }
                if db {
                    fields.push(("database", opt(self.database())));
                }
            }
            Engine::Mongodb => fields.push(("uri", opt(self.uri().map(str::trim)))),
            Engine::Dynamodb | Engine::S3 => {
                fields.push(("access_key_id", opt(self.access_key_id())));
                fields.push(("region", opt(self.region())));
                let endpoint = self.endpoint().map(|e| {
                    let e = e.trim();
                    e.strip_suffix('/').unwrap_or(e)
                });
                fields.push(("endpoint", opt(endpoint)));
            }
            Engine::Libsql => {
                fields.push((
                    "url",
                    opt(self.url().and_then(crate::libsql_url::canonical)),
                ));
            }
            Engine::Sqlite | Engine::Duckdb => {
                let file = self.file_path().map(|p| p.to_string_lossy().into_owned());
                fields.push(("file_path", opt(file)));
            }
        }
        let tls_ca = tls.and(self.tls_ca().map(Path::to_path_buf));
        if let Some(mode) = tls {
            // libSQL has a CA but no mode: it always verifies.
            if engine != Engine::Libsql {
                fields.push(("tls", opt(mode.map(tls_word))));
            }
            let ca = tls_ca.as_ref().map(|p| p.to_string_lossy().into_owned());
            fields.push(("tls_ca", opt(ca)));
        }
        if let Some(ssh) = self.ssh() {
            let via = render(&[
                ("host", json(normal_host(ssh.host()))),
                ("port", opt(ssh.port())),
            ]);
            fields.push(("via", via));
        }
        // The server's name resolves at the proxy, so a new proxy may lead elsewhere. Under ssh
        // the database host resolves at the SSH server, so the proxy cannot redirect it.
        if let Some(proxy) = self.proxy().filter(|_| self.ssh().is_none()) {
            let proxy = render(&[
                ("type", json(proxy.kind.name())),
                ("host", json(normal_host(&proxy.host))),
                ("port", json(proxy.port)),
            ]);
            fields.push(("proxy", proxy));
        }
        SecretPin {
            text: render(&fields),
            tls_ca,
        }
    }
}

// The engines whose pin names the TLS mode and CA a password is sent under.
fn pins_tls(engine: Engine) -> bool {
    match engine {
        Engine::Postgres
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Redis
        | Engine::Surrealdb
        | Engine::Libsql => true,
        Engine::Sqlite | Engine::Duckdb | Engine::Mongodb | Engine::Dynamodb | Engine::S3 => false,
    }
}

fn tls_word(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Verify => "verify",
        TlsMode::Off => "off",
    }
}

fn json(v: impl Into<Value>) -> String {
    v.into().to_string()
}

fn opt<T: Into<Value>>(v: Option<T>) -> String {
    v.map_or_else(|| Value::Null.to_string(), json)
}

// Keys are fixed ASCII literals, so only the values need JSON escaping.
fn render(fields: &[(&str, String)]) -> String {
    let body: Vec<String> = fields.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
    format!("{{{}}}", body.join(","))
}

/// Merges only spellings of one socket: no DNS, IDNA or percent decoding.
fn normal_host(raw: &str) -> String {
    if raw.starts_with('/') {
        return raw.to_owned();
    }
    let h = raw.trim();
    let h = h.strip_suffix('.').unwrap_or(h);
    let h = h
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(h);
    match h.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) if h.is_ascii() => h.to_ascii_lowercase(),
        Err(_) => h.to_owned(),
    }
}
