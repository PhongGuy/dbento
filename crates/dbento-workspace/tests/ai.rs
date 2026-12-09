//! The `[connections.<name>.ai]` table: the login MCP uses and the columns it may not read.
use std::path::{Path, PathBuf};

use dbento_workspace::{ConnectionConfig, Engine, HiddenColumn, OpenError, Workspace};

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

/// The refusal's code and text.
fn refusal(text: &str) -> (&'static str, String) {
    match open(text) {
        Ok(_) => panic!("accepted: {text}"),
        Err(e) => (e.code(), e.to_string()),
    }
}

const PG: &str = "[connections.c]\nengine = \"postgres\"\nhost = \"db.internal\"\ndatabase = \"d\"\nuser = \"u\"\n";
const LITE: &str = "[connections.c]\nengine = \"sqlite\"\npath = \"app.db\"\n";

#[test]
fn a_postgres_ai_table_names_the_login_and_the_hidden_columns() {
    let c = conn(&format!(
        "{PG}[connections.c.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.users.email\", 'app.public.\"Odd.Table\".\"e\"\"mail\"']\n"
    ));
    let ai = c.ai().expect("an ai table");
    assert_eq!(ai.user(), Some("dbento_ai"));
    let h = ai.hidden();
    assert_eq!(h.len(), 2);
    assert_eq!(
        (h[0].database(), h[0].schema(), h[0].table(), h[0].column()),
        (None, Some("public"), "users", "email")
    );
    assert_eq!(
        (h[1].database(), h[1].schema(), h[1].table(), h[1].column()),
        (Some("app"), Some("public"), "Odd.Table", "e\"mail")
    );
    assert_eq!(h[0].to_string(), "public.users.email");
    assert_eq!(h[1].to_string(), r#"app.public."Odd.Table"."e""mail""#);
}

#[test]
fn a_sqlite_ai_table_takes_two_part_names_and_no_user() {
    let c = conn(&format!(
        "{LITE}[connections.c.ai]\nhidden = [\"users.email\"]\n"
    ));
    let h = &c.ai().unwrap().hidden()[0];
    assert_eq!(
        (h.database(), h.schema(), h.table(), h.column()),
        (None, None, "users", "email")
    );
    let (code, text) = refusal(&format!("{LITE}[connections.c.ai]\nuser = \"x\"\n"));
    assert_eq!(code, "invalid-ai", "{text}");
    assert!(text.contains("`ai.user`"), "{text}");
}

#[test]
fn no_ai_table_means_none_and_an_empty_one_is_allowed() {
    assert!(conn(PG).ai().is_none());
    let c = conn(&format!("{PG}[connections.c.ai]\n"));
    let ai = c.ai().unwrap();
    assert_eq!((ai.user(), ai.hidden().len()), (None, 0));
    let e = open(&format!("{PG}[connections.c.ai]\nusers = \"x\"\n")).unwrap_err();
    assert_eq!(e.code(), "parse", "unknown ai keys: {e}");
}

#[test]
fn engines_without_hidden_columns_refuse_an_ai_table() {
    let body = "[connections.c]\nengine = \"duckdb\"\npath = \"x.duckdb\"\n";
    let (code, text) = refusal(&format!("{body}[connections.c.ai]\nhidden = [\"a.b.c\"]\n"));
    assert_eq!(code, "invalid-ai", "{body}: {text}");
    assert!(text.contains("`ai` is not valid for"), "{text}");
}

#[test]
fn postgres_hidden_columns_need_a_non_empty_ai_user() {
    let (code, text) = refusal(&format!(
        "{PG}[connections.c.ai]\nhidden = [\"public.t.email\"]\n"
    ));
    assert_eq!(code, "invalid-ai", "{text}");
    assert!(text.contains("`ai.user`"), "{text}");
    let (code, text) = refusal(&format!("{PG}[connections.c.ai]\nuser = \"\"\n"));
    assert_eq!(code, "invalid-ai", "{text}");
}

#[test]
fn a_client_certificate_connection_refuses_an_ai_table() {
    let (code, text) = refusal(&format!(
        "{PG}tls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\n[connections.c.ai]\nuser = \"dbento_ai\"\n"
    ));
    assert_eq!(code, "invalid-ai", "{text}");
    assert!(text.contains("tls_cert"), "{text}");
}

#[test]
fn malformed_and_repeated_names_are_refused_with_the_name() {
    for (body, name) in [
        (PG, "users.email"),
        (PG, "a.b.c.d.e"),
        (PG, "public..email"),
        (PG, "public.users."),
        (PG, "\"unclosed.users.email"),
        (LITE, "email"),
        (LITE, "main.users.email"),
    ] {
        let user = if body == PG {
            "user = \"dbento_ai\"\n"
        } else {
            ""
        };
        let text = format!("{body}[connections.c.ai]\n{user}hidden = ['{name}']\n");
        let err = open(&text)
            .err()
            .unwrap_or_else(|| panic!("accepted {name}"));
        assert_eq!(err.code(), "invalid-hidden", "{name}: {err}");
        assert!(
            matches!(&err, OpenError::InvalidHidden { name: n, .. } if n == name),
            "{err:?}"
        );
    }
    let err = open(&format!(
        "{PG}[connections.c.ai]\nuser = \"a\"\nhidden = [\"public.t.email\", \"public.t.email\"]\n"
    ))
    .unwrap_err();
    assert_eq!(err.code(), "invalid-hidden");
    assert!(err.to_string().contains("twice"), "{err}");
    // SQLite resolves names regardless of ASCII case, so these name one column.
    let err = open(&format!(
        "{LITE}[connections.c.ai]\nhidden = [\"t.email\", \"T.EMAIL\"]\n"
    ))
    .unwrap_err();
    assert_eq!(err.code(), "invalid-hidden", "{err}");
    // Postgres names are case-sensitive as stored, so these are two columns.
    conn(&format!(
        "{PG}[connections.c.ai]\nuser = \"a\"\nhidden = [\"public.t.email\", \"public.t.Email\"]\n"
    ));
}

#[test]
fn a_multi_database_connection_needs_four_part_names_and_children_inherit_the_table() {
    let base =
        format!("{PG}databases = [\"app\", \"crm\"]\n[connections.c.ai]\nuser = \"dbento_ai\"\n");
    let err = open(&format!("{base}hidden = [\"public.t.email\"]\n")).unwrap_err();
    assert_eq!(err.code(), "invalid-hidden", "{err}");
    assert!(
        err.to_string().contains("database.schema.table.column"),
        "{err}"
    );
    let ws = open(&format!("{base}hidden = [\"app.public.t.email\"]\n")).unwrap();
    for name in ["c", "c/app", "c/crm"] {
        let child = ws.connection(name).unwrap();
        let ai = child.ai().expect("inherited");
        assert_eq!(ai.user(), Some("dbento_ai"), "{name}");
        assert_eq!(ai.hidden()[0].to_string(), "app.public.t.email", "{name}");
    }
    let child = ws.connection("c/app").unwrap();
    let h = &child.ai().unwrap().hidden()[0];
    assert!(h.applies_to("app"));
    assert!(!h.applies_to("crm"));
    let three = HiddenColumn::parse("public.t.email", Engine::Postgres).unwrap();
    assert!(three.applies_to("anything"));
}

#[test]
fn hidden_column_parse_and_display_round_trip() {
    for (text, engine) in [
        ("public.users.email", Engine::Postgres),
        ("db.public.users.email", Engine::Postgres),
        (r#"public."a.b"."c""d""#, Engine::Postgres),
        ("users.email", Engine::Sqlite),
        ("shop.users.email", Engine::Mysql),
    ] {
        let h = HiddenColumn::parse(text, engine).unwrap();
        assert_eq!(h.to_string(), text);
    }
    assert!(HiddenColumn::parse("users.email", Engine::Postgres).is_err());
    assert!(HiddenColumn::parse("public.users.email", Engine::Sqlite).is_err());
    assert!(HiddenColumn::parse("users.email", Engine::Mysql).is_err());
}

#[test]
fn the_ai_table_is_a_differing_key() {
    let a = conn(&format!("{PG}[connections.c.ai]\nuser = \"x\"\n"));
    let b = conn(&format!("{PG}[connections.c.ai]\nuser = \"y\"\n"));
    assert_eq!(a.differing_keys(&b), vec!["ai"]);
    assert!(a.differing_keys(&a.clone()).is_empty());
}

#[test]
fn hides_matches_postgres_exactly_and_sqlite_ignoring_case() {
    let c = conn(&format!(
        "{PG}[connections.c.ai]\nuser = \"ai\"\nhidden = [\"public.users.email\", \"d.public.users.ssn\", \"x.public.users.pin\"]\n"
    ));
    let ai = c.ai().unwrap();
    let pg = |s, t, col| ai.hides(Engine::Postgres, Some("d"), s, t, col);
    assert!(pg("public", "users", "email"));
    assert!(
        pg("public", "users", "ssn"),
        "a 4-part entry naming the session's database"
    );
    assert!(!pg("public", "users", "pin"), "another database");
    assert!(!pg("public", "users", "Email"), "Postgres names are exact");
    assert!(!pg("other", "users", "email"));
    assert!(!ai.hides(Engine::Postgres, None, "public", "users", "ssn"));
    let c = conn(&format!(
        "{LITE}[connections.c.ai]\nhidden = [\"Users.EMAIL\"]\n"
    ));
    let ai = c.ai().unwrap();
    assert!(ai.hides(Engine::Sqlite, None, "main", "users", "email"));
    assert!(ai.hides(Engine::Sqlite, None, "MAIN", "USERS", "Email"));
    assert!(!ai.hides(Engine::Sqlite, None, "temp", "users", "email"));
}

#[test]
fn a_new_hidden_column_writes_and_parses_back_the_same() {
    let c = HiddenColumn::new(None, Some("my.schema".into()), "Odd \"T\"", "e.mail");
    assert_eq!(c.to_string(), "\"my.schema\".\"Odd \"\"T\"\"\".\"e.mail\"");
    assert_eq!(
        HiddenColumn::parse(&c.to_string(), Engine::Postgres).unwrap(),
        c
    );
    let four = HiddenColumn::new(Some("app".into()), Some("public".into()), "t", "c");
    assert_eq!(four.to_string(), "app.public.t.c");
    let lite = HiddenColumn::new(None, None, "t", "c");
    assert_eq!(HiddenColumn::parse("t.c", Engine::Sqlite).unwrap(), lite);
}

const MY: &str = "[connections.c]\nengine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\n";
const MARIA: &str = "[connections.c]\nengine = \"mariadb\"\nhost = \"h\"\nuser = \"u\"\n";

#[test]
fn a_mysql_or_mariadb_ai_table_takes_three_part_names_and_needs_a_user() {
    for base in [MY, MARIA] {
        let c = conn(&format!(
            "{base}[connections.c.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.users.email\", 'shop.\"odd.t\".c']\n"
        ));
        let ai = c.ai().unwrap();
        assert_eq!(ai.user(), Some("dbento_ai"));
        let h = &ai.hidden()[0];
        assert_eq!(
            (h.database(), h.schema(), h.table(), h.column()),
            (None, Some("shop"), "users", "email")
        );
        assert_eq!(ai.hidden()[1].to_string(), "shop.\"odd.t\".c");
        let (code, text) = refusal(&format!(
            "{base}[connections.c.ai]\nhidden = [\"shop.users.email\"]\n"
        ));
        assert_eq!(code, "invalid-ai", "{text}");
        assert!(text.contains("`ai.user`"), "{text}");
        conn(&format!("{base}[connections.c.ai]\nuser = \"dbento_ai\"\n"));
    }
}

#[test]
fn a_mysql_name_needs_exactly_three_parts() {
    for name in ["users.email", "a.shop.users.email", "email"] {
        let err = open(&format!(
            "{MY}[connections.c.ai]\nuser = \"a\"\nhidden = ['{name}']\n"
        ))
        .err()
        .unwrap_or_else(|| panic!("accepted {name}"));
        assert_eq!(err.code(), "invalid-hidden", "{name}: {err}");
        assert!(err.to_string().contains("database.table.column"), "{err}");
    }
}

#[test]
fn mysql_duplicates_ignore_the_case_of_the_column_only() {
    let err = open(&format!(
        "{MY}[connections.c.ai]\nuser = \"a\"\nhidden = [\"d.t.email\", \"d.t.EMAIL\"]\n"
    ))
    .unwrap_err();
    assert_eq!(err.code(), "invalid-hidden");
    assert!(err.to_string().contains("twice"), "{err}");
    conn(&format!(
        "{MY}[connections.c.ai]\nuser = \"a\"\nhidden = [\"d.t.email\", \"d.T.email\", \"D.t.email\"]\n"
    ));
}

#[test]
fn hides_matches_a_mysql_database_and_table_exactly_and_the_column_ignoring_case() {
    let c = conn(&format!(
        "{MY}[connections.c.ai]\nuser = \"a\"\nhidden = [\"shop.users.email\"]\n"
    ));
    let ai = c.ai().unwrap();
    assert!(ai.hides(Engine::Mysql, None, "shop", "users", "email"));
    assert!(ai.hides(Engine::Mysql, Some("other"), "shop", "users", "EMAIL"));
    assert!(!ai.hides(Engine::Mysql, None, "Shop", "users", "email"));
    assert!(!ai.hides(Engine::Mysql, None, "shop", "Users", "email"));
}

#[test]
fn a_mysql_client_certificate_still_refuses_an_ai_table() {
    let (code, text) = refusal(&format!(
        "{MY}tls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\n[connections.c.ai]\nuser = \"dbento_ai\"\n"
    ));
    assert_eq!(code, "invalid-ai", "{text}");
    assert!(text.contains("tls_cert"), "{text}");
}

const MS: &str = "[connections.c]\nengine = \"mssql\"\nhost = \"h\"\nuser = \"u\"\n";

#[test]
fn a_sql_server_ai_table_takes_postgres_names_and_needs_a_user() {
    for base in [MS.to_owned(), MS.replace("mssql", "sqlserver")] {
        let c = conn(&format!(
            "{base}[connections.c.ai]\nuser = \"dbento_ai\"\nhidden = [\"dbo.users.email\", 'app.dbo.\"odd.t\".c']\n"
        ));
        let ai = c.ai().unwrap();
        let h = &ai.hidden()[0];
        assert_eq!(
            (h.database(), h.schema(), h.table(), h.column()),
            (None, Some("dbo"), "users", "email")
        );
        assert_eq!(ai.hidden()[1].to_string(), "app.dbo.\"odd.t\".c");
        let (code, text) = refusal(&format!(
            "{base}[connections.c.ai]\nhidden = [\"dbo.users.email\"]\n"
        ));
        assert_eq!(code, "invalid-ai", "{text}");
        assert!(text.contains("`ai.user`"), "{text}");
        let err = open(&format!(
            "{base}[connections.c.ai]\nuser = \"a\"\nhidden = [\"users.email\"]\n"
        ))
        .unwrap_err();
        assert_eq!(err.code(), "invalid-hidden");
        assert!(err.to_string().contains("schema.table.column"), "{err}");
    }
}

#[test]
fn sql_server_duplicates_and_matching_ignore_case() {
    for pair in [
        "\"dbo.t.email\", \"DBO.T.EMAIL\"",
        "\"app.dbo.t.c\", \"APP.dbo.t.c\"",
    ] {
        let err = open(&format!(
            "{MS}[connections.c.ai]\nuser = \"a\"\nhidden = [{pair}]\n"
        ))
        .unwrap_err();
        assert_eq!(err.code(), "invalid-hidden", "{pair}");
        assert!(err.to_string().contains("twice"), "{err}");
    }
    let c = conn(&format!(
        "{MS}[connections.c.ai]\nuser = \"a\"\nhidden = [\"dbo.users.email\", \"app.dbo.orders.card\"]\n"
    ));
    let ai = c.ai().unwrap();
    assert!(ai.hides(Engine::Mssql, None, "DBO", "Users", "EMAIL"));
    assert!(ai.hides(Engine::Mssql, Some("crm"), "dbo", "users", "email"));
    assert!(ai.hides(Engine::Mssql, Some("APP"), "dbo", "orders", "Card"));
    assert!(!ai.hides(Engine::Mssql, Some("crm"), "dbo", "orders", "card"));
    assert!(!ai.hides(Engine::Mssql, None, "dbo", "orders", "card"));
    let four = HiddenColumn::parse("app.dbo.t.c", Engine::Mssql).unwrap();
    assert!(four.applies_on(Engine::Mssql, "APP"));
    assert!(!four.applies_on(Engine::Postgres, "APP"));
    assert!(four.applies_on(Engine::Postgres, "app"));
}

#[test]
fn a_multi_database_sql_server_connection_needs_four_part_names() {
    let base = format!("{MS}databases = [\"app\"]\n[connections.c.ai]\nuser = \"dbento_ai\"\n");
    let err = open(&format!("{base}hidden = [\"dbo.t.email\"]\n")).unwrap_err();
    assert_eq!(err.code(), "invalid-hidden", "{err}");
    open(&format!("{base}hidden = [\"app.dbo.t.email\"]\n")).unwrap();
}
