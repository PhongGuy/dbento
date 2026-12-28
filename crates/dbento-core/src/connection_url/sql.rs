//! Postgres, MySQL and SQL Server URLs.

use super::{
    ConnectionUrlError, Fields, Hosts, Names, Url, UrlConnection, first_label, is_local,
    missing_note, read_port, suggest_name,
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

const MSSQL: Names = Names {
    used: &[
        "user",
        "userName",
        "password",
        "database",
        "databaseName",
        "port",
        "portNumber",
    ],
    ignored: &[
        "instanceName",
        "integratedSecurity",
        "authentication",
        "hostNameInCertificate",
        "applicationName",
        "loginTimeout",
        "applicationIntent",
    ],
};

pub(super) fn read(url: &Url<'_>) -> Result<UrlConnection, ConnectionUrlError> {
    let postgres = url.engine == Engine::Postgres;
    let mssql = url.engine == Engine::Mssql;
    let names = match (postgres, mssql) {
        (true, _) => &POSTGRES,
        (_, true) => &MSSQL,
        _ => &MYSQL,
    };
    read_named(url, names)
}

/// Like [`read`], for a text whose ignored options have other `names` than a URL's.
pub(super) fn read_named(
    url: &Url<'_>,
    names: &'static Names,
) -> Result<UrlConnection, ConnectionUrlError> {
    let postgres = url.engine == Engine::Postgres;
    let mssql = url.engine == Engine::Mssql;
    let fields = Fields::new(url, names)?;
    if fields.has(&["socket", "localSocket", "pipe"]) && !postgres && !mssql {
        return Err(ConnectionUrlError::Socket);
    }

    let (list, mut instance) = match without_instance(fields.parts.hosts) {
        Some(list) if mssql => (list, true),
        _ => (fields.parts.hosts.to_owned(), false),
    };
    let list = if mssql { comma_port(list) } else { list };
    let mut hosts = Hosts::read(&list, postgres)?;
    let mut named_database = None;
    let mut port = None;
    if postgres {
        // As in libpq, the options beat the authority and the path.
        if let Some(list) = fields.option(&["host"]) {
            let named = Hosts::read(&list, true)?;
            hosts = Hosts {
                port: named.port.or(hosts.port),
                ..named
            };
        }
        port = fields.text(&["port"])?;
        named_database = fields.text(&["dbname"])?;
    } else if mssql {
        port = fields.text(&["port", "portNumber"])?;
        named_database = fields.text(&["database", "databaseName"])?;
        // Next to a database option, the path is the instance's name, as in Go's driver.
        instance |= named_database.is_some() && fields.parts.path.len() > 1;
    }
    if let Some(ports) = port {
        hosts.port = read_port(ports.split(',').next().unwrap_or_default())?;
    }
    if hosts.host.is_empty() {
        if mssql {
            return Err(ConnectionUrlError::BadHost);
        }
        hosts.host = "localhost".to_owned();
    }
    let database = match named_database {
        Some(database) => database,
        None => fields.path_database()?,
    };
    let user = fields.user(if mssql {
        &["user", "userName"]
    } else {
        &["user"]
    })?;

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
    let tls = fields.tls(url, local);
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
    } else if !mssql {
        spec.tls_ca = fields.text(&["ssl-ca"])?;
    }

    let mut notes = tls.notes;
    notes.extend(hosts.note());
    let password = fields.password(fields.parts.password, &["password"], &mut notes)?;
    notes.extend(missing_note(missing));
    let mut unused = fields.unused(dropped, tls.secured);
    if instance {
        unused.name_first("instanceName");
    }
    notes.extend(unused.note());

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

/// Turns Microsoft's `host,1433` into `host:1433`. Any other text after a comma is a further host.
fn comma_port(list: String) -> String {
    match list.split_once(',') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && (host.ends_with(']') || !host.contains(':')) =>
        {
            format!("{host}:{port}")
        }
        _ => list,
    }
}

/// `host[:port]` out of `host\INSTANCE[:port]`, where a `,` may start the port as well, or None
/// without an instance.
fn without_instance(hosts: &str) -> Option<String> {
    let (host, instance) = hosts.split_once('\\')?;
    let port = instance.find([':', ',']).map_or("", |at| &instance[at..]);
    Some(format!("{host}{port}"))
}
