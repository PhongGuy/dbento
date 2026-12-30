//! One connection per field of `dbento.toml` that can hold a login by mistake, for the tests that
//! look for its password in everything a shell prints.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// The made-up password every canary field holds. Its percent-encoded form differs, and
/// [`holds_canary`] finds either end of it.
pub const CANARY: &str = "zqx7w=kq9v8";
/// [`CANARY`] as a URL's user holds it.
const ENCODED: &str = "zqx7w%3Dkq9v8";

/// The variables that the canaries whose engine needs a secret before it dials read it from. Each
/// has its own, since a variable is sent to one server only.
pub const CANARY_SECRET_VARS: [&str; 3] = [
    "DBENTO_SECRET_CANARY_MSSQL",
    "DBENTO_SECRET_CANARY_REGION",
    "DBENTO_SECRET_CANARY_KEY",
];
/// What each of [`CANARY_SECRET_VARS`] holds.
pub const CANARY_SECRET: &str = "not-a-secret";

/// A connection with [`CANARY`] in one field.
pub struct CanaryField {
    /// The connection's name: the key, or the engine for a key another connection has.
    pub name: String,
    /// The flagged key, as `login_fields` names it.
    pub key: &'static str,
    /// The lines of its table.
    pub body: String,
    /// A statement that reads.
    pub read: &'static str,
    /// Whether opening it stays on this machine; an AWS profile would read the user's own files.
    pub opens: bool,
}

/// Every canary connection. Those with a server reach for loopback `port`, where the caller has
/// nothing listening.
pub fn canary_fields(port: u16) -> Vec<CanaryField> {
    const READ: &str = "SELECT 1";
    let login = format!("u:{CANARY}@h");
    let dial = format!("host = \"127.0.0.1\"\nport = {port}\n");
    let secret = |var: usize| format!("secret = {{ env = \"{}\" }}", CANARY_SECRET_VARS[var]);
    let server = |engine: &str, rest: &str| {
        format!("engine = \"{engine}\"\n{dial}secret = \"none\"\ntls = \"off\"\n{rest}")
    };
    let pg = |rest: &str| server("postgres", rest);
    let whole = |rest: &str| pg(&format!("user = \"u\"\ndatabase = \"d\"\n{rest}"));
    let ssh = |rest: &str| {
        whole(&format!(
            "ssh = {{ host = \"127.0.0.1\", port = {port}, {rest} }}"
        ))
    };
    let s3 = |var, rest: &str| {
        format!(
            "engine = \"s3\"\nendpoint = \"http://127.0.0.1:{port}\"\n{}\n{rest}",
            secret(var)
        )
    };
    let rows = [
        (
            "host",
            READ,
            format!(
                "engine = \"postgres\"\nhost = \"u:{CANARY}@127.0.0.1\"\nport = {port}\nuser = \"u\"\ndatabase = \"d\"\nsecret = \"none\""
            ),
        ),
        (
            "proxy.host",
            READ,
            whole(&format!(
                "proxy = {{ type = \"http\", host = \"u:{CANARY}@127.0.0.1\", port = {port}, user = \"p\" }}"
            )),
        ),
        (
            "ssh.host",
            READ,
            whole(&format!(
                "ssh = {{ host = \"u:{CANARY}@127.0.0.1\", port = {port}, user = \"u\" }}"
            )),
        ),
        (
            "user",
            READ,
            pg(&format!("user = \"u:{CANARY}\"\ndatabase = \"d\"")),
        ),
        (
            "read_only_user",
            READ,
            format!(
                "engine = \"mssql\"\n{dial}{}\nuser = \"u\"\nread_only_user = \"r:{CANARY}\"",
                secret(0)
            ),
        ),
        (
            "ai.user",
            READ,
            whole(&format!("ai = {{ user = \"bot:{CANARY}\" }}")),
        ),
        ("ssh.user", READ, ssh(&format!("user = \"u:{CANARY}\""))),
        (
            "ssh.jump",
            READ,
            ssh(&format!(
                "user = \"u\", jump = [\"u:{CANARY}@localhost:{port}\"]"
            )),
        ),
        (
            "uri",
            "db.t.find()",
            format!(
                "engine = \"mongodb\"\nuri = \"mongodb://u%3A{ENCODED}@127.0.0.1:{port}/d?serverSelectionTimeoutMS=300\""
            ),
        ),
        (
            "database",
            READ,
            pg(&format!("user = \"u\"\ndatabase = \"{login}\"")),
        ),
        (
            "namespace",
            READ,
            server(
                "surrealdb",
                &format!("namespace = \"{login}\"\ndatabase = \"d\""),
            ),
        ),
        (
            "settings",
            READ,
            whole(&format!(
                "settings = {{ application_name = \"password={CANARY}\" }}"
            )),
        ),
        (
            "region",
            "ls",
            s3(1, &format!("access_key_id = \"k\"\nregion = \"{login}\"")),
        ),
        ("folder", READ, whole(&format!("folder = \"{login}\""))),
        (
            "path",
            READ,
            format!("engine = \"sqlite\"\npath = \"postgres://{login}/d\""),
        ),
        (
            "ssh.identity_file",
            READ,
            ssh(&format!("user = \"u\", identity_file = \"//{login}/key\"")),
        ),
        (
            "access_key_id",
            "ls",
            s3(
                2,
                &format!("access_key_id = \"AKIAEXAMPLE:{CANARY}\"\nregion = \"r\""),
            ),
        ),
    ];
    let field = |name: String, key, read, body| CanaryField {
        name,
        key,
        body,
        read,
        opens: true,
    };
    let mut fields: Vec<CanaryField> = rows
        .into_iter()
        .map(|(key, read, body)| field(key.replace(['.', '_'], "-"), key, read, body))
        .collect();
    let user = format!("user = \"u:{CANARY}\"");
    fields.extend([
        field("mysql".into(), "user", READ, server("mysql", &user)),
        field("redis".into(), "user", "GET k", server("redis", &user)),
        field(
            "libsql".into(),
            "folder",
            READ,
            format!(
                "engine = \"libsql\"\nurl = \"http://127.0.0.1:{port}\"\nsecret = \"none\"\nfolder = \"{login}\""
            ),
        ),
        CanaryField {
            opens: false,
            ..field(
                "profile".into(),
                "profile",
                READ,
                format!("engine = \"dynamodb\"\nregion = \"r\"\nprofile = \"{login}\""),
            )
        },
    ]);
    fields
}

/// `dbento.toml` with every canary connection.
pub fn canary_toml(port: u16) -> String {
    let mut text = "dbento = 1\n".to_owned();
    for field in canary_fields(port) {
        text.push_str(&format!("[connections.{}]\n{}\n", field.name, field.body));
    }
    text
}

/// Whether `text` holds [`CANARY`]: either end of it, or its base64 at any place in a longer
/// encoded text. The percent-encoded form keeps both ends.
pub fn holds_canary(text: &str) -> bool {
    let (head, tail) = (&CANARY[..5], &CANARY[CANARY.len() - 5..]);
    let in_base64 = (0..3).any(|before| {
        let encoded = STANDARD.encode([&[0; 3][..before], CANARY.as_bytes()].concat());
        // Only the characters made of the canary's bits alone stay the same in any text.
        let from = (before * 8).div_ceil(6);
        let to = (before + CANARY.len()) * 8 / 6;
        text.contains(&encoded[from..to])
    });
    text.contains(head) || text.contains(tail) || in_base64
}

/// The text of every file below `dir`; none while the folder is missing.
pub fn texts_under(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for entry in entries {
        let path = entry.expect("a folder entry").path();
        if path.is_dir() {
            texts.extend(texts_under(&path));
        } else if let Ok(bytes) = std::fs::read(&path) {
            texts.push(format!(
                "{}: {}",
                path.display(),
                String::from_utf8_lossy(&bytes)
            ));
        }
    }
    texts
}

/// A loopback port that was just free, so nothing listens there.
pub fn closed_port() -> u16 {
    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("binding a loopback port for a moment");
    let bound = listener.local_addr().expect("the bound port");
    bound.port()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_canary_is_found_cut_and_encoded() {
        for text in [
            format!("u:{CANARY}@h"),
            ENCODED.to_owned(),
            CANARY[..6].to_owned(),
            CANARY[5..].to_owned(),
            STANDARD.encode(CANARY),
            STANDARD.encode(format!("u:{CANARY}@h")),
            STANDARD.encode(format!("me:{CANARY}")),
        ] {
            assert!(holds_canary(&text), "{text}");
        }
        assert!(!holds_canary("u:(withheld)@h"));
    }
}
