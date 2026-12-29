use crate::support;
use crate::support::{LONG, label_of, opened, present, wait_real};
use dbento_app::query_tab::connection_chip_text;
use dbento_app::query_tab::{
    READ_ONLY_MONGO_BEST_EFFORT_TOOLTIP, READ_ONLY_MONGO_READER_TOOLTIP,
    READ_ONLY_MONGO_UNCONNECTED_TOOLTIP, READ_ONLY_MSSQL_BEST_EFFORT_TOOLTIP,
    READ_ONLY_MSSQL_READER_TOOLTIP, READ_ONLY_MYSQL_BEST_EFFORT_TOOLTIP,
    READ_ONLY_MYSQL_DATABASE_TOOLTIP, READ_ONLY_MYSQL_TOOLTIP, READ_ONLY_PG_TOOLTIP,
    READ_ONLY_REDIS_ACL_TOOLTIP, READ_ONLY_REDIS_BEST_EFFORT_TOOLTIP,
    READ_ONLY_REDIS_UNCONNECTED_TOOLTIP, READ_ONLY_SQLITE_TOOLTIP,
    READ_ONLY_SURREAL_BEST_EFFORT_TOOLTIP, READ_ONLY_SURREAL_UNCONNECTED_TOOLTIP,
    READ_ONLY_SURREAL_VIEWER_TOOLTIP, commit_ask, confirm_explanation, confirm_title,
    editor_language, prompt_language, read_only_badge_text, read_only_tooltip,
    read_only_tooltip_of, unguarded_ask,
};
use dbento_app::result_body::{ErrorView, code_label};
use dbento_core::{Engine, Unguarded};
use dbento_core::{ReadOnlyEnforcement, read_only_residual};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, px};
const T: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3);";

fn answer(cx: &mut TestAppContext, o: &support::Opened, id: &'static str) {
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    cx.update_window(o.win, |_, w, cx| w.click(id, cx)).unwrap();
    o.idle(cx);
}
#[gpui_kit::test]
fn clicking_a_connection_opens_its_tab(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert_eq!(
        label_of(cx, o.win, ("tab-connection", 0usize)).as_deref(),
        Some("lite")
    );
    for id in ["tab-bar", "editor", "run", "run-split", "result-grid"] {
        assert!(present(cx, o.win, id), "{id}");
    }
    assert!(!present(cx, o.win, "cancel"));
    assert!(!present(cx, o.win, "production-band") && !present(cx, o.win, "read-only-badge"));
}
#[gpui_kit::test]
fn run_executes_the_editor_text(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT x FROM t ORDER BY x");
    o.idle(cx);
    assert_eq!(label_of(cx, o.win, "cell-2-0").as_deref(), Some("3"));
}
#[gpui_kit::test]
fn an_unguarded_update_asks_and_skip_runs_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "UPDATE t SET x = 0");
    answer(cx, &o, "confirm-skip");
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x = 0"), 0);
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("skipped")
    );
}
#[gpui_kit::test]
fn confirm_run_executes_it(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "UPDATE t SET x = 0");
    answer(cx, &o, "confirm-run");
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x = 0"), 3);
}
#[gpui_kit::test]
fn red_shows_the_band_the_tab_tag_and_read_only_the_badge(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"\nread_only = true", 0);
    assert!(present(cx, o.win, "production-band"));
    assert_eq!(label_of(cx, o.win, "tab-accent").as_deref(), Some("red"));
    assert!(
        !present(cx, o.win, ("tab-color", 0usize)),
        "only the top line carries the color, so a dot on a tab means unsaved"
    );
    assert_eq!(
        label_of(cx, o.win, "read-only-badge").as_deref(),
        Some(READ_ONLY_SQLITE_TOOLTIP)
    );
}
#[test]
fn the_badge_tooltip_follows_the_engine() {
    assert_eq!(read_only_tooltip(Engine::Postgres), READ_ONLY_PG_TOOLTIP);
    assert_eq!(read_only_tooltip(Engine::Sqlite), READ_ONLY_SQLITE_TOOLTIP);
    assert!(READ_ONLY_PG_TOOLTIP.contains("SET lasts one statement"));
    assert!(
        !READ_ONLY_PG_TOOLTIP.contains('`'),
        "{READ_ONLY_PG_TOOLTIP}"
    );
    assert_eq!(read_only_tooltip(Engine::Mysql), READ_ONLY_MYSQL_TOOLTIP);
    assert!(READ_ONLY_MYSQL_TOOLTIP.contains("only SELECT"));
}
#[gpui_kit::test]
fn cancel_stops_a_long_statement(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, LONG);
    let m = o.model(cx);
    wait_real(cx, "the connection", |cx| {
        m.read_with(cx, |m, _| m.read_only().is_some())
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    cx.update_window(o.win, |_, w, cx| w.click("cancel", cx))
        .unwrap();
    o.idle(cx);
    let text = label_of(cx, o.win, ("statement-result", 0usize)).unwrap();
    assert_eq!(text, "stopped");
}
#[test]
fn the_dialog_names_the_kind_and_the_connection() {
    assert_eq!(
        confirm_title(Unguarded::UpdateWithoutWhere, "prod"),
        "UPDATE without WHERE on 'prod'"
    );
    assert_eq!(
        confirm_title(Unguarded::DeleteWithoutWhere, "prod"),
        "DELETE without WHERE on 'prod'"
    );
    assert_eq!(confirm_title(Unguarded::Drop, "prod"), "DROP on 'prod'");
    assert_eq!(
        confirm_title(Unguarded::Truncate, "prod"),
        "TRUNCATE on 'prod'"
    );
}
#[gpui_kit::test]
fn a_drop_asks_and_skip_keeps_the_table(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "DROP TABLE t");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("It removes the object and everything in it.")
    );
    answer(cx, &o, "confirm-skip");
    assert_eq!(o.fx.count("SELECT count(*) FROM t"), 3);
}
#[gpui_kit::test]
// The Cancel button goes through TabModel::cancel, which skips a statement still asking.
fn cancel_while_asking_skips_the_statement(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "UPDATE t SET x = 0");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update(|cx| tab.update(cx, |t, cx| t.cancel(cx)));
    o.idle(cx);
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x = 0"), 0);
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("skipped")
    );
    assert!(
        !present(cx, o.win, "confirm-dialog"),
        "the dialog stayed open"
    );
}
// Skip is both the default and the cancel choice, so neither key can run an unguarded write.
fn a_key_answers_skip(cx: &mut TestAppContext, key: &str) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "UPDATE t SET x = 0");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    cx.update_window(o.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    o.idle(cx);
    assert_eq!(
        o.fx.count("SELECT count(*) FROM t WHERE x = 0"),
        0,
        "the declined update changed no row"
    );
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("skipped"),
        "the declined statement shows as skipped"
    );
}
#[gpui_kit::test]
fn escape_answers_skip(cx: &mut TestAppContext) {
    a_key_answers_skip(cx, "escape");
}
#[gpui_kit::test]
fn enter_answers_skip(cx: &mut TestAppContext) {
    a_key_answers_skip(cx, "enter");
}
#[gpui_kit::test]
fn a_statement_waiting_on_its_question_says_so(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "UPDATE t SET x = 0");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("waiting for confirmation")
    );
    answer(cx, &o, "confirm-skip");
}
#[gpui_kit::test]
fn a_red_folder_makes_its_connection_production_and_tints_tab_and_toolbar(cx: &mut TestAppContext) {
    let o = opened(
        cx,
        T,
        "folder = \"Prod/EU\"\n[folders.\"Prod\"]\ncolor = \"red\"",
        0,
    );
    assert!(present(cx, o.win, "production-band"));
    assert_eq!(label_of(cx, o.win, "query-toolbar").as_deref(), Some("red"));
    assert_eq!(label_of(cx, o.win, "tab-accent").as_deref(), Some("red"));
}
#[gpui_kit::test]
fn an_untagged_connection_has_an_unlabelled_toolbar(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert!(present(cx, o.win, "query-toolbar"));
    assert_eq!(label_of(cx, o.win, "query-toolbar"), None);
    assert!(!present(cx, o.win, "tab-accent"));
}
#[gpui_kit::test]
fn production_is_a_chip_in_a_40_px_toolbar_not_a_band(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"", 0);
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let (bar, chip) = (
            w.find("query-toolbar").bounds(),
            w.find("production-band").bounds(),
        );
        assert_eq!(bar.size.height, px(40.));
        assert_eq!(chip.size.height, px(22.));
        assert!(
            bar.contains(&chip.origin) && chip.bottom() <= bar.bottom(),
            "{chip:?} in {bar:?}"
        );
    })
    .unwrap();
    assert_eq!(
        label_of(cx, o.win, "production-band").as_deref(),
        Some("production")
    );
}
#[gpui_kit::test]
fn the_run_summary_counts_statements_after_a_run(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert!(!present(cx, o.win, "run-summary"));
    o.run(cx, "SELECT 1; SELECT 2");
    o.idle(cx);
    assert_eq!(
        label_of(cx, o.win, "run-summary").as_deref(),
        Some("2 statements")
    );
    o.run(cx, "SELECT 1");
    o.idle(cx);
    assert_eq!(
        label_of(cx, o.win, "run-summary").as_deref(),
        Some("1 statement")
    );
}

#[gpui_kit::test]
fn stop_appearing_does_not_move_its_neighbours(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let spots = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            ["query-save", "row-limit"].map(|id| w.find(id).bounds())
        })
        .unwrap()
    };
    let idle = spots(cx);
    o.run(cx, LONG);
    wait_real(cx, "the Stop button", |cx| present(cx, o.win, "cancel"));
    assert_eq!(spots(cx), idle);
    cx.update_window(o.win, |_, w, cx| w.click("cancel", cx))
        .unwrap();
    o.idle(cx);
}

fn ms_workspace() -> (tempfile::TempDir, dbento_core::Workspace) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n\n[connections.ms]\nengine = \"mssql\"\nhost = \"db.example\"\n\
         database = \"shop\"\nuser = \"sa\"\nread_only = true\n\n[connections.rr]\n\
         engine = \"mssql\"\nhost = \"db.example\"\nuser = \"sa\"\nread_only = true\n\
         read_only_user = \"dbento_reader\"\n",
    )
    .unwrap();
    let ws = dbento_core::Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

#[test]
fn the_sql_server_badge_names_its_enforcement_level() {
    let (_dir, ws) = ms_workspace();
    assert_eq!(
        read_only_tooltip_of(ws.declared("ms").unwrap()),
        READ_ONLY_MSSQL_BEST_EFFORT_TOOLTIP
    );
    assert_eq!(
        read_only_tooltip_of(ws.declared("rr").unwrap()),
        READ_ONLY_MSSQL_READER_TOOLTIP
    );
    assert_eq!(
        READ_ONLY_MSSQL_READER_TOOLTIP,
        "Read-only: runs as the read_only_user principal, so SQL Server refuses writes. \
         Procedures granted to public can still write."
    );
    assert_eq!(
        READ_ONLY_MSSQL_BEST_EFFORT_TOOLTIP,
        "Read-only is best effort: each batch is fenced in a rolled-back transaction and \
         parseable writes are refused, but a hidden commit can get past it. Set \
         read_only_user for enforcement."
    );
}

#[test]
fn the_sql_server_chip_names_its_database_and_its_errors_their_number() {
    let (_dir, ws) = ms_workspace();
    assert_eq!(
        connection_chip_text(ws.declared("ms").unwrap()),
        "ms \u{b7} mssql \u{b7} shop"
    );
    assert_eq!(
        connection_chip_text(ws.declared("rr").unwrap()),
        "rr \u{b7} mssql \u{b7} sa@db.example:1433"
    );
    let v = ErrorView {
        message: "Invalid object name 'nope'.".into(),
        code: Some("208".into()),
        sqlstate: None,
        detail: None,
        hint: None,
        position: None,
        sql: "SELECT * FROM nope".into(),
    };
    assert_eq!(
        code_label(Some(Engine::Mssql), &v).as_deref(),
        Some("error 208")
    );
}

fn sr_workspace() -> (tempfile::TempDir, dbento_core::Workspace) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n\n[connections.sr]\nengine = \"surrealdb\"\nhost = \"db.example\"\n\
         namespace = \"app\"\ndatabase = \"main\"\nread_only = true\n",
    )
    .unwrap();
    let ws = dbento_core::Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

#[test]
fn the_surrealdb_badge_names_the_session_s_level_and_what_the_fence_cannot_undo() {
    let (_dir, ws) = sr_workspace();
    let c = ws.declared("sr").unwrap();
    let residual = read_only_residual(Engine::Surrealdb).unwrap();
    for (level, head) in [
        (
            Some(ReadOnlyEnforcement::Database),
            READ_ONLY_SURREAL_VIEWER_TOOLTIP,
        ),
        (
            Some(ReadOnlyEnforcement::BestEffort),
            READ_ONLY_SURREAL_BEST_EFFORT_TOOLTIP,
        ),
        (None, READ_ONLY_SURREAL_UNCONNECTED_TOOLTIP),
    ] {
        assert_eq!(read_only_badge_text(c, level), format!("{head} {residual}"));
    }
    assert_eq!(
        READ_ONLY_SURREAL_VIEWER_TOOLTIP,
        "Read-only: this VIEWER login cannot write, and Dbento runs each statement in a \
         transaction it cancels."
    );
    assert_eq!(
        READ_ONLY_SURREAL_BEST_EFFORT_TOOLTIP,
        "Read-only is best effort: Dbento runs each statement in a transaction it cancels and \
         refuses the writes it can see. Use a VIEWER login for enforcement."
    );
    let (_ms_dir, ms) = ms_workspace();
    assert_eq!(
        read_only_badge_text(
            ms.declared("ms").unwrap(),
            Some(ReadOnlyEnforcement::Database)
        ),
        READ_ONLY_MSSQL_BEST_EFFORT_TOOLTIP,
        "other engines read their config"
    );
}

#[test]
fn the_surrealdb_chip_names_namespace_and_database_and_its_errors_their_code() {
    let (_dir, ws) = sr_workspace();
    assert_eq!(
        connection_chip_text(ws.declared("sr").unwrap()),
        "sr \u{b7} surrealdb \u{b7} app/main"
    );
    let view = |code: &str| ErrorView {
        message: "The table 'nope' does not exist".into(),
        code: Some(code.into()),
        sqlstate: None,
        detail: None,
        hint: None,
        position: None,
        sql: "SELECT * FROM nope".into(),
    };
    assert_eq!(code_label(Some(Engine::Surrealdb), &view("0")), None);
    assert_eq!(
        code_label(Some(Engine::Surrealdb), &view("-32000")).as_deref(),
        Some("error -32000")
    );
}

#[test]
fn surrealql_is_not_highlighted_as_sql() {
    assert_eq!(editor_language(Engine::Surrealdb), "text");
    assert_eq!(editor_language(Engine::Mongodb), "javascript");
    for e in [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Mssql,
    ] {
        assert_eq!(editor_language(e), "sql", "{e:?}");
    }
}

#[test]
fn the_confirm_prompt_highlights_as_the_editor_does() {
    for e in [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Surrealdb,
        Engine::Mongodb,
        Engine::Redis,
        Engine::Dynamodb,
    ] {
        assert_eq!(prompt_language(e), editor_language(e), "{e:?}");
    }
}

#[test]
fn the_mongodb_shell_grammar_is_built_in() {
    use gpui_kit::component::highlighter::LanguageRegistry;
    let registry = LanguageRegistry::singleton();
    assert!(
        registry
            .language(editor_language(Engine::Mongodb))
            .is_some()
    );
    assert!(
        registry
            .language(editor_language(Engine::Postgres))
            .is_some()
    );
}

#[test]
fn empty_filter_kinds_explain_what_they_change() {
    assert_eq!(
        confirm_explanation(Some(Unguarded::UpdateAllDocuments)),
        "Its filter is empty, so it changes every document in the collection."
    );
    assert_eq!(
        confirm_explanation(Some(Unguarded::DeleteAllDocuments)),
        "Its filter is empty, so it deletes every document in the collection."
    );
    assert_eq!(
        confirm_title(Unguarded::DeleteAllDocuments, "shop"),
        "deleteMany with an empty filter on 'shop'"
    );
}

#[test]
fn the_mysql_badge_names_the_session_s_level() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n\n[connections.my]\nengine = \"mysql\"\nhost = \"db.example\"\n\
         user = \"u\"\nread_only = true\n",
    )
    .unwrap();
    let ws = dbento_core::Workspace::open(dir.path()).unwrap();
    let c = ws.declared("my").unwrap();
    let database = Some(ReadOnlyEnforcement::Database);
    let best = Some(ReadOnlyEnforcement::BestEffort);
    assert_eq!(read_only_badge_text(c, None), READ_ONLY_MYSQL_TOOLTIP);
    assert_eq!(
        read_only_badge_text(c, database),
        READ_ONLY_MYSQL_DATABASE_TOOLTIP
    );
    assert_eq!(
        read_only_badge_text(c, best),
        READ_ONLY_MYSQL_BEST_EFFORT_TOOLTIP
    );
    assert!(READ_ONLY_MYSQL_TOOLTIP.contains("shows once connected"));
    assert!(READ_ONLY_MYSQL_DATABASE_TOOLTIP.contains("GET_LOCK"));
    assert!(READ_ONLY_MYSQL_BEST_EFFORT_TOOLTIP.starts_with("Read-only is best effort"));
    for text in [
        READ_ONLY_MYSQL_TOOLTIP,
        READ_ONLY_MYSQL_DATABASE_TOOLTIP,
        READ_ONLY_MYSQL_BEST_EFFORT_TOOLTIP,
    ] {
        assert!(text.contains("only SELECT"), "{text}");
    }
}

#[test]
fn a_mongodb_badge_names_the_level_its_users_privileges_give() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.mg]\nengine = \"mongodb\"\nuri = \"mongodb://reader@h/app\"\n\
         secret = { env = \"DBENTO_SECRET_X\" }\nread_only = true\n",
    )
    .unwrap();
    let ws = dbento_core::Workspace::open(dir.path()).unwrap();
    let c = ws.declared("mg").unwrap();
    let text = |level| read_only_badge_text(c, level);
    assert_eq!(
        text(Some(ReadOnlyEnforcement::Database)),
        READ_ONLY_MONGO_READER_TOOLTIP
    );
    assert_eq!(
        text(Some(ReadOnlyEnforcement::BestEffort)),
        READ_ONLY_MONGO_BEST_EFFORT_TOOLTIP
    );
    assert_eq!(text(None), READ_ONLY_MONGO_UNCONNECTED_TOOLTIP);
}

#[test]
fn a_redis_badge_names_the_level_its_acl_gives_and_the_residual() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.rd]\nengine = \"redis\"\nhost = \"h\"\n\
         secret = { env = \"DBENTO_SECRET_X\" }\nread_only = true\n",
    )
    .unwrap();
    let ws = dbento_core::Workspace::open(dir.path()).unwrap();
    let c = ws.declared("rd").unwrap();
    let residual = read_only_residual(Engine::Redis).expect("Redis states a residual");
    let text = |level| read_only_badge_text(c, level);
    assert_eq!(
        text(Some(ReadOnlyEnforcement::Database)),
        format!("{READ_ONLY_REDIS_ACL_TOOLTIP} {residual}")
    );
    assert_eq!(
        text(Some(ReadOnlyEnforcement::BestEffort)),
        format!("{READ_ONLY_REDIS_BEST_EFFORT_TOOLTIP} {residual}")
    );
    assert_eq!(
        text(None),
        format!("{READ_ONLY_REDIS_UNCONNECTED_TOOLTIP} {residual}")
    );
    assert!(READ_ONLY_REDIS_BEST_EFFORT_TOOLTIP.contains("dbento_ro"));
}

#[test]
fn a_flush_names_the_one_command_it_runs() {
    let flush = |sql| {
        let a = unguarded_ask(
            Some(Unguarded::FlushKeys),
            None,
            false,
            Engine::Redis,
            "cache",
            sql,
        );
        (a.title.to_string(), a.detail.unwrap().to_string())
    };
    assert_eq!(
        flush("FLUSHDB"),
        (
            "FLUSHDB on 'cache'".to_owned(),
            "It deletes every key in this database.".to_owned()
        )
    );
    assert_eq!(
        flush("flushall async"),
        (
            "FLUSHALL on 'cache'".to_owned(),
            "It deletes every key in every database on the server.".to_owned()
        )
    );
}

#[test]
fn a_surrealdb_prompt_speaks_of_records() {
    let detail = |kind| {
        unguarded_ask(
            Some(kind),
            None,
            false,
            Engine::Surrealdb,
            "s",
            "DELETE person",
        )
        .detail
        .unwrap()
        .to_string()
    };
    assert_eq!(
        detail(Unguarded::DeleteWithoutWhere),
        "It has no WHERE clause, so it deletes every record."
    );
    assert_eq!(
        detail(Unguarded::UpdateWithoutWhere),
        "It has no WHERE clause, so it changes every record."
    );
}

#[gpui_kit::test]
fn a_key_tab_offers_no_run_or_save(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    for id in ["run", "run-all", "query-save"] {
        assert!(present(cx, o.win, id), "a query tab shows {id}");
    }
    cx.update_window(o.win, |_, w, cx| {
        o.shell
            .update(cx, |s, cx| s.open_key("lite", 0, b"k".to_vec(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    for id in ["run", "run-all", "query-save"] {
        assert!(!present(cx, o.win, id), "a key tab hides {id}");
    }
}

#[test]
fn redis_command_lines_are_highlighted_as_shell() {
    use gpui_kit::component::highlighter::LanguageRegistry;
    assert_eq!(editor_language(Engine::Redis), "bash");
    assert!(
        LanguageRegistry::singleton()
            .language(editor_language(Engine::Redis))
            .is_some()
    );
}

#[gpui_kit::test]
fn run_all_on_production_runs_every_write_after_one_question(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"", 0);
    o.run(
        cx,
        "UPDATE t SET x = 7 WHERE x = 1; UPDATE t SET x = 8 WHERE x = 2",
    );
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-run-all"));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("UPDATE may change data. Run it?")
    );
    answer(cx, &o, "confirm-run-all");
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x IN (7, 8)"), 2);
}
#[gpui_kit::test]
fn run_all_on_an_unguarded_production_write_runs_the_rest_without_asking(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"", 0);
    o.run(cx, "UPDATE t SET x = 9; UPDATE t SET x = 5 WHERE x = 9");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-run-all"));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("It has no WHERE clause, so it changes every row. This runs on production.")
    );
    answer(cx, &o, "confirm-run-all");
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x = 5"), 3);
}

#[gpui_kit::test]
fn cancel_on_production_runs_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"", 0);
    o.run(cx, "UPDATE t SET x = 7 WHERE x = 1");
    answer(cx, &o, "confirm-skip");
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x = 7"), 0);
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("skipped")
    );
}

#[test]
fn the_commit_question_offers_cancel_and_run_anyway_only() {
    let a = commit_ask(
        2,
        None,
        false,
        Engine::Mysql,
        "my",
        "ALTER TABLE t ADD y INT",
    );
    assert_eq!(
        a.title.to_string(),
        "This commits the open transaction on 'my'"
    );
    assert_eq!(
        a.detail.as_ref().unwrap().to_string(),
        dbento_app::txn::commits_text(2)
    );
    let ids: Vec<&str> = a.choices.iter().map(|c| c.id).collect();
    assert_eq!(ids, ["confirm-skip", "confirm-run"]);
    assert_eq!(a.choices[1].label.to_string(), "Run anyway");
    assert!(a.choices[1].danger && !a.choices[0].danger);
    let prod = commit_ask(1, None, true, Engine::Mysql, "my", "CREATE TABLE u (x INT)");
    assert_eq!(
        prod.detail.unwrap().to_string(),
        format!(
            "{} This runs on production.",
            dbento_app::txn::commits_text(1)
        )
    );
}

#[test]
fn an_unguarded_statement_that_also_commits_keeps_both_explanations() {
    let a = commit_ask(
        1,
        Some(Unguarded::Drop),
        false,
        Engine::Mysql,
        "my",
        "DROP TABLE t",
    );
    assert_eq!(a.title.to_string(), confirm_title(Unguarded::Drop, "my"));
    assert_eq!(
        a.detail.unwrap().to_string(),
        format!(
            "{} {}",
            dbento_app::txn::commits_text(1),
            confirm_explanation(Some(Unguarded::Drop))
        )
    );
    let ids: Vec<&str> = a.choices.iter().map(|c| c.id).collect();
    assert_eq!(ids, ["confirm-skip", "confirm-run"]);
}

// Hands the open tab's model a NeedsConfirm for its current run, as the runner would.
fn needs_confirm(cx: &mut TestAppContext, o: &support::Opened, analyze: bool, commits: u64) {
    let model = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    model.update(cx, |m, cx| {
        m.apply(dbento_app::runner::Event::NeedsConfirm {
            run_id: m.run_id(),
            stmt: 0,
            sql: "ALTER TABLE t ADD y INT".into(),
            kinds: Vec::new(),
            analyze,
            write: None,
            commits_open: Some(commits),
        });
        cx.notify();
    });
}

#[gpui_kit::test]
fn a_statement_that_commits_the_open_transaction_asks_the_commit_question(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    needs_confirm(cx, &o, false, 2);
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail"),
        Some(dbento_app::txn::commits_text(2))
    );
    assert!(present(cx, o.win, "confirm-run"));
    assert!(!present(cx, o.win, "confirm-run-all"));
}

#[gpui_kit::test]
fn an_analyze_question_wins_over_the_commit_question(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    needs_confirm(cx, &o, true, 2);
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    let detail = label_of(cx, o.win, "confirm-detail").unwrap();
    assert!(
        detail.starts_with("ANALYZE executes the statement"),
        "{detail}"
    );
}
