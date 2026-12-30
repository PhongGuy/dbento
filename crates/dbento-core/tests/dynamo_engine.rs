//! The DynamoDB engine as the workspace and dialect layers see it, before any server.
use dbento_core::{
    ConnectError, ConnectionSpec, Edit, Engine, ExplainError, ExplainMode, FormatOptions,
    OpenError, QueryLanguage, ReadOnlyEnforcement, SecretSource, SessionOptions, Workspace,
    connect, default_schema, explain_request, explain_text, format_sql, line_comment_starts,
    plan_edit, quote_ident, quote_literal, read_only_residual, single_source, statement_count,
    statement_ranges,
};

fn ws_with(toml: &str) -> (tempfile::TempDir, Result<Workspace, OpenError>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path());
    (dir, ws)
}

fn open(toml: &str) -> (tempfile::TempDir, Workspace) {
    let (d, ws) = ws_with(toml);
    (d, ws.unwrap())
}

fn invalid(toml: &str) -> String {
    match ws_with(toml).1 {
        Err(OpenError::Invalid { message, .. }) => message,
        other => panic!("{:?}", other.err()),
    }
}

const HEAD: &str = "dbento = 1\n[connections.orders]\nengine = \"dynamodb\"\n";
const DY: &str = "dbento = 1\n[connections.orders]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\n\
                  endpoint = \"http://127.0.0.1:5000\"\naccess_key_id = \"AKIDTEST\"\n\
                  secret = \"keychain\"\nconsistent_read = true\nread_only = true\n";

#[test]
fn a_dynamodb_entry_opens_with_its_keys() {
    let (_d, ws) = open(DY);
    let c = ws.declared("orders").unwrap();
    assert_eq!(
        (c.engine(), c.engine().name()),
        (Engine::Dynamodb, "dynamodb")
    );
    assert_eq!(
        (c.region(), c.endpoint(), c.access_key_id()),
        (
            Some("eu-west-1"),
            Some("http://127.0.0.1:5000"),
            Some("AKIDTEST")
        )
    );
    assert!(c.consistent_read() && c.read_only());
    assert_eq!(c.secret_source(), &SecretSource::Keychain);
    assert_eq!(
        (c.host(), c.port(), c.database(), c.user(), c.tls()),
        (None, None, None, None, None)
    );
    assert_eq!(c.display_target(), "eu-west-1 at http://127.0.0.1:5000");
    assert_eq!(
        default_schema(Engine::Dynamodb, c).as_deref(),
        Some("eu-west-1")
    );
    assert_eq!(c.read_only_enforcement(), ReadOnlyEnforcement::BestEffort);
}

#[test]
fn a_bare_entry_takes_everything_from_the_environment() {
    let (_d, ws) = open("dbento = 1\n[connections.orders]\nengine = \"dynamo\"\n");
    let c = ws.declared("orders").unwrap();
    assert_eq!(c.engine(), Engine::Dynamodb);
    assert_eq!(
        (
            c.region(),
            c.endpoint(),
            c.access_key_id(),
            c.consistent_read()
        ),
        (None, None, None, false)
    );
    assert_eq!(c.secret_source(), &SecretSource::None);
    assert_eq!(c.display_target(), "(region from environment)");
    assert_eq!(default_schema(Engine::Dynamodb, c), None);
    let (_d, ws) = open(&format!("{HEAD}region = \"us-east-1\"\n"));
    assert_eq!(ws.declared("orders").unwrap().display_target(), "us-east-1");
}

#[test]
fn an_access_key_takes_its_secret_from_the_keychain_or_a_variable_but_never_none() {
    let key = format!("{HEAD}access_key_id = \"AKIDTEST\"\n");
    let (_d, ws) = open(&key);
    assert_eq!(
        ws.declared("orders").unwrap().secret_source(),
        &SecretSource::Keychain
    );
    let (_d, ws) = open(&format!(
        "{key}secret = {{ env = \"DBENTO_SECRET_ORDERS_SECRET\" }}\n"
    ));
    assert_eq!(
        ws.declared("orders").unwrap().secret_source(),
        &SecretSource::Env("DBENTO_SECRET_ORDERS_SECRET".into())
    );
    let m = invalid(&format!("{key}secret = \"none\"\n"));
    assert!(m.contains("unsigned"), "{m}");
    let m = invalid(&format!("{HEAD}secret = \"keychain\"\n"));
    assert!(m.contains("`secret` needs `access_key_id`"), "{m}");
}

#[test]
fn keys_of_other_engines_are_refused_with_a_reason() {
    for (line, want) in [
        (
            "host = \"h\"",
            "`host` is not valid for dynamodb; use `endpoint`",
        ),
        (
            "port = 8000",
            "`port` is not valid for dynamodb; use `endpoint`",
        ),
        ("database = \"d\"", "`database` is not valid for dynamodb"),
        (
            "user = \"u\"",
            "`user` is not valid for dynamodb; use `access_key_id`",
        ),
        ("path = \"x\"", "`path` is not valid for dynamodb"),
        (
            "settings = { a = \"b\" }",
            "`settings` is not valid for dynamodb",
        ),
        ("tls = \"verify\"", "`tls` is not valid for dynamodb"),
        ("tls_ca = \"ca.pem\"", "`tls_ca` is not valid for dynamodb"),
        (
            "tls_cert = \"c.pem\"",
            "`tls_cert` is not valid for dynamodb",
        ),
        ("tls_key = \"k.pem\"", "`tls_key` is not valid for dynamodb"),
        (
            "uri = \"x\"",
            "`uri` is a mongodb key, not valid for dynamodb",
        ),
        (
            "namespace = \"a\"",
            "`namespace` is a surrealdb key, not valid for dynamodb",
        ),
        (
            "auth_level = \"root\"",
            "`auth_level` is a surrealdb key, not valid for dynamodb",
        ),
        (
            "read_only_user = \"r\"",
            "`read_only_user` is a mssql key, not valid for dynamodb",
        ),
    ] {
        let m = invalid(&format!("{HEAD}{line}\n"));
        assert!(m.contains(want), "{line}: {m}");
    }
    let m = invalid("dbento = 1\n[connections.x]\nengine = \"oracle\"\n");
    assert!(m.contains("dynamodb"), "{m}");
}

#[test]
fn the_dynamodb_keys_are_refused_on_every_other_engine() {
    for base in [
        "engine = \"sqlite\"\npath = \"a.db\"\n",
        "engine = \"redis\"\n",
        "engine = \"mongodb\"\nuri = \"mongodb://localhost/x\"\n",
        "engine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n",
    ] {
        for (line, want) in [
            (
                "region = \"eu-west-1\"",
                "is a dynamodb and s3 key, not valid for",
            ),
            (
                "endpoint = \"https://h\"",
                "is a dynamodb and s3 key, not valid for",
            ),
            (
                "access_key_id = \"A\"",
                "is a dynamodb and s3 key, not valid for",
            ),
            ("consistent_read = true", "is a dynamodb key, not valid for"),
        ] {
            let m = invalid(&format!("dbento = 1\n[connections.c]\n{base}{line}\n"));
            assert!(m.contains(want), "{base}{line}: {m}");
        }
    }
}

#[test]
fn a_changed_region_endpoint_key_or_consistency_is_a_different_session() {
    let (_a, a) = open(DY);
    let a = a.declared("orders").unwrap();
    assert!(a.same_session(a));
    for (from, to) in [
        ("eu-west-1", "us-east-1"),
        ("127.0.0.1:5000", "127.0.0.1:5001"),
        ("AKIDTEST", "AKIDOTHER"),
        ("consistent_read = true", "consistent_read = false"),
    ] {
        let (_b, b) = open(&DY.replace(from, to));
        assert!(!a.same_session(b.declared("orders").unwrap()), "{from}");
    }
}

#[test]
fn statement_ranges_are_the_partiql_statements() {
    let text = "-- c\nSELECT * FROM \"t\";\nUPDATE t SET a = 'x;y' WHERE pk = '1'";
    assert_eq!(
        statement_ranges(Engine::Dynamodb, text),
        [5..22, 24..text.len()]
    );
    assert_eq!(statement_count(Engine::Dynamodb, text), 2);
}

#[test]
fn capabilities_and_the_sql_helpers_fit_partiql() {
    let d = Engine::Dynamodb.capabilities();
    assert!(d.password, "{d:?}");
    assert!(
        !d.schemas
            && !d.tls
            && !d.server_cancel
            && !d.file
            && !d.edit_rows
            && !d.explain
            && !d.table_definition
            && !d.key_browser,
        "{d:?}"
    );
    assert_eq!(d.language, QueryLanguage::PartiQl);
    assert_eq!(quote_ident(Engine::Dynamodb, "orders"), "\"orders\"");
    assert_eq!(
        (
            quote_ident(Engine::Dynamodb, "a\"b"),
            quote_literal(Engine::Dynamodb, "it's")
        ),
        ("\"a\"\"b\"".to_owned(), "'it''s'".to_owned())
    );
    let q = "SELECT  *  FROM \"orders\" -- c";
    assert_eq!(
        format_sql(Engine::Dynamodb, q, &FormatOptions::default()),
        q
    );
    assert_eq!(line_comment_starts(Engine::Dynamodb, q), None);
    assert_eq!(single_source(Engine::Dynamodb, q, Some("eu-west-1")), None);
    let unsupported = Some(ExplainError::UnsupportedEngine);
    assert_eq!(
        explain_request(Engine::Dynamodb, q, ExplainMode::Plan).err(),
        unsupported
    );
    assert_eq!(explain_text(Engine::Dynamodb, q).err(), unsupported);
}

#[test]
fn the_residual_says_iam_is_out_of_sight() {
    let r = read_only_residual(Engine::Dynamodb).unwrap();
    assert!(
        r.contains("IAM") && r.contains("dynamodb:PartiQLSelect"),
        "{r}"
    );
}

#[cfg(feature = "dynamodb")]
#[tokio::test]
async fn connect_without_a_server_is_open_naming_the_endpoint() {
    let (_d, ws) = open(&DY.replace("http://127.0.0.1:5000", "http://127.0.0.1:9"));
    match connect(
        &ws,
        ws.declared("orders").unwrap(),
        Some(dbento_core::Secret::new("s")),
        SessionOptions::default(),
    )
    .await
    {
        Err(ConnectError::Open { message, .. }) => {
            assert!(message.contains("127.0.0.1:9"), "{message}")
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a DynamoDB session opened with no server"),
    }
}

#[cfg(not(feature = "dynamodb"))]
#[tokio::test]
async fn connect_refuses_dynamodb_without_the_feature() {
    let (_d, ws) = open(DY);
    match connect(
        &ws,
        ws.declared("orders").unwrap(),
        None,
        SessionOptions::default(),
    )
    .await
    {
        Err(ConnectError::Unsupported { reason }) => {
            assert!(reason.contains("DynamoDB"), "{reason}")
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a DynamoDB session opened"),
    }
}

#[test]
fn a_region_or_access_key_must_not_be_blank() {
    for blank in ["", "  "] {
        let m = invalid(&format!("{HEAD}access_key_id = \"{blank}\"\n"));
        assert!(m.contains("`access_key_id` must not be empty"), "{m}");
        let m = invalid(&format!("{HEAD}region = \"{blank}\"\n"));
        assert!(m.contains("`region` must not be empty"), "{m}");
    }
}

#[test]
fn an_endpoint_is_https_or_loopback_http_with_no_user_path_or_query() {
    for ok in [
        "https://dynamodb.eu-west-1.amazonaws.com",
        "https://vpce-1.dynamodb.eu-west-1.vpce.amazonaws.com:443/",
        "http://localhost:8000",
        "http://127.0.0.1:5000",
        "http://127.9.9.9",
        "http://[::1]:5000",
        "HTTP://LOCALHOST:5000",
    ] {
        let (_d, ws) = open(&format!("{HEAD}endpoint = \"{ok}\"\n"));
        assert_eq!(ws.declared("orders").unwrap().endpoint(), Some(ok), "{ok}");
    }
    for plain in [
        "http://dynamo.internal:8000",
        "http://10.0.0.5",
        "http://[::2]",
    ] {
        let m = invalid(&format!("{HEAD}endpoint = \"{plain}\"\n"));
        assert!(
            m.contains("use https; signed requests over http expose the data"),
            "{plain}: {m}"
        );
    }
    for bad in [
        "dynamodb.eu-west-1.amazonaws.com",
        "ftp://h",
        "https://",
        "https://h/path",
        "https://h?x=1",
        "https://h#f",
        "not a url",
    ] {
        let m = invalid(&format!("{HEAD}endpoint = \"{bad}\"\n"));
        assert!(m.contains("`endpoint`"), "{bad}: {m}");
        assert!(!m.contains("hunter2"), "{bad}: {m}");
    }
    for bad in ["https://u:hunter2@h", "https://u@h"] {
        match ws_with(&format!("{HEAD}endpoint = \"{bad}\"\n")).1 {
            Err(OpenError::Secret { key, message, .. }) => {
                assert_eq!(key, "endpoint", "{bad}");
                assert!(message.contains("`endpoint`"), "{bad}: {message}");
                assert!(!message.contains("hunter2"), "{bad}: {message}");
            }
            other => panic!("{bad}: {:?}", other.err()),
        }
    }
}

#[test]
fn a_dynamodb_entry_round_trips_through_a_save() {
    let (_dir, ws) = open("dbento = 1\n");
    let mut spec = ConnectionSpec::new(Engine::Dynamodb);
    spec.region = Some("eu-west-1".into());
    spec.endpoint = Some("http://127.0.0.1:5000".into());
    spec.access_key_id = Some("AKIDTEST".into());
    spec.secret = Some(SecretSource::Env("DBENTO_SECRET_ORDERS_SECRET".into()));
    spec.consistent_read = Some(true);
    spec.read_only = Some(true);
    let edit = Edit::PutConnection {
        previous: None,
        name: "orders".into(),
        spec: spec.clone(),
    };
    let text = plan_edit(&ws, &edit).unwrap().new_text().to_owned();
    assert!(text.contains("engine = \"dynamodb\""), "{text}");
    assert!(text.contains("region = \"eu-west-1\""), "{text}");
    assert!(text.contains("consistent_read = true"), "{text}");
    assert_eq!(open(&text).1.connection_spec("orders"), Some(spec));
}

#[test]
fn a_profile_names_the_identity_and_shows_in_the_target() {
    let (_d, ws) = open(&format!(
        "{HEAD}region = \"eu-west-1\"\nprofile = \"dev\"\n"
    ));
    let c = ws.declared("orders").unwrap();
    assert_eq!((c.profile(), c.access_key_id()), (Some("dev"), None));
    assert_eq!(c.secret_source(), &SecretSource::None);
    assert_eq!(c.display_target(), "eu-west-1 via profile dev");
    let (_d, ws) = open(&format!(
        "{HEAD}endpoint = \"http://127.0.0.1:5000\"\nprofile = \"dev\"\n"
    ));
    assert_eq!(
        ws.declared("orders").unwrap().display_target(),
        "(region from profile or environment) at http://127.0.0.1:5000 via profile dev"
    );
    let (_d, ws) = open(DY);
    assert_eq!(ws.declared("orders").unwrap().profile(), None);
}

#[test]
fn a_profile_is_refused_beside_an_access_key_blank_or_with_control_characters() {
    let m = invalid(&format!(
        "{HEAD}profile = \"dev\"\naccess_key_id = \"AKIDTEST\"\n"
    ));
    assert!(
        m.contains(
            "`profile` and `access_key_id` are exclusive: the profile supplies its own keys"
        ),
        "{m}"
    );
    let m = invalid(&format!(
        "{HEAD}profile = \"dev\"\naccess_key_id = \"AKIDTEST\"\nsecret = \"keychain\"\n"
    ));
    assert!(m.contains("are exclusive"), "{m}");
    let m = invalid(&format!("{HEAD}profile = \"dev\"\nsecret = \"keychain\"\n"));
    assert!(m.contains("`secret` needs `access_key_id`"), "{m}");
    for blank in ["", "  "] {
        let m = invalid(&format!("{HEAD}profile = \"{blank}\"\n"));
        assert!(m.contains("`profile` must not be empty"), "{m}");
    }
    for control in ["dev\\nprod", "dev\\tprod"] {
        let m = invalid(&format!("{HEAD}profile = \"{control}\"\n"));
        assert!(
            m.contains("`profile` must not contain control characters"),
            "{m}"
        );
    }
}

#[test]
fn a_profile_is_refused_on_every_other_engine() {
    for base in [
        "engine = \"sqlite\"\npath = \"a.db\"\n",
        "engine = \"redis\"\n",
        "engine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n",
    ] {
        let m = invalid(&format!(
            "dbento = 1\n[connections.c]\n{base}profile = \"dev\"\n"
        ));
        assert!(
            m.contains("`profile` is a dynamodb and s3 key, not valid for"),
            "{base}: {m}"
        );
    }
}

#[test]
fn a_changed_profile_is_a_different_session_and_a_differing_key() {
    let with = |p: &str| format!("{HEAD}region = \"eu-west-1\"\nprofile = \"{p}\"\n");
    let (_a, a) = open(&with("dev"));
    let (_b, b) = open(&with("prod"));
    let (a, b) = (a.declared("orders").unwrap(), b.declared("orders").unwrap());
    assert!(!a.same_session(b), "a profile switch is a new identity");
    assert_eq!(a.differing_keys(b), ["profile"]);
}

#[test]
fn a_profile_entry_round_trips_through_a_save() {
    let (_dir, ws) = open("dbento = 1\n");
    let mut spec = ConnectionSpec::new(Engine::Dynamodb);
    spec.region = Some("eu-west-1".into());
    spec.profile = Some("dev".into());
    let edit = Edit::PutConnection {
        previous: None,
        name: "orders".into(),
        spec: spec.clone(),
    };
    let text = plan_edit(&ws, &edit).unwrap().new_text().to_owned();
    assert!(text.contains("profile = \"dev\""), "{text}");
    assert_eq!(open(&text).1.connection_spec("orders"), Some(spec));
}
