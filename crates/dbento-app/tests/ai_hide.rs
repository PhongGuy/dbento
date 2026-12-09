//! Hide from AI on a tree column: the menu item per state, the written table, the badge, the guidance.
use crate::support::{self, click_id, label_of, launched, present, started, wait_real};
use dbento_app::explorer::part_id;
use dbento_app::schema_tree::ai_entry;
use dbento_core::{AiColumnState, AiHideRefusal, Engine, HiddenColumn, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, email TEXT);";
const V: &str =
    "CREATE TABLE t(id INTEGER PRIMARY KEY, email TEXT); CREATE VIEW v AS SELECT email FROM t;";
const PG: &str =
    "engine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n";

fn rows_in(cx: &mut TestAppContext, win: AnyWindowHandle) -> Vec<String> {
    (0usize..)
        .map_while(|i| label_of(cx, win, ("tree-row", i)))
        .collect()
}
fn rows(cx: &mut TestAppContext, o: &support::Opened) -> Vec<String> {
    rows_in(cx, o.win)
}
fn row_of(cx: &mut TestAppContext, o: &support::Opened, aria: &str) -> usize {
    rows(cx, o)
        .iter()
        .position(|r| r == aria)
        .unwrap_or_else(|| panic!("no {aria}"))
}
/// `lite` expanded down to `rel`'s columns, waiting for `column`.
fn columns_of(cx: &mut TestAppContext, setup: &str, rel: &str, column: &str) -> support::Opened {
    let o = launched(cx, setup, "");
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    let rel_row = format!("lite.main.{rel}");
    wait_real(cx, "the relation", |cx| rows(cx, &o).contains(&rel_row));
    let r = row_of(cx, &o, &rel_row);
    click_id(cx, o.win, ("tree-toggle", r));
    let col_row = format!("{rel_row}.{column}");
    wait_real(cx, "the columns", |cx| rows(cx, &o).contains(&col_row));
    o
}
fn right(cx: &mut TestAppContext, o: &support::Opened, row: usize) {
    cx.update_window(o.win, |_, w, cx| w.right_click(("tree-row", row), cx))
        .unwrap();
    cx.run_until_parked();
}

#[test]
fn the_entry_follows_the_column_state() {
    let c = HiddenColumn::parse("t.email", Engine::Sqlite).unwrap();
    assert_eq!(
        ai_entry(&AiColumnState::Hideable(c.clone())).unwrap().id,
        "tree-menu-hide-ai",
        "a hideable column offers Hide"
    );
    assert_eq!(
        ai_entry(&AiColumnState::Hidden(c)).unwrap().id,
        "tree-menu-unhide-ai",
        "a hidden column offers Unhide"
    );
    for r in [
        AiHideRefusal::Unsupported,
        AiHideRefusal::NotATable,
        AiHideRefusal::ClientCertificate,
        AiHideRefusal::NotMainSchema,
    ] {
        assert!(
            ai_entry(&AiColumnState::Refused(r)).is_none(),
            "{r:?} offers nothing"
        );
    }
}

#[gpui_kit::test]
fn hide_then_unhide_a_sqlite_column(cx: &mut TestAppContext) {
    let o = columns_of(cx, T, "t", "email");
    let email = row_of(cx, &o, "lite.main.t.email");
    assert!(
        !present(cx, o.win, ("tree-ai-hidden", email)),
        "no badge before hiding"
    );
    right(cx, &o, email);
    click_id(cx, o.win, "tree-menu-hide-ai");
    wait_real(cx, "the note", |cx| present(cx, o.win, "ai-guidance-close"));
    assert!(
        !present(cx, o.win, "ai-guidance-copy"),
        "SQLite has no grants to run"
    );
    click_id(cx, o.win, "ai-guidance-close");
    let toml = || std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    assert!(
        toml().contains("[connections.lite.ai]\nhidden = [\"t.email\"]\n"),
        "{}",
        toml()
    );
    let email = row_of(cx, &o, "lite.main.t.email");
    wait_real(cx, "the badge", |cx| {
        present(cx, o.win, ("tree-ai-hidden", email))
    });
    right(cx, &o, email);
    assert!(
        !present(cx, o.win, "tree-menu-hide-ai"),
        "a hidden column offers no Hide"
    );
    click_id(cx, o.win, "tree-menu-unhide-ai");
    wait_real(cx, "the table gone", |_| {
        !toml().contains("[connections.lite.ai]")
    });
    let email = row_of(cx, &o, "lite.main.t.email");
    wait_real(cx, "no badge", |cx| {
        !present(cx, o.win, ("tree-ai-hidden", email))
    });
}

#[gpui_kit::test]
fn a_view_column_offers_no_hide(cx: &mut TestAppContext) {
    let o = columns_of(cx, V, "v", "email");
    let email = row_of(cx, &o, "lite.main.v.email");
    right(cx, &o, email);
    assert!(
        present(cx, o.win, "tree-menu-copy-name"),
        "the column's menu opened"
    );
    assert!(
        !present(cx, o.win, "tree-menu-hide-ai"),
        "a view's column cannot be hidden"
    );
}

#[gpui_kit::test]
fn a_postgres_hide_asks_for_the_ai_login_then_shows_the_grants(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let shell = o.shell.clone();
    let rel = RelationRef::new("public", "t");
    let col = HiddenColumn::parse("public.t.email", Engine::Postgres).unwrap();
    let columns = vec!["id".to_owned(), "email".to_owned()];
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.hide_from_ai("nopg", &rel, col, columns, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the login prompt", |cx| present(cx, o.win, "save-name"));
    cx.update_window(o.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("dbento_ai", cx);
    })
    .unwrap();
    click_id(cx, o.win, "save-ok");
    wait_real(cx, "the grants", |cx| {
        present(cx, o.win, "ai-guidance-copy")
    });
    assert_eq!(
        label_of(cx, o.win, "confirm-sql").as_deref(),
        Some(
            "REVOKE SELECT ON TABLE public.t FROM dbento_ai;\nREVOKE SELECT (email) ON TABLE public.t FROM dbento_ai;\nGRANT SELECT (id) ON TABLE public.t TO dbento_ai;"
        )
    );
    assert!(present(cx, o.win, "ai-guidance-check"), "Check now offered");
    let toml = std::fs::read_to_string(o.fx.dir.path().join("dbento.toml")).unwrap();
    assert!(
        toml.contains(
            "[connections.nopg.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.t.email\"]\n"
        ),
        "{toml}"
    );
}

#[gpui_kit::test]
fn a_child_database_hide_lands_on_its_parent_with_the_database(cx: &mut TestAppContext) {
    let s = started(
        cx,
        &format!(
            "dbento = 1\n[connections.listed]\n{PG}databases = [\"app\", \"booking\"]\n[connections.listed.ai]\nuser = \"dbento_ai\"\n"
        ),
    );
    let shell = s.shell.clone();
    let rel = RelationRef::new("public", "t");
    let col = HiddenColumn::parse("app.public.t.email", Engine::Postgres).unwrap();
    let columns = vec!["id".to_owned(), "email".to_owned()];
    let (c2, cols2) = (col.clone(), columns.clone());
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.hide_from_ai("listed/app", &rel, col, columns, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the grants", |cx| {
        present(cx, s.win, "ai-guidance-copy")
    });
    let sql = label_of(cx, s.win, "confirm-sql").unwrap_or_default();
    assert!(
        sql.starts_with("-- run in database app\n"),
        "the grants name the child's database: {sql}"
    );
    let toml = || std::fs::read_to_string(s.dir.path().join("dbento.toml")).unwrap();
    assert!(
        toml().contains(
            "[connections.listed.ai]\nuser = \"dbento_ai\"\nhidden = [\"app.public.t.email\"]\n"
        ),
        "{}",
        toml()
    );
    click_id(cx, s.win, "ai-guidance-close");
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.unhide_from_ai("listed/app", &rel, c2, cols2, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the unhide note", |cx| {
        label_of(cx, s.win, "confirm-sql").is_some_and(|sql| !sql.contains("REVOKE SELECT (email)"))
    });
    assert!(!toml().contains("hidden"), "{}", toml());
}

#[gpui_kit::test]
fn a_mysql_hide_asks_for_the_ai_login_then_shows_the_grants(cx: &mut TestAppContext) {
    let s = started(
        cx,
        "dbento = 1\n[connections.my]\nengine = \"mysql\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"shop\"\nuser = \"x\"\n",
    );
    let shell = s.shell.clone();
    let rel = RelationRef::new("shop", "users");
    let col = HiddenColumn::parse("shop.users.email", Engine::Mysql).unwrap();
    let columns = vec!["id".to_owned(), "email".to_owned()];
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.hide_from_ai("my", &rel, col, columns, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the login prompt", |cx| present(cx, s.win, "save-name"));
    cx.update_window(s.win, |_, w, cx| w.input("dbento_ai", cx))
        .unwrap();
    click_id(cx, s.win, "save-ok");
    wait_real(cx, "the grants", |cx| {
        present(cx, s.win, "ai-guidance-copy")
    });
    let sql = label_of(cx, s.win, "confirm-sql").unwrap_or_default();
    assert!(
        sql.ends_with(
            "GRANT SELECT (`id`), REFERENCES (`email`) ON `shop`.`users` TO `dbento_ai`@`%`;"
        ),
        "{sql}"
    );
    let toml = std::fs::read_to_string(s.dir.path().join("dbento.toml")).unwrap();
    assert!(
        toml.contains(
            "[connections.my.ai]\nuser = \"dbento_ai\"\nhidden = [\"shop.users.email\"]\n"
        ),
        "{toml}"
    );
}

#[gpui_kit::test]
fn a_sql_server_hide_asks_for_the_ai_user_then_shows_the_grants(cx: &mut TestAppContext) {
    let s = started(
        cx,
        "dbento = 1\n[connections.ms]\nengine = \"mssql\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"shop\"\nuser = \"x\"\n",
    );
    let shell = s.shell.clone();
    let rel = RelationRef::new("dbo", "users");
    let col = HiddenColumn::parse("dbo.users.email", Engine::Mssql).unwrap();
    let columns = vec!["id".to_owned(), "email".to_owned()];
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.hide_from_ai("ms", &rel, col, columns, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the login prompt", |cx| present(cx, s.win, "save-name"));
    cx.update_window(s.win, |_, w, cx| w.input("dbento_ai", cx))
        .unwrap();
    click_id(cx, s.win, "save-ok");
    wait_real(cx, "the grants", |cx| {
        present(cx, s.win, "ai-guidance-copy")
    });
    assert_eq!(
        label_of(cx, s.win, "confirm-sql").as_deref(),
        Some(
            "REVOKE SELECT ON OBJECT::[dbo].[users] FROM [dbento_ai];\nGRANT SELECT ON OBJECT::[dbo].[users] ([id]) TO [dbento_ai];\nDENY SELECT ON OBJECT::[dbo].[users] ([email]) TO [dbento_ai];\n-- a later table-wide GRANT SELECT undoes this DENY, so run the DENY again after one"
        )
    );
    let toml = std::fs::read_to_string(s.dir.path().join("dbento.toml")).unwrap();
    assert!(
        toml.contains(
            "[connections.ms.ai]\nuser = \"dbento_ai\"\nhidden = [\"dbo.users.email\"]\n"
        ),
        "{toml}"
    );
}
