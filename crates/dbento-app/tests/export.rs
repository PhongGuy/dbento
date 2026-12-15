//! The results pane exports a result's loaded rows; it never re-runs.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![warn(clippy::wildcard_enum_match_arm)]
mod support;
use dbento_app::export::chosen_path;
use dbento_app::results_pane::ResultsPane;
use dbento_app::tab_model::TabModel;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::path::PathBuf;
use support::{label_of, opened, wait_real};

/// Clicks the strip's Export, picks `format` in the dialog when given, saves, and answers the
/// file dialog with `path`.
fn save_as_format(
    cx: &mut TestAppContext,
    o: &support::Opened,
    format: Option<&'static str>,
    path: PathBuf,
) {
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_new_path(), "the format comes first");
    if let Some(id) = format {
        support::click_id(cx, o.win, id);
    }
    support::click_id(cx, o.win, "export-save");
    cx.run_until_parked();
    cx.simulate_new_path_selection(move |_| Some(path));
}

fn save_as(cx: &mut TestAppContext, o: &support::Opened, path: PathBuf) {
    save_as_format(cx, o, None, path);
}

#[test]
fn a_failed_save_dialog_says_so_and_a_cancelled_one_says_nothing() {
    let picked = PathBuf::from("/w/t.csv");
    assert_eq!(
        chosen_path::<&str, ()>(Ok(Ok(Some(picked.clone())))),
        Ok(Some(picked))
    );
    assert_eq!(chosen_path::<&str, ()>(Ok(Ok(None))), Ok(None));
    assert_eq!(
        chosen_path::<&str, ()>(Err(())),
        Ok(None),
        "a dropped dialog"
    );
    assert_eq!(
        chosen_path::<_, ()>(Ok(Err("portal unavailable"))),
        Err("Export failed: portal unavailable".to_owned())
    );
}

#[gpui_kit::test]
fn the_strip_export_writes_the_loaded_rows_without_a_rerun(cx: &mut TestAppContext) {
    let o = opened(
        cx,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b'), (2, 'a');",
        "",
        0,
    );
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let run_id = o.model(cx).read_with(cx, |m, _| m.run_id());
    let out = o.files.path().join("rows.json");
    let (target, ws) = (out.clone(), o.fx.dir.path().to_path_buf());
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    support::click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |dir| {
        assert_eq!(dir, ws.as_path(), "the dialog opens in the workspace");
        Some(target)
    });
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "[\n  {\"id\": 1, \"name\": \"b\"},\n  {\"id\": 2, \"name\": \"a\"}\n]\n"
    );
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").as_deref() == Some("Exported 2 rows to rows.json")
    });
    assert_eq!(
        o.model(cx).read_with(cx, |m, _| m.run_id()),
        run_id,
        "no re-run"
    );
}

#[gpui_kit::test]
fn exporting_a_parked_result_says_the_rest_was_left_out_and_points_at_whole_result(
    cx: &mut TestAppContext,
) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x, -x AS y FROM r");
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    let out = o.files.path().join("orders.tsv");
    save_as(cx, &o, out.clone());
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").is_some()
    });
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some(
            "Exported the 1,000 loaded rows to orders.tsv; the result has more. Pick Whole result in Export to write everything."
        )
    );
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(text.lines().count(), 1_001, "a header and the loaded rows");
    assert!(text.starts_with("x\ty\n1\t-1\n2\t-2\n"), "tab-separated");
}

#[gpui_kit::test]
fn the_strip_export_needs_rows_like_the_menu(cx: &mut TestAppContext) {
    let o = opened(cx, "CREATE TABLE t(id INTEGER);", "", 0);
    o.run(cx, "SELECT id FROM t");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_new_path(), "no rows, no export dialog");
    assert!(
        !support::present(cx, o.win, "export-save"),
        "no format dialog either"
    );
}

const TABLE: &str =
    "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b'), (2, 'a');";

const FORMATS: [&str; 7] = [
    "export-format-csv",
    "export-format-tsv",
    "export-format-json",
    "export-format-jsonl",
    "export-format-markdown",
    "export-format-insert",
    "export-format-xlsx",
];

#[gpui_kit::test]
fn the_format_dialog_comes_before_the_file_dialog_and_escape_closes_it(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT id, name FROM t");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    for id in FORMATS
        .into_iter()
        .chain(["export-save", "export-dialog-cancel"])
    {
        assert!(support::present(cx, o.win, id), "{id}");
    }
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    assert!(!support::present(cx, o.win, "export-save"), "closed");
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    support::click_id(cx, o.win, "export-dialog-cancel");
    assert!(
        !support::present(cx, o.win, "export-save"),
        "closed by Cancel"
    );
    assert!(!cx.did_prompt_for_new_path(), "no file was asked for");
}

#[gpui_kit::test]
fn the_list_picks_the_format_unless_the_file_names_a_known_one(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let md = o.files.path().join("rows.txt");
    save_as_format(cx, &o, Some("export-format-markdown"), md.clone());
    wait_real(cx, "the markdown", |_| md.exists());
    assert_eq!(
        std::fs::read_to_string(&md).unwrap(),
        "| id | name |\n| --- | --- |\n| 1 | b |\n| 2 | a |\n"
    );
    let json = o.files.path().join("rows.json");
    save_as_format(cx, &o, Some("export-format-markdown"), json.clone());
    wait_real(cx, "the json", |_| json.exists());
    assert!(
        std::fs::read_to_string(&json)
            .unwrap()
            .starts_with("[\n  {\"id\": 1"),
        "the extension wins"
    );
    let sql = o.files.path().join("t.out");
    save_as_format(cx, &o, Some("export-format-insert"), sql.clone());
    wait_real(cx, "the inserts", |_| sql.exists());
    assert_eq!(
        std::fs::read_to_string(&sql).unwrap(),
        "INSERT INTO main.t (id, name) VALUES (1, 'b');\nINSERT INTO main.t (id, name) VALUES (2, 'a');\n"
    );
    let xlsx = o.files.path().join("r.out");
    save_as_format(cx, &o, Some("export-format-xlsx"), xlsx.clone());
    wait_real(cx, "the workbook", |_| xlsx.exists());
    assert!(
        std::fs::read(&xlsx).unwrap().starts_with(b"PK\x03\x04"),
        "a zip"
    );
}

#[gpui_kit::test]
fn the_formula_option_shows_for_csv_and_tsv_and_escapes_the_loaded_rows(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT '=1+1' AS f, -5 AS n, '-5' AS t");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(support::present(cx, o.win, "export-escape-formulas"), "CSV");
    support::click_id(cx, o.win, "export-format-json");
    assert!(
        !support::present(cx, o.win, "export-escape-formulas"),
        "JSON"
    );
    support::click_id(cx, o.win, "export-format-tsv");
    support::click_id(cx, o.win, "export-escape-formulas");
    support::click_id(cx, o.win, "export-save");
    cx.run_until_parked();
    let out = o.files.path().join("f.tsv");
    let target = out.clone();
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the tsv", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "f\tn\tt\n'=1+1\t-5\t'-5\n"
    );
    let plain = o.files.path().join("plain.csv");
    save_as(cx, &o, plain.clone());
    wait_real(cx, "the csv", |_| plain.exists());
    assert_eq!(
        std::fs::read_to_string(&plain).unwrap(),
        "f,n,t\n=1+1,-5,-5\n",
        "off each time the dialog opens"
    );
}

#[gpui_kit::test]
fn enter_exports_the_chosen_format(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    support::click_id(cx, o.win, "export-format-markdown");
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path(), "Enter goes on to the file");
    let md = o.files.path().join("rows.txt");
    let target = md.clone();
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the markdown", |_| md.exists());
    assert_eq!(
        std::fs::read_to_string(&md).unwrap(),
        "| id | name |\n| --- | --- |\n| 1 | b |\n| 2 | a |\n"
    );
}

#[gpui_kit::test]
fn a_new_run_while_choosing_the_format_says_so_and_asks_no_file(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT id, name FROM t");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    // Started from the model: a click on Run would land outside the modal and close it.
    o.model(cx)
        .update(cx, |m, cx| m.run("SELECT 2 AS z".into(), cx));
    o.idle(cx);
    support::click_id(cx, o.win, "export-save");
    assert!(
        !cx.did_prompt_for_new_path(),
        "no file for a replaced result"
    );
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("Export failed: the result changed while choosing the file")
    );
}

#[gpui_kit::test]
fn insert_picked_with_no_mapped_column_says_so_before_the_file(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT id + 1 AS n FROM t");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    support::click_id(cx, o.win, "export-format-insert");
    support::click_id(cx, o.win, "export-save");
    assert!(!cx.did_prompt_for_new_path(), "no file is asked for");
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("Nothing exported: no column of the result comes from main.t")
    );
}

#[gpui_kit::test]
fn insert_is_disabled_without_a_table(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT 1 AS a");
    o.idle(cx);
    let out = o.files.path().join("x.out");
    save_as_format(cx, &o, Some("export-format-insert"), out.clone());
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "a\n1\n",
        "the click did nothing; CSV stayed chosen"
    );
}

#[gpui_kit::test]
fn a_sql_file_gets_inserts_into_the_result_s_table(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let out = o.files.path().join("t.sql");
    save_as(cx, &o, out.clone());
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "INSERT INTO main.t (id, name) VALUES (1, 'b');\nINSERT INTO main.t (id, name) VALUES (2, 'a');\n"
    );
}

#[gpui_kit::test]
fn a_sql_file_without_a_table_exports_nothing_and_says_why(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT 1 AS a");
    o.idle(cx);
    let out = o.files.path().join("x.sql");
    save_as(cx, &o, out.clone());
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").is_some()
    });
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some(
            "Nothing exported: x.sql asks for SQL INSERT, but this result has no single table to insert into"
        )
    );
    assert!(!out.exists(), "no file");
    o.run(cx, "SELECT id + 1 AS n FROM t");
    o.idle(cx);
    save_as(cx, &o, out.clone());
    wait_real(cx, "the second notice", |cx| {
        label_of(cx, o.win, "notice").as_deref()
            == Some("Nothing exported: no column of the result comes from main.t")
    });
    assert!(!out.exists(), "still no file");
}

/// The tokio runtime the pane runs on, started for this test with the app's globals.
fn runtime(cx: &mut TestAppContext) -> tokio::runtime::Handle {
    support::init(cx);
    support::init_tokio(cx);
    cx.update(|cx| dbento_app::tokio_bridge::handle(cx))
}

/// Showing another result while the save dialog is open still exports the one asked for, as
/// SQL INSERT too: only a new run drops an export.
#[gpui_kit::test]
fn a_sql_export_survives_showing_another_result_meanwhile(cx: &mut TestAppContext) {
    let o = opened(cx, TABLE, "", 0);
    o.run(cx, "SELECT 1 AS a; SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let out = o.files.path().join("t.sql");
    let target = out.clone();
    cx.update_window(o.win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    support::click_id(cx, o.win, "export-save");
    cx.update_window(o.win, |_, w, cx| w.click(("statement-result", 0usize), cx))
        .unwrap();
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "INSERT INTO main.t (id, name) VALUES (1, 'b');\nINSERT INTO main.t (id, name) VALUES (2, 'a');\n"
    );
}

/// A Postgres pane with table `t` made by `setup`, `sql` run and finished; the files folder kept.
/// The caller holds `rt.enter()` for the whole test, since a container's drop needs a runtime.
fn pg_pane(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Handle,
    setup: &str,
    sql: &str,
) -> (
    dbento_testkit::PgDb,
    tempfile::TempDir,
    tempfile::TempDir,
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<TabModel>,
) {
    let (db, dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(setup).await.unwrap() });
    let model = cx.new(|_| TabModel::new(spec));
    let m = model.clone();
    let (win, _) = support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| ResultsPane::new(m, window, cx))
    })
    .unwrap();
    model.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| model.read_with(cx, |m, _| !m.running()));
    (db, dir, tempfile::tempdir().unwrap(), win, model)
}

/// A Postgres alias is named through the session's catalog: the async path copy uses.
#[gpui_kit::test]
fn a_postgres_insert_export_resolves_aliases_through_the_catalog(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (_db, _dir, files, win, _) = pg_pane(
        cx,
        &rt,
        "CREATE TABLE t(a int, b text); INSERT INTO t VALUES (1, 'x');",
        "SELECT a AS n, a + 1 AS b FROM t",
    );
    let out = files.path().join("t.sql");
    let target = out.clone();
    cx.update_window(win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    support::click_id(cx, win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "-- Skipped columns not in public.t: b\nINSERT INTO public.t (a) VALUES (1);\n"
    );
}

/// A run that replaces the result while the save dialog is open fails an INSERT export with
/// the notice every other format gives, and writes nothing.
#[gpui_kit::test]
fn a_new_run_while_choosing_the_file_fails_an_insert_export(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (_db, _dir, files, win, model) = pg_pane(
        cx,
        &rt,
        "CREATE TABLE t(a int); INSERT INTO t VALUES (1);",
        "SELECT a AS n FROM t",
    );
    let out = files.path().join("t.sql");
    let target = out.clone();
    cx.update_window(win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    support::click_id(cx, win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    // The dialog's answer is read on a later tick, so the new run starts first.
    model.update(cx, |m, cx| m.run("SELECT 2 AS z".into(), cx));
    wait_real(cx, "the new run", |cx| {
        model.read_with(cx, |m, _| !m.running())
    });
    cx.run_until_parked();
    assert!(!out.exists(), "no file for a replaced result");
    assert_eq!(
        label_of(cx, win, "notice").as_deref(),
        Some("Export failed: the result changed while choosing the file")
    );
}

/// A run that replaces the result while its INSERT columns are being named drops the export
/// silently once the catalog answers, as copy drops its INSERT.
#[gpui_kit::test]
fn a_new_run_during_insert_resolution_drops_the_export(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let (db, _dir, files, win, model) = pg_pane(
        cx,
        &rt,
        "CREATE TABLE t(a int); INSERT INTO t VALUES (1);",
        "SELECT a AS n FROM t",
    );
    let out = files.path().join("t.sql");
    let target = out.clone();
    cx.update_window(win, |_, w, cx| w.click("result-export", cx))
        .unwrap();
    cx.run_until_parked();
    // The catalog lookup reads pg_namespace, so a lock on it in this test's own database holds
    // the answer back until the new run has started; other databases on the server never wait.
    let admin = rt.block_on(db.admin());
    rt.block_on(
        admin.batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_namespace IN ACCESS EXCLUSIVE MODE"),
    )
    .unwrap();
    support::click_id(cx, win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    let waiting = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'dbento' \
                   AND datname = current_database() AND wait_event_type = 'Lock'";
    wait_real(cx, "the lookup to block", |_| {
        rt.block_on(admin.query_one(waiting, &[]))
            .unwrap()
            .get::<_, i64>(0)
            == 1
    });
    model.update(cx, |m, cx| m.run("SELECT 2 AS z".into(), cx));
    rt.block_on(admin.batch_execute("ROLLBACK")).unwrap();
    wait_real(cx, "the new run", |cx| {
        model.read_with(cx, |m, _| !m.running())
    });
    cx.run_until_parked();
    assert!(!out.exists(), "no file for a replaced result");
    assert_eq!(label_of(cx, win, "notice"), None, "dropped silently");
}
