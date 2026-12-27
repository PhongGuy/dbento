//! The Export dialog's Whole result scope, its progress strip with Cancel, and its notices.
use crate::support::{click_id, label_of, opened, present, wait_real};
use dbento_app::runner::StatementEnd;
use gpui_kit::TestAppContext;

const FIVE_K: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 20000000) SELECT x FROM r";

/// Opens the Export dialog on the shown result, picks Whole result and CSV, and answers the
/// save dialog with `out`.
fn export_whole(cx: &mut TestAppContext, o: &crate::support::Opened, out: std::path::PathBuf) {
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-scope-whole");
    click_id(cx, o.win, "export-format-csv");
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(out));
}

#[gpui_kit::test]
fn a_whole_export_writes_every_row_and_cuts_the_parked_result(cx: &mut TestAppContext) {
    // Read-only, so the export's cut of the parked result settles instead of draining.
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    click_id(cx, o.win, "result-export");
    assert_eq!(
        label_of(cx, o.win, "export-scope-loaded").as_deref(),
        Some("Loaded rows (1,000)")
    );
    assert_eq!(
        label_of(cx, o.win, "export-scope-whole").as_deref(),
        Some("Whole result: runs the statement again, read-only")
    );
    click_id(cx, o.win, "export-scope-whole");
    assert_eq!(
        label_of(cx, o.win, "export-scope-note").as_deref(),
        Some("The statement timeout covers the whole export. The loaded result stops fetching.")
    );
    click_id(cx, o.win, "export-format-csv");
    let out = o.files.path().join("whole.csv");
    let target = out.clone();
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").as_deref() == Some("Exported 5,000 rows to whole.csv")
    });
    assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 5001);
    m.read_with(cx, |m, _| {
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Truncated(_))
        ));
        assert_eq!(m.results()[0].store.rows(), 1000, "the loaded rows stay");
    });
}

#[gpui_kit::test]
fn a_whole_export_escapes_formulas_when_asked(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    o.run(cx, "SELECT '@x' AS f, -5 AS n");
    o.idle(cx);
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-scope-whole");
    click_id(cx, o.win, "export-escape-formulas");
    let out = o.files.path().join("whole.csv");
    let target = out.clone();
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").as_deref() == Some("Exported 1 row to whole.csv")
    });
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "f,n\n'@x,-5\n");
}

#[gpui_kit::test]
fn a_write_offers_only_the_loaded_rows(cx: &mut TestAppContext) {
    let o = opened(cx, "CREATE TABLE t(id INTEGER PRIMARY KEY)", "", 0);
    o.run(cx, "INSERT INTO t VALUES (1) RETURNING id");
    o.idle(cx);
    click_id(cx, o.win, "result-export");
    assert!(present(cx, o.win, "export-scope-loaded"));
    assert!(!present(cx, o.win, "export-scope-whole"));
}

#[gpui_kit::test]
fn the_strip_shows_progress_and_cancel_leaves_no_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, HUGE);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    let out = o.files.path().join("huge.csv");
    export_whole(cx, &o, out.clone());
    wait_real(cx, "progress", |cx| {
        label_of(cx, o.win, "export-progress")
            .is_some_and(|l| l.starts_with("Exporting: ") && l != "Exporting: 0 rows")
    });
    click_id(cx, o.win, "export-cancel");
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").is_some_and(|t| {
            t.starts_with("Export cancelled after ") && t.ends_with("; huge.csv was not changed")
        })
    });
    assert!(!out.exists());
    assert!(!present(cx, o.win, "export-progress"));
}

/// Opens connection `name` in `s`'s window, runs `text` in its tab and waits for the run.
#[cfg(any(feature = "s3", feature = "redis"))]
fn run_in(cx: &mut TestAppContext, s: &crate::support::Started, name: &str, text: &str) {
    use gpui_kit::AppContext as _;
    crate::support::open_connection_row(cx, s.win, name);
    let tab = s.shell.read_with(cx, |sh, _| sh.tab().unwrap().clone());
    cx.update_window(s.win, |_, window, cx| {
        tab.update(cx, |t, cx| t.set_sql(text, window, cx))
    })
    .unwrap();
    click_id(cx, s.win, "run-all");
    let m = tab.read_with(cx, |t, _| t.model().clone());
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| !m.running() && !m.results().is_empty())
    });
}

#[cfg(feature = "s3")]
#[gpui_kit::test]
fn an_s3_listing_offers_and_writes_a_whole_export(cx: &mut TestAppContext) {
    use dbento_testkit::{S3_SECRET, S3_SECRET_VAR, s3_moto};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _enter = rt.enter();
    let s3 = rt.block_on(s3_moto());
    let toml = format!("dbento = 1\n{}", s3.connection_toml("s3", ""));
    let s = crate::support::started_custom(cx, &toml, |sv| {
        sv.env = std::sync::Arc::new(|v| (v == S3_SECRET_VAR).then(|| S3_SECRET.to_owned()))
    });
    run_in(cx, &s, "s3", "ls");
    click_id(cx, s.win, "result-export");
    assert!(present(cx, s.win, "export-scope-whole"));
    click_id(cx, s.win, "export-scope-whole");
    click_id(cx, s.win, "export-format-csv");
    let out = s.files.path().join("ls.csv");
    let target = out.clone();
    click_id(cx, s.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the notice", |cx| {
        label_of(cx, s.win, "notice").is_some_and(|t| t.starts_with("Exported "))
    });
    assert!(std::fs::read_to_string(&out).unwrap().lines().count() > 1);
}

#[cfg(feature = "redis")]
#[gpui_kit::test]
fn a_redis_read_on_a_writable_session_offers_a_whole_export(cx: &mut TestAppContext) {
    use dbento_testkit::{RD_SECRET_VAR, RdUser, redis_db};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _enter = rt.enter();
    let db = rt.block_on(redis_db());
    let toml = format!(
        "dbento = 1\n{}",
        db.connection_toml("rd", RdUser::Writer, "")
    );
    let password = db.password(RdUser::Writer).map(str::to_owned);
    let s = crate::support::started_custom(cx, &toml, move |sv| {
        sv.env =
            std::sync::Arc::new(move |v| (v == RD_SECRET_VAR).then(|| password.clone()).flatten())
    });
    run_in(cx, &s, "rd", "HGETALL hash");
    click_id(cx, s.win, "result-export");
    assert!(present(cx, s.win, "export-scope-whole"));
}

/// An export of `scope` over the database the window has open gives the reason as its notice, and
/// the database keeps its rows.
fn refused_over_the_open_database(cx: &mut TestAppContext, scope: &'static str) {
    let table = "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);";
    let o = opened(cx, table, "read_only = true", 0);
    o.run(cx, "SELECT a FROM t");
    o.idle(cx);
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, scope);
    click_id(cx, o.win, "export-format-csv");
    click_id(cx, o.win, "export-save");
    let db = o.fx.dir.path().join("data/app.db");
    cx.simulate_new_path_selection(move |_| Some(db));
    let mut notice = None;
    wait_real(cx, "the notice", |cx| {
        notice = label_of(cx, o.win, "notice");
        notice.is_some()
    });
    assert_eq!(
        notice.as_deref(),
        Some(
            "Nothing exported: app.db is a database file; choose another name, or delete it first"
        ),
        "{scope}"
    );
    let rows = o.fx.count("SELECT count(*) FROM t");
    assert_eq!(rows, 2, "{scope}: the database keeps its rows");
}

#[gpui_kit::test]
fn loaded_rows_are_not_exported_over_the_open_database(cx: &mut TestAppContext) {
    refused_over_the_open_database(cx, "export-scope-loaded");
}

#[gpui_kit::test]
fn a_whole_result_is_not_exported_over_the_open_database(cx: &mut TestAppContext) {
    refused_over_the_open_database(cx, "export-scope-whole");
}
