//! The libsql engine as dbento.toml writes it: keys, url refusals, levels, pin and session.
use dbento_workspace::{
    ConnectionConfig, DefinitionKind, Engine, OpenError, QueryLanguage, ReadOnlyEnforcement,
    SecretSource, Workspace,
};
use std::path::{Path, PathBuf};

const TURSO: &str = "engine = \"libsql\"\nurl = \"libsql://app-acme.turso.io\"\n";

fn load(body: &str) -> Result<Workspace, OpenError> {
    let text = format!("dbento = 1\n[connections.c]\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
}

fn conn(body: &str) -> ConnectionConfig {
    load(body)
        .unwrap_or_else(|e| panic!("{body}: {e}"))
        .declared("c")
        .unwrap()
        .clone()
}

fn invalid(body: &str) -> String {
    match load(body) {
        Err(OpenError::Invalid { message, .. }) => message,
        other => panic!("{body}: {:?}", other.err()),
    }
}

fn secret(body: &str) -> (String, String) {
    match load(body) {
        Err(OpenError::Secret { key, message, .. }) => (key, message),
        other => panic!("{body}: {:?}", other.err()),
    }
}

#[test]
fn a_libsql_entry_opens_with_its_url_and_a_keychain_token() {
    let c = conn(TURSO);
    assert_eq!((c.engine(), c.engine_label()), (Engine::Libsql, "libsql"));
    assert_eq!(c.url(), Some("libsql://app-acme.turso.io"));
    assert_eq!(c.secret_source(), &SecretSource::Keychain);
    assert_eq!(
        (
            c.host(),
            c.port(),
            c.database(),
            c.user(),
            c.tls(),
            c.tls_ca()
        ),
        (None, None, None, None, None, None)
    );
    assert_eq!(c.display_target(), "app-acme.turso.io");
    assert_eq!(c.read_only_enforcement(), ReadOnlyEnforcement::BestEffort);
}

#[test]
fn turso_is_an_alias_and_an_open_server_takes_no_secret_and_a_ca() {
    let c = conn(
        "engine = \"turso\"\nurl = \"https://db.example:8443/proxy/\"\nsecret = \"none\"\n\
         tls_ca = \"certs/ca.pem\"\n",
    );
    assert_eq!(c.engine(), Engine::Libsql);
    assert_eq!(c.secret_source(), &SecretSource::None);
    assert_eq!(c.tls_ca(), Some(Path::new("/w/certs/ca.pem")));
    assert_eq!(c.display_target(), "db.example:8443/proxy");
    let env = conn(
        "engine = \"libsql\"\nurl = \"http://127.0.0.1:8080\"\n\
         secret = { env = \"DBENTO_SECRET_LOCAL\" }\n",
    );
    assert_eq!(
        env.secret_source(),
        &SecretSource::Env("DBENTO_SECRET_LOCAL".into())
    );
    assert_eq!(env.display_target(), "127.0.0.1:8080");
}

#[test]
fn libsql_needs_a_url_and_refuses_the_keys_of_other_engines() {
    assert!(
        invalid("engine = \"libsql\"\n").contains("libsql needs `url`"),
        "no url"
    );
    for (key, line) in [
        ("host", "host = \"h\""),
        ("port", "port = 1"),
        ("database", "database = \"d\""),
        ("user", "user = \"u\""),
        ("path", "path = \"a.db\""),
        ("settings", "settings = { a = \"b\" }"),
        ("tls", "tls = \"off\""),
        ("tls_cert", "tls_cert = \"c.pem\""),
        ("tls_key", "tls_key = \"k.pem\""),
    ] {
        let m = invalid(&format!("{TURSO}{line}\n"));
        assert!(
            m.contains(&format!("`{key}` is not valid for libsql")),
            "{key}: {m}"
        );
    }
    let m = invalid(&format!("{TURSO}region = \"r\"\n"));
    assert!(
        m.contains("`region` is a dynamodb and s3 key, not valid for libsql"),
        "{m}"
    );
    let m = invalid(&format!("{TURSO}databases = \"all\"\n"));
    assert!(m.contains("`databases` is a postgres and mssql key"), "{m}");
    let m = invalid(&format!("{TURSO}[connections.c.ssh]\nhost = \"bastion\"\n"));
    assert!(m.contains("`ssh` is not valid for libsql"), "{m}");
}

#[test]
fn url_belongs_to_libsql_alone() {
    let m = invalid(
        "engine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nurl = \"libsql://x\"\n",
    );
    assert!(
        m.contains("`url` is a libsql key, not valid for postgres"),
        "{m}"
    );
    let m = invalid("engine = \"oracle\"\n");
    assert!(m.ends_with("dynamodb, s3 or libsql"), "{m}");
}

#[test]
fn url_refusals_name_the_key_and_never_quote_the_value() {
    let (key, m) = secret("engine = \"libsql\"\nurl = \"libsql://db.example?authToken=hunter2\"\n");
    assert_eq!(key, "url", "{m}");
    assert!(m.contains("authToken") && !m.contains("hunter2"), "{m}");
    let (key, m) = secret("engine = \"libsql\"\nurl = \"https://hunter2@db.example\"\n");
    assert_eq!(key, "url", "{m}");
    assert!(!m.contains("hunter2"), "{m}");
    let m = invalid("engine = \"libsql\"\nurl = \"http://hunter2.example\"\n");
    assert!(
        m.contains("not this machine") && !m.contains("hunter2"),
        "{m}"
    );
    let m = invalid("engine = \"libsql\"\nurl = \"libsql://db.example?tls=0\"\n");
    assert!(m.contains("http://127.0.0.1"), "{m}");
}

#[test]
fn capabilities_are_a_remote_sql_server_without_files_or_edits() {
    let c = Engine::Libsql.capabilities();
    assert!(c.password && c.tls && c.explain && c.server_cancel, "{c:?}");
    assert!(
        !c.schemas
            && !c.file
            && !c.edit_rows
            && !c.table_definition
            && !c.key_browser
            && !c.object_browser,
        "{c:?}"
    );
    assert_eq!(c.language, QueryLanguage::Sql, "{c:?}");
    for kind in [
        DefinitionKind::Table,
        DefinitionKind::View,
        DefinitionKind::Trigger,
    ] {
        assert!(!Engine::Libsql.defines(kind), "{kind:?}");
    }
    assert_eq!(Engine::Libsql.name(), "libsql");
}

#[test]
fn the_pin_is_the_canonical_origin() {
    let pin = |url: &str| {
        conn(&format!("engine = \"libsql\"\nurl = \"{url}\"\n"))
            .secret_pin()
            .as_str()
            .to_owned()
    };
    assert_eq!(
        pin("libsql://app-acme.turso.io"),
        r#"{"v":2,"engine":"libsql","url":"https://app-acme.turso.io:443","tls_ca":null}"#
    );
    assert_eq!(
        pin("libsql://X.turso.io"),
        pin("https://x.turso.io:443/"),
        "spellings"
    );
    assert_ne!(
        pin("libsql://x.turso.io"),
        pin("libsql://y.turso.io"),
        "host"
    );
    assert_ne!(
        pin("https://x.turso.io/a"),
        pin("https://x.turso.io/b"),
        "path"
    );
    assert_ne!(
        pin("http://127.0.0.1:8080"),
        pin("http://127.0.0.1:8081"),
        "port"
    );
    let a = conn("engine = \"libsql\"\nurl = \"libsql://X.turso.io\"\n");
    let b = conn("engine = \"turso\"\nurl = \"https://x.turso.io\"\nsecret = \"none\"\n");
    assert!(a.same_login(&b), "same origin, same login");
}

#[test]
fn url_joins_the_session_and_the_spec() {
    let a = conn(TURSO);
    let b = conn("engine = \"libsql\"\nurl = \"libsql://other.turso.io\"\n");
    assert!(!a.same_session(&b), "another server");
    assert_ne!(a.session_binding(), b.session_binding(), "binding");
    assert_eq!(a.differing_keys(&b), ["url"]);
    let binding = a.session_binding();
    assert!(
        binding.contains(r#""url":"libsql://app-acme.turso.io""#),
        "{binding}"
    );
    assert!(
        a.same_session(&conn(&format!("{TURSO}color = \"red\"\n"))),
        "colour is a label"
    );
    let spec = load(TURSO).unwrap().connection_spec("c").unwrap();
    assert_eq!(
        (spec.engine, spec.url.as_deref()),
        (Engine::Libsql, Some("libsql://app-acme.turso.io"))
    );
}
