//! The connection form descriptor agrees with the dbento.toml parser for every engine.
use dbento_core::{Engine, FieldKind, FormField, Workspace, connection_form};

const ENGINES: [Engine; 11] = [
    Engine::Postgres,
    Engine::Sqlite,
    Engine::Mysql,
    Engine::Mssql,
    Engine::Duckdb,
    Engine::Mongodb,
    Engine::Surrealdb,
    Engine::Redis,
    Engine::Dynamodb,
    Engine::S3,
    Engine::Libsql,
];
/// Engine-specific keys the parser knows; the TLS kind's file keys and `settings` are not
/// form fields of their own.
const SERVER_KEYS: [&str; 20] = [
    "path",
    "host",
    "port",
    "database",
    "user",
    "secret",
    "tls",
    "read_only_user",
    "uri",
    "namespace",
    "auth_level",
    "region",
    "endpoint",
    "profile",
    "access_key_id",
    "consistent_read",
    "databases",
    "virtual_hosted",
    "buckets",
    "url",
];

fn fields(engine: Engine) -> Vec<FormField> {
    connection_form(engine)
        .sections
        .into_iter()
        .flat_map(|s| s.fields)
        .collect()
}

fn line(key: &str, kind: Option<FieldKind>) -> String {
    let value = match (key, kind) {
        (_, Some(FieldKind::Port { default })) => default.to_string(),
        (_, Some(FieldKind::Flag)) | ("consistent_read" | "virtual_hosted", _) => "true".to_owned(),
        (_, Some(FieldKind::Names)) | ("buckets", _) => "[\"logs\"]".to_owned(),
        ("port", _) => "1".to_owned(),
        // An env secret is valid with a user or an access key, where "none" may not be.
        ("secret", _) => "{ env = \"DBENTO_SECRET_FORM\" }".to_owned(),
        ("tls", _) => "\"off\"".to_owned(),
        ("uri", _) => "\"mongodb://u@localhost/x\"".to_owned(),
        ("endpoint", _) => "\"http://127.0.0.1:5000\"".to_owned(),
        ("auth_level", _) => "\"root\"".to_owned(),
        ("database", _) => "\"0\"".to_owned(),
        ("databases", _) => "\"all\"".to_owned(),
        ("url", _) => "\"libsql://x.turso.io\"".to_owned(),
        _ => "\"x.db\"".to_owned(),
    };
    format!("{key} = {value}")
}

fn lines(fields: &[FormField], only_required: bool) -> Vec<String> {
    fields
        .iter()
        .filter(|f| f.required || !only_required)
        .map(|f| line(f.key, Some(f.kind)))
        .collect()
}

fn parses(engine: Engine, lines: &[String]) -> Result<Workspace, String> {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.c]\nengine = \"{}\"\n{}\n",
        engine.name(),
        lines.join("\n")
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    Workspace::open(dir.path()).map_err(|e| e.to_string())
}

#[test]
fn every_descriptor_key_parses_and_every_required_key_is_required() {
    for engine in ENGINES {
        // `profile` is exclusive with `access_key_id`, so the all-keys connection leaves it out.
        let fields: Vec<FormField> = fields(engine)
            .into_iter()
            .filter(|f| f.key != "profile")
            .collect();
        let all = lines(&fields, false);
        assert!(
            parses(engine, &all).is_ok(),
            "{engine:?}: {:?}",
            parses(engine, &all).err()
        );
        let required = lines(&fields, true);
        assert!(
            parses(engine, &required).is_ok(),
            "{engine:?} with only required keys"
        );
        for (i, f) in fields.iter().enumerate().filter(|(_, f)| f.required) {
            let mut without = all.clone();
            without.remove(i);
            assert!(
                parses(engine, &without).is_err(),
                "{engine:?} parses without required `{}`",
                f.key
            );
        }
    }
}

#[test]
fn a_profile_parses_alone_and_is_refused_beside_an_access_key() {
    for engine in [Engine::Dynamodb, Engine::S3] {
        let ws = parses(engine, &["profile = \"dev\"".to_owned()]).unwrap();
        assert_eq!(
            ws.declared("c").unwrap().profile(),
            Some("dev"),
            "{engine:?}"
        );
        let both = [
            "profile = \"dev\"".to_owned(),
            "access_key_id = \"A\"".to_owned(),
        ];
        assert!(
            parses(engine, &both).unwrap_err().contains("exclusive"),
            "{engine:?}"
        );
    }
}

#[test]
fn the_parser_refuses_every_server_key_the_descriptor_leaves_out() {
    for engine in ENGINES {
        let fields = fields(engine);
        for key in SERVER_KEYS {
            if fields.iter().any(|f| f.key == key) {
                continue;
            }
            let mut with = lines(&fields, true);
            with.push(line(key, None));
            assert!(parses(engine, &with).is_err(), "{engine:?} accepts `{key}`");
        }
    }
}

#[test]
fn a_port_left_out_is_the_descriptor_default() {
    for (engine, want) in [
        (Engine::Postgres, 5432),
        (Engine::Mysql, 3306),
        (Engine::Mssql, 1433),
        (Engine::Surrealdb, 8000),
        (Engine::Redis, 6379),
    ] {
        let fields = fields(engine);
        let default = fields.iter().find_map(|f| match f.kind {
            FieldKind::Port { default } => Some(default),
            FieldKind::Text
            | FieldKind::Path
            | FieldKind::Secret
            | FieldKind::Tls
            | FieldKind::Uri
            | FieldKind::Flag
            | FieldKind::Databases
            | FieldKind::Names
            | _ => None,
        });
        assert_eq!(default, Some(want), "{engine:?}");
        let ws = parses(engine, &lines(&fields, true)).unwrap();
        assert_eq!(ws.declared("c").unwrap().port(), Some(want), "{engine:?}");
    }
}

#[test]
fn the_descriptors_pin_their_fields_sections_and_help() {
    let keys = |e: Engine| -> Vec<(&'static str, bool)> {
        fields(e).into_iter().map(|f| (f.key, f.required)).collect()
    };
    assert_eq!(
        keys(Engine::Postgres),
        [
            ("host", true),
            ("port", false),
            ("database", true),
            ("databases", false),
            ("user", true),
            ("secret", false),
            ("tls", false),
        ]
    );
    // MySQL browses every schema without a database, so it takes no `databases`.
    assert_eq!(
        keys(Engine::Mysql),
        [
            ("host", true),
            ("port", false),
            ("database", false),
            ("user", true),
            ("secret", false),
            ("tls", false),
        ]
    );
    assert_eq!(keys(Engine::Sqlite), [("path", true)]);
    let titles = |e: Engine| -> Vec<&'static str> {
        connection_form(e)
            .sections
            .iter()
            .map(|s| s.title)
            .collect()
    };
    assert_eq!(
        titles(Engine::Postgres),
        ["Connection", "Authentication", "Options"]
    );
    assert_eq!(
        titles(Engine::Mysql),
        ["Connection", "Authentication", "Options"]
    );
    assert_eq!(titles(Engine::Sqlite), ["Connection"]);
    assert!(
        connection_form(Engine::Mysql)
            .read_only_help
            .is_some_and(|h| h.contains("only SELECT"))
    );
    assert_eq!(connection_form(Engine::Postgres).read_only_help, None);
    assert_eq!(connection_form(Engine::Sqlite).read_only_help, None);
    let database = fields(Engine::Mysql)
        .into_iter()
        .find(|f| f.key == "database")
        .unwrap();
    assert!(database.help.is_some());
}

#[test]
fn the_sql_server_descriptor_pins_its_fields_sections_and_help() {
    let ms = fields(Engine::Mssql);
    let keys: Vec<(&str, bool)> = ms.iter().map(|f| (f.key, f.required)).collect();
    assert_eq!(
        keys,
        [
            ("host", true),
            ("port", false),
            ("database", false),
            ("databases", false),
            ("user", true),
            ("secret", false),
            ("tls", false),
            ("read_only_user", false)
        ]
    );
    let kinds: Vec<FieldKind> = ms.iter().map(|f| f.kind).collect();
    assert_eq!(
        kinds,
        [
            FieldKind::Text,
            FieldKind::Port { default: 1433 },
            FieldKind::Text,
            FieldKind::Databases,
            FieldKind::Text,
            FieldKind::Secret,
            FieldKind::Tls,
            FieldKind::Text
        ]
    );
    let form = connection_form(Engine::Mssql);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Secret", "TLS", "Read-only"]);
    assert!(
        form.read_only_help
            .is_some_and(|h| h.contains("best effort") && h.contains("reader"))
    );
    let help = |key: &str| ms.iter().find(|f| f.key == key).and_then(|f| f.help);
    assert!(
        help("tls").is_some_and(|h| h.contains("not encrypted")),
        "{:?}",
        help("tls")
    );
    assert!(help("read_only_user").is_some_and(|h| h.contains("IMPERSONATE")));
    assert!(help("database").is_some());
    assert!(help("databases").is_some_and(|h| h.contains("<name>/<database>")));
}

#[test]
fn the_mongodb_descriptor_is_one_uri_and_a_secret() {
    let mg = fields(Engine::Mongodb);
    let keys: Vec<(&str, bool, FieldKind)> =
        mg.iter().map(|f| (f.key, f.required, f.kind)).collect();
    assert_eq!(
        keys,
        [
            ("uri", true, FieldKind::Uri),
            ("secret", false, FieldKind::Secret)
        ]
    );
    let form = connection_form(Engine::Mongodb);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Secret"]);
    assert!(
        form.read_only_help
            .is_some_and(|h| h.contains("privileges"))
    );
    assert!(mg[0].help.is_some_and(|h| h.contains("keychain")));
}

#[test]
fn the_libsql_descriptor_is_a_url_a_token_and_a_ca() {
    let lq = fields(Engine::Libsql);
    let keys: Vec<(&str, bool, FieldKind)> =
        lq.iter().map(|f| (f.key, f.required, f.kind)).collect();
    assert_eq!(
        keys,
        [
            ("url", true, FieldKind::Uri),
            ("secret", false, FieldKind::Secret),
            ("tls_ca", false, FieldKind::Path)
        ]
    );
    let form = connection_form(Engine::Libsql);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Secret", "TLS"]);
    assert_eq!(lq[1].label, "Auth token");
    assert!(lq[0].help.is_some_and(|h| h.contains("keychain")));
    assert!(lq[2].help.is_some_and(|h| h.contains("sqld")));
    let help = form.read_only_help.unwrap();
    for word in [
        "token",
        "turso db tokens create --read-only",
        "best effort",
        "PRAGMA",
    ] {
        assert!(help.contains(word), "{word}: {help}");
    }
}

#[test]
fn the_surrealdb_descriptor_pins_its_fields_sections_and_help() {
    let sr = fields(Engine::Surrealdb);
    let keys: Vec<(&str, bool, FieldKind)> =
        sr.iter().map(|f| (f.key, f.required, f.kind)).collect();
    assert_eq!(
        keys,
        [
            ("host", true, FieldKind::Text),
            ("port", false, FieldKind::Port { default: 8000 }),
            ("namespace", true, FieldKind::Text),
            ("database", true, FieldKind::Text),
            ("user", false, FieldKind::Text),
            ("auth_level", false, FieldKind::Text),
            ("secret", false, FieldKind::Secret),
            ("tls", false, FieldKind::Tls),
        ]
    );
    let form = connection_form(Engine::Surrealdb);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Secret", "TLS"]);
    assert!(form.read_only_help.is_some_and(|h| h.contains("cancels")
        && h.contains("anonymous")
        && h.contains("ALTER SYSTEM")));
    let help = |key: &str| sr.iter().find(|f| f.key == key).and_then(|f| f.help);
    assert!(help("auth_level").is_some_and(|h| h.contains("root, namespace or database")));
    assert!(help("user").is_some_and(|h| h.contains("anonymous")));
}

#[test]
fn the_redis_descriptor_pins_its_fields_sections_and_help() {
    let rd = fields(Engine::Redis);
    let keys: Vec<(&str, &str, bool, FieldKind)> = rd
        .iter()
        .map(|f| (f.key, f.label, f.required, f.kind))
        .collect();
    assert_eq!(
        keys,
        [
            ("host", "Host", false, FieldKind::Text),
            ("port", "Port", false, FieldKind::Port { default: 6379 }),
            ("database", "DB index", false, FieldKind::Text),
            ("user", "User", false, FieldKind::Text),
            ("secret", "Password", false, FieldKind::Secret),
            ("tls", "TLS", false, FieldKind::Tls),
        ]
    );
    let form = connection_form(Engine::Redis);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Authentication", "Options"]);
    let help = form.read_only_help.unwrap();
    let pinned = help.contains("ACL SETUSER dbento_ro") && help.contains("+multi +exec +discard");
    assert!(pinned && !help.contains("@connection"), "{help}");
    let host = rd.iter().find(|f| f.key == "host").unwrap();
    assert_eq!(host.placeholder, "127.0.0.1");
}

#[test]
fn the_dynamodb_descriptor_pins_its_fields_sections_and_help() {
    let dy = fields(Engine::Dynamodb);
    let keys: Vec<(&str, &str, bool, FieldKind)> = dy
        .iter()
        .map(|f| (f.key, f.label, f.required, f.kind))
        .collect();
    assert_eq!(
        keys,
        [
            ("region", "Region", false, FieldKind::Text),
            ("endpoint", "Endpoint", false, FieldKind::Text),
            ("profile", "AWS profile", false, FieldKind::Text),
            ("access_key_id", "Access key ID", false, FieldKind::Text),
            ("secret", "Secret access key", false, FieldKind::Secret),
            (
                "consistent_read",
                "Consistent reads",
                false,
                FieldKind::Flag
            ),
        ]
    );
    let form = connection_form(Engine::Dynamodb);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Authentication", "Options"]);
    let ro = form.read_only_help.unwrap();
    assert!(
        ro.contains("IAM") && ro.contains("dynamodb:PartiQLSelect"),
        "{ro}"
    );
    let help = |key: &str| dy.iter().find(|f| f.key == key).and_then(|f| f.help);
    assert!(help("region").is_some_and(|h| h.contains("AWS_REGION")));
    assert!(help("endpoint").is_some_and(|h| h.contains("https")));
    assert!(help("access_key_id").is_some_and(|h| h.contains("AWS_ACCESS_KEY_ID")));
}

#[test]
fn the_s3_descriptor_pins_its_fields_sections_and_help() {
    let s3 = fields(Engine::S3);
    let keys: Vec<(&str, &str, bool, FieldKind)> = s3
        .iter()
        .map(|f| (f.key, f.label, f.required, f.kind))
        .collect();
    assert_eq!(
        keys,
        [
            ("region", "Region", false, FieldKind::Text),
            ("endpoint", "Endpoint", false, FieldKind::Text),
            (
                "virtual_hosted",
                "Virtual-hosted addressing",
                false,
                FieldKind::Flag
            ),
            ("profile", "AWS profile", false, FieldKind::Text),
            ("access_key_id", "Access key ID", false, FieldKind::Text),
            ("secret", "Secret access key", false, FieldKind::Secret),
            ("buckets", "Buckets", false, FieldKind::Names),
        ]
    );
    let form = connection_form(Engine::S3);
    let titles: Vec<&str> = form.sections.iter().map(|s| s.title).collect();
    assert_eq!(titles, ["Connection", "Authentication", "Options"]);
    let help = |key: &str| s3.iter().find(|f| f.key == key).and_then(|f| f.help);
    assert!(help("region").is_some_and(|h| h.contains("AWS_REGION") && h.contains("auto")));
    assert!(help("endpoint").is_some_and(|h| h.contains("https")));
    assert!(help("virtual_hosted").is_some_and(|h| h.contains("endpoint")));
    assert!(help("access_key_id").is_some_and(|h| h.contains("AWS_ACCESS_KEY_ID")));
    assert!(help("buckets").is_some_and(|h| h.contains("ListBuckets") || h.contains("list")));
    let buckets = s3.iter().find(|f| f.key == "buckets").unwrap();
    assert_eq!(buckets.placeholder, "e.g. logs, media");
}
