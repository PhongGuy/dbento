//! The runner binds a run's params; the tab model asks, runs, cancels and re-runs with them.
use crate::support::{fixture, init_tokio, opened, spec, wait_real};
use async_channel::Receiver;
use dbento_app::runner::{AppLimits, Command, Event, RunnerTuning, StatementEnd, spawn_on};
use dbento_app::tab_model::{Fence, ParamAsk, TabModel};
use dbento_core::{
    Browse, CellRef, Engine, ExecuteError, ParamName, ParamValue, ParamValues, RelationRef,
    placeholders,
};
use gpui_kit::{AppContext as _, TestAppContext};
use std::time::Duration;

async fn next(rx: &Receiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("an event within 10 s")
        .expect("the runner is alive")
}
fn run(run_id: u64, sql: &str, params: ParamValues) -> Command {
    Command::Run {
        run_id,
        sql: sql.into(),
        limits: AppLimits {
            max_rows: Some(1_000),
            ..AppLimits::default()
        },
        confirm_writes: false,
        params,
        manual: false,
        printed_like: None,
    }
}
fn one(name: &str, v: &str) -> ParamValues {
    let mut p = ParamValues::default();
    p.set(ParamName::Named(name.into()), ParamValue::Text(v.into()));
    p
}
/// Every statement end of run `id`, up to its `RunDone`.
async fn ends(ev: &Receiver<Event>, id: u64) -> Vec<StatementEnd> {
    let mut out = Vec::new();
    loop {
        let e = next(ev).await;
        if let Event::RunDone { run_id } = e
            && run_id == id
        {
            return out;
        }
        if let Event::StatementDone { run_id, end, .. } = e
            && run_id == id
        {
            out.push(end);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_binds_its_params() {
    let fx = fixture("", "");
    let r = spawn_on(&tokio::runtime::Handle::current(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run(1, "SELECT :n AS v", one(":n", "7")));
    let ends = ends(&ev, 1).await;
    assert!(
        matches!(ends.as_slice(), [StatementEnd::Complete(o)] if o.rows == 1),
        "{ends:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_values_is_refused_not_run_with_null() {
    let fx = fixture("", "");
    let r = spawn_on(&tokio::runtime::Handle::current(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run(1, "SELECT :n AS v", ParamValues::default()));
    let ends = ends(&ev, 1).await;
    assert!(
        matches!(ends.as_slice(), [StatementEnd::Failed(ExecuteError::UnboundParameters { names })] if names == &[":n"]),
        "{ends:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_no_statement_uses_fails_the_run() {
    let fx = fixture("", "");
    let r = spawn_on(&tokio::runtime::Handle::current(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run(1, "SELECT 1", one(":zz", "1")));
    let ends = ends(&ev, 1).await;
    assert!(
        matches!(ends.as_slice(), [StatementEnd::Failed(ExecuteError::Unsupported { reason })] if reason.contains(":zz")),
        "{ends:?}"
    );
}

#[gpui_kit::test]
fn the_model_runs_an_answered_question_and_drops_a_cancelled_one(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    let sql = "SELECT :n AS v";
    let ask = || ParamAsk {
        sql: sql.to_owned(),
        start: 0,
        placeholders: placeholders(Engine::Sqlite, sql).unwrap(),
    };
    m.update(cx, |m, cx| m.ask_params(ask(), cx));
    assert!(m.read_with(cx, |m, _| m.params_ask().is_some()));
    m.update(cx, |m, cx| m.answer_params(None, cx));
    assert!(m.read_with(cx, |m, _| m.params_ask().is_none()
        && !m.running()
        && m.results().is_empty()));
    m.update(cx, |m, cx| m.ask_params(ask(), cx));
    m.update(cx, |m, cx| m.answer_params(Some(one(":n", "seven")), cx));
    o.idle(cx);
    let cell = m.read_with(cx, |m, _| {
        let r = m.results().first()?;
        if let Some(CellRef::Text(t)) = r.store.cell(0, 0) {
            Some(t.to_owned())
        } else {
            None
        }
    });
    assert_eq!(cell.as_deref(), Some("seven"));
}

fn ask_n() -> ParamAsk {
    let sql = "SELECT :n AS v";
    ParamAsk {
        sql: sql.to_owned(),
        start: 0,
        placeholders: placeholders(Engine::Sqlite, sql).unwrap(),
    }
}

#[gpui_kit::test]
fn a_fenced_tab_never_asks_for_values(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, cx| m.set_fence(Some(Fence::Gone), cx));
    m.update(cx, |m, cx| m.ask_params(ask_n(), cx));
    assert!(
        m.read_with(cx, |m, _| m.params_ask().is_none()),
        "a fenced tab would run nothing, so it does not ask"
    );
}

#[gpui_kit::test]
fn a_restored_table_tab_loads_its_target_instead_of_asking(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    let rel = RelationRef::new("main", "t");
    m.update(cx, |m, cx| m.defer_target(rel, Browse::default(), cx));
    m.update(cx, |m, cx| m.ask_params(ask_n(), cx));
    assert!(
        m.read_with(cx, |m, _| m.params_ask().is_none()
            && m.deferred_target().is_none()),
        "the run loads the restored table, so it does not ask"
    );
}

#[gpui_kit::test]
fn run_again_keeps_the_runs_values(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    init_tokio(cx);
    // No first-rows pause below the cap, and parks that expire after 300 ms, as in fence_model.
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: Duration::from_millis(300),
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), tuning));
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < :n) SELECT x FROM r";
    m.update(cx, |m, cx| {
        m.request_run_with(sql.into(), 0, one(":n", "5000"), cx)
    });
    wait_real(cx, "an expired, truncated result", |cx| {
        m.read_with(cx, |m, _| m.can_run_again())
    });
    assert!(m.update(cx, |m, cx| m.run_again(cx)));
    wait_real(cx, "the re-run to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
    let (rows, failed) = m.read_with(cx, |m, _| {
        let r = &m.results()[0];
        (
            r.store.rows(),
            matches!(r.store.end(), Some(StatementEnd::Failed(_))),
        )
    });
    assert!(!failed, "the re-run bound :n again");
    assert_eq!(rows, 5000);
}
