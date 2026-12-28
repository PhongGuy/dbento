//! `Key=Value;` connection strings: ADO.NET's and ODBC's for SQL Server, and which others to refuse.
//!
//! A string that fits is rewritten as a JDBC URL's options, so one reader decides what they mean.

use super::ConnectionUrlError::{self, BadHost, BadPort, NotAUrl};
use super::ConnectionUrlError::{OtherString, UnclearEngine, UnclearString};
use super::{
    Names, PasteInto, QUOTES, Url, UrlConnection, is_connection_url, is_variable, one_line, sql,
    starts_with_file_url, starts_with_scheme, strip_jdbc, unquoted, value_of,
};
use crate::Engine;
use std::net::Ipv6Addr;

/// What a keyword is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Server,
    Database,
    User,
    Password,
    Driver,
    /// Read by the TLS table, under this name.
    Tls(&'static str),
    /// Known to SQL Server's clients and not used, with the spelling notes use.
    Ignored(&'static str),
    /// Belongs to another database's strings.
    Foreign,
}

/// Lower case and without spaces, as [`squeezed`] gives a keyword.
const USED: &[(&str, Key)] = &[
    ("server", Key::Server),
    ("datasource", Key::Server),
    ("address", Key::Server),
    ("addr", Key::Server),
    ("networkaddress", Key::Server),
    ("database", Key::Database),
    ("initialcatalog", Key::Database),
    ("userid", Key::User),
    ("uid", Key::User),
    ("user", Key::User),
    ("password", Key::Password),
    ("pwd", Key::Password),
    ("driver", Key::Driver),
    ("encrypt", Key::Tls("encrypt")),
    ("trustservercertificate", Key::Tls("trustServerCertificate")),
];

const FOREIGN: &[&str] = &[
    "host",
    "hostaddr",
    "port",
    "username",
    "dbname",
    "sslmode",
    "filename",
    "sslrootcert",
    "allowuservariables",
    "searchpath",
];

/// Keywords no other database's strings have.
const SIGNS: &[&str] = &[
    "initialcatalog",
    "encrypt",
    "trustservercertificate",
    "multipleactiveresultsets",
    "applicationintent",
    "multisubnetfailover",
];

const NAMES: Names = Names {
    used: &["user", "password", "database"],
    ignored: &[
        INSTANCE,
        "Application Name",
        "ApplicationIntent",
        "AttachDbFilename",
        "Authentication",
        "Column Encryption Setting",
        "Command Timeout",
        "Connect Retry Count",
        "Connect Retry Interval",
        "Connect Timeout",
        "Current Language",
        "Enclave Attestation Url",
        "Enlist",
        "Failover Partner",
        "HostNameInCertificate",
        "Integrated Security",
        "IP Address Preference",
        "Load Balance Timeout",
        "Max Pool Size",
        "Min Pool Size",
        "MultipleActiveResultSets",
        "MultiSubnetFailover",
        "Network Library",
        "Packet Size",
        "Persist Security Info",
        "Pool Blocking Period",
        "Pooling",
        "Replication",
        "Server Certificate",
        "Server SPN",
        "Transaction Binding",
        "Type System Version",
        "User Instance",
        "Workstation ID",
    ],
};

const INSTANCE: &str = "instanceName";

/// Other spellings of the ignored keywords.
const ALIASES: &[(&str, &str)] = &[
    ("app", "Application Name"),
    ("connectiontimeout", "Connect Timeout"),
    ("timeout", "Connect Timeout"),
    ("connectionlifetime", "Load Balance Timeout"),
    ("language", "Current Language"),
    ("mars_connection", "MultipleActiveResultSets"),
    ("net", "Network Library"),
    ("network", "Network Library"),
    ("trusted_connection", "Integrated Security"),
    ("wsid", "Workstation ID"),
];

/// Azure's portal writes one of these where the password belongs.
const PLACEHOLDERS: [&str; 2] = ["{your_password}", "{your_password_here}"];

fn squeezed(name: &str) -> String {
    name.split_whitespace().collect::<String>().to_lowercase()
}

fn lookup(name: &str) -> Option<Key> {
    let name = squeezed(name);
    if let Some((_, key)) = USED.iter().find(|(known, _)| *known == name) {
        return Some(*key);
    }
    if FOREIGN.contains(&name.as_str()) {
        return Some(Key::Foreign);
    }
    let alias = ALIASES.iter().find(|(alias, _)| *alias == name);
    let canonical = alias.map(|(_, canonical)| *canonical).or_else(|| {
        let mut names = NAMES.ignored.iter();
        names.find(|known| squeezed(known) == name).copied()
    });
    canonical.map(Key::Ignored)
}

/// Reads a connection string, or gives None when `text` is not one.
pub(super) fn read(
    text: &str,
    form: Engine,
    into: PasteInto,
) -> Option<Result<UrlConnection, ConnectionUrlError>> {
    if !text.lines().any(|line| is_string(line, into)) {
        return None;
    }
    match one_line(text) {
        Err(why) => Some(Err(why)),
        Ok(line) if is_string(line, into) => Some(fill(&body(line), form)),
        // Only a comment held the keywords. A URL below it is still a URL.
        Ok(_) => (!is_connection_url(text)).then_some(Err(NotAUrl)),
    }
}

/// Whether `line` starts with a known keyword and holds a second one. In a field that names a
/// server a password is enough, since no server's name holds `password=`.
fn is_string(line: &str, into: PasteInto) -> bool {
    let line = line.trim();
    let body = body(line).text;
    let first = first_key(body);
    if first != Some(Key::Password) {
        if first.is_none() && starts_as_url(value_of(line).trim_start_matches(QUOTES)) {
            return false;
        }
        // `url=jdbc:...;password=x` is a URL's line, unless the URL reader would let it land.
        let value = body.split_once('=').map_or("", |(_, value)| value);
        let value = value.trim_start().trim_start_matches(QUOTES);
        let end = value.find(|c: char| c == ';' || c.is_whitespace());
        let value = &value[..end.unwrap_or(value.len())];
        if (strip_jdbc(value).is_some() || value.contains("://")) && is_connection_url(line) {
            return false;
        }
    }
    let named = first.is_some() && assigned(body, ANY).nth(1).is_some();
    let password = |key| key == Key::Password;
    named || (into == PasteInto::Server && assigned(body, PAIRS).any(password))
}

struct Body<'a> {
    text: &'a str,
    /// Double quotes around the whole were taken off, so a backslash may start an escape.
    double_quoted: bool,
}

/// `line` without `export`, quotes around the whole and a `NAME=` that is no keyword. A name is
/// taken off only before a keyword, so that an unknown option in front stays one.
fn body(line: &str) -> Body<'_> {
    let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
    let mut whole = line;
    if let Some((name, value)) = line.split_once('=')
        && is_variable(name)
        && lookup(name).is_none()
        && first_key(value.trim_start().trim_start_matches(QUOTES)).is_some()
    {
        whole = value.trim_start();
    }
    let text = unquoted(whole);
    Body {
        text,
        double_quoted: text.len() < whole.len() && whole.starts_with('"'),
    }
}

fn first_key(text: &str) -> Option<Key> {
    lookup(text.split_once('=')?.0)
}

fn starts_as_url(text: &str) -> bool {
    starts_with_scheme(text) || strip_jdbc(text).is_some() || starts_with_file_url(text)
}

/// What parts one pair from the next in a string this module reads.
const PAIRS: &[char] = &[';', '\'', '"', '`'];
/// The same, with what parts them in other texts.
const ANY: &[char] = &[';', '\'', '"', '`', ',', '&', '|', '?'];

/// Every known keyword that stands before a `=` at the start of `text` or after one of `ends` or
/// whitespace. Loose on purpose: it finds keywords also where the string has no one reading.
fn assigned<'a>(text: &'a str, ends: &'a [char]) -> impl Iterator<Item = Key> + 'a {
    let mut from = 0;
    text.match_indices('=').filter_map(move |(at, _)| {
        let before = &text[from..at];
        let cut = before.rfind(ends).map(|i| i + 1);
        let name = &before[cut.unwrap_or(0)..];
        let whole = from == 0 || cut.is_some() || name.starts_with(char::is_whitespace);
        from = at + 1;
        // The longest keyword wins, and none has more words than this.
        let words: Vec<&str> = name.split_whitespace().collect();
        let first = usize::from(!whole).max(words.len().saturating_sub(5));
        (first..words.len()).find_map(|i| lookup(&words[i..].concat()))
    })
}

/// Whether a line of `text` gives a value to a name that ends in `password`, `passwd` or `pwd`,
/// as `DB_PASSWORD=...` and `"password": "..."` do.
pub(super) fn names_password(text: &str) -> bool {
    // Without a `=` a line that starts with `/` is a path, such as Cloud SQL's socket folder
    // `/cloudsql/project:region:instance`, whose parts may end in any word.
    let path = |line: &str| line.trim_start().starts_with('/') && !line.contains('=');
    text.lines()
        .any(|line| !path(line) && assigns_password(line))
}

/// As [`names_password`] for one line or value, a path included.
fn assigns_password(line: &str) -> bool {
    let mut marks = line.match_indices(['=', ':']);
    marks.any(|(at, mark)| {
        let (before, after) = (&line[..at], &line[at + 1..]);
        let name = before.trim_end().trim_end_matches(QUOTES);
        let bare = mark == ":" && before.len() == name.len();
        let name = name.to_lowercase();
        let ends = ["password", "passwd", "pwd"];
        let named = ends.iter().any(|end| name.ends_with(end));
        let value = after.trim_matches(|c: char| QUOTES.contains(&c) || c.is_whitespace());
        // `password:5432` is a host with its port, and `pwd:x@h` a login.
        let place = bare && (starts_with_port(after) || is_login_tail(after));
        named && !value.is_empty() && !place
    })
}

fn starts_with_port(text: &str) -> bool {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let ends = |c: char| c.is_whitespace() || matches!(c, '/' | ',');
    (1..=5).contains(&digits) && (digits == text.len() || text[digits..].starts_with(ends))
}

fn is_login_tail(text: &str) -> bool {
    text.contains('@') && !text.starts_with(|c: char| c.is_whitespace() || QUOTES.contains(&c))
}

struct Pair<'a> {
    name: &'a str,
    key: Option<Key>,
    /// Without its quotes or braces.
    value: String,
    placeholder: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quoting {
    /// `'..'` or `".."` with the quote doubled inside. Braces are plain characters.
    Ado,
    /// `{..}` with `}}` inside. Quotes are plain characters.
    Odbc,
}

/// Splits a string into its pairs, or gives None when it has more than one reading.
fn pairs(text: &str, quoting: Quoting) -> Option<Vec<Pair<'_>>> {
    let mut list: Vec<Pair<'_>> = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
        if rest.is_empty() {
            return Some(list);
        }
        let (name, after) = rest.split_once('=')?;
        let key = lookup(name);
        let unclear = name.trim().is_empty() || name.contains(';') || name.contains(QUOTES);
        // `x Password=` may be an unknown word before a keyword.
        if unclear || (key.is_none() && assigned(&rest[..=name.len()], ANY).next().is_some()) {
            return None;
        }
        let after = after.trim_start();
        let close = match (quoting, after.chars().next()) {
            (Quoting::Ado, Some(quote @ ('\'' | '"'))) => Some(quote),
            (Quoting::Odbc, Some('{')) => Some('}'),
            _ => None,
        };
        let (raw, value) = match close {
            Some(close) => enclosed(after, close)?,
            None => {
                let raw = &after[..after.find(';').unwrap_or(after.len())];
                // `==` writes a `=` into the name, and a keyword in here may start a new pair.
                let another = assigned(raw, ANY).next().is_some() || assigns_password(raw);
                if raw.starts_with('=') || another {
                    return None;
                }
                (raw, raw.trim().to_owned())
            }
        };
        rest = after[raw.len()..].trim_start();
        if !(rest.is_empty() || rest.starts_with(';')) {
            return None;
        }
        let once = matches!(
            key,
            Some(Key::Server | Key::Database | Key::User | Key::Password)
        );
        if once && list.iter().any(|pair| pair.key == key) {
            return None;
        }
        list.push(Pair {
            name,
            key,
            placeholder: PLACEHOLDERS.contains(&raw.trim()) || PLACEHOLDERS.contains(&&*value),
            value,
        });
    }
}

/// The value that `text` starts with, up to its `close`, as written and as meant.
fn enclosed(text: &str, close: char) -> Option<(&str, String)> {
    let mut value = String::new();
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if c == close && chars.next_if(|(_, next)| *next == close).is_none() {
            return Some((&text[..=at], value));
        }
        value.push(c);
    }
    None
}

/// The pairs under the quoting the string itself asks for: ODBC's needs a Driver.
fn read_pairs(text: &str) -> Option<Vec<Pair<'_>>> {
    let has_driver = |list: &Vec<Pair<'_>>| list.iter().any(|p| p.key == Some(Key::Driver));
    match pairs(text, Quoting::Ado) {
        Some(list) if !has_driver(&list) => Some(list),
        _ => pairs(text, Quoting::Odbc).filter(has_driver),
    }
}

fn fill(body: &Body<'_>, form: Engine) -> Result<UrlConnection, ConnectionUrlError> {
    let text = body.text;
    // JSON would write a backslash as two, a shell as one or two.
    if body.double_quoted && text.contains('\\') {
        return Err(UnclearString);
    }
    let Some(pairs) = read_pairs(text) else {
        let foreign = assigned(text, ANY).any(|key| key == Key::Foreign);
        return Err(if foreign { OtherString } else { UnclearString });
    };
    let mut server = "";
    let mut certain = false;
    for pair in &pairs {
        certain |= SIGNS.contains(&squeezed(pair.name).as_str());
        match pair.key {
            Some(Key::Foreign) => return Err(OtherString),
            Some(Key::Driver) if !squeezed(&pair.value).contains("sqlserver") => {
                return Err(OtherString);
            }
            Some(Key::Driver) => certain = true,
            Some(Key::Server) => {
                server = &pair.value;
                certain |= names_sql_server(server);
            }
            _ => {}
        }
    }
    if !certain && form != Engine::Mssql {
        // On a file engine's form a backslash is a folder's, not an instance's.
        let file = matches!(form, Engine::Sqlite | Engine::Duckdb);
        if file && server.contains('\\') {
            return Err(OtherString);
        }
        if !names_instance(server) {
            return Err(UnclearEngine);
        }
    }

    let (mut rest, instance) = place(server)?;
    rest.push(';');
    if instance {
        push(&mut rest, INSTANCE, "");
    }
    for pair in &pairs {
        match pair.key {
            Some(Key::Database) => push(&mut rest, "database", &pair.value),
            Some(Key::User) => push(&mut rest, "user", &pair.value),
            // The URL reader takes `<...>` for a placeholder and says so.
            Some(Key::Password) if pair.placeholder => push(&mut rest, "password", "<>"),
            Some(Key::Password) => push(&mut rest, "password", &pair.value),
            Some(Key::Tls(name)) => push(&mut rest, name, &pair.value),
            Some(Key::Ignored(name)) => push(&mut rest, name, ""),
            Some(Key::Server | Key::Driver | Key::Foreign) => {}
            // An unknown word may be a piece of a password, so only its presence goes on.
            None => push(&mut rest, "-", ""),
        }
    }
    let url = Url {
        engine: Engine::Mssql,
        scheme: "sqlserver",
        rest: &rest,
        jdbc: true,
    };
    sql::read_named(&url, &NAMES)
}

/// Adds a JDBC option whose braces keep every character of `value`.
fn push(rest: &mut String, name: &str, value: &str) {
    let value = value.replace('}', "}}");
    rest.extend([name, "={", &value, "};"]);
}

/// Whether only SQL Server writes a server this way. An instance's name is weighed apart, since
/// it may also be a file's path.
fn names_sql_server(server: &str) -> bool {
    let lower = server.to_lowercase();
    let port = lower.rsplit_once(',').map_or("", |(_, port)| port.trim());
    ["tcp:", "np:", "lpc:", "(local)", "(localdb)"]
        .iter()
        .any(|start| lower.starts_with(start))
        || (!port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        || without_port(&lower).ends_with(".database.windows.net")
}

/// Whether `server` is a `host\INSTANCE`, with or without a port.
fn names_instance(server: &str) -> bool {
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '#');
    without_port(server)
        .split_once('\\')
        .is_some_and(|(host, name)| {
            !host.is_empty() && !name.is_empty() && name.chars().all(allowed)
        })
}

fn without_port(server: &str) -> &str {
    server.split(',').next().unwrap_or_default().trim()
}

/// `[tcp:]host[\instance][,port]` as a URL's `host[:port]`, and whether it named an instance.
fn place(server: &str) -> Result<(String, bool), ConnectionUrlError> {
    let lower = server.to_ascii_lowercase();
    if ["np:", "lpc:", "(localdb)", "\\\\"]
        .iter()
        .any(|start| lower.starts_with(start))
    {
        return Err(ConnectionUrlError::Unsupported {
            what: "named pipes or LocalDB",
        });
    }
    // Lower-casing ASCII keeps every byte's place.
    let server = &server[if lower.starts_with("tcp:") { 4 } else { 0 }..];
    let (server, port) = server.split_once(',').unwrap_or((server, ""));
    let (host, instance) = match server.split_once('\\') {
        Some(_) if !names_instance(server) => return Err(BadHost),
        Some((host, _)) => (host.trim(), true),
        None => (server.trim(), false),
    };
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'));
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    let mut place = if host == "." || host.eq_ignore_ascii_case("(local)") {
        "localhost".to_owned()
    } else if bare.unwrap_or(host).parse::<Ipv6Addr>().is_ok() {
        format!("[{}]", bare.unwrap_or(host))
    } else if host.chars().all(plain) {
        host.to_owned()
    } else {
        return Err(BadHost);
    };
    let port = port.trim();
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BadPort);
    }
    if !port.is_empty() {
        place.push(':');
        place.push_str(port);
    }
    Ok((place, instance))
}
