//! One connection per field of `dbento.toml` that can hold a login by mistake, for the tests that
//! look for its password in everything a shell prints.

/// The made-up password every canary field holds.
pub const CANARY: &str = "hunter2";

/// A connection with [`CANARY`] in one field.
pub struct CanaryField {
    /// The connection's name, which says the field.
    pub name: &'static str,
    /// The lines of its table.
    pub body: String,
    /// Whether opening it stays on this machine; an AWS profile would read the user's own files.
    pub opens: bool,
}

/// Every canary connection. Those with a server reach for loopback `port`, where the caller has
/// nothing listening.
pub fn canary_fields(port: u16) -> Vec<CanaryField> {
    let server = format!("host = \"127.0.0.1\"\nport = {port}\nsecret = \"none\"\n");
    let pg = |rest: &str| format!("engine = \"postgres\"\n{server}tls = \"off\"\n{rest}\n");
    let whole = |rest: &str| pg(&format!("user = \"u\"\ndatabase = \"d\"\n{rest}"));
    let field = |name, body| CanaryField {
        name,
        body,
        opens: true,
    };
    let mut fields = vec![
        field(
            "host",
            format!(
                "engine = \"postgres\"\nhost = \"u:{CANARY}@127.0.0.1\"\nport = {port}\nuser = \"u\"\ndatabase = \"d\"\nsecret = \"none\""
            ),
        ),
        field(
            "user",
            pg(&format!("user = \"u:{CANARY}\"\ndatabase = \"d\"")),
        ),
        field(
            "database",
            pg(&format!("user = \"u\"\ndatabase = \"u:{CANARY}@h\"")),
        ),
        field(
            "settings",
            whole(&format!(
                "settings = {{ application_name = \"password={CANARY}\" }}"
            )),
        ),
        field("folder", whole(&format!("folder = \"u:{CANARY}@h\""))),
        field(
            "ai-user",
            whole(&format!("ai = {{ user = \"bot:{CANARY}\" }}")),
        ),
        field(
            "proxy-host",
            whole(&format!(
                "proxy = {{ type = \"http\", host = \"u:{CANARY}@127.0.0.1\", port = {port}, user = \"p\" }}"
            )),
        ),
        field(
            "ssh-host",
            whole(&format!(
                "ssh = {{ host = \"u:{CANARY}@127.0.0.1\", port = {port}, user = \"u\" }}"
            )),
        ),
        field(
            "ssh-user",
            whole(&format!(
                "ssh = {{ host = \"127.0.0.1\", port = {port}, user = \"u:{CANARY}\" }}"
            )),
        ),
        field(
            "ssh-jump",
            whole(&format!(
                "ssh = {{ host = \"127.0.0.1\", port = {port}, user = \"u\", jump = [\"u:{CANARY}@localhost:{port}\"] }}"
            )),
        ),
        field(
            "ssh-key",
            whole(&format!(
                "ssh = {{ host = \"127.0.0.1\", port = {port}, user = \"u\", identity_file = \"//u:{CANARY}@h/key\" }}"
            )),
        ),
        field(
            "read-only-user",
            format!(
                "engine = \"mssql\"\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"u\"\nread_only_user = \"r:{CANARY}\""
            ),
        ),
        field(
            "namespace",
            format!(
                "engine = \"surrealdb\"\n{server}tls = \"off\"\nnamespace = \"u:{CANARY}@h\"\ndatabase = \"d\""
            ),
        ),
        field(
            "path",
            format!("engine = \"sqlite\"\npath = \"postgres://u:{CANARY}@h/d\""),
        ),
        field(
            "uri",
            format!(
                "engine = \"mongodb\"\nuri = \"mongodb://u%3A{CANARY}@127.0.0.1:{port}/d?serverSelectionTimeoutMS=300\""
            ),
        ),
        field(
            "region",
            format!(
                "engine = \"s3\"\nendpoint = \"http://127.0.0.1:{port}\"\naccess_key_id = \"k\"\nregion = \"u:{CANARY}@h\""
            ),
        ),
        field(
            "access-key-id",
            format!(
                "engine = \"s3\"\nendpoint = \"http://127.0.0.1:{port}\"\naccess_key_id = \"AKIAEXAMPLE:{CANARY}\"\nregion = \"r\""
            ),
        ),
    ];
    fields.push(CanaryField {
        name: "profile",
        body: format!("engine = \"dynamodb\"\nregion = \"r\"\nprofile = \"u:{CANARY}@h\""),
        opens: false,
    });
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

/// A loopback port that was just free, so nothing listens there.
pub fn closed_port() -> u16 {
    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("binding a loopback port for a moment");
    let bound = listener.local_addr().expect("the bound port");
    bound.port()
}
