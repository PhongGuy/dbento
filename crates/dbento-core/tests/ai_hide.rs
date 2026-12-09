//! Which table column a "Hide from AI" names, whether it is hidden, and the grants to run.
use std::path::{Path, PathBuf};

use dbento_core::{
    AiColumnState, AiHideRefusal, Engine, HiddenColumn, RelationKind, RelationRef, Workspace,
    ai_column_state, ai_guidance,
};

fn ws(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}
fn pg(name: &str) -> HiddenColumn {
    HiddenColumn::parse(name, Engine::Postgres).unwrap()
}
fn lite(name: &str) -> HiddenColumn {
    HiddenColumn::parse(name, Engine::Sqlite).unwrap()
}
fn state(
    w: &Workspace,
    conn: &str,
    schema: &str,
    table: &str,
    kind: RelationKind,
    col: &str,
) -> AiColumnState {
    ai_column_state(w, conn, &RelationRef::new(schema, table), kind, col)
}
fn cols(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

const PG: &str =
    "[connections.pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n";
const PARENT: &str = "[connections.pg]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\ndatabases = [\"app\"]\n";
const LITE: &str = "[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
const T: RelationKind = RelationKind::Table;

#[test]
fn a_postgres_column_is_named_in_three_parts_and_a_childs_in_four() {
    assert_eq!(
        state(&ws(PG), "pg", "public", "users", T, "email"),
        AiColumnState::Hideable(pg("public.users.email"))
    );
    assert_eq!(
        state(&ws(PARENT), "pg/app", "public", "users", T, "email"),
        AiColumnState::Hideable(pg("app.public.users.email"))
    );
    assert_eq!(
        state(&ws(LITE), "lite", "main", "users", T, "email"),
        AiColumnState::Hideable(lite("users.email"))
    );
}

#[test]
fn a_hidden_column_reads_as_hidden() {
    let w = ws(&format!(
        "{PG}[connections.pg.ai]\nuser = \"ai\"\nhidden = [\"public.users.email\", \"d.public.users.ssn\"]\n"
    ));
    assert_eq!(
        state(&w, "pg", "public", "users", T, "email"),
        AiColumnState::Hidden(pg("public.users.email"))
    );
    assert_eq!(
        state(&w, "pg", "public", "users", T, "ssn"),
        AiColumnState::Hidden(pg("public.users.ssn"))
    );
    assert_eq!(
        state(&w, "pg", "public", "users", T, "Email"),
        AiColumnState::Hideable(pg("public.users.Email"))
    );
    let w = ws(&format!(
        "{PARENT}[connections.pg.ai]\nuser = \"ai\"\nhidden = [\"app.public.users.email\"]\n"
    ));
    assert_eq!(
        state(&w, "pg/app", "public", "users", T, "email"),
        AiColumnState::Hidden(pg("app.public.users.email"))
    );
    let w = ws(&format!(
        "{LITE}[connections.lite.ai]\nhidden = [\"Users.EMAIL\"]\n"
    ));
    assert_eq!(
        state(&w, "lite", "main", "users", T, "email"),
        AiColumnState::Hidden(lite("users.email"))
    );
}

#[test]
fn only_supported_tables_in_reach_can_be_hidden() {
    let duck = "[connections.c]\nengine = \"duckdb\"\npath = \"x.duckdb\"\n";
    assert_eq!(
        state(&ws(duck), "c", "s", "t", T, "x"),
        AiColumnState::Refused(AiHideRefusal::Unsupported),
        "{duck}"
    );
    let cert = format!("{PG}tls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\n");
    assert_eq!(
        state(&ws(&cert), "pg", "public", "t", T, "x"),
        AiColumnState::Refused(AiHideRefusal::ClientCertificate)
    );
    for kind in [
        RelationKind::View,
        RelationKind::MaterializedView,
        RelationKind::ForeignTable,
        RelationKind::Other,
    ] {
        assert_eq!(
            state(&ws(PG), "pg", "public", "v", kind, "x"),
            AiColumnState::Refused(AiHideRefusal::NotATable)
        );
    }
    assert_eq!(
        state(&ws(LITE), "lite", "temp", "t", T, "x"),
        AiColumnState::Refused(AiHideRefusal::NotMainSchema)
    );
    assert_eq!(
        state(&ws(PG), "nope", "public", "t", T, "x"),
        AiColumnState::Refused(AiHideRefusal::UnknownConnection)
    );
}

#[test]
fn the_guidance_revokes_the_table_and_hidden_columns_and_grants_the_rest() {
    let w = ws(&format!(
        "{PG}[connections.pg.ai]\nuser = \"AI Login\"\nhidden = ['public.Odd Table.email', 'public.Odd Table.\"Weird\"\"Name\"']\n"
    ));
    let conn = w.connection("pg").unwrap();
    let rel = RelationRef::new("public", "Odd Table");
    assert_eq!(
        ai_guidance(&conn, &rel, &cols(&["id", "email", "Weird\"Name"])).unwrap(),
        "REVOKE SELECT ON TABLE public.\"Odd Table\" FROM \"AI Login\";\n\
         REVOKE SELECT (email, \"Weird\"\"Name\") ON TABLE public.\"Odd Table\" FROM \"AI Login\";\n\
         GRANT SELECT (id) ON TABLE public.\"Odd Table\" TO \"AI Login\";"
    );
    assert_eq!(
        ai_guidance(&conn, &rel, &cols(&["email"])).unwrap(),
        "REVOKE SELECT ON TABLE public.\"Odd Table\" FROM \"AI Login\";\n\
         REVOKE SELECT (email) ON TABLE public.\"Odd Table\" FROM \"AI Login\";"
    );
}

#[test]
fn a_childs_guidance_names_its_database_and_unhidden_tables_get_grants_only() {
    let w = ws(&format!(
        "{PARENT}[connections.pg.ai]\nuser = \"dbento_ai\"\nhidden = [\"app.public.t.email\"]\n"
    ));
    let rel = RelationRef::new("public", "t");
    assert_eq!(
        ai_guidance(
            &w.connection("pg/app").unwrap(),
            &rel,
            &cols(&["id", "email"])
        )
        .unwrap(),
        "-- run in database app\nREVOKE SELECT ON TABLE public.t FROM dbento_ai;\n\
         REVOKE SELECT (email) ON TABLE public.t FROM dbento_ai;\nGRANT SELECT (id) ON TABLE public.t TO dbento_ai;"
    );
    let w = ws(&format!("{PG}[connections.pg.ai]\nuser = \"dbento_ai\"\n"));
    assert_eq!(
        ai_guidance(&w.connection("pg").unwrap(), &rel, &cols(&["id", "email"])).unwrap(),
        "REVOKE SELECT ON TABLE public.t FROM dbento_ai;\nGRANT SELECT (id, email) ON TABLE public.t TO dbento_ai;"
    );
}

#[test]
fn sqlite_and_a_postgres_connection_without_an_ai_login_get_no_guidance() {
    let rel = RelationRef::new("main", "t");
    let w = ws(&format!(
        "{LITE}[connections.lite.ai]\nhidden = [\"t.email\"]\n"
    ));
    assert_eq!(
        ai_guidance(&w.connection("lite").unwrap(), &rel, &cols(&["email"])),
        None
    );
    assert_eq!(
        ai_guidance(&ws(PG).connection("pg").unwrap(), &rel, &cols(&["email"])),
        None
    );
}

const MY: &str = "[connections.my]\nengine = \"mysql\"\nhost = \"db\"\nuser = \"u\"\n";
const MARIA: &str = "[connections.my]\nengine = \"mariadb\"\nhost = \"db\"\nuser = \"u\"\n";
fn my(name: &str) -> HiddenColumn {
    HiddenColumn::parse(name, Engine::Mysql).unwrap()
}

#[test]
fn a_mysql_column_is_named_database_table_column_and_reads_hidden_ignoring_case() {
    assert_eq!(
        state(&ws(MY), "my", "shop", "users", T, "email"),
        AiColumnState::Hideable(my("shop.users.email"))
    );
    let w = ws(&format!(
        "{MY}[connections.my.ai]\nuser = \"ai\"\nhidden = [\"shop.users.EMAIL\"]\n"
    ));
    assert!(matches!(
        state(&w, "my", "shop", "users", T, "email"),
        AiColumnState::Hidden(_)
    ));
    assert_eq!(
        state(&ws(MY), "my", "shop", "v", RelationKind::View, "x"),
        AiColumnState::Refused(AiHideRefusal::NotATable)
    );
}

#[test]
fn mysql_guidance_revokes_the_table_then_grants_the_visible_columns_and_the_marker() {
    let w = ws(&format!(
        "{MY}[connections.my.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.users.email\"]\n"
    ));
    let rel = RelationRef::new("shop", "users");
    assert_eq!(
        ai_guidance(
            &w.connection("my").unwrap(),
            &rel,
            &cols(&["id", "name", "email"])
        )
        .unwrap(),
        "-- change `%` if the AI login has another host\n\
         -- error 1147 on the REVOKE only means there was no table-wide SELECT to revoke\n\
         -- a MariaDB server needs REFERENCES alone: the check refuses any SELECT on the table there\n\
         REVOKE SELECT ON `shop`.`users` FROM `dbento_ai`@`%`;\n\
         GRANT SELECT (`id`, `name`), REFERENCES (`email`) ON `shop`.`users` TO `dbento_ai`@`%`;"
    );
    let w = ws(&format!(
        "{MARIA}[connections.my.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.users.email\"]\n"
    ));
    assert_eq!(
        ai_guidance(&w.connection("my").unwrap(), &rel, &cols(&["id", "email"])).unwrap(),
        "-- change `%` if the AI login has another host\n\
         -- error 1147 on the REVOKE only means there was no table-wide SELECT to revoke\n\
         -- MariaDB hides the whole table: HANDLER reads every column once the login can select any\n\
         -- keep this REFERENCES grant: a MariaDB login with no grant on the database cannot connect to it\n\
         REVOKE SELECT ON `shop`.`users` FROM `dbento_ai`@`%`;\n\
         GRANT REFERENCES (`email`) ON `shop`.`users` TO `dbento_ai`@`%`;"
    );
    let w = ws(&format!("{MY}[connections.my.ai]\nuser = \"dbento_ai\"\n"));
    assert!(
        ai_guidance(&w.connection("my").unwrap(), &rel, &cols(&["id"]))
            .unwrap()
            .ends_with("GRANT SELECT (`id`) ON `shop`.`users` TO `dbento_ai`@`%`;")
    );
    assert_eq!(
        ai_guidance(&ws(MY).connection("my").unwrap(), &rel, &cols(&["id"])),
        None
    );
}

#[test]
fn mysql_guidance_with_every_column_hidden_grants_only_the_markers() {
    let w = ws(&format!(
        "{MY}[connections.my.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.users.id\", \"shop.users.email\"]\n"
    ));
    let sql = ai_guidance(
        &w.connection("my").unwrap(),
        &RelationRef::new("shop", "users"),
        &cols(&["id", "email"]),
    )
    .unwrap();
    assert!(sql.ends_with("REVOKE SELECT ON `shop`.`users` FROM `dbento_ai`@`%`;\nGRANT REFERENCES (`id`, `email`) ON `shop`.`users` TO `dbento_ai`@`%`;"), "{sql}");
    assert!(!sql.contains("SELECT ("), "{sql}");
}

#[test]
fn mysql_guidance_quotes_the_login_as_backtick_identifiers() {
    for (user, login) in [
        (r#"o'brien"#, "`o'brien`@`%`"),
        (r#"ai\\x"#, r"`ai\x`@`%`"),
        (r#"a`b"#, "`a``b`@`%`"),
        (r#"me@there"#, "`me@there`@`%`"),
    ] {
        let w = ws(&format!(
            "{MY}[connections.my.ai]\nuser = \"{user}\"\nhidden = [\"shop.users.email\"]\n"
        ));
        let sql = ai_guidance(
            &w.connection("my").unwrap(),
            &RelationRef::new("shop", "users"),
            &cols(&["id", "email"]),
        )
        .unwrap();
        assert!(sql.starts_with("-- change `%` if"), "{sql}");
        assert!(
            sql.ends_with(&format!(
                "REVOKE SELECT ON `shop`.`users` FROM {login};\nGRANT SELECT (`id`), REFERENCES (`email`) ON `shop`.`users` TO {login};"
            )),
            "{sql}"
        );
    }
}

// The suggested grants must land on the AI account itself whatever the session's sql_mode:
// a backslash in a single-quoted name is an escape in one mode and a literal in another.
#[tokio::test(flavor = "multi_thread")]
async fn mysql_guidance_grants_reach_a_login_named_with_a_quote_a_backslash_and_a_backtick() {
    use mysql_async::prelude::Queryable;

    for (flavor, label) in [
        (dbento_testkit::MyFlavor::Mysql, "mysql"),
        (dbento_testkit::MyFlavor::Mariadb, "mariadb"),
    ] {
        let db = match flavor {
            dbento_testkit::MyFlavor::Mysql => dbento_testkit::mysql_db().await,
            dbento_testkit::MyFlavor::Mariadb => dbento_testkit::mariadb_db().await,
        };
        let run = db.database().trim_start_matches("dbento_t_");
        let user = format!(r"q{run}o'b\x`y");
        // Created and checked through a bound parameter and a default-mode literal, so neither
        // depends on the quoting under test.
        let literal = format!("'{}'@'%'", user.replace('\\', r"\\").replace('\'', "''"));
        let text = format!(
            "dbento = 1\n[connections.my]\nengine = \"{label}\"\nhost = \"db\"\nuser = \"u\"\ndatabase = \"{}\"\n[connections.my.ai]\nuser = \"{}\"\nhidden = [\"{}.t.email\"]\n",
            db.database(),
            user.replace('\\', r"\\"),
            db.database()
        );
        let w =
            Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap();
        let guidance = ai_guidance(
            &w.connection("my").unwrap(),
            &RelationRef::new(db.database(), "t"),
            &cols(&["id", "email"]),
        )
        .unwrap();

        let mut c = db.admin().await;
        c.query_drop("CREATE TABLE t(id INT PRIMARY KEY, email VARCHAR(50))")
            .await
            .unwrap();
        for mode in ["", ",NO_BACKSLASH_ESCAPES,ANSI_QUOTES"] {
            c.query_drop("SET SESSION sql_mode = DEFAULT")
                .await
                .unwrap();
            c.query_drop(format!("DROP USER IF EXISTS {literal}"))
                .await
                .unwrap();
            c.query_drop(format!("CREATE USER {literal}"))
                .await
                .unwrap();
            c.query_drop(format!(
                "SET SESSION sql_mode = CONCAT(@@sql_mode, '{mode}')"
            ))
            .await
            .unwrap();
            for line in guidance.lines().filter(|l| !l.starts_with("--")) {
                match c.query_drop(line).await {
                    Ok(()) => {}
                    Err(mysql_async::Error::Server(e))
                        if e.code == 1147 && line.starts_with("REVOKE") => {}
                    Err(e) => panic!("{label} mode {mode:?}: {line}: {e}"),
                }
            }
            c.query_drop("SET SESSION sql_mode = DEFAULT")
                .await
                .unwrap();
            let granted: Option<u64> = c
                .exec_first(
                    "SELECT COUNT(*) FROM mysql.columns_priv WHERE User = ? AND Db = ? AND Table_name = 't' AND Column_name = 'email'",
                    (&user, db.database()),
                )
                .await
                .unwrap();
            assert_eq!(granted, Some(1), "{label} mode {mode:?}:\n{guidance}");
            let shown: Vec<String> = c.query(format!("SHOW GRANTS FOR {literal}")).await.unwrap();
            assert!(
                shown.iter().any(|g| g.contains("REFERENCES (`email`)")),
                "{label} mode {mode:?}: {shown:?}"
            );
        }
        c.query_drop(format!("DROP USER IF EXISTS {literal}"))
            .await
            .unwrap();
        c.disconnect().await.unwrap();
    }
}

const MS: &str =
    "[connections.ms]\nengine = \"mssql\"\nhost = \"db\"\ndatabase = \"shop\"\nuser = \"u\"\n";

#[test]
fn a_sql_server_column_is_named_like_postgres_and_matched_ignoring_case() {
    assert_eq!(
        state(&ws(MS), "ms", "dbo", "users", T, "email"),
        AiColumnState::Hideable(HiddenColumn::parse("dbo.users.email", Engine::Mssql).unwrap())
    );
    let w = ws(&format!(
        "{MS}[connections.ms.ai]\nuser = \"dbento_ai\"\nhidden = [\"dbo.users.email\"]\n"
    ));
    assert_eq!(
        state(&w, "ms", "DBO", "Users", T, "EMAIL"),
        AiColumnState::Hidden(HiddenColumn::new(
            None,
            Some("DBO".into()),
            "Users",
            "EMAIL"
        ))
    );
}

#[test]
fn sql_server_guidance_revokes_the_table_grants_the_rest_and_denies_the_hidden() {
    let w = ws(&format!(
        "{MS}[connections.ms.ai]\nuser = \"dbento ai\"\nhidden = [\"dbo.users.email\"]\n"
    ));
    let conn = w.connection("ms").unwrap();
    let rel = RelationRef::new("dbo", "users");
    assert_eq!(
        ai_guidance(&conn, &rel, &cols(&["id", "EMAIL", "x]y"])).unwrap(),
        "REVOKE SELECT ON OBJECT::[dbo].[users] FROM [dbento ai];\n\
         GRANT SELECT ON OBJECT::[dbo].[users] ([id], [x]]y]) TO [dbento ai];\n\
         DENY SELECT ON OBJECT::[dbo].[users] ([EMAIL]) TO [dbento ai];\n\
         -- a later table-wide GRANT SELECT undoes this DENY, so run the DENY again after one"
    );
    assert_eq!(
        ai_guidance(&conn, &rel, &cols(&["email"])).unwrap(),
        "REVOKE SELECT ON OBJECT::[dbo].[users] FROM [dbento ai];\n\
         DENY SELECT ON OBJECT::[dbo].[users] ([email]) TO [dbento ai];\n\
         -- a later table-wide GRANT SELECT undoes this DENY, so run the DENY again after one\n\
         GRANT VIEW DEFINITION ON OBJECT::[dbo].[users] TO [dbento ai];"
    );
    assert_eq!(
        ai_guidance(&conn, &RelationRef::new("dbo", "orders"), &cols(&["id"])).unwrap(),
        "REVOKE SELECT ON OBJECT::[dbo].[orders] FROM [dbento ai];\n\
         GRANT SELECT ON OBJECT::[dbo].[orders] ([id]) TO [dbento ai];"
    );
    let parent = ws(
        "[connections.ms]\nengine = \"mssql\"\nhost = \"db\"\nuser = \"u\"\ndatabases = [\"shop\"]\n[connections.ms.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.dbo.users.email\"]\n",
    );
    let g = ai_guidance(
        &parent.connection("ms/shop").unwrap(),
        &rel,
        &cols(&["id", "email"]),
    )
    .unwrap();
    assert!(
        g.starts_with("USE [shop];\n")
            && g.contains("DENY SELECT ON OBJECT::[dbo].[users] ([email])"),
        "{g}"
    );
    assert_eq!(
        ai_guidance(&ws(MS).connection("ms").unwrap(), &rel, &cols(&["id"])),
        None
    );
}
