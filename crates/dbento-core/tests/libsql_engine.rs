//! The libsql engine in core before its driver: SQLite's dialect, its form, a save, connect.
#[cfg(feature = "libsql")]
use dbento_core::{ConnectError, SessionOptions, connect};
use dbento_core::{
    ConnectionSpec, Edit, Engine, ExplainMode, FieldKind, FormatOptions, SecretSource, Workspace,
    connection_form, default_schema, explain_request, explain_text, explainable_list, format_sql,
    line_comment_starts, plan_edit, quote_ident, quote_literal, read_only_residual, result_ranges,
    single_source, statement_count, statement_ranges,
};

const TURSO: &str =
    "dbento = 1\n[connections.prod]\nengine = \"libsql\"\nurl = \"libsql://app-acme.turso.io\"\n";

fn open(toml: &str) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

#[test]
fn the_sql_helpers_read_libsql_as_sqlite() {
    let script = "select [select], \"c\" from t; -- note\ninsert into t values ('x;y');\nselect 1";
    let fmt = FormatOptions::default();
    let lite = format_sql(Engine::Sqlite, "select [select] from t", &fmt);
    assert!(
        lite.contains("[select]"),
        "the premise: SQLite keeps a bracketed name: {lite}"
    );
    assert_eq!(
        format_sql(Engine::Libsql, "select [select] from t", &fmt),
        lite
    );
    assert_eq!(
        format_sql(Engine::Libsql, script, &fmt),
        format_sql(Engine::Sqlite, script, &fmt)
    );
    assert_eq!(
        statement_ranges(Engine::Libsql, script),
        statement_ranges(Engine::Sqlite, script)
    );
    assert_eq!(
        statement_count(Engine::Libsql, script),
        statement_count(Engine::Sqlite, script)
    );
    assert_eq!(
        result_ranges(Engine::Libsql, script),
        result_ranges(Engine::Sqlite, script)
    );
    assert_eq!(
        line_comment_starts(Engine::Libsql, script),
        line_comment_starts(Engine::Sqlite, script)
    );
    for ident in ["plain", "select", "two words", "q\"uote"] {
        assert_eq!(
            quote_ident(Engine::Libsql, ident),
            quote_ident(Engine::Sqlite, ident),
            "{ident}"
        );
    }
    assert_eq!(
        quote_literal(Engine::Libsql, "it's"),
        quote_literal(Engine::Sqlite, "it's")
    );
    assert_eq!(single_source(Engine::Libsql, "SELECT * FROM t", None), None);
    assert_eq!(read_only_residual(Engine::Libsql), None);
}

#[test]
fn explain_is_sqlite_query_plan() {
    let q = "SELECT * FROM t";
    assert_eq!(
        explain_text(Engine::Libsql, q),
        Ok("EXPLAIN QUERY PLAN SELECT * FROM t".to_owned())
    );
    let lib = explain_request(Engine::Libsql, q, ExplainMode::Analyze).unwrap();
    let lite = explain_request(Engine::Sqlite, q, ExplainMode::Analyze).unwrap();
    assert_eq!(lib.engine, Engine::Libsql);
    assert_eq!(
        (lib.mode, lib.analyze_unavailable, lib.sql),
        (lite.mode, lite.analyze_unavailable, lite.sql)
    );
    assert_eq!(
        explainable_list(Engine::Libsql),
        explainable_list(Engine::Sqlite)
    );
}

#[test]
fn the_default_schema_is_main_and_the_form_asks_for_url_and_token() {
    let (_d, ws) = open(TURSO);
    let c = ws.declared("prod").unwrap();
    assert_eq!(default_schema(Engine::Libsql, c), Some("main".to_owned()));
    let fields: Vec<(&str, FieldKind, bool)> = connection_form(Engine::Libsql)
        .sections
        .iter()
        .flat_map(|s| &s.fields)
        .map(|f| (f.key, f.kind, f.required))
        .collect();
    assert_eq!(
        fields,
        [
            ("url", FieldKind::Uri, true),
            ("secret", FieldKind::Secret, false),
            ("tls_ca", FieldKind::Path, false)
        ]
    );
}

#[test]
fn a_libsql_entry_round_trips_through_a_save() {
    let (_dir, ws) = open("dbento = 1\n");
    let mut spec = ConnectionSpec::new(Engine::Libsql);
    spec.url = Some("libsql://app-acme.turso.io".into());
    spec.secret = Some(SecretSource::Env("DBENTO_SECRET_PROD".into()));
    spec.tls_ca = Some("certs/ca.pem".into());
    spec.read_only = Some(true);
    let edit = Edit::PutConnection {
        previous: None,
        name: "prod".into(),
        spec: spec.clone(),
    };
    let text = plan_edit(&ws, &edit).unwrap().new_text().to_owned();
    assert!(text.contains("engine = \"libsql\""), "{text}");
    assert!(
        text.contains("url = \"libsql://app-acme.turso.io\""),
        "{text}"
    );
    assert_eq!(open(&text).1.connection_spec("prod"), Some(spec));
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn nothing_listening_is_refused() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let (_d, ws) = open(&format!(
        "dbento = 1\n[connections.c]\nengine = \"libsql\"\nurl = \"http://127.0.0.1:{port}\"\nsecret = \"none\"\n"
    ));
    match connect(
        &ws,
        ws.declared("c").unwrap(),
        None,
        SessionOptions::default(),
    )
    .await
    {
        Err(ConnectError::Refused { address, .. }) => {
            assert_eq!(address, format!("127.0.0.1:{port}"))
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a session opened"),
    }
}
