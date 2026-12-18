//! The tab tracks one whole-result export: which results offer it, its progress, and how it ended.
use crate::support::{fixture, init_tokio, ready, spec, wait_real};
use dbento_app::export::{ExportEnd, SESSION_REOPENED, file_options, whole_export_notice};
use dbento_app::runner::Event;
use dbento_app::tab_model::{
    CapView, Expiry, Fence, SWITCH_WHILE_RUNNING, SwitchBlocked, TabModel,
};
use dbento_core::export::{ExportFormat, ExportRefusal, InsertTarget};
use dbento_core::{
    Engine, ExplainMode, Outcome, ParamName, ParamValue, ParamValues, RelationRef, explain_request,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, x); INSERT INTO t(x) VALUES (1),(2),(3);";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r";

fn model(cx: &mut TestAppContext, fx: &crate::support::Fx) -> Entity<TabModel> {
    init_tokio(cx);
    cx.new(|_| TabModel::new(spec(fx, "lite")))
}

fn run_to_end(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
}

/// Parks `HUGE` at a 1,000-row cap and starts exporting it to `name`, waiting for progress.
fn exporting_huge(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    fx: &crate::support::Fx,
    name: &str,
) -> std::path::PathBuf {
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    m.update(cx, |m, cx| m.run(HUGE.into(), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    let out = fx.dir.path().join(name);
    let to = out.clone();
    assert!(
        m.update(cx, |m, cx| m.start_export(
            0,
            ExportFormat::Csv,
            to,
            file_options(Engine::Sqlite, false),
            cx
        )),
        "the export starts"
    );
    wait_real(cx, "progress", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_some_and(|n| n > 0))
    });
    out
}

#[gpui_kit::test]
fn a_read_from_the_editor_offers_a_whole_export_and_a_write_does_not(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run_to_end(cx, &m, "SELECT x FROM t ORDER BY x");
    m.read_with(cx, |m, _| {
        let w = m.whole_export(0).expect("offered");
        assert_eq!(
            (w.sql.as_str(), w.columns.clone(), w.engine),
            (
                "SELECT x FROM t ORDER BY x",
                vec!["x".to_owned()],
                Engine::Sqlite
            )
        );
        assert_eq!(w.session_gen, m.results()[0].session_gen);
    });
    run_to_end(cx, &m, "INSERT INTO t(x) VALUES (4) RETURNING x");
    m.read_with(cx, |m, _| {
        assert!(m.whole_export(0).is_none(), "a write is never re-run");
    });
}

#[gpui_kit::test]
fn a_browse_never_offers_a_whole_export(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.read_with(cx, |m, _| {
        assert!(m.whole_export(0).is_none(), "a browse is not the tab's SQL");
    });
}

#[gpui_kit::test]
fn an_explain_never_offers_a_whole_export(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    let req = explain_request(Engine::Sqlite, "SELECT x FROM t", ExplainMode::Plan).unwrap();
    m.update(cx, |m, cx| {
        assert!(m.request_explain(req, 0, cx), "the explain starts");
    });
    wait_real(cx, "the plan", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        assert!(m.results()[0].plan.is_some(), "the result is a plan");
        assert!(m.whole_export(0).is_none(), "a plan is never re-run");
    });
}

#[gpui_kit::test]
fn a_reconnect_leaves_the_old_result_without_a_whole_export(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run_to_end(cx, &m, "SELECT x FROM t ORDER BY x");
    m.read_with(cx, |m, _| {
        assert!(m.whole_export(0).is_some(), "offered before the reconnect");
    });
    m.update(cx, |m, cx| {
        let ws = std::sync::Arc::clone(&m.spec().workspace);
        let _closing = m.reconnect(ws, cx);
    });
    wait_real(cx, "the new session", |cx| {
        m.read_with(cx, |m, _| m.read_only().is_some())
    });
    let out = fx.dir.path().join("stale.csv");
    m.read_with(cx, |m, _| {
        assert!(
            m.whole_export(0).is_none(),
            "the result belongs to the old session"
        );
    });
    assert!(
        !m.update(cx, |m, cx| m.start_export(
            0,
            ExportFormat::Csv,
            out.clone(),
            file_options(Engine::Sqlite, false),
            cx
        )),
        "a stale result does not export"
    );
    assert!(!out.exists(), "nothing was written");
}

#[gpui_kit::test]
fn a_whole_export_writes_the_file_and_ends_done(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run_to_end(cx, &m, "SELECT x FROM t ORDER BY x");
    let out = fx.dir.path().join("x.csv");
    let to = out.clone();
    assert!(
        m.update(cx, |m, cx| m.start_export(
            0,
            ExportFormat::Csv,
            to,
            file_options(Engine::Sqlite, false),
            cx
        )),
        "the export starts"
    );
    m.read_with(cx, |m, _| {
        assert!(m.whole_export(0).is_none(), "one export at a time");
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.export_end().is_some())
    });
    let end = m.update(cx, |m, _| m.take_export_end()).unwrap();
    assert_eq!(
        end,
        ExportEnd::Done {
            file: "x.csv".into(),
            rows: 3,
            full: false,
            cells_cut: 0,
            extra_results: 0
        }
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "x\n1\n2\n3\n");
    m.read_with(cx, |m, _| {
        assert!(
            m.exporting().is_none() && m.export_end().is_none(),
            "the end was taken"
        );
    });
}

#[gpui_kit::test]
fn cancelling_a_whole_export_ends_it_cancelled_and_writes_nothing(cx: &mut TestAppContext) {
    // Read-only, so the export's cut of the parked result settles instead of draining.
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    let out = exporting_huge(cx, &m, &fx, "huge.csv");
    m.update(cx, |m, _| m.cancel_export());
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.export_end().is_some())
    });
    let end = m.update(cx, |m, _| m.take_export_end()).unwrap();
    assert!(
        matches!(end, ExportEnd::Cancelled { ref file, rows } if file == "huge.csv" && rows > 0),
        "{end:?}"
    );
    assert!(!out.exists(), "a cancelled export writes nothing");
}

#[gpui_kit::test]
fn an_export_in_progress_holds_session_requests_until_it_ends(cx: &mut TestAppContext) {
    // The runner drops a Target or column read while it exports, so the tab must not send one
    // it would then wait on forever: the column read is refused and the target waits its turn.
    let fx = fixture(T, "read_only = true");
    let m = model(cx, &fx);
    let out = exporting_huge(cx, &m, &fx, "held.csv");
    let rel = RelationRef::new("main", "t");
    let refused = m.update(cx, |m, cx| {
        let columns: std::sync::Arc<[_]> = m.results()[0].store.columns().into();
        m.source_columns(rel.clone(), columns, cx).is_err()
    });
    assert!(refused, "no column read goes out during an export");
    m.update(cx, |m, cx| m.load_target(rel.clone(), cx));
    m.read_with(cx, |m, _| {
        assert_eq!(m.target_pending(), Some(&rel), "the target waits");
    });
    wait_real(cx, "the export's end", |cx| {
        m.read_with(cx, |m, _| m.export_end().is_some())
    });
    let end = m.update(cx, |m, _| m.take_export_end()).unwrap();
    assert!(
        matches!(end, ExportEnd::Cancelled { .. }),
        "the target replaces the export as a run would: {end:?}"
    );
    assert!(!out.exists(), "a cancelled export writes nothing");
    wait_real(cx, "the target's answer", |cx| {
        m.read_with(cx, |m, _| m.target_pending().is_none())
    });
}

#[gpui_kit::test]
fn an_insert_export_refuses_a_result_whose_columns_changed(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run_to_end(cx, &m, "SELECT * FROM t ORDER BY id");
    rusqlite::Connection::open(fx.dir.path().join("data/app.db"))
        .unwrap()
        .execute_batch("ALTER TABLE t ADD COLUMN y")
        .unwrap();
    let target = InsertTarget::new(
        Engine::Sqlite,
        RelationRef::new("main", "t"),
        vec![Some("id".to_owned()), Some("x".to_owned())],
    )
    .unwrap();
    let out = fx.dir.path().join("t.sql");
    let to = out.clone();
    assert!(
        m.update(cx, |m, cx| m.start_export(
            0,
            ExportFormat::Insert(target),
            to,
            file_options(Engine::Sqlite, false),
            cx
        )),
        "the export starts"
    );
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.export_end().is_some())
    });
    let end = m.update(cx, |m, _| m.take_export_end()).unwrap();
    assert_eq!(
        end,
        ExportEnd::Failed {
            file: "t.sql".into(),
            rows: 0,
            reason: ExportRefusal::ColumnsChanged.to_string()
        }
    );
    assert!(!out.exists(), "a refused export writes nothing");
}

#[gpui_kit::test]
fn a_fenced_tab_offers_no_whole_export(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run_to_end(cx, &m, "SELECT x FROM t ORDER BY x");
    m.read_with(cx, |m, _| {
        assert!(m.whole_export(0).is_some(), "offered before the fence");
    });
    m.update(cx, |m, cx| m.set_fence(Some(Fence::Gone), cx));
    let out = fx.dir.path().join("fenced.csv");
    m.read_with(cx, |m, _| {
        assert!(
            m.whole_export(0).is_none(),
            "a fenced session re-runs nothing"
        );
    });
    assert!(
        !m.update(cx, |m, cx| m.start_export(
            0,
            ExportFormat::Csv,
            out.clone(),
            file_options(Engine::Sqlite, false),
            cx
        )),
        "a fenced tab does not export"
    );
    assert!(!out.exists(), "nothing was written");
}

#[gpui_kit::test]
fn a_switch_is_refused_while_an_export_runs(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    let out = exporting_huge(cx, &m, &fx, "switch.csv");
    let ws = m.read_with(cx, |m, _| std::sync::Arc::clone(&m.spec().workspace));
    let switched = m.update(cx, |m, cx| m.switch_connection("nopg", ws, cx).err());
    assert_eq!(switched, Some(SwitchBlocked::Running));
    m.read_with(cx, |m, _| {
        assert!(m.exporting().is_some(), "the export goes on");
        assert_eq!(m.spec().connection, "lite");
    });
    assert_eq!(
        SWITCH_WHILE_RUNNING,
        "Cancel the running statement or export before switching connection."
    );
    m.update(cx, |m, _| m.cancel_export());
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.export_end().is_some())
    });
    assert!(!out.exists(), "a cancelled export writes nothing");
}

#[gpui_kit::test]
fn a_reconnect_mid_export_ends_it_cancelled(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    let out = exporting_huge(cx, &m, &fx, "reconnect.csv");
    m.update(cx, |m, cx| {
        let ws = std::sync::Arc::clone(&m.spec().workspace);
        let _closing = m.reconnect(ws, cx);
    });
    m.read_with(cx, |m, _| {
        assert!(m.exporting().is_none(), "the tab is not left exporting");
        assert!(
            matches!(m.export_end(), Some(ExportEnd::Cancelled { file, rows }) if file == "reconnect.csv" && *rows > 0),
            "{:?}",
            m.export_end()
        );
    });
    // The retired runner's Close cancels the export, which deletes its temp file.
    wait_real(cx, "the new session", |cx| {
        m.read_with(cx, |m, _| m.read_only().is_some())
    });
    assert!(!out.exists(), "a cancelled export writes nothing");
}

#[test]
fn whole_export_notices_say_what_happened_to_the_file() {
    let done = |rows, full, cells_cut, extra_results| ExportEnd::Done {
        file: "out.xlsx".into(),
        rows,
        full,
        cells_cut,
        extra_results,
    };
    assert_eq!(
        whole_export_notice(&done(5000, false, 0, 0)),
        ("Exported 5,000 rows to out.xlsx".to_owned(), true)
    );
    assert_eq!(
        whole_export_notice(&done(268_435_200, true, 2, 0)),
        ("Exported 268,435,200 rows to out.xlsx; XLSX holds no more sheets; 2 cells were cut to 32,767 characters, the XLSX limit".to_owned(), false)
    );
    assert_eq!(
        whole_export_notice(&done(1, false, 1, 3)).0,
        "Exported 1 row to out.xlsx; 1 cell was cut to 32,767 characters, the XLSX limit; the statement returned 3 more result sets, which were left out"
    );
    assert_eq!(
        whole_export_notice(&ExportEnd::Cancelled {
            file: "big.csv".into(),
            rows: 12_000
        }),
        (
            "Export cancelled after 12,000 rows; big.csv was not changed".to_owned(),
            false
        )
    );
    assert_eq!(
        whole_export_notice(&ExportEnd::Failed {
            file: "big.csv".into(),
            rows: 1,
            reason: "disk full".into()
        })
        .0,
        "Export failed after 1 row: disk full; big.csv was not changed"
    );
    assert_eq!(
        whole_export_notice(&ExportEnd::Failed {
            file: "big.csv".into(),
            rows: 0,
            reason: SESSION_REOPENED.into()
        })
        .0,
        format!("Export failed: {SESSION_REOPENED}; big.csv was not changed")
    );
}

#[gpui_kit::test]
fn a_whole_export_binds_the_values_of_the_run_that_produced_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    // Each statement takes only its own value; the export of either binds the run's values.
    let sql =
        "SELECT x FROM t WHERE x >= :lo ORDER BY x; SELECT x FROM t WHERE x <= :hi ORDER BY x";
    let mut values = ParamValues::default();
    values.set(ParamName::Named(":lo".into()), ParamValue::Text("2".into()));
    values.set(ParamName::Named(":hi".into()), ParamValue::Text("1".into()));
    m.update(cx, |m, cx| m.request_run_with(sql.into(), 0, values, cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    for (stmt, name, want) in [(0, "lo.csv", "x\n2\n3\n"), (1, "hi.csv", "x\n1\n")] {
        let out = fx.dir.path().join(name);
        let to = out.clone();
        assert!(
            m.update(cx, |m, cx| m.start_export(
                stmt,
                ExportFormat::Csv,
                to,
                file_options(Engine::Sqlite, false),
                cx
            )),
            "export {stmt} starts"
        );
        wait_real(cx, "the end", |cx| {
            m.read_with(cx, |m, _| m.export_end().is_some())
        });
        let end = m.update(cx, |m, _| m.take_export_end()).unwrap();
        assert!(matches!(end, ExportEnd::Done { .. }), "{end:?}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want, "{name}");
    }
}

#[gpui_kit::test]
fn an_export_of_a_parked_query_closes_its_stream_as_superseded(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    let _out = exporting_huge(cx, &m, &fx, "huge.csv");
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Ended {
                expired: Some(Expiry::Superseded)
            })
        );
        assert!(!m.can_run_again(), "nothing re-runs beside the export");
    });
    m.update(cx, |m, _| m.cancel_export());
    wait_real(cx, "the export's end", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_none())
    });
    m.read_with(cx, |m, _| assert!(m.can_run_again()));
}

#[gpui_kit::test]
fn an_export_sent_while_fetching_stays_superseded_when_the_fetch_parks_late(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    m.update(cx, |m, cx| m.run(HUGE.into(), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    let out = fx.dir.path().join("late.csv");
    m.update(cx, |m, cx| {
        m.fetch_next();
        assert_eq!(m.cap_view(0), Some(CapView::Fetching));
        assert!(
            m.start_export(
                0,
                ExportFormat::Csv,
                out,
                file_options(Engine::Sqlite, false),
                cx
            ),
            "a fetching result exports"
        );
        // The Fetch reached the cap before the runner read the Export.
        m.apply(Event::ParkedAtCap {
            run_id: m.run_id(),
            stmt: 0,
            outcome: Outcome::complete(2_000),
            elapsed: std::time::Duration::from_millis(1),
        });
    });
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.update(cx, |m, _| m.cancel_export());
    wait_real(cx, "the export's end", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_none())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Ended {
                expired: Some(Expiry::Superseded)
            })
        );
        assert!(
            m.can_run_again(),
            "the export closed the stream, not the user"
        );
    });
}
