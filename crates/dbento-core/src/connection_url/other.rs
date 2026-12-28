//! Redis, MongoDB, libSQL and database file URLs.

use super::split::names_option;
use super::{
    ConnectionUrlError, Fields, Hosts, Names, Unused, Url, UrlConnection, UrlNote, decode, find,
    first_label, host_and_port, is_local, missing_note, suggest_name, tls,
};
use crate::{ConnectionSpec, Edit, Engine, Workspace, plan_edit};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::path::{Path, PathBuf};

const REDIS: Names = Names {
    used: &["db", "user", "password"],
    ignored: &["protocol", "timeout"],
};

pub(super) fn redis(url: &Url<'_>) -> Result<UrlConnection, ConnectionUrlError> {
    if url.scheme == "redis+unix" {
        return Err(ConnectionUrlError::Socket);
    }
    let mut fields = Fields::new(url, &REDIS)?;
    // Redis clients read a userinfo without `:` as the password. Beside a password option it
    // can only be the user.
    if fields.parts.password.is_none() && fields.option(&["password"]).is_none() {
        fields.parts.password = fields.parts.user.take();
    }
    let hosts = Hosts::read(fields.parts.hosts, false)?;
    let database = match fields.text(&["db"])? {
        Some(index) => index,
        None => fields.path_database()?,
    };
    let database = match database.as_str() {
        "" => None,
        index => {
            let index: u32 = index
                .parse()
                .map_err(|_| ConnectionUrlError::BadDatabaseIndex)?;
            Some(index.to_string())
        }
    };
    let host = Some(hosts.host.clone()).filter(|host| !host.is_empty());
    let tls = fields.tls(url, is_local(host.as_deref()));

    let mut notes = tls.notes;
    notes.extend(hosts.note());
    let password = fields.password(fields.parts.password, &["password"], &mut notes)?;
    notes.extend(fields.unused(&[], tls.secured).note());

    let mut spec = ConnectionSpec::new(url.engine);
    spec.tls = tls.mode;
    spec.port = hosts.port;
    spec.database = database;
    spec.user = fields.user(&["user"])?;
    let suggested_name = suggest_name(&[host.as_deref().and_then(first_label)]);
    spec.host = host;
    Ok(UrlConnection {
        spec,
        password,
        suggested_name,
        notes,
    })
}

const PROPERTIES: &str = "authMechanismProperties";

/// Every used option but the login stays in the `uri`; the driver refuses any it does not know.
const MONGODB: Names = Names {
    used: &[
        "user",
        "password",
        "appName",
        "authMechanism",
        PROPERTIES,
        "authSource",
        "compressors",
        "connectTimeoutMS",
        "directConnection",
        "heartbeatFrequencyMS",
        "journal",
        "loadBalanced",
        "localThresholdMS",
        "maxConnecting",
        "maxIdleTimeMS",
        "maxPoolSize",
        "maxStalenessSeconds",
        "minPoolSize",
        "readConcernLevel",
        "readPreference",
        "readPreferenceTags",
        "replicaSet",
        "retryReads",
        "retryWrites",
        "serverMonitoringMode",
        "serverSelectionTimeoutMS",
        "socketTimeoutMS",
        "srvMaxHosts",
        "srvServiceName",
        "ssl",
        "tls",
        "tlsAllowInvalidCertificates",
        "tlsCAFile",
        "tlsCertificateKeyFile",
        "tlsInsecure",
        "uuidRepresentation",
        "w",
        "waitQueueTimeoutMS",
        "wTimeoutMS",
        "zlibCompressionLevel",
    ],
    ignored: &[
        "tlsCertificateKeyFilePassword",
        "proxyHost",
        "proxyPort",
        "proxyUsername",
        "proxyPassword",
        "tlsAllowInvalidHostnames",
    ],
};

/// Everything but the characters a URL never reserves.
const USERINFO: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(super) fn mongodb(url: &Url<'_>) -> Result<UrlConnection, ConnectionUrlError> {
    let fields = Fields::new(url, &MONGODB)?;
    let hosts = fields.parts.hosts;
    let mut first_host = None;
    for text in hosts.split(',') {
        let (host, _) = host_and_port(text, false)?;
        if host.is_empty() {
            return Err(ConnectionUrlError::BadHost);
        }
        first_host.get_or_insert(host);
    }
    let database = fields.path_database()?;
    let user = fields.user(&["user"])?;

    // The session token is a secret, and one property list holding it is not worth splitting.
    let token = fields.parts.options.iter().any(|o| {
        let value = percent_decode_str(o.value).decode_utf8_lossy();
        o.name.eq_ignore_ascii_case(PROPERTIES)
            && value.to_ascii_uppercase().contains("AWS_SESSION_TOKEN")
    });
    let dropped: &[&str] = if token { &[PROPERTIES] } else { &[] };
    let mut kept = Vec::new();
    for option in &fields.parts.options {
        let stays = find(MONGODB.used, option.name)
            .is_some_and(|n| !["user", "password"].contains(&n) && !dropped.contains(&n));
        if stays {
            decode(option.value, "option value")?;
            // A raw `@` here would read as the end of a userinfo.
            kept.push(format!(
                "{}={}",
                option.name,
                option.value.replace('@', "%40")
            ));
        }
    }

    let mut uri = format!("{}://", url.scheme);
    if let Some(user) = &user {
        uri.extend(utf8_percent_encode(user, USERINFO));
        uri.push('@');
    }
    uri += hosts;
    uri += fields.parts.path;
    if !kept.is_empty() {
        if fields.parts.path.is_empty() {
            uri.push('/');
        }
        uri.push('?');
        uri += &kept.join("&");
    }

    let mut notes = Vec::new();
    let password = fields.password(fields.parts.password, &["password"], &mut notes)?;
    // The loader never uses a password without a user.
    if password.is_some() && user.is_none() {
        notes.extend(missing_note(vec!["user"]));
    }
    notes.extend(fields.unused(dropped, false).note());

    let mut spec = ConnectionSpec::new(url.engine);
    spec.uri = Some(uri);
    check_with_loader(&spec)?;
    Ok(UrlConnection {
        spec,
        password,
        suggested_name: suggest_name(&[
            Some(&database),
            first_host.as_deref().and_then(first_label),
        ]),
        notes,
    })
}

const LIBSQL: Names = Names {
    used: &["authToken", "tls"],
    ignored: &[],
};

pub(super) fn libsql(url: &Url<'_>) -> Result<UrlConnection, ConnectionUrlError> {
    let fields = Fields::new(url, &LIBSQL)?;
    let (host, _) = host_and_port(fields.parts.hosts, false)?;
    if host.is_empty() {
        return Err(ConnectionUrlError::BadHost);
    }
    let mut notes = Vec::new();
    let mut scheme = url.scheme;
    if fields.text(&["tls"])?.is_some_and(|tls| tls::is_no(&tls)) {
        if is_local(Some(&host)) {
            scheme = "http";
        } else {
            notes.push(UrlNote::TlsStricter { asked: "tls=0" });
        }
    }
    let password = fields.password(None, &["authToken"], &mut notes)?;
    let mut unused = fields.unused(&[], false);
    if fields.parts.user.is_some() {
        unused.name_first("user and password");
    }
    notes.extend(unused.note());

    let mut spec = ConnectionSpec::new(url.engine);
    spec.url = Some(format!(
        "{scheme}://{}{}",
        fields.parts.hosts, fields.parts.path
    ));
    check_with_loader(&spec)?;
    Ok(UrlConnection {
        spec,
        password,
        suggested_name: suggest_name(&[first_label(&host)]),
        notes,
    })
}

/// Puts `spec` through the workspace format's own rules, without touching the disk. Its
/// messages may quote the URL, so none is passed on.
fn check_with_loader(spec: &ConnectionSpec) -> Result<(), ConnectionUrlError> {
    let refused = ConnectionUrlError::Refused;
    let empty = Workspace::from_text(PathBuf::new(), Path::new("dbento.toml"), "dbento = 1\n")
        .map_err(|_| refused)?;
    let edit = Edit::PutConnection {
        previous: None,
        name: "new".to_owned(),
        spec: spec.clone(),
    };
    plan_edit(&empty, &edit).map_err(|_| refused)?;
    Ok(())
}

/// Whether a file URL names a user or a password where other URLs do: an `@` before the path, or
/// a `:` there and any later `@`, since a password may hold a `/`. A drive's `C:` is no login.
fn holds_login(rest: &str) -> bool {
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    let start = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let drive = matches!(start.as_bytes(), [d, b':'] if d.is_ascii_alphabetic());
    start.contains('@') || (start.contains(':') && !drive && rest.contains('@'))
}

/// Reads what follows the scheme's `:` of a SQLite, DuckDB or `file:` URL. A path may hold `@`,
/// so there is no userinfo.
pub(super) fn file(scheme: &str, rest: &str) -> Result<UrlConnection, ConnectionUrlError> {
    if holds_login(rest) {
        return Err(ConnectionUrlError::Refused);
    }
    let (rest, fragment) = match rest.split_once('#') {
        Some((rest, _)) => (rest, true),
        None => (rest, false),
    };
    let (path, options) = rest.split_once('?').unwrap_or((rest, ""));
    // `x.db&key=...`, a mistyped `?`, would show the key as part of the path.
    if names_option(path) {
        return Err(ConnectionUrlError::UnclearFile);
    }
    let path = match path.strip_prefix("//") {
        Some(path) if path.starts_with("//") => &path[1..],
        Some(path) => path,
        None => path,
    };
    let path = decode(path, "path")?;
    let path = match path.as_bytes() {
        [b'/', drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => &path[1..],
        _ => path.as_str(),
    };
    let duckdb =
        scheme == "duckdb" || (scheme == "file" && path.to_ascii_lowercase().ends_with(".duckdb"));
    // `sqlite:///:memory:` and `duckdb:///md:shop` name no file either.
    let place = path.trim_start_matches('/');
    if place.is_empty() || place.starts_with(":memory:") {
        return Err(ConnectionUrlError::InMemory);
    }
    if duckdb && place.starts_with("md:") {
        return Err(ConnectionUrlError::Unsupported {
            what: "MotherDuck databases",
        });
    }

    let mut spec = ConnectionSpec::new(if duckdb {
        Engine::Duckdb
    } else {
        Engine::Sqlite
    });
    let mut unused = Unused::new(fragment);
    for option in options.split('&').filter(|option| !option.is_empty()) {
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        let is = |n: &str, v: &str| name.eq_ignore_ascii_case(n) && value.eq_ignore_ascii_case(v);
        let known = find(&["cache", "key", "_journal_mode", "mode"], name);
        if duckdb {
            if is("access_mode", "read_only") {
                spec.read_only = Some(true);
            } else {
                unused.unnamed += 1;
            }
        } else if is("mode", "memory") {
            return Err(ConnectionUrlError::InMemory);
        } else if is("mode", "ro") {
            spec.read_only = Some(true);
        } else if let Some(name) = known {
            unused.name(name);
        } else {
            unused.unnamed += 1;
        }
    }
    let file = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let suggested_name = suggest_name(&[Some(stem)]);
    spec.path = Some(path.to_owned());
    Ok(UrlConnection {
        spec,
        password: None,
        suggested_name,
        notes: unused.note().into_iter().collect(),
    })
}
