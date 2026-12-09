//! Writing `[connections.<name>.ai]` through `plan_edit`: hide, unhide, and the forms it keeps.
use crate::edit::ws;
use dbento_core::{ConnectionSpec, Edit, EditError, Engine, HiddenColumn, Workspace, plan_edit};

const BASE: &str = "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n\n[connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";

fn pg(name: &str) -> HiddenColumn {
    HiddenColumn::parse(name, Engine::Postgres).unwrap()
}
fn hide(
    w: &Workspace,
    conn: &str,
    col: HiddenColumn,
    user: Option<&str>,
) -> Result<String, EditError> {
    let edit = Edit::HideFromAi {
        connection: conn.into(),
        column: col,
        user: user.map(Into::into),
    };
    plan_edit(w, &edit).map(|p| p.new_text().to_owned())
}
fn unhide(w: &Workspace, conn: &str, col: HiddenColumn) -> Result<String, EditError> {
    plan_edit(
        w,
        &Edit::UnhideFromAi {
            connection: conn.into(),
            column: col,
        },
    )
    .map(|p| p.new_text().to_owned())
}

#[test]
fn the_first_hide_writes_the_ai_table_under_the_entry() {
    let (_d, w) = ws(BASE);
    assert_eq!(
        hide(&w, "a", pg("public.t.email"), Some("dbento_ai")).unwrap(),
        BASE.replace("user = \"u\"\n", "user = \"u\"\n[connections.a.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.t.email\"]\n")
    );
    assert_eq!(
        hide(
            &w,
            "b",
            HiddenColumn::parse("t.email", Engine::Sqlite).unwrap(),
            None
        )
        .unwrap(),
        format!("{BASE}[connections.b.ai]\nhidden = [\"t.email\"]\n")
    );
}

#[test]
fn postgres_without_an_ai_login_asks_for_one_and_writes_nothing() {
    let (_d, w) = ws(BASE);
    assert_eq!(
        hide(&w, "a", pg("public.t.email"), None),
        Err(EditError::AiLoginNeeded {
            connection: "a".into()
        })
    );
    assert_eq!(
        hide(&w, "zz", pg("public.t.email"), Some("x")),
        Err(EditError::NotFound { name: "zz".into() })
    );
}

#[test]
fn a_hide_appends_in_the_header_dotted_and_inline_forms() {
    let header = "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n# the AI\n[connections.a.ai]\nuser = \"x\"\nhidden = [\"public.t.a\"] # keep\n\n[connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";
    let (_d, w) = ws(header);
    assert_eq!(
        hide(&w, "a", pg("public.t.b"), Some("ignored")).unwrap(),
        header.replace("[\"public.t.a\"]", "[\"public.t.a\", \"public.t.b\"]")
    );
    let dotted = BASE.replace(
        "user = \"u\"\n",
        "user = \"u\"\nai.user = \"x\"\nai.hidden = [\"public.t.a\"]\n",
    );
    let (_d, w) = ws(&dotted);
    assert_eq!(
        hide(&w, "a", pg("public.t.b"), None).unwrap(),
        dotted.replace("[\"public.t.a\"]", "[\"public.t.a\", \"public.t.b\"]")
    );
    let inline = BASE.replace(
        "user = \"u\"\n",
        "user = \"u\"\nai = { user = \"x\", hidden = [\"public.t.a\"] }\n",
    );
    let (_d, w) = ws(&inline);
    assert_eq!(
        hide(&w, "a", pg("public.t.b"), None).unwrap(),
        inline.replace("[\"public.t.a\"]", "[\"public.t.a\", \"public.t.b\"]")
    );
}

#[test]
fn a_one_per_line_array_stays_one_per_line_and_crlf_stays_crlf() {
    let ml = BASE.replace("user = \"u\"\n", "user = \"u\"\n[connections.a.ai]\nuser = \"x\"\nhidden = [\n  \"public.t.a\",\n  \"public.t.b\",\n]\n");
    let (_d, w) = ws(&ml);
    assert_eq!(
        hide(&w, "a", pg("public.t.c"), None).unwrap(),
        ml.replace(
            "  \"public.t.b\",\n",
            "  \"public.t.b\",\n  \"public.t.c\",\n"
        )
    );
    let crlf = BASE.replace('\n', "\r\n");
    let (_d, w) = ws(&crlf);
    let want = BASE.replace(
        "user = \"u\"\n",
        "user = \"u\"\n[connections.a.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.t.email\"]\n",
    );
    assert_eq!(
        hide(&w, "a", pg("public.t.email"), Some("dbento_ai")).unwrap(),
        want.replace('\n', "\r\n")
    );
}

#[test]
fn hiding_a_hidden_column_changes_nothing() {
    let text = BASE.replace(
        "user = \"u\"\n",
        "user = \"u\"\n[connections.a.ai]\nuser = \"x\"\nhidden = [\"public.t.a\"]\n",
    );
    let (_d, w) = ws(&text);
    assert_eq!(hide(&w, "a", pg("public.t.a"), None).unwrap(), text);
}

#[test]
fn unhide_removes_the_entry_then_the_key_then_an_empty_table() {
    let two = BASE.replace("user = \"u\"\n", "user = \"u\"\n[connections.a.ai]\nuser = \"x\"\nhidden = [\"public.t.a\", \"d.public.t.b\"]\n");
    let (_d, w) = ws(&two);
    let one = unhide(&w, "a", pg("public.t.a")).unwrap();
    assert_eq!(
        one,
        two.replace("[\"public.t.a\", \"d.public.t.b\"]", "[\"d.public.t.b\"]")
    );
    let (_d, w) = ws(&one);
    assert_eq!(
        unhide(&w, "a", pg("public.t.b")).unwrap(),
        BASE.replace(
            "user = \"u\"\n",
            "user = \"u\"\n[connections.a.ai]\nuser = \"x\"\n"
        ),
        "the 4-part entry names the connection's own database"
    );
    let lite = format!("{BASE}[connections.b.ai]\nhidden = [\"T.Email\"]\n");
    let (_d, w) = ws(&lite);
    assert_eq!(
        unhide(
            &w,
            "b",
            HiddenColumn::parse("t.email", Engine::Sqlite).unwrap()
        )
        .unwrap(),
        BASE
    );
}

#[test]
fn validation_still_refuses_ai_on_an_engine_without_it() {
    let duck = "dbento = 1\n[connections.m]\nengine = \"duckdb\"\npath = \"x.duckdb\"\n";
    let (_d, w) = ws(duck);
    assert!(matches!(
        hide(&w, "m", pg("d.t.c"), Some("x")),
        Err(EditError::Invalid { .. })
    ));
    let with_ai = format!("{BASE}[connections.b.ai]\nhidden = [\"t.c\"]\n");
    let (_d, w) = ws(&with_ai);
    let mut spec: ConnectionSpec = w.connection_spec("b").unwrap();
    spec.engine = Engine::Duckdb;
    let err = plan_edit(
        &w,
        &Edit::PutConnection {
            previous: Some("b".into()),
            name: "b".into(),
            spec,
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("`ai` is not valid"), "{err}");
}

#[test]
fn unhide_matches_by_the_engine_name_rule_not_by_the_written_text() {
    // A tree-built target reads SQLite names in lower case and a single-database Postgres
    // entry without its database; both must still find the entry the file holds.
    let lite = format!("{BASE}[connections.b.ai]\nhidden = [\"Users.EMAIL\", \"t.keep\"]\n");
    let (_d, w) = ws(&lite);
    assert_eq!(
        unhide(&w, "b", HiddenColumn::new(None, None, "users", "email")).unwrap(),
        format!("{BASE}[connections.b.ai]\nhidden = [\"t.keep\"]\n")
    );
    let ml = BASE.replace("user = \"u\"\n", "user = \"u\"\n[connections.a.ai]\nuser = \"x\"\nhidden = [\n  \"d.public.users.ssn\",\n  \"public.t.keep\",\n]\n");
    let (_d, w) = ws(&ml);
    assert_eq!(
        unhide(&w, "a", pg("public.users.ssn")).unwrap(),
        ml.replace("  \"d.public.users.ssn\",\n", ""),
        "a removed first element of a one-per-line array keeps the layout"
    );
    assert_eq!(
        unhide(&w, "a", pg("public.users.other")).unwrap(),
        ml,
        "no match changes nothing"
    );
}

#[test]
fn a_mysql_hide_needs_a_login_and_matches_the_column_ignoring_case() {
    let my = "dbento = 1\n[connections.m]\nengine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\n";
    let col = |n: &str| HiddenColumn::parse(n, Engine::Mysql).unwrap();
    let (_d, w) = ws(my);
    assert!(matches!(
        hide(&w, "m", col("d.t.c"), None),
        Err(EditError::AiLoginNeeded { .. })
    ));
    let written = hide(&w, "m", col("d.t.c"), Some("x")).unwrap();
    assert_eq!(
        written,
        format!("{my}[connections.m.ai]\nuser = \"x\"\nhidden = [\"d.t.c\"]\n")
    );
    let (_d, w) = ws(&written);
    assert_eq!(hide(&w, "m", col("d.t.C"), None).unwrap(), written);
    assert_eq!(
        unhide(&w, "m", col("d.t.C")).unwrap(),
        format!("{my}[connections.m.ai]\nuser = \"x\"\n")
    );
}

#[test]
fn a_sql_server_hide_needs_a_login_and_matches_ignoring_case() {
    let ms = "dbento = 1\n[connections.m]\nengine = \"mssql\"\nhost = \"h\"\nuser = \"u\"\n";
    let col = |n: &str| HiddenColumn::parse(n, Engine::Mssql).unwrap();
    let (_d, w) = ws(ms);
    assert!(matches!(
        hide(&w, "m", col("dbo.t.c"), None),
        Err(EditError::AiLoginNeeded { .. })
    ));
    let written = hide(&w, "m", col("dbo.t.c"), Some("x")).unwrap();
    assert_eq!(
        written,
        format!("{ms}[connections.m.ai]\nuser = \"x\"\nhidden = [\"dbo.t.c\"]\n")
    );
    let (_d, w) = ws(&written);
    assert_eq!(hide(&w, "m", col("DBO.T.C"), None).unwrap(), written);
    assert_eq!(
        unhide(&w, "m", col("dbo.T.c")).unwrap(),
        format!("{ms}[connections.m.ai]\nuser = \"x\"\n")
    );
}
