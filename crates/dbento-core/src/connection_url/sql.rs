//! Postgres and MySQL URLs.

use super::{
    ConnectionUrlError, Fields, Hosts, Names, Url, UrlConnection, UrlNote, decode, first_label,
    is_local, read_port, suggest_name,
};
use crate::{ConnectionSpec, Engine, TlsMode};

const POSTGRES: Names = Names {
    used: &[
        "user",
        "password",
        "host",
        "port",
        "dbname",
        "sslrootcert",
        "sslcert",
        "sslkey",
    ],
    ignored: &[
        "options",
        "channel_binding",
        "application_name",
        "connect_timeout",
        "target_session_attrs",
        "currentSchema",
        "schema",
        "pgbouncer",
        "sslpassword",
        "sslcrl",
        "gssencmode",
        "sslnegotiation",
        "connection_limit",
        "pool_timeout",
    ],
};

const MYSQL: Names = Names {
    used: &[
        "user",
        "password",
        "ssl-ca",
        "socket",
        "localSocket",
        "pipe",
    ],
    ignored: &[
        "charset",
        "serverTimezone",
        "allowPublicKeyRetrieval",
        "connectTimeout",
        "connection_limit",
        "ssl-cert",
        "ssl-key",
    ],
};

pub(super) fn read(url: &Url<'_>) -> Result<UrlConnection, ConnectionUrlError> {
    let postgres = url.engine == Engine::Postgres;
    let fields = Fields::new(url, if postgres { &POSTGRES } else { &MYSQL })?;
    if !postgres && fields.has(&["socket", "localSocket", "pipe"]) {
        return Err(ConnectionUrlError::Socket);
    }

    let mut hosts = Hosts::read(fields.parts.hosts, postgres)?;
    let path = fields.parts.path.strip_prefix('/').unwrap_or_default();
    let mut database = None;
    if postgres {
        // As in libpq, the options beat the authority and the path.
        if let Some(list) = fields.option(&["host"]) {
            let named = Hosts::read(&list, true)?;
            hosts = Hosts {
                port: named.port.or(hosts.port),
                ..named
            };
        }
        if let Some(ports) = fields.text(&["port"])? {
            hosts.port = read_port(ports.split(',').next().unwrap_or_default())?;
        }
        database = fields.text(&["dbname"])?;
    }
    if hosts.host.is_empty() {
        hosts.host = "localhost".to_owned();
    }
    let database = match database {
        Some(database) => database,
        None => decode(path, "database")?,
    };
    let user = fields.user(&["user"])?;

    let mut missing = Vec::new();
    if user.is_none() {
        missing.push("user");
    }
    // libpq takes the user's name for a missing database.
    let mut database = Some(database).filter(|d| !d.is_empty());
    if postgres && database.is_none() {
        database.clone_from(&user);
        if user.is_none() {
            missing.push("database");
        }
    }

    let local = is_local(Some(&hosts.host));
    let tls = fields.tls(local);
    let mut spec = ConnectionSpec::new(url.engine);
    spec.tls = tls.mode;
    let mut dropped: &[&str] = &[];
    if postgres {
        spec.tls_ca = fields
            .text(&["sslrootcert"])?
            .filter(|ca| !ca.eq_ignore_ascii_case("system"));
        let verified = tls.mode == Some(TlsMode::Verify) || (tls.mode.is_none() && !local);
        // The loader takes a certificate only as a pair and only with verified TLS.
        match (fields.text(&["sslcert"])?, fields.text(&["sslkey"])?) {
            (Some(cert), Some(key)) if verified => {
                spec.tls_cert = Some(cert);
                spec.tls_key = Some(key);
            }
            _ => dropped = &["sslcert", "sslkey"],
        }
    } else {
        spec.tls_ca = fields.text(&["ssl-ca"])?;
    }

    let mut notes = tls.notes;
    if hosts.others > 0 {
        notes.push(UrlNote::OtherHosts {
            count: hosts.others,
        });
    }
    let password = fields.password(&["password"], &mut notes)?;
    if !missing.is_empty() {
        notes.push(UrlNote::Missing { fields: missing });
    }
    notes.extend(fields.unused(dropped, tls.secured).note());

    let suggested_name = suggest_name(&[database.as_deref(), first_label(&hosts.host)]);
    spec.host = Some(hosts.host);
    spec.port = hosts.port;
    spec.database = database;
    spec.user = user;
    Ok(UrlConnection {
        spec,
        password,
        suggested_name,
        notes,
    })
}
