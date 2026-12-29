//! Close results in other tabs: every other query tab drops its results and keeps its SQL, unless
//! the tab is busy or holds work, which the notice then names.
use std::cell::Cell;
use std::rc::Rc;

use crate::support::{
    LONG, MANY, Opened, click_id, init_tokio, label_of, launched, opened, pg_spec, present,
    wait_real,
};
use dbento_app::query_tab::QueryTab;
use dbento_app::results_pane::ResultView;
use dbento_app::tab_model::{AutoPause, ScrollLoad, TabModel};
use dbento_core::{Engine, ExplainMode, RelationKind, RelationRef, explain_request};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";

fn tab(cx: &mut TestAppContext, o: &Opened, ix: usize) -> Entity<QueryTab> {
    o.shell.read_with(cx, |s, _| s.tabs()[ix].clone())
}
fn model(cx: &mut TestAppContext, o: &Opened, ix: usize) -> Entity<TabModel> {
    let t = tab(cx, o, ix);
    t.read_with(cx, |t, _| t.model().clone())
}
fn title(cx: &mut TestAppContext, o: &Opened, ix: usize) -> String {
    let t = tab(cx, o, ix);
    t.read_with(cx, |t, _| t.title())
}
fn sql(cx: &mut TestAppContext, o: &Opened, ix: usize) -> String {
    let t = tab(cx, o, ix);
    t.read_with(cx, |t, cx| t.sql(cx))
}
fn results(cx: &mut TestAppContext, o: &Opened, ix: usize) -> usize {
    let m = model(cx, o, ix);
    m.read_with(cx, |m, _| m.results().len())
}
fn held(cx: &mut TestAppContext, m: &Entity<TabModel>) -> u64 {
    m.read_with(cx, |m, _| {
        m.results()
            .iter()
            .map(|r| r.store.heap_bytes() as u64)
            .sum()
    })
}
fn total(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.shell.read_with(cx, |s, _| s.result_ledger().total())
}
// Runs `sql` in a new tab and waits for its first result to end.
fn new_tab_run(cx: &mut TestAppContext, o: &Opened, sql: &str) {
    click_id(cx, o.win, "tab-new");
    ran(cx, o, sql);
}
fn ran(cx: &mut TestAppContext, o: &Opened, sql: &str) {
    o.run(cx, sql);
    let m = o.model(cx);
    wait_real(cx, "the run to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}
fn drop_others(cx: &mut TestAppContext, o: &Opened, keep: usize) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.drop_other_results(Some(keep), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_other_tabs_drop_their_results_and_keep_their_sql(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    ran(cx, &o, "SELECT 1 AS a");
    new_tab_run(cx, &o, "SELECT 2 AS b");
    new_tab_run(cx, &o, "SELECT 3 AS c");
    let before = total(cx, &o);
    drop_others(cx, &o, 0);
    for (ix, text) in [(1, "SELECT 2 AS b"), (2, "SELECT 3 AS c")] {
        assert_eq!(results(cx, &o, ix), 0, "tab {ix} dropped its results");
        assert_eq!(sql(cx, &o, ix), text, "tab {ix} kept its SQL");
    }
    assert_eq!(results(cx, &o, 0), 1, "the kept tab keeps its result");
    let kept = model(cx, &o, 0);
    let after = total(cx, &o);
    assert!(after < before, "{after} < {before}");
    assert_eq!(after, held(cx, &kept));
    assert!(!present(cx, o.win, "notice"), "nothing was kept back");
    assert_eq!(
        o.shell.read_with(cx, |s, _| s.tabs().len()),
        3,
        "no tab closes"
    );
}

#[gpui_kit::test]
fn a_running_tab_is_left_running_and_named(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    ran(cx, &o, "SELECT 1 AS a");
    click_id(cx, o.win, "tab-new");
    o.run(cx, LONG);
    let running = o.model(cx);
    wait_real(cx, "the long run", |cx| {
        running.read_with(cx, |m, _| m.running())
    });
    let run = running.read_with(cx, |m, _| m.run_id());
    click_id(cx, o.win, "tab-new");
    drop_others(cx, &o, 2);
    assert_eq!(results(cx, &o, 0), 0);
    running.read_with(cx, |m, _| {
        assert!(m.running(), "still running");
        assert_eq!(m.run_id(), run, "the run was left alone");
    });
    let want = format!("Kept the results of {} (running).", title(cx, &o, 1));
    assert_eq!(label_of(cx, o.win, "notice"), Some(want));
}

#[gpui_kit::test]
fn a_tab_with_staged_edits_keeps_them_and_its_rows(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    assert!(o.model(cx).update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, "tab-new");
    drop_others(cx, &o, 1);
    let m = model(cx, &o, 0);
    m.read_with(cx, |m, _| {
        assert_eq!(m.results().len(), 1, "the rows stay");
        assert_eq!(m.edits().len(), 1, "the edit stays");
        assert!(m.browse().is_some(), "still browsing");
    });
    let want = format!("Kept the results of {} (staged edits).", title(cx, &o, 0));
    assert_eq!(label_of(cx, o.win, "notice"), Some(want));
}

#[gpui_kit::test]
fn a_tab_with_an_open_transaction_keeps_its_results(cx: &mut TestAppContext) {
    let o = opened(cx, T, "transaction_mode = \"manual\"", 0);
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    let m = o.model(cx);
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
    let shown = results(cx, &o, 0);
    assert!(shown > 0);
    click_id(cx, o.win, "tab-new");
    drop_others(cx, &o, 1);
    assert_eq!(results(cx, &o, 0), shown, "the results stay");
    assert!(
        m.read_with(cx, |m, _| m.txn().open()),
        "the transaction stays open"
    );
    let want = format!(
        "Kept the results of {} (open transaction).",
        title(cx, &o, 0)
    );
    assert_eq!(label_of(cx, o.win, "notice"), Some(want));
}

#[gpui_kit::test]
fn a_tab_paused_at_the_total_cap_wakes_once_the_others_drop(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    ran(
        cx,
        &o,
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 100) \
         SELECT x, randomblob(10000) AS b FROM r",
    );
    let big = total(cx, &o);
    click_id(cx, o.win, "tab-new");
    let b = o.model(cx);
    b.update(cx, |m, _| {
        m.set_max_rows(Some(1_000));
        m.set_total_cap(Some(big));
    });
    o.run(cx, MANY);
    wait_real(cx, "the park at the cap", |cx| {
        b.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert!(matches!(
        b.read_with(cx, |m, _| m.auto_load_paused(0)),
        Some(AutoPause::Total { .. })
    ));
    let woke = Rc::new(Cell::new(0));
    let count = Rc::clone(&woke);
    cx.update(|cx| {
        cx.observe(&b, move |_, _| count.set(count.get() + 1))
            .detach()
    });
    drop_others(cx, &o, 1);
    assert_eq!(total(cx, &o), held(cx, &b));
    assert!(woke.get() > 0, "the paused tab was woken");
    b.read_with(cx, |m, _| {
        assert_eq!(m.auto_load_paused(0), None);
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
    });
}

#[gpui_kit::test]
fn a_table_tab_goes_back_to_waiting_and_a_run_loads_it_again(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    let browse = "SELECT *\nFROM main.t\nORDER BY id ASC";
    o.wait_browse(cx, browse);
    click_id(cx, o.win, "tab-new");
    drop_others(cx, &o, 1);
    let m = model(cx, &o, 0);
    m.read_with(cx, |m, _| {
        assert!(m.results().is_empty());
        assert!(m.browse().is_none());
        assert_eq!(m.deferred_target(), Some(&RelationRef::new("main", "t")));
    });
    assert_eq!(sql(cx, &o, 0), browse);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.activate(0, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    click_id(cx, o.win, "run-all");
    o.wait_browse(cx, browse);
    assert!(m.read_with(cx, |m, _| m.deferred_target().is_none()));
}

#[gpui_kit::test]
fn a_dropped_plan_or_record_view_shows_the_empty_grid(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let req = explain_request(Engine::Sqlite, "SELECT * FROM t", ExplainMode::Plan).unwrap();
    let plan = o.model(cx);
    plan.update(cx, |m, cx| assert!(m.request_explain(req, 0, cx)));
    o.idle(cx);
    new_tab_run(cx, &o, "SELECT * FROM t");
    let pane = |cx: &mut TestAppContext, ix| {
        let t = tab(cx, &o, ix);
        t.read_with(cx, |t, _| t.results_pane().clone())
    };
    let record = pane(cx, 1);
    cx.update_window(o.win, |_, w, cx| {
        record.update(cx, |p, cx| p.set_view(ResultView::Record, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(pane(cx, 0).read_with(cx, |p, _| p.view()), ResultView::Plan);
    assert_eq!(record.read_with(cx, |p, _| p.view()), ResultView::Record);
    click_id(cx, o.win, "tab-new");
    drop_others(cx, &o, 2);
    for ix in [0, 1] {
        assert_eq!(results(cx, &o, ix), 0, "tab {ix}");
        let p = pane(cx, ix);
        assert_eq!(
            p.read_with(cx, |p, _| p.view()),
            ResultView::Grid,
            "tab {ix}"
        );
    }
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.activate(1, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        present(cx, o.win, "result-grid"),
        "the grid, as before any run"
    );
    assert!(!present(cx, o.win, "statement-list"), "no result tabs");
}

/// 100,000 rows: more than one read-ahead batch, so the stream parks.
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 100000) SELECT x FROM r";
fn parked(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "a parked stream", |cx| {
        m.read_with(cx, |m, _| holds_stream(m))
    });
}
fn holds_stream(m: &TabModel) -> bool {
    !m.running() && (m.paused().is_some() || m.parked_at_cap().is_some())
}

#[gpui_kit::test]
fn a_parked_read_is_ended_and_dropped(cx: &mut TestAppContext) {
    for extra in ["read_only = true", ""] {
        let o = opened(cx, "", extra, 0);
        o.run(cx, HUGE);
        let m = o.model(cx);
        parked(cx, &m);
        let before = total(cx, &o);
        assert!(before > 0);
        click_id(cx, o.win, "tab-new");
        drop_others(cx, &o, 1);
        m.read_with(cx, |m, _| {
            assert!(m.results().is_empty(), "{extra:?}");
            assert!(
                !holds_stream(m) && !m.running(),
                "{extra:?} the stream ended"
            );
        });
        assert_eq!(total(cx, &o), 0, "{extra:?}");
        assert_eq!(sql(cx, &o, 0), HUGE, "{extra:?}");
        let want = format!(
            "Ended the open result of {}; it reconnects on its next run.",
            title(cx, &o, 0)
        );
        assert_eq!(label_of(cx, o.win, "notice"), Some(want), "{extra:?}");
    }
}

#[gpui_kit::test]
fn a_parked_read_on_a_session_whose_settings_changed_is_kept(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (_db, _dir, spec) = rt.block_on(pg_spec(""));
    let m = cx.new(|_| TabModel::new(spec));
    m.update(cx, |m, cx| {
        m.run("SET TIME ZONE 'Pacific/Chatham'".into(), cx)
    });
    wait_real(cx, "the SET", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    m.update(cx, |m, cx| {
        m.run("SELECT x FROM generate_series(1, 100000) AS x".into(), cx)
    });
    parked(cx, &m);
    m.update(cx, |m, cx| {
        assert_eq!(m.drop_refusal(), Some("session settings changed"));
        assert!(!m.drop_results(cx));
        assert!(!m.results().is_empty() && holds_stream(m));
    });
}
