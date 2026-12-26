//! The connection form descriptor: which `dbento.toml` keys each engine's form shows.

use crate::workspace::Engine;

/// The engine-specific part of a connection form, in display order.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionForm {
    /// The titled groups of fields.
    pub sections: Vec<FormSection>,
    /// Help shown beside the read-only checkbox, when the engine's read-only has gaps.
    pub read_only_help: Option<&'static str>,
}

/// One titled group of fields.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormSection {
    /// The section heading.
    pub title: &'static str,
    /// The fields in display order.
    pub fields: Vec<FormField>,
}

/// One field, named by its `dbento.toml` key.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormField {
    /// The `dbento.toml` key the field writes.
    pub key: &'static str,
    /// The row label.
    pub label: &'static str,
    /// What kind of input the field takes.
    pub kind: FieldKind,
    /// Placeholder text for an empty input; empty when there is none.
    pub placeholder: &'static str,
    /// Whether the parser refuses the connection without this key.
    pub required: bool,
    /// Help shown under the field.
    pub help: Option<&'static str>,
}

/// The input a field takes.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Free text.
    Text,
    /// A port number; `default` applies when the key is left out.
    Port {
        /// The port the parser uses when the key is absent.
        default: u16,
    },
    /// A file path, relative to the workspace.
    Path,
    /// The password, kept in the keychain rather than the file.
    Secret,
    /// The TLS mode.
    Tls,
    /// A connection string; it never holds the password.
    Uri,
    /// A true-or-false key, shown as a checkbox; absent means false.
    Flag,
    /// Which of the server's databases become child connections: `"all"` or a list of names;
    /// absent means only the connection's own database.
    Databases,
    /// Names separated by commas or whitespace, saved as a TOML array of strings; the key is
    /// removed when none are left.
    Names,
}

const DATABASES_HELP: &str = "Each database shows as its own connection, <name>/<database>, \
     with this connection's login and settings.";

// The `databases` key, which only Postgres and SQL Server parents take.
fn databases_field() -> FormField {
    let mut f = field("databases", "Databases", FieldKind::Databases, "", false);
    f.help = Some(DATABASES_HELP);
    f
}

const MYSQL_READ_ONLY_HELP: &str = "Read-only is enforced by the database where the server \
     offers XA transactions, and is best effort elsewhere, such as on a Galera cluster. INTO \
     OUTFILE, SET GLOBAL and GET_LOCK are not blocked. For production, use an account with only \
     SELECT.";

const DUCKDB_READ_ONLY_HELP: &str = "Read-only opens the file read-only with file access off, \
     so read_csv and parquet of local files do not work. While the app holds a writable DuckDB \
     connection, the CLI and MCP cannot open that file.";

/// The form for `engine`; it mirrors the parser's per-engine rules in `ConnectionConfig`.
pub fn connection_form(engine: Engine) -> ConnectionForm {
    match engine {
        Engine::Sqlite => ConnectionForm {
            sections: vec![section(
                "Connection",
                vec![field(
                    "path",
                    "File",
                    FieldKind::Path,
                    "path/to/database.sqlite",
                    true,
                )],
            )],
            read_only_help: None,
        },
        Engine::Postgres => {
            let mut form =
                server_form((5432, "5432"), "e.g. postgres", true, "e.g. postgres", None);
            form.sections[0].fields.push(databases_field());
            form
        }
        // A MySQL connection may leave the database out and browse every schema it can see.
        Engine::Mysql => {
            let mut form = server_form(
                (3306, "3306"),
                "optional, the default schema",
                false,
                "e.g. root",
                Some(MYSQL_READ_ONLY_HELP),
            );
            form.sections[0].fields[2].help =
                Some("Leave empty to browse every database the account can see.");
            form
        }
        Engine::Duckdb => ConnectionForm {
            sections: vec![section(
                "Connection",
                vec![field(
                    "path",
                    "File",
                    FieldKind::Path,
                    "path/to/database.duckdb",
                    true,
                )],
            )],
            read_only_help: Some(DUCKDB_READ_ONLY_HELP),
        },
        Engine::Mssql => mssql_form(),
        Engine::Mongodb => mongodb_form(),
        Engine::Surrealdb => surrealdb_form(),
        Engine::Redis => redis_form(),
        Engine::Dynamodb => dynamodb_form(),
        Engine::S3 => s3_form(),
        Engine::Libsql => libsql_form(),
    }
}

const MSSQL_READ_ONLY_HELP: &str = "SQL Server has no read-only transaction. Without a reader \
     user, read-only is best effort; set one for production.";

/// SQL Server's own layout: its TLS `off` still encrypts the login, and read-only work can
/// impersonate a reader user, so both get a section with help of their own.
fn mssql_form() -> ConnectionForm {
    let help = |mut f: FormField, text: &'static str| {
        f.help = Some(text);
        f
    };
    ConnectionForm {
        sections: vec![
            section(
                "Connection",
                vec![
                    field("host", "Host", FieldKind::Text, "e.g. localhost", true),
                    field(
                        "port",
                        "Port",
                        FieldKind::Port { default: 1433 },
                        "1433",
                        false,
                    ),
                    help(
                        field("database", "Database", FieldKind::Text, "optional", false),
                        "Leave empty to use the login's default database.",
                    ),
                    databases_field(),
                    field("user", "User", FieldKind::Text, "e.g. sa", true),
                ],
            ),
            section(
                "Secret",
                vec![field("secret", "Password", FieldKind::Secret, "", false)],
            ),
            section(
                "TLS",
                vec![help(
                    field("tls", "TLS", FieldKind::Tls, "", false),
                    "`off` encrypts the login against passive capture only; data is not \
                     encrypted.",
                )],
            ),
            section(
                "Read-only",
                vec![help(
                    field(
                        "read_only_user",
                        "Reader user",
                        FieldKind::Text,
                        "e.g. dbento_reader",
                        false,
                    ),
                    "A user without login in db_datareader and db_denydatawriter, with VIEW \
                     DEFINITION and DENY ALTER ANY USER; the login needs IMPERSONATE on it. A \
                     user that can write is refused at connect.",
                )],
            ),
        ],
        read_only_help: Some(MSSQL_READ_ONLY_HELP),
    }
}

const MONGODB_READ_ONLY_HELP: &str = "MongoDB has no read-only session. Dbento reads the user's \
     privileges at connect: a user with only read actions is enforced by the database, and any \
     other user is best effort, with its writes and unknown commands refused by Dbento.";

/// MongoDB's layout: the URI carries everything but the password.
fn mongodb_form() -> ConnectionForm {
    let mut uri = field(
        "uri",
        "URI",
        FieldKind::Uri,
        "mongodb://user@host:27017/database",
        true,
    );
    uri.help = Some("No password here; it goes in the keychain.");
    ConnectionForm {
        sections: vec![
            section("Connection", vec![uri]),
            section(
                "Secret",
                vec![field("secret", "Password", FieldKind::Secret, "", false)],
            ),
        ],
        read_only_help: Some(MONGODB_READ_ONLY_HELP),
    }
}

const LIBSQL_READ_ONLY_HELP: &str = "Read-only follows the token. With a read-only token \
     (turso db tokens create --read-only) the server refuses writes; with any other token \
     read-only is best effort: Dbento refuses ATTACH, DETACH, PRAGMA and every statement the \
     server describes as a write.";

/// libSQL takes one `url`; its auth token is the connection's secret, kept out of the URL.
/// The CA is a plain path, since libSQL has no `tls` mode key.
fn libsql_form() -> ConnectionForm {
    let mut url = field(
        "url",
        "URL",
        FieldKind::Uri,
        "libsql://<database>-<org>.turso.io",
        true,
    );
    url.help = Some("No token here; it goes in the keychain.");
    ConnectionForm {
        sections: vec![
            section("Connection", vec![url]),
            section(
                "Secret",
                vec![field("secret", "Auth token", FieldKind::Secret, "", false)],
            ),
            section(
                "TLS",
                vec![help(
                    field(
                        "tls_ca",
                        "CA cert",
                        FieldKind::Path,
                        "e.g. certs/ca.pem",
                        false,
                    ),
                    "An extra root certificate, for a self-hosted sqld behind a private CA. \
                     Turso Cloud needs none.",
                )],
            ),
        ],
        read_only_help: Some(LIBSQL_READ_ONLY_HELP),
    }
}

const SURREALDB_READ_ONLY_HELP: &str = "SurrealDB has no read-only session. Dbento runs each \
     statement in a transaction it cancels, so changes are undone. Stored code can still \
     advance sequences and, on servers that allow them, reach http:: and files; a root OWNER \
     or an anonymous session can also reach ALTER SYSTEM.";

/// SurrealDB's own layout: `namespace` sits beside `database`, and `user` is optional because
/// no user means an anonymous session.
fn surrealdb_form() -> ConnectionForm {
    let help = |mut f: FormField, text: &'static str| {
        f.help = Some(text);
        f
    };
    ConnectionForm {
        sections: vec![
            section(
                "Connection",
                vec![
                    field("host", "Host", FieldKind::Text, "e.g. localhost", true),
                    field(
                        "port",
                        "Port",
                        FieldKind::Port { default: 8000 },
                        "8000",
                        false,
                    ),
                    field("namespace", "Namespace", FieldKind::Text, "e.g. app", true),
                    field("database", "Database", FieldKind::Text, "e.g. main", true),
                    help(
                        field("user", "User", FieldKind::Text, "optional", false),
                        "Leave empty for anonymous access.",
                    ),
                    help(
                        field(
                            "auth_level",
                            "Auth level",
                            FieldKind::Text,
                            "root, namespace or database",
                            false,
                        ),
                        "root, namespace or database, as the user was defined.",
                    ),
                ],
            ),
            section(
                "Secret",
                vec![field("secret", "Password", FieldKind::Secret, "", false)],
            ),
            section("TLS", vec![field("tls", "TLS", FieldKind::Tls, "", false)]),
        ],
        read_only_help: Some(SURREALDB_READ_ONLY_HELP),
    }
}

const REDIS_READ_ONLY_HELP: &str = "Redis has no read-only session. At connect Dbento checks that \
     the user's ACL refuses every write, and otherwise refuses writes itself from the server's \
     command table. For a server-enforced reader: ACL SETUSER dbento_ro on >… ~* &* -@all +@read \
     +ping +echo +time +hello +select +command +multi +exec +discard +client|setname \
     +client|setinfo +client|id +client|info";

/// Redis's layout: the server shape with nothing required, since the host defaults to the
/// local machine, a blank user is the `default` user and the database is a numbered index.
fn redis_form() -> ConnectionForm {
    ConnectionForm {
        sections: vec![
            section(
                "Connection",
                vec![
                    field("host", "Host", FieldKind::Text, "127.0.0.1", false),
                    field(
                        "port",
                        "Port",
                        FieldKind::Port { default: 6379 },
                        "6379",
                        false,
                    ),
                    field("database", "DB index", FieldKind::Text, "0", false),
                ],
            ),
            section(
                "Authentication",
                vec![
                    field("user", "User", FieldKind::Text, "default", false),
                    field("secret", "Password", FieldKind::Secret, "", false),
                ],
            ),
            section(
                "Options",
                vec![field("tls", "TLS", FieldKind::Tls, "", false)],
            ),
        ],
        read_only_help: Some(REDIS_READ_ONLY_HELP),
    }
}

const DYNAMODB_READ_ONLY_HELP: &str = "DynamoDB has no read-only session: Dbento sends only \
     reads, but anyone holding these keys can write with other tools. For a reader IAM enforces, \
     grant only dynamodb:ListTables, DescribeTable, Scan, Query, GetItem, BatchGetItem and \
     dynamodb:PartiQLSelect, scoped to the tables.";

/// DynamoDB's layout: every key is optional, since the AWS_* variables can supply the
/// region and the credentials, and the endpoint only overrides the region's own.
fn dynamodb_form() -> ConnectionForm {
    let mut sections = aws_sections(help(
        field("region", "Region", FieldKind::Text, "e.g. eu-west-1", false),
        "Leave empty to use the profile's region, else AWS_REGION or AWS_DEFAULT_REGION, else the \
         region of the AWS_PROFILE (or default) profile.",
    ));
    sections.push(section(
        "Options",
        vec![help(
            field(
                "consistent_read",
                "Consistent reads",
                FieldKind::Flag,
                "",
                false,
            ),
            "Strongly consistent table reads cost double the capacity units.",
        )],
    ));
    ConnectionForm {
        sections,
        read_only_help: Some(DYNAMODB_READ_ONLY_HELP),
    }
}

const S3_READ_ONLY_HELP: &str = "S3 has no read-only session: Dbento sends only reads, but \
     anyone holding these keys can write with other tools. For a reader IAM enforces, grant only \
     s3:ListAllMyBuckets, s3:ListBucket and s3:GetObject.";

/// S3's layout: DynamoDB's region and key, plus the addressing style an endpoint needs and
/// the buckets to list when the key cannot list them itself.
fn s3_form() -> ConnectionForm {
    let mut sections = aws_sections(help(
        field(
            "region",
            "Region",
            FieldKind::Text,
            "e.g. auto or eu-west-1",
            false,
        ),
        "Leave empty to use the profile's region, else AWS_REGION or AWS_DEFAULT_REGION, else the \
         region of the AWS_PROFILE (or default) profile. Cloudflare R2 uses auto.",
    ));
    if let Some(connection) = sections.first_mut() {
        connection.fields.push(help(
            field(
                "virtual_hosted",
                "Virtual-hosted addressing",
                FieldKind::Flag,
                "",
                false,
            ),
            "Puts the bucket in the host name instead of the path; only with an endpoint.",
        ));
    }
    sections.push(section(
        "Options",
        vec![help(
            field(
                "buckets",
                "Buckets",
                FieldKind::Names,
                "e.g. logs, media",
                false,
            ),
            "Lists only these buckets. Needed when the key may not list buckets itself.",
        )],
    ));
    ConnectionForm {
        sections,
        read_only_help: Some(S3_READ_ONLY_HELP),
    }
}

fn help(mut f: FormField, text: &'static str) -> FormField {
    f.help = Some(text);
    f
}

/// The region and credentials DynamoDB and S3 share: a profile or a key, else the AWS default
/// chain.
/// The region field differs per engine in its placeholder and help.
fn aws_sections(region: FormField) -> Vec<FormSection> {
    vec![
        section(
            "Connection",
            vec![
                region,
                help(
                    field("endpoint", "Endpoint", FieldKind::Text, "optional", false),
                    "Overrides the region's endpoint: https, or http only to this machine.",
                ),
            ],
        ),
        section(
            "Authentication",
            vec![
                help(
                    field("profile", "AWS profile", FieldKind::Text, "optional", false),
                    "A profile from ~/.aws/config, used instead of an access key. Leave both \
                     empty for the AWS default chain.",
                ),
                help(
                    field(
                        "access_key_id",
                        "Access key ID",
                        FieldKind::Text,
                        "optional",
                        false,
                    ),
                    "Leave empty to use the profile, or AWS_ACCESS_KEY_ID and the rest of the \
                     AWS default chain.",
                ),
                field("secret", "Secret access key", FieldKind::Secret, "", false),
            ],
        ),
    ]
}

/// The server engines' shared shape, varying in the port, database and user details.
fn server_form(
    (port, port_placeholder): (u16, &'static str),
    database_placeholder: &'static str,
    database_required: bool,
    user_placeholder: &'static str,
    read_only_help: Option<&'static str>,
) -> ConnectionForm {
    ConnectionForm {
        sections: vec![
            section(
                "Connection",
                vec![
                    field("host", "Host", FieldKind::Text, "e.g. localhost", true),
                    field(
                        "port",
                        "Port",
                        FieldKind::Port { default: port },
                        port_placeholder,
                        false,
                    ),
                    field(
                        "database",
                        "Database",
                        FieldKind::Text,
                        database_placeholder,
                        database_required,
                    ),
                ],
            ),
            section(
                "Authentication",
                vec![
                    field("user", "User", FieldKind::Text, user_placeholder, true),
                    field("secret", "Password", FieldKind::Secret, "", false),
                ],
            ),
            section(
                "Options",
                vec![field("tls", "TLS", FieldKind::Tls, "", false)],
            ),
        ],
        read_only_help,
    }
}

fn section(title: &'static str, fields: Vec<FormField>) -> FormSection {
    FormSection { title, fields }
}

fn field(
    key: &'static str,
    label: &'static str,
    kind: FieldKind,
    placeholder: &'static str,
    required: bool,
) -> FormField {
    FormField {
        key,
        label,
        kind,
        placeholder,
        required,
        help: None,
    }
}
