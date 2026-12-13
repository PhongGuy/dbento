//! The parameter prompt: one row per placeholder, Escape cancels, values bind and are remembered.
use crate::support::{Opened, click_id, fixture, label_of, opened, present, ready, wait_real};
use dbento_app::tab_model::Discard;
use dbento_core::{Browse, CellRef, ParamName, ParamValue, ParamValues, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

/// The first cell of the first result: `Some(None)` for NULL.
pub fn first(cx: &mut TestAppContext, o: &Opened) -> Option<Option<String>> {
    o.model(cx).read_with(cx, |m, _| {
        let r = m.results().first()?;
        if let Some(CellRef::Text(t)) = r.store.cell(0, 0) {
            Some(Some(t.to_owned()))
        } else if let Some(CellRef::Null) = r.store.cell(0, 0) {
            Some(None)
        } else {
            None
        }
    })
}
pub fn prompt(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the prompt", |cx| present(cx, o.win, "params-dialog"));
}
pub fn key(cx: &mut TestAppContext, o: &Opened, k: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(k, cx)).unwrap();
    cx.run_until_parked();
}
pub fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_query_without_placeholders_runs_without_asking(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS one");
    o.idle(cx);
    assert!(!present(cx, o.win, "params-dialog"));
    assert_eq!(first(cx, &o), Some(Some("1".into())));
}

#[gpui_kit::test]
fn each_placeholder_gets_a_row_labelled_as_written(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :a AS a, ? AS b");
    prompt(cx, &o);
    assert_eq!(label_of(cx, o.win, "param-field-0").as_deref(), Some(":a"));
    assert_eq!(label_of(cx, o.win, "param-field-1").as_deref(), Some("?2"));
    assert!(present(cx, o.win, "param-null-1") && !present(cx, o.win, "param-field-2"));
    for id in ["params-run", "params-cancel"] {
        assert!(present(cx, o.win, id), "{id}");
    }
}

#[gpui_kit::test]
fn escape_cancels_and_nothing_runs(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    key(cx, &o, "escape");
    assert!(!present(cx, o.win, "params-dialog"));
    let m = o.model(cx);
    assert!(
        m.read_with(cx, |m, _| !m.running() && m.results().is_empty()),
        "nothing ran"
    );
}

#[gpui_kit::test]
fn a_typed_value_binds_and_is_offered_next_time(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    type_text(cx, &o, "7");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    assert_eq!(first(cx, &o), Some(Some("7".into())));
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    key(cx, &o, "enter");
    o.idle(cx);
    assert!(!present(cx, o.win, "params-dialog"));
    assert_eq!(first(cx, &o), Some(Some("7".into())), "the field kept 7");
}

#[gpui_kit::test]
fn the_null_toggle_binds_null(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    click_id(cx, o.win, "param-null-0");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    assert_eq!(first(cx, &o), Some(None));
}

#[gpui_kit::test]
fn a_gap_warns_and_runs_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT ?3");
    cx.run_until_parked();
    assert!(!present(cx, o.win, "params-dialog"));
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("?3 leaves ?1 to ?2 unnumbered; number parameters from ?1 without gaps")
    );
    let m = o.model(cx);
    assert!(
        m.read_with(cx, |m, _| !m.running() && m.results().is_empty()),
        "nothing ran"
    );
}

#[gpui_kit::test]
fn run_at_the_caret_asks_for_that_statement_only(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let sql = "SELECT :a AS a;\nSELECT :n AS v";
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(sql, w, cx));
        e.update(cx, |e, cx| {
            e.focus(w, cx);
            e.set_selected_range(sql.len()..sql.len(), cx);
        });
        w.press("ctrl-enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    prompt(cx, &o);
    assert_eq!(label_of(cx, o.win, "param-field-0").as_deref(), Some(":n"));
    assert!(
        !present(cx, o.win, "param-field-1"),
        "only the caret's statement asks"
    );
    type_text(cx, &o, "7");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    assert_eq!(first(cx, &o), Some(Some("7".into())));
}

#[gpui_kit::test]
fn a_restored_table_tab_with_unnumbered_placeholders_loads_its_table(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let m = o.model(cx);
    let rel = RelationRef::new("main", "t");
    m.update(cx, |m, cx| m.defer_target(rel, Browse::default(), cx));
    o.run(cx, "SELECT * FROM t WHERE x = ?3");
    assert!(!present(cx, o.win, "notice"), "no placeholder warning");
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.browse().is_some() && !m.running())
    });
    assert!(m.read_with(cx, |m, _| m.deferred_target().is_none()));
}

#[gpui_kit::test]
fn a_value_never_reaches_the_history_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :pw AS v");
    prompt(cx, &o);
    type_text(cx, &o, "hunter2-secret");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    assert_eq!(first(cx, &o), Some(Some("hunter2-secret".into())));
    let history = dbento_app::app::AppPaths::in_dir(o.files.path()).history;
    wait_real(cx, "the history entry", |_| {
        std::fs::read_to_string(&history).is_ok_and(|t| t.contains("AS v"))
    });
    let text = std::fs::read_to_string(&history).unwrap();
    assert!(!text.contains("hunter2"), "{text}");
}

const T: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3);";

#[gpui_kit::test]
fn a_production_write_keeps_its_values_through_the_confirm(cx: &mut TestAppContext) {
    let o = opened(cx, T, "color = \"red\"", 0);
    o.run(cx, "UPDATE t SET x = :v WHERE x = 1");
    prompt(cx, &o);
    type_text(cx, &o, "7");
    click_id(cx, o.win, "params-run");
    wait_real(cx, "the confirm", |cx| present(cx, o.win, "confirm-dialog"));
    click_id(cx, o.win, "confirm-run");
    o.idle(cx);
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE x = 7"), 1);
}

#[gpui_kit::test]
fn a_discarded_run_keeps_its_values(cx: &mut TestAppContext) {
    let fx = fixture(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b');",
        "",
    );
    let m = ready(cx, &fx, "t");
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)),
        "the cell stages"
    );
    let mut values = ParamValues::default();
    values.set(ParamName::Named(":n".into()), ParamValue::Text("7".into()));
    let sql = "SELECT :n AS v".to_owned();
    assert!(
        !m.update(cx, |m, cx| m.request_run_with(
            sql.clone(),
            0,
            values.clone(),
            cx
        )),
        "staged edits ask first"
    );
    let q = m
        .read_with(cx, |m, _| m.discard_question().cloned())
        .unwrap();
    assert_eq!(q.action, Discard::Run(sql, values));
    m.update(cx, |m, cx| m.answer_discard(q.id, true, cx));
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| {
            !m.running()
                && m.results().first().and_then(|r| r.store.cell(0, 0)) == Some(CellRef::Text("7"))
        })
    });
}
