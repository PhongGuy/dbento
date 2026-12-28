//! A login without a scheme, `user:password@host[:port][/database]`, for the form's engine.

use super::ConnectionUrlError::{self, NoEngine, NotAUrl, UnclearLogin, Unencoded};
use super::{
    QUOTES, Url, UrlConnection, one_line, other, sql, starts_with_scheme, unquoted, value_of,
};
use crate::Engine;

/// Reads such a login, or gives None when `text` holds none.
pub(super) fn read(text: &str, form: Engine) -> Option<Result<UrlConnection, ConnectionUrlError>> {
    if !text.lines().any(is_login) {
        return None;
    }
    let read = one_line(text).and_then(|line| match is_login(line) {
        true => fill(line, form),
        // It stood in a comment, which would land with the rest.
        false => Err(NotAUrl),
    });
    Some(read)
}

/// Refuses a login copied with its slashes, as `//user:password@host`, where `text` names a file.
/// A share, `//server/folder/a:b@c.db`, passes: its server's name never holds a `:`.
pub(super) fn read_for_file(text: &str) -> Option<Result<UrlConnection, ConnectionUrlError>> {
    let is_login = |line: &str| {
        let line = unquoted(line.trim());
        let rest = line.trim_start_matches('/');
        // A `/` may also stand in the password, so the `@` counts wherever it is.
        line.starts_with("//")
            && rest
                .split_once(':')
                .is_some_and(|(server, after)| !server.contains('/') && after.contains('@'))
    };
    text.lines().any(is_login).then_some(Err(NoEngine))
}

/// Whether a `:` stands before the last `@`, in what is no path and no URL. A user's name can
/// hold an `@` of its own. `git@host:path` holds no login. One leading `/` starts a socket's
/// folder, and more are what is left of a URL without its scheme.
fn is_login(line: &str) -> bool {
    if starts_with_scheme(value_of(line.trim()).trim_start_matches(QUOTES)) {
        return false;
    }
    let line = unquoted(line.trim());
    let drive = matches!(line.as_bytes(), [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic());
    let login = line
        .rsplit_once('@')
        .is_some_and(|(login, _)| login.contains(':'));
    let folder = line.starts_with('/') && !line.starts_with("//");
    login && !drive && !folder
}

fn fill(line: &str, form: Engine) -> Result<UrlConnection, ConnectionUrlError> {
    let rest = unquoted(line).trim_start_matches('/');
    let (login, server) = rest.split_once('@').ok_or(NotAUrl)?;
    // `NAME=user` may also be a user's name. An escape may be a password's own characters.
    let named = value_of(line).len() != line.len();
    let unclear = named
        || server.contains('@')
        || rest.contains(char::is_whitespace)
        || login.contains(['/', '?', '#'])
        || holds_escape(login);
    if unclear {
        return Err(UnclearLogin);
    }
    let hosts = &server[..server.find(['/', '?', '#', ';']).unwrap_or(server.len())];
    if let Some((_, after)) = hosts.split_once(',') {
        let port = !after.is_empty() && after.bytes().all(|b| b.is_ascii_digit());
        if form != Engine::Mssql || !port {
            return Err(NoEngine);
        }
    }
    let url = |scheme| Url {
        engine: form,
        scheme,
        rest,
        jdbc: false,
    };
    let read = match form {
        Engine::Postgres => sql::read(&url("postgres")),
        Engine::Mysql => sql::read(&url("mysql")),
        Engine::Mssql => sql::read(&url("sqlserver")),
        Engine::Redis => other::redis(&url("redis")),
        Engine::Sqlite
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Libsql
        | Engine::Surrealdb
        | Engine::Dynamodb
        | Engine::S3 => Err(NoEngine),
    };
    read.map_err(|why| if why == Unencoded { UnclearLogin } else { why })
}

/// Whether `text` holds a `%` with two hex digits.
fn holds_escape(text: &str) -> bool {
    let mut windows = text.as_bytes().windows(3);
    windows.any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit())
}
