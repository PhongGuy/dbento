//! Reads a pasted connection URL, connection string or login into a [`ConnectionSpec`], its
//! password kept apart.
//!
//! Notes and errors hold only fixed words and counts, so pasted text cannot reach them.

mod keywords;
mod login;
mod other;
mod split;
mod sql;
mod tls;

use crate::import::pg::parse_port;
use crate::workspace::is_local_host;
use crate::{ConnectionSpec, Engine, Secret};
use percent_encoding::percent_decode_str;
use split::{Opt, Parts};
use std::borrow::Cow;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

/// What a connection URL says, ready for a connection form.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct UrlConnection {
    /// The connection's keys; never holds a secret.
    pub spec: ConnectionSpec,
    /// The password or token the URL carried.
    pub password: Option<Secret>,
    /// A valid connection name made from the database, host or file.
    pub suggested_name: Option<String>,
    /// What the user should know about the reading, in display order.
    pub notes: Vec<UrlNote>,
}

impl UrlConnection {
    /// Whether `spec.host` is this machine or absent, where an absent `tls` means no TLS.
    /// Always false for a spec with a `uri` or `url`: the server's name is in that text.
    pub fn on_this_machine(&self) -> bool {
        let spec = &self.spec;
        spec.uri.is_none() && spec.url.is_none() && is_local(spec.host.as_deref())
    }
}

/// Something a URL asked for that was read differently or not used. `Display` gives the sentence.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlNote {
    /// Options that were not used.
    Ignored {
        /// Those Dbento knows by name.
        named: Vec<&'static str>,
        /// How many it does not know.
        unnamed: usize,
    },
    /// Dbento checks the certificate although the URL asks for less.
    TlsStricter {
        /// The request, in fixed words.
        asked: &'static str,
    },
    /// The URL makes TLS optional, and this machine is connected to without it.
    TlsOptional {
        /// The request, in fixed words.
        asked: &'static str,
    },
    /// The URL turns TLS off for a remote server.
    TlsOff,
    /// The URL asks SQL Server to encrypt only the login.
    LoginOnlyTls,
    /// The URL names more hosts than the one used.
    OtherHosts {
        /// How many more.
        count: usize,
    },
    /// A client certificate in the form was cleared, because TLS no longer uses one.
    ClientFilesDropped,
    /// The URL lacks fields the engine needs.
    Missing {
        /// The fields' names.
        fields: Vec<&'static str>,
    },
    /// The password was a placeholder such as `[YOUR-PASSWORD]`, so none was taken.
    PasswordPlaceholder,
    /// The password was no valid percent-encoding, so it was taken literally.
    PasswordAsWritten,
}

impl fmt::Display for UrlNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlNote::Ignored { named, unnamed } => {
                let mut items: Vec<String> = named.iter().map(|n| (*n).to_owned()).collect();
                match unnamed {
                    0 => {}
                    1 => items.push("1 option Dbento does not know".to_owned()),
                    n => items.push(format!("{n} options Dbento does not know")),
                }
                write!(f, "Not used from the URL: {}.", and(&items))
            }
            UrlNote::TlsStricter { asked } => write!(
                f,
                "The URL asks for {asked}. Dbento also checks the server's certificate."
            ),
            UrlNote::TlsOptional { asked } => write!(
                f,
                "{asked} makes TLS optional. On this machine Dbento connects without it."
            ),
            UrlNote::TlsOff => f.write_str(
                "TLS is off, as the URL asks. The password and data travel unencrypted.",
            ),
            UrlNote::LoginOnlyTls => f.write_str("Only the login is encrypted, as the URL asks."),
            UrlNote::OtherHosts { count } => {
                let hosts = if *count == 1 { "host" } else { "hosts" };
                write!(
                    f,
                    "The URL names {count} more {hosts}. Only the first is used."
                )
            }
            UrlNote::ClientFilesDropped => {
                f.write_str("The client certificate was cleared, because it needs TLS with Verify.")
            }
            UrlNote::Missing { fields } => {
                let items: Vec<String> = fields.iter().map(|n| format!("no {n}")).collect();
                let them = if items.len() == 1 { "it" } else { "them" };
                write!(
                    f,
                    "The URL names {}. Fill {them} in before saving.",
                    and(&items)
                )
            }
            UrlNote::PasswordPlaceholder => {
                f.write_str("The URL holds a placeholder for the password. Type the real one.")
            }
            UrlNote::PasswordAsWritten => {
                f.write_str("The password is not percent-encoded, so it was taken as written.")
            }
        }
    }
}

/// Why a pasted text gives no connection. No variant holds any of the text.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionUrlError {
    /// The text is not one URL.
    #[error("The clipboard holds no connection URL Dbento can read.")]
    NotAUrl,
    /// More than one line is left after blank and comment lines.
    #[error("The clipboard holds more than one line. Copy only the URL.")]
    SeveralLines,
    /// The scheme belongs to no engine that can be filled from a URL.
    #[error("Dbento does not know this kind of URL. Type the fields by hand.")]
    UnknownScheme,
    /// Reserved characters leave it unclear where the password ends.
    #[error(
        "The password seems to hold characters a URL must encode: write @ as %40, / as %2F, ? as %3F and # as %23, or type the fields by hand."
    )]
    Unencoded,
    /// A host is missing or malformed.
    #[error("The host in the URL is not valid.")]
    BadHost,
    /// A port is outside 1 to 65535.
    #[error("The port in the URL is not a number from 1 to 65535.")]
    BadPort,
    /// A part is malformed percent-encoding or not UTF-8.
    #[error("The {part} in the URL is not valid percent-encoding.")]
    BadEncoding {
        /// The part, in fixed words.
        part: &'static str,
    },
    /// A Redis database that is no index.
    #[error("The database in the URL is not a number, as Redis needs.")]
    BadDatabaseIndex,
    /// A local socket for an engine that is only reached over TCP.
    #[error("The URL names a socket, which Dbento cannot use for this database.")]
    Socket,
    /// A database that lives in memory.
    #[error("The URL names an in-memory database. Dbento needs a file.")]
    InMemory,
    /// The workspace format refuses the result.
    #[error("Dbento cannot use this URL. Type the fields by hand.")]
    Refused,
    /// A kind of database Dbento cannot open.
    #[error("Dbento cannot open {what}.")]
    Unsupported {
        /// The kind, in fixed words.
        what: &'static str,
    },
    /// A connection string that fits SQL Server and other databases alike.
    #[error(
        "This connection string does not say which database it is for. If it is for SQL Server, choose SQL Server and paste it again. Otherwise type the fields by hand."
    )]
    UnclearEngine,
    /// A connection string of a kind that fills no form.
    #[error(
        "Dbento cannot fill the form from this kind of connection string. Type the fields by hand."
    )]
    OtherString,
    /// A connection string whose values do not end in one certain place.
    #[error(
        "The connection string can be read in more than one way. Copy it without quotes around it and with single backslashes, put a value that holds ; or a quote in double quotes, or type the fields by hand."
    )]
    UnclearString,
    /// A login without a scheme, on an engine or with hosts that need one.
    #[error(
        "The text holds a login but does not say which database it is for. Put the scheme in front, such as postgres://, or type the fields by hand."
    )]
    NoEngine,
    /// A login without a scheme that leaves unclear where the password ends.
    #[error(
        "The login can be read in more than one way. Put the scheme in front, such as postgres://, and in the password write @ as %40, / as %2F, ? as %3F, # as %23 and % as %25."
    )]
    UnclearLogin,
    /// A file URL whose path holds what looks like options.
    #[error(
        "Options in a file URL start with ?. Write & in the path as %26 and ; as %3B, or type the path by hand."
    )]
    UnclearFile,
}

/// Every scheme with its engine. A SQL scheme may also carry a driver, as in `mysql+pymysql`.
const SCHEMES: &[(&str, Engine)] = &[
    ("postgres", Engine::Postgres),
    ("postgresql", Engine::Postgres),
    ("mysql", Engine::Mysql),
    ("mariadb", Engine::Mysql),
    ("sqlserver", Engine::Mssql),
    ("mssql", Engine::Mssql),
    ("redis", Engine::Redis),
    ("rediss", Engine::Redis),
    ("redis+unix", Engine::Redis),
    ("valkey", Engine::Redis),
    ("valkeys", Engine::Redis),
    ("mongodb", Engine::Mongodb),
    ("mongodb+srv", Engine::Mongodb),
    ("libsql", Engine::Libsql),
    ("sqlite", Engine::Sqlite),
    ("sqlite3", Engine::Sqlite),
    ("file", Engine::Sqlite),
    ("duckdb", Engine::Duckdb),
];

/// Where a text is pasted, which decides how much of it may be read as a connection.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteInto {
    /// A field that names a server, or the form as a whole.
    Server,
    /// A field that names a file, where `a:b@c.db` and `x;password=1.db` are legal names.
    /// `//a:b@c` is none.
    File,
}

/// Reads `text`, pasted into a form that stands on `form`. None is ordinary text that may land
/// in the field. An error means the text must stay out of the field, and says why; neither it
/// nor a note holds any of the text. The secret is only in [`UrlConnection::password`].
pub fn read_pasted_connection(
    text: &str,
    form: Engine,
    into: PasteInto,
) -> Option<Result<UrlConnection, ConnectionUrlError>> {
    // Keywords come first: the URL reader would take a leading `Server=` for a variable's name.
    keywords::read(text, form, into)
        .or_else(|| is_connection_url(text).then(|| parse_connection_url(text)))
        .or_else(|| match into {
            // A login's reader would take the end of `h,password=a@b` for the host.
            PasteInto::Server if keywords::names_password(text) => {
                Some(Err(ConnectionUrlError::OtherString))
            }
            PasteInto::Server => login::read(text, form),
            PasteInto::File => login::read_for_file(text),
        })
}

/// Whether pasted `text` must be kept out of a visible field: a known `scheme://` or a `jdbc:`
/// anywhere in it, a line that starts with `sqlite:`, `duckdb:` or `file:`, or any `scheme://`
/// with a userinfo, a `password` or an `authToken`.
fn is_connection_url(text: &str) -> bool {
    if holds_jdbc(text) || text.lines().any(starts_with_file_url) {
        return true;
    }
    text.match_indices("://").any(|(at, _)| {
        let in_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-');
        let scheme = &text[text[..at].trim_end_matches(in_scheme).len()..at];
        let rest = &text[at + 3..];
        let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        let options = rest.to_ascii_lowercase();
        // All but the first hold for a scheme Dbento does not know: it may still carry a secret.
        known_scheme(scheme).is_some()
            || authority.contains('@')
            || (rest.contains('@') && authority.contains(':') && !split::is_host_port(authority))
            || ["password=", "authtoken="]
                .iter()
                .any(|name| options.contains(name))
    })
}

/// Whether `text` holds a `jdbc:` that ends no longer word. Such a URL may lack `//` and still
/// carry a password, as in `jdbc:postgresql:shop?...`, and no host name looks like it.
fn holds_jdbc(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let in_word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    text.match_indices("jdbc:")
        .any(|(at, _)| !text[..at].ends_with(in_word))
}

/// Whether `line` is a database file's URL, which needs no `//`. Digits alone are a port.
fn starts_with_file_url(line: &str) -> bool {
    let start = value_of(line.trim()).trim_start_matches(QUOTES);
    start.split_once(':').is_some_and(|(scheme, rest)| {
        let port = !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
        names_file(scheme) && !port
    })
}

/// Reads one pasted connection URL, also out of a `NAME="url"` line. The secret is only in
/// `password`; a text that leaves unclear where the password ends is refused.
fn parse_connection_url(text: &str) -> Result<UrlConnection, ConnectionUrlError> {
    let text = unquoted(value_of(one_line(text)?));
    if text.contains(char::is_whitespace) {
        return Err(ConnectionUrlError::NotAUrl);
    }
    let bare = strip_jdbc(text);
    let (scheme, rest) = bare
        .unwrap_or(text)
        .split_once(':')
        .ok_or(ConnectionUrlError::NotAUrl)?;
    let known = known_scheme(scheme);
    if let Some((scheme, Engine::Sqlite | Engine::Duckdb)) = known {
        return other::file(scheme, rest);
    }
    let rest = rest.strip_prefix("//").ok_or(ConnectionUrlError::NotAUrl)?;
    let (scheme, engine) = known.ok_or(ConnectionUrlError::UnknownScheme)?;
    let url = Url {
        engine,
        scheme,
        rest,
        jdbc: bare.is_some(),
    };
    match engine {
        Engine::Postgres | Engine::Mysql | Engine::Mssql => sql::read(&url),
        Engine::Redis => other::redis(&url),
        Engine::Mongodb => other::mongodb(&url),
        Engine::Libsql => other::libsql(&url),
        Engine::Sqlite | Engine::Duckdb | Engine::Surrealdb | Engine::Dynamodb | Engine::S3 => {
            Err(ConnectionUrlError::UnknownScheme)
        }
    }
}

/// The one line of `text` that is neither blank nor a comment.
fn one_line(text: &str) -> Result<&str, ConnectionUrlError> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let line = lines.next().ok_or(ConnectionUrlError::NotAUrl)?;
    if lines.next().is_some() {
        return Err(ConnectionUrlError::SeveralLines);
    }
    Ok(line)
}

/// `text` without a pair of quotes around the whole.
fn unquoted(text: &str) -> &str {
    let mut quotes = QUOTES.into_iter();
    let inner = quotes.find_map(|quote| text.strip_prefix(quote)?.strip_suffix(quote));
    inner.unwrap_or(text)
}

const QUOTES: [char; 3] = ['\'', '"', '`'];

/// A trimmed line without `export` and a `NAME=`, its quotes still on.
fn value_of(line: &str) -> &str {
    let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
    match line.split_once('=') {
        Some((name, value)) if is_variable(name) => value.trim_start(),
        _ => line,
    }
}

fn is_variable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `text` starts with `scheme://`, whatever the scheme.
fn starts_with_scheme(text: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-');
    text.split_once("://")
        .is_some_and(|(scheme, _)| !scheme.is_empty() && scheme.chars().all(allowed))
}

/// What follows `jdbc:`, or None without one.
fn strip_jdbc(text: &str) -> Option<&str> {
    let (prefix, rest) = text.split_once(':')?;
    prefix.eq_ignore_ascii_case("jdbc").then_some(rest)
}

/// A scheme in any case, in the table's spelling, with a SQLAlchemy driver left out.
fn known_scheme(scheme: &str) -> Option<(&'static str, Engine)> {
    let find = |name: &str| {
        let row = SCHEMES.iter().find(|(s, _)| s.eq_ignore_ascii_case(name));
        row.copied()
    };
    find(scheme).or_else(|| {
        let (name, driver) = scheme.split_once('+')?;
        let (name, engine) = find(name)?;
        let sql = matches!(
            engine,
            Engine::Postgres | Engine::Mysql | Engine::Mssql | Engine::Sqlite | Engine::Duckdb
        );
        (sql && !driver.eq_ignore_ascii_case("srv")).then_some((name, engine))
    })
}

/// Whether `scheme` names a database file, whose URL needs no `//`.
fn names_file(scheme: &str) -> bool {
    known_scheme(scheme).is_some_and(|(_, e)| matches!(e, Engine::Sqlite | Engine::Duckdb))
}

/// A URL with its scheme read and taken off.
struct Url<'a> {
    engine: Engine,
    /// In the spelling of [`SCHEMES`].
    scheme: &'static str,
    rest: &'a str,
    jdbc: bool,
}

/// The options an engine takes besides those in the TLS table, in the spelling notes use.
struct Names {
    used: &'static [&'static str],
    /// Known, never used, and named to the user.
    ignored: &'static [&'static str],
}

/// A URL split into parts, its options read by one engine's names.
struct Fields<'a> {
    parts: Parts<'a>,
    names: &'static Names,
    plus_is_space: bool,
    /// What each option says about TLS, in the options' order.
    tls: Vec<Option<(&'static str, tls::Meaning)>>,
}

impl<'a> Fields<'a> {
    fn new(url: &Url<'a>, names: &'static Names) -> Result<Self, ConnectionUrlError> {
        let known = |name: &str| {
            find(names.used, name).is_some()
                || find(names.ignored, name).is_some()
                || tls::rule(url.engine, name).is_some()
        };
        let parts = split::split(url.rest, url.engine == Engine::Mssql, known)?;
        let mut fields = Fields {
            plus_is_space: url.jdbc && !parts.semicolons,
            parts,
            names,
            tls: Vec::new(),
        };
        for option in &fields.parts.options {
            let rule = tls::rule(url.engine, option.name).filter(|_| !fields.is_bare(option));
            let meaning = match rule {
                Some(rule) => {
                    let value = fields.plain(&fields.value(option), "option value")?;
                    rule.read(&value).map(|meaning| (rule.option, meaning))
                }
                None => None,
            };
            fields.tls.push(meaning);
        }
        Ok(fields)
    }

    /// Whether a `;` part has no `=`, so that it is no option but may be a piece of a password.
    fn is_bare(&self, option: &Opt<'_>) -> bool {
        // Only `name=` puts a character between the end of the name and the start of the value.
        self.parts.semicolons && option.name.as_bytes().as_ptr_range().end == option.value.as_ptr()
    }

    /// An option's value before percent-decoding.
    fn value(&self, option: &Opt<'a>) -> Cow<'a, str> {
        let braced = option
            .value
            .strip_prefix('{')
            .and_then(|value| value.strip_suffix('}'))
            .filter(|_| self.parts.semicolons);
        if let Some(value) = braced {
            Cow::Owned(value.replace("}}", "}"))
        } else if self.plus_is_space {
            Cow::Owned(option.value.replace('+', " "))
        } else {
            Cow::Borrowed(option.value)
        }
    }

    /// A [`Fields::value`] decoded; the values of `;` options are never encoded.
    fn plain(&self, value: &str, part: &'static str) -> Result<String, ConnectionUrlError> {
        if self.parts.semicolons {
            Ok(value.to_owned())
        } else {
            decode(value, part)
        }
    }

    /// Whether the URL has an option with one of `names`, even an empty one.
    fn has(&self, names: &[&str]) -> bool {
        let mut options = self.parts.options.iter();
        options.any(|o| names.iter().any(|n| n.eq_ignore_ascii_case(o.name)))
    }

    /// The first option with one of `names` that is not empty, before percent-decoding.
    fn option(&self, names: &[&str]) -> Option<Cow<'a, str>> {
        let options = self.parts.options.iter();
        options
            .filter(|o| names.iter().any(|n| n.eq_ignore_ascii_case(o.name)))
            .map(|o| self.value(o))
            .find(|value| !value.is_empty())
    }

    /// Like [`Fields::option`], decoded.
    fn text(&self, names: &[&str]) -> Result<Option<String>, ConnectionUrlError> {
        self.option(names)
            .map(|value| self.plain(&value, "option value"))
            .transpose()
    }

    /// The database that the path names, or an empty text.
    fn path_database(&self) -> Result<String, ConnectionUrlError> {
        decode(
            self.parts.path.strip_prefix('/').unwrap_or_default(),
            "database",
        )
    }

    /// `written` in the userinfo, else the first of `names` in the options. The flag says that
    /// it held a stray `%` and was kept whole.
    fn login(
        &self,
        written: Option<&str>,
        names: &[&str],
        part: &'static str,
    ) -> Result<Option<(String, bool)>, ConnectionUrlError> {
        if let Some(text) = written.filter(|text| !text.is_empty()) {
            return decode_or_keep(text, part).map(Some);
        }
        match self.option(names) {
            Some(text) if self.parts.semicolons => Ok(Some((text.into_owned(), false))),
            Some(text) => decode_or_keep(&text, part).map(Some),
            None => Ok(None),
        }
    }

    /// The user of the userinfo, else of the options.
    fn user(&self, names: &[&str]) -> Result<Option<String>, ConnectionUrlError> {
        let user = self.login(self.parts.user, names, "user")?;
        Ok(user.map(|(user, _)| user))
    }

    /// The password `written` in the userinfo, else of the options, with a note when it needs
    /// one.
    fn password(
        &self,
        written: Option<&str>,
        names: &[&str],
        notes: &mut Vec<UrlNote>,
    ) -> Result<Option<Secret>, ConnectionUrlError> {
        let Some((password, as_written)) = self.login(written, names, "password")? else {
            return Ok(None);
        };
        let wrapped = |open, close| password.starts_with(open) && password.ends_with(close);
        if wrapped('[', ']') || wrapped('<', '>') {
            notes.push(UrlNote::PasswordPlaceholder);
            return Ok(None);
        }
        if as_written {
            notes.push(UrlNote::PasswordAsWritten);
        }
        Ok(Some(Secret::new(password)))
    }

    /// What `url` as a whole asks of TLS, for a server that is `local` or not.
    fn tls(&self, url: &Url<'_>, local: bool) -> tls::Verdict {
        let options: Vec<_> = self.tls.iter().flatten().map(|(_, m)| *m).collect();
        tls::settle(url.engine, url.scheme, &options, local)
    }

    /// The options that changed nothing. `dropped` are used names that were not used after all,
    /// and `secured` is whether the URL asks for TLS.
    fn unused(&self, dropped: &[&str], secured: bool) -> Unused {
        let mut unused = Unused::new(self.parts.fragment);
        for (option, tls) in self.parts.options.iter().zip(&self.tls) {
            if option.name.is_empty() && option.value.is_empty() {
                continue;
            }
            if self.is_bare(option) {
                unused.unnamed += 1;
            } else if let Some((name, meaning)) = tls {
                if meaning.is_unused(secured) {
                    unused.name(name);
                }
            } else if let Some(name) = find(self.names.used, option.name) {
                if dropped.contains(&name) {
                    unused.name(name);
                }
            } else if let Some(name) = find(self.names.ignored, option.name) {
                unused.name(name);
            } else {
                unused.unnamed += 1;
            }
        }
        unused
    }
}

/// Collects what [`UrlNote::Ignored`] tells.
struct Unused {
    named: Vec<&'static str>,
    unnamed: usize,
}

impl Unused {
    /// A fragment counts as one unknown option.
    fn new(fragment: bool) -> Unused {
        Unused {
            named: Vec::new(),
            unnamed: usize::from(fragment),
        }
    }

    /// Names a part that stands before the options.
    fn name_first(&mut self, name: &'static str) {
        if !self.named.contains(&name) {
            self.named.insert(0, name);
        }
    }

    fn name(&mut self, name: &'static str) {
        if !self.named.contains(&name) {
            self.named.push(name);
        }
    }

    fn note(self) -> Option<UrlNote> {
        (!self.named.is_empty() || self.unnamed > 0).then_some(UrlNote::Ignored {
            named: self.named,
            unnamed: self.unnamed,
        })
    }
}

fn find(names: &[&'static str], name: &str) -> Option<&'static str> {
    names.iter().find(|n| n.eq_ignore_ascii_case(name)).copied()
}

/// The first host of a list with its port, and how many hosts follow it. Every one is checked.
struct Hosts {
    host: String,
    port: Option<u16>,
    others: usize,
}

impl Hosts {
    /// `folders` allows a Postgres socket folder in place of a host.
    fn read(list: &str, folders: bool) -> Result<Hosts, ConnectionUrlError> {
        let mut hosts = list.split(',').map(|text| host_and_port(text, folders));
        let (host, port) = hosts.next().transpose()?.unwrap_or_default();
        let mut others = 0;
        for host in hosts {
            host?;
            others += 1;
        }
        Ok(Hosts { host, port, others })
    }

    fn note(&self) -> Option<UrlNote> {
        (self.others > 0).then_some(UrlNote::OtherHosts { count: self.others })
    }
}

fn host_and_port(text: &str, folders: bool) -> Result<(String, Option<u16>), ConnectionUrlError> {
    use ConnectionUrlError::BadHost;
    if let Some(rest) = text.strip_prefix('[') {
        let (host, port) = rest.split_once(']').ok_or(BadHost)?;
        if host.parse::<Ipv6Addr>().is_err() || !(port.is_empty() || port.starts_with(':')) {
            return Err(BadHost);
        }
        return Ok((host.to_owned(), read_port(port.trim_start_matches(':'))?));
    }
    let colons = text.matches(':').count();
    let folder = folders && (text.starts_with('/') || text.to_ascii_uppercase().starts_with("%2F"));
    // Cloud SQL names its folder `/cloudsql/project:region:instance`: those colons are no port.
    if folder && colons > 1 {
        return Ok((decode(text, "host")?, None));
    }
    let (host, port) = text.split_once(':').unwrap_or((text, ""));
    if folder {
        return Ok((decode(host, "host")?, read_port(port)?));
    }
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    if colons > 1 || !host.chars().all(allowed) {
        return Err(BadHost);
    }
    Ok((host.to_owned(), read_port(port)?))
}

fn read_port(port: &str) -> Result<Option<u16>, ConnectionUrlError> {
    parse_port(port).map_err(|_| ConnectionUrlError::BadPort)
}

/// Whether TLS defaults to off for `host`, as it does for this machine.
fn is_local(host: Option<&str>) -> bool {
    host.is_none_or(is_local_host)
}

/// Percent-decodes `text`; `part` names it in the error.
fn decode(text: &str, part: &'static str) -> Result<String, ConnectionUrlError> {
    let bad = ConnectionUrlError::BadEncoding { part };
    if !is_encoded(text) {
        return Err(bad);
    }
    let decoded = percent_decode_str(text).decode_utf8().map_err(|_| bad)?;
    Ok(decoded.into_owned())
}

/// Like [`decode`], but a text with a stray `%` is kept whole, and the flag says so.
fn decode_or_keep(text: &str, part: &'static str) -> Result<(String, bool), ConnectionUrlError> {
    if is_encoded(text) {
        Ok((decode(text, part)?, false))
    } else {
        Ok((text.to_owned(), true))
    }
}

/// Whether every `%` starts an escape.
fn is_encoded(text: &str) -> bool {
    text.split('%').skip(1).all(|after| {
        let hex = after.bytes().take(2).filter(u8::is_ascii_hexdigit);
        hex.count() == 2
    })
}

fn missing_note(fields: Vec<&'static str>) -> Option<UrlNote> {
    (!fields.is_empty()).then_some(UrlNote::Missing { fields })
}

/// The first candidate with an ASCII letter or digit, made a valid connection name.
fn suggest_name(candidates: &[Option<&str>]) -> Option<String> {
    let mut candidates = candidates.iter().flatten();
    let name = candidates.find(|c| c.contains(|c: char| c.is_ascii_alphanumeric()))?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    Some(
        name.chars()
            .map(|c| if allowed(c) { c } else { '-' })
            .collect(),
    )
}

/// A host's first label, or None for an address or a folder.
fn first_label(host: &str) -> Option<&str> {
    let named = !host.starts_with('/') && host.parse::<IpAddr>().is_err();
    host.split('.').next().filter(|_| named)
}

/// `a, b and c`.
fn and(items: &[String]) -> String {
    match items.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => items.concat(),
    }
}
