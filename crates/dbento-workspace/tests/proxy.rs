//! The optional `[connections.<name>.proxy]` table: parsing, load refusals, binding and its pin.
use dbento_workspace::{
    ConnectionConfig, Engine, OpenError, ProxyKind, ProxySpec, Workspace, proxy_engine,
};
use std::path::{Path, PathBuf};

fn open(text: &str) -> Result<Workspace, OpenError> {
    let text = format!("dbento = 1\n{text}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text)
}

fn conn(text: &str) -> ConnectionConfig {
    open(text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .declared("c")
        .unwrap()
        .clone()
}

/// The refusal's text, which must carry the `invalid` code.
fn refusal(text: &str) -> String {
    match open(text) {
        Ok(_) => panic!("accepted: {text}"),
        Err(e) => {
            assert_eq!(e.code(), "invalid", "{text}: {e}");
            e.to_string()
        }
    }
}

const PG: &str = "[connections.c]\nengine = \"postgres\"\nhost = \"db.internal\"\ndatabase = \"d\"\nuser = \"u\"\n";
const PROXY: &str =
    "[connections.c.proxy]\ntype = \"socks5\"\nhost = \"proxy.corp\"\nport = 1080\n";
const FULL: &str = "[connections.c.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n";

#[test]
fn every_proxy_key_is_read() {
    let c = conn(&format!("{PG}{FULL}"));
    let p = c.proxy().expect("a proxy table");
    assert_eq!(
        (p.kind, p.host.as_str(), p.port, p.user.as_deref()),
        (ProxyKind::HttpConnect, "proxy.corp", 3128, Some("alice"))
    );
    let p = conn(&format!("{PG}{PROXY}")).proxy().cloned().unwrap();
    assert_eq!((p.kind, p.user), (ProxyKind::Socks5, None));
    assert!(conn(PG).proxy().is_none());
    assert_eq!(
        (ProxyKind::Socks5.name(), ProxyKind::HttpConnect.name()),
        ("socks5", "http")
    );
    assert_eq!(ProxyKind::parse("http"), Some(ProxyKind::HttpConnect));
    assert_eq!(ProxyKind::parse("https"), None);
}

#[test]
fn the_engines_that_tunnel_take_a_proxy() {
    for body in [
        PG,
        "[connections.c]\nengine = \"mysql\"\nhost = \"db\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"mariadb\"\nhost = \"db\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"mssql\"\nhost = \"db\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"surrealdb\"\nhost = \"db\"\nnamespace = \"n\"\ndatabase = \"d\"\n",
        "[connections.c]\nengine = \"redis\"\nhost = \"cache.internal\"\n",
        "[connections.c]\nengine = \"mongodb\"\nuri = \"mongodb://app@db:27017/shop\"\n",
        "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\n",
        "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"https://vpce-1-abc.dynamodb.eu-west-1.vpce.amazonaws.com\"\n",
    ] {
        assert!(conn(&format!("{body}{PROXY}")).proxy().is_some(), "{body}");
    }
}

#[test]
fn engines_without_a_tcp_server_refuse_a_proxy() {
    for (engine, body) in [
        (
            "s3",
            "[connections.c]\nengine = \"s3\"\nregion = \"eu-west-1\"\n",
        ),
        (
            "sqlite",
            "[connections.c]\nengine = \"sqlite\"\npath = \"a.db\"\n",
        ),
        (
            "duckdb",
            "[connections.c]\nengine = \"duckdb\"\npath = \"a.duckdb\"\n",
        ),
        (
            "libsql",
            "[connections.c]\nengine = \"libsql\"\nurl = \"libsql://app-acme.turso.io\"\n",
        ),
    ] {
        let e = refusal(&format!("{body}{PROXY}"));
        assert!(
            e.contains(&format!("`proxy` is not valid for {engine}")),
            "{e}"
        );
    }
}

const SSH: &str = "[connections.c.ssh]\nhost = \"bastion\"\n";

#[test]
fn a_proxy_and_a_tunnel_together_load_both() {
    let c = conn(&format!("{PG}{PROXY}{SSH}"));
    assert_eq!(c.ssh().map(|s| s.host()), Some("bastion"));
    assert_eq!(c.proxy().map(|p| p.host.as_str()), Some("proxy.corp"));
}

#[test]
fn sockets_and_a_plain_http_dynamodb_endpoint_cannot_go_through_a_proxy() {
    let cases = [
        (
            "[connections.c]\nengine = \"postgres\"\nhost = \"/var/run/postgresql\"\ndatabase = \"d\"\nuser = \"u\"\n",
            "a postgres socket cannot be reached through a proxy",
        ),
        (
            "[connections.c]\nengine = \"mongodb\"\nuri = \"mongodb://db:27017,%2Ftmp%2Fm.sock/shop\"\n",
            "a mongodb socket cannot be reached through a proxy",
        ),
        (
            "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"http://127.0.0.1:8000\"\n",
            "`endpoint` uses plain http, which cannot go through a proxy",
        ),
        (
            "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"HTTP://localhost:8000\"\n",
            "`endpoint` uses plain http, which cannot go through a proxy",
        ),
    ];
    for (body, want) in cases {
        let e = refusal(&format!("{body}{PROXY}"));
        assert!(e.contains(want), "{body}: {e}");
        assert!(
            conn(body).proxy().is_none(),
            "loads without the proxy: {body}"
        );
    }
}

#[test]
fn bad_proxy_values_are_refused_naming_the_key() {
    let table = |rest: &str| format!("{PG}[connections.c.proxy]\n{rest}");
    let cases = [
        (
            "type = \"https\"\nhost = \"p\"\nport = 1\n",
            "proxy `type` `https` must be \"socks5\" or \"http\"",
        ),
        (
            "type = \"http\"\nhost = \"  \"\nport = 1\n",
            "`proxy.host` must not be empty",
        ),
        (
            "type = \"http\"\nhost = \"p q\"\nport = 1\n",
            "`proxy.host` must not hold whitespace or control characters",
        ),
        (
            "type = \"http\"\nhost = \"p\\r\\nX: y\"\nport = 1\n",
            "`proxy.host` must not hold whitespace or control characters",
        ),
        (
            "type = \"http\"\nhost = \"p\"\nport = 0\n",
            "`proxy.port` must be between 1 and 65535",
        ),
        (
            "type = \"http\"\nhost = \"p\"\nport = 1\nuser = \"\"\n",
            "`proxy.user` must not be empty",
        ),
        (
            "type = \"http\"\nhost = \"p\"\nport = 1\nuser = \"a:b\"\n",
            "`proxy.user` must not hold `:` or control characters",
        ),
        (
            "type = \"http\"\nhost = \"p\"\nport = 1\nuser = \"a\\tb\"\n",
            "`proxy.user` must not hold `:` or control characters",
        ),
    ];
    for (rest, want) in cases {
        let e = refusal(&table(rest));
        assert!(e.contains(want), "{rest}: {e}");
    }
    let long = "u".repeat(256);
    let e = refusal(&table(&format!(
        "type = \"http\"\nhost = \"p\"\nport = 1\nuser = \"{long}\"\n"
    )));
    assert!(e.contains("`proxy.user` must be at most 255 bytes"), "{e}");
    let ok = "u".repeat(255);
    assert!(
        open(&table(&format!(
            "type = \"http\"\nhost = \"p\"\nport = 1\nuser = \"{ok}\"\n"
        )))
        .is_ok()
    );
}

#[test]
fn missing_keys_unknown_keys_and_passwords_use_the_existing_codes() {
    let missing = open(&format!(
        "{PG}[connections.c.proxy]\ntype = \"http\"\nhost = \"p\"\n"
    ))
    .unwrap_err();
    assert_eq!(missing.code(), "parse", "{missing}");
    let unknown = open(&format!("{PG}{PROXY}hostname = \"x\"\n")).unwrap_err();
    assert_eq!(unknown.code(), "parse", "{unknown}");
    assert!(matches!(
        open(&format!("{PG}{PROXY}password = \"hunter2\"\n")),
        Err(OpenError::Password { .. })
    ));
}

#[test]
fn a_derived_child_keeps_its_parents_proxy() {
    let ws = open(&format!("{PG}databases = [\"app\"]\n{FULL}")).unwrap();
    let child = ws.connection("c/app").unwrap();
    assert_eq!(child.proxy().unwrap().host, "proxy.corp");
    assert!(
        ws.proxy_password_target("c/app").is_none(),
        "only declared names get a target"
    );
}

#[test]
fn the_password_target_is_pinned_to_type_user_host_and_port() {
    let ws = open(&format!("{PG}{FULL}")).unwrap();
    let key = ws.proxy_password_target("c").expect("a user, so a target");
    assert_eq!(key.pin(), Some("http://alice@proxy.corp:3128"));
    assert_eq!(key.ssh_login(), None);
    assert_eq!(key.connection(), "c");
    for (from, to) in [
        ("type = \"http\"", "type = \"socks5\""),
        ("host = \"proxy.corp\"", "host = \"evil.example\""),
        ("port = 3128", "port = 3129"),
        ("user = \"alice\"", "user = \"mallory\""),
    ] {
        let other = open(&format!("{PG}{}", FULL.replace(from, to))).unwrap();
        assert_ne!(other.proxy_password_target("c"), Some(key.clone()), "{to}");
    }
    assert!(
        open(&format!("{PG}{PROXY}"))
            .unwrap()
            .proxy_password_target("c")
            .is_none(),
        "no user"
    );
    assert!(
        open(PG).unwrap().proxy_password_target("c").is_none(),
        "no proxy"
    );
    let v6 = open(&format!("{PG}{}", FULL.replace("proxy.corp", "fd00::1"))).unwrap();
    assert_eq!(
        v6.proxy_password_target("c").unwrap().pin(),
        Some("http://alice@[fd00::1]:3128")
    );
}

#[test]
fn a_connection_without_proxy_binds_and_pins_as_before() {
    // Postgres's binding today; adding the proxy key must leave it byte-identical.
    assert_eq!(
        conn(PG).session_binding(),
        r#"{"b":1,"engine":"postgres","read_only":false,"statement_timeout_ns":null,"secret_source":"keychain","file_path":null,"host":"db.internal","port":5432,"database":"d","user":"u","tls":"verify","tls_ca":null,"tls_cert":null,"tls_key":null,"settings":{},"read_only_user":null,"uri":null,"namespace":null,"auth_level":null,"region":null,"endpoint":null,"access_key_id":null,"consistent_read":false}"#
    );
}

#[test]
fn the_proxy_table_is_appended_to_the_binding_and_the_pin() {
    let plain = conn(PG);
    let proxied = conn(&format!("{PG}{FULL}"));
    let head = plain.session_binding();
    let head = head.strip_suffix('}').unwrap();
    assert_eq!(
        proxied.session_binding(),
        format!(
            "{head},\"proxy\":{{\"type\":\"http\",\"host\":\"proxy.corp\",\"port\":3128,\"user\":\"alice\"}}}}"
        )
    );
    let pin = plain.secret_pin();
    let pin = pin.as_str().strip_suffix('}').unwrap();
    assert_eq!(
        proxied.secret_pin().as_str(),
        format!("{pin},\"proxy\":{{\"type\":\"http\",\"host\":\"proxy.corp\",\"port\":3128}}}}")
    );
}

#[test]
fn every_proxy_key_changes_the_session_and_is_listed_as_proxy() {
    let base = conn(&format!("{PG}{FULL}"));
    let cases = [
        ("type", FULL.replace("\"http\"", "\"socks5\""), false),
        ("host", FULL.replace("proxy.corp", "proxy2.corp"), false),
        ("port", FULL.replace("3128", "3129"), false),
        ("user", FULL.replace("\"alice\"", "\"bob\""), true),
        ("no user", FULL.replace("user = \"alice\"\n", ""), true),
        ("removed", String::new(), false),
    ];
    for (label, table, login) in cases {
        let other = conn(&format!("{PG}{table}"));
        assert!(!base.same_session(&other), "{label}");
        assert!(!other.same_session(&base), "{label}");
        assert_ne!(base.session_binding(), other.session_binding(), "{label}");
        assert_eq!(base.differing_keys(&other), vec!["proxy"], "{label}");
        assert_eq!(base.same_login(&other), login, "{label}");
    }
    assert!(base.same_session(&conn(&format!("{PG}{FULL}"))));
}

#[test]
fn proxy_engine_agrees_with_the_loader_for_every_engine() {
    let engines = [
        (Engine::Postgres, PG),
        (
            Engine::Mysql,
            "[connections.c]\nengine = \"mysql\"\nhost = \"db\"\nuser = \"u\"\n",
        ),
        (
            Engine::Mssql,
            "[connections.c]\nengine = \"mssql\"\nhost = \"db\"\nuser = \"u\"\n",
        ),
        (
            Engine::Surrealdb,
            "[connections.c]\nengine = \"surrealdb\"\nhost = \"db\"\nnamespace = \"n\"\ndatabase = \"d\"\n",
        ),
        (
            Engine::Redis,
            "[connections.c]\nengine = \"redis\"\nhost = \"cache.internal\"\n",
        ),
        (
            Engine::Mongodb,
            "[connections.c]\nengine = \"mongodb\"\nuri = \"mongodb://app@db:27017/shop\"\n",
        ),
        (
            Engine::Dynamodb,
            "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\n",
        ),
        (
            Engine::S3,
            "[connections.c]\nengine = \"s3\"\nregion = \"eu-west-1\"\n",
        ),
        (
            Engine::Sqlite,
            "[connections.c]\nengine = \"sqlite\"\npath = \"a.db\"\n",
        ),
        (
            Engine::Duckdb,
            "[connections.c]\nengine = \"duckdb\"\npath = \"a.duckdb\"\n",
        ),
        (
            Engine::Libsql,
            "[connections.c]\nengine = \"libsql\"\nurl = \"libsql://app-acme.turso.io\"\n",
        ),
    ];
    for (engine, body) in engines {
        assert_eq!(
            conn(body).engine(),
            engine,
            "the body is a valid {}",
            engine.name()
        );
        let accepted = open(&format!("{body}{PROXY}")).is_ok();
        assert_eq!(proxy_engine(engine), accepted, "{}", engine.name());
    }
}

#[test]
fn the_spec_login_matches_the_loaded_proxy_login() {
    for table in [
        FULL.to_owned(),
        PROXY.to_owned(),
        FULL.replace("proxy.corp", "fd00::1"),
    ] {
        let ws = open(&format!("{PG}{table}")).unwrap();
        let spec = ws.connection_spec("c").unwrap().proxy.unwrap();
        let loaded = ws.declared("c").unwrap().proxy().unwrap().login();
        assert_eq!(spec.login(), loaded, "{table}");
    }
    let mut spec = ProxySpec::new(ProxyKind::Socks5, "p", 1080);
    assert_eq!(spec.login(), None);
    spec.user = Some("bob".into());
    assert_eq!(spec.login().as_deref(), Some("socks5://bob@p:1080"));
}

#[test]
fn under_ssh_the_proxy_only_checks_step_aside_and_the_rest_still_hold() {
    let dynamo = "[connections.c]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"http://127.0.0.1:8000\"\n";
    let c = conn(&format!("{dynamo}{PROXY}{SSH}"));
    assert!(
        c.ssh().is_some() && c.proxy().is_some(),
        "plain http rides inside SSH"
    );
    let socket = "[connections.c]\nengine = \"postgres\"\nhost = \"/var/run/postgresql\"\ndatabase = \"d\"\nuser = \"u\"\n";
    let e = refusal(&format!("{socket}{PROXY}{SSH}"));
    assert!(
        e.contains("a postgres socket cannot be reached over SSH"),
        "{e}"
    );
    let e = refusal(&format!(
        "[connections.c]\nengine = \"sqlite\"\npath = \"a.db\"\n{PROXY}{SSH}"
    ));
    assert!(e.contains("`ssh` is not valid for sqlite"), "{e}");
    let e = refusal(&format!(
        "{PG}{SSH}{}",
        PROXY.replace("port = 1080", "port = 0")
    ));
    assert!(
        e.contains("`proxy.port` must be between 1 and 65535"),
        "{e}"
    );
}

#[test]
fn under_ssh_the_database_password_pin_leaves_the_proxy_out() {
    let tunnel = conn(&format!("{PG}{SSH}"));
    let both = conn(&format!("{PG}{SSH}{FULL}"));
    assert_eq!(
        both.secret_pin(),
        tunnel.secret_pin(),
        "adding a proxy keeps the stored password"
    );
    assert!(
        !both.secret_pin().as_str().contains("proxy"),
        "{}",
        both.secret_pin().as_str()
    );
    assert_ne!(
        both.session_binding(),
        tunnel.session_binding(),
        "the session still reopens"
    );
}

#[test]
fn format_md_describes_a_proxy_in_front_of_ssh() {
    let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/FORMAT.md")).unwrap();
    let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        !text.contains("a connection takes one route"),
        "the refusal bullet is gone"
    );
    assert!(
        text.contains("### Proxy and SSH together"),
        "the new section is there"
    );
}
