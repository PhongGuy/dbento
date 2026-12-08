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
fn only_postgres_and_sqlite_tables_in_reach_can_be_hidden() {
    for body in [
        "[connections.c]\nengine = \"mssql\"\nhost = \"h\"\nuser = \"u\"\n",
        "[connections.c]\nengine = \"duckdb\"\npath = \"x.duckdb\"\n",
    ] {
        assert_eq!(
            state(&ws(body), "c", "s", "t", T, "x"),
            AiColumnState::Refused(AiHideRefusal::Unsupported),
            "{body}"
        );
    }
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
        "-- change '%' if the AI login has another host\n\
         -- error 1147 on the REVOKE only means there was no table-wide SELECT to revoke\n\
         -- a MariaDB server needs REFERENCES alone: the check refuses any SELECT on the table there\n\
         REVOKE SELECT ON `shop`.`users` FROM 'dbento_ai'@'%';\n\
         GRANT SELECT (`id`, `name`), REFERENCES (`email`) ON `shop`.`users` TO 'dbento_ai'@'%';"
    );
    let w = ws(&format!(
        "{MARIA}[connections.my.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.users.email\"]\n"
    ));
    assert_eq!(
        ai_guidance(&w.connection("my").unwrap(), &rel, &cols(&["id", "email"])).unwrap(),
        "-- change '%' if the AI login has another host\n\
         -- error 1147 on the REVOKE only means there was no table-wide SELECT to revoke\n\
         -- MariaDB hides the whole table: HANDLER reads every column once the login can select any\n\
         -- keep this REFERENCES grant: a MariaDB login with no grant on the database cannot connect to it\n\
         REVOKE SELECT ON `shop`.`users` FROM 'dbento_ai'@'%';\n\
         GRANT REFERENCES (`email`) ON `shop`.`users` TO 'dbento_ai'@'%';"
    );
    let w = ws(&format!("{MY}[connections.my.ai]\nuser = \"dbento_ai\"\n"));
    assert!(
        ai_guidance(&w.connection("my").unwrap(), &rel, &cols(&["id"]))
            .unwrap()
            .ends_with("GRANT SELECT (`id`) ON `shop`.`users` TO 'dbento_ai'@'%';")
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
    assert!(sql.ends_with("REVOKE SELECT ON `shop`.`users` FROM 'dbento_ai'@'%';\nGRANT REFERENCES (`id`, `email`) ON `shop`.`users` TO 'dbento_ai'@'%';"), "{sql}");
    assert!(!sql.contains("SELECT ("), "{sql}");
}
