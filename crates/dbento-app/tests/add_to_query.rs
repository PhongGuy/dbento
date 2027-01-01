//! The filters of a query's result go into a new tab as SQL, which does not run, or a reason says
//! why not.
use crate::support::loaded_filter::{QUERY, T, narrow, queried, queried_with};
use crate::support::{Opened, files_changed, opened, rewrite, tab_sql};
use dbento_app::ddl_handover::{HandOver, HandOverRefused};
use dbento_app::runner::Event;
use dbento_app::tab_model::AddRefused;
use dbento_core::{ParamName, ParamValue, ParamValues};
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::Arc;

fn ask(cx: &mut TestAppContext, o: &Opened, stmt: usize) -> Result<HandOver, AddRefused> {
    o.model(cx).read_with(cx, |m, _| m.add_to_query(stmt))
}
fn refusal(cx: &mut TestAppContext, o: &Opened, stmt: usize) -> String {
    ask(cx, o, stmt).unwrap_err().to_string()
}
fn send(cx: &mut TestAppContext, o: &Opened, req: HandOver) -> Result<(), HandOverRefused> {
    let shell = o.shell.clone();
    let answer = cx
        .update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.hand_over(req, |_, _| {}, w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    answer
}
/// Points `lite` at another file, as an edit of dbento.toml does.
fn retarget(cx: &mut TestAppContext, o: &Opened) {
    let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/else.db\"\n";
    std::fs::write(o.fx.dir.path().join("dbento.toml"), toml).unwrap();
    files_changed(cx, o);
}
fn tabs(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.shell.read_with(cx, |s, _| s.tabs().len())
}

#[gpui_kit::test]
fn the_new_tab_holds_the_wrapped_query_unsaved_and_unrun(cx: &mut TestAppContext) {
    let o = queried(cx);
    let first = o.model(cx);
    assert!(!first.read_with(cx, |m, _| m.offers_add_to_query(0)));
    narrow(cx, &first, 0, 1, "ann");
    assert!(first.read_with(cx, |m, _| m.offers_add_to_query(0)));
    let req = ask(cx, &o, 0).unwrap();
    assert!(!req.run && req.reads_only);
    assert_eq!(send(cx, &o, req), Ok(()));
    assert_eq!(tabs(cx, &o), 2);
    let sql = tab_sql(cx, &o);
    assert!(
        sql.contains(QUERY) && sql.ends_with("WHERE q.name LIKE '%ann%' ESCAPE '!';"),
        "{sql}"
    );
    let model = o.model(cx);
    assert_ne!(model, first);
    assert!(model.read_with(cx, |m, _| !m.running() && m.results().is_empty()));
    assert!(
        o.shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).edited(cx))
    );
}

#[gpui_kit::test]
fn a_read_only_connection_takes_it(cx: &mut TestAppContext) {
    let o = queried_with(cx, "read_only = true");
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let req = ask(cx, &o, 0).unwrap();
    assert_eq!(send(cx, &o, req), Ok(()));
    assert_eq!(tabs(cx, &o), 2);
}

#[gpui_kit::test]
fn a_connection_changed_since_the_run_opens_nothing(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let req = ask(cx, &o, 0).unwrap();
    retarget(cx, &o);
    let e = send(cx, &o, req).unwrap_err();
    assert_eq!(e, HandOverRefused::ChangedSinceRun("lite".into()));
    assert_eq!(
        e.to_string(),
        "The settings of lite changed since this ran. Run it again."
    );
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn the_text_on_screen_counts_and_an_error_refuses(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    // Typed, not applied yet.
    m.update(cx, |m, cx| assert!(m.type_loaded(0, 0, "<3", cx)));
    let sql = ask(cx, &o, 0).unwrap().sql;
    assert!(sql.contains("+q.id < 3\nAND q.name LIKE"), "{sql}");
    m.update(cx, |m, cx| assert!(m.type_loaded(0, 0, "abc", cx)));
    let why = refusal(cx, &o, 0);
    assert!(
        why.starts_with("The filter on id: ") && why.ends_with('.'),
        "{why}"
    );
}

#[gpui_kit::test]
fn a_changed_session_refuses_also_once_it_is_gone(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, &format!("CREATE TEMP TABLE x(a); {QUERY}"));
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 1, 1, "ann");
    let why = AddRefused::SessionChanged.to_string();
    assert_eq!(
        why,
        "This tab changed its session (SET, USE or a temporary table), which a new tab would not have."
    );
    assert_eq!(refusal(cx, &o, 1), why);
    drop(m.update(cx, |m, cx| m.disconnect(cx)));
    cx.run_until_parked();
    assert_eq!(refusal(cx, &o, 1), why);
}

#[gpui_kit::test]
fn a_plain_disconnect_is_no_reason_to_refuse(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    drop(m.update(cx, |m, cx| m.disconnect(cx)));
    cx.run_until_parked();
    assert!(ask(cx, &o, 0).is_ok());
}

#[gpui_kit::test]
fn a_result_of_an_earlier_connection_refuses(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
    drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
    assert_eq!(
        refusal(cx, &o, 0),
        "This result came from an earlier connection. Run the query again."
    );
    assert_eq!(refusal(cx, &o, 7), "This result is no longer there.");
}

// The second statement waits at its question, so the script has not ended.
#[gpui_kit::test]
fn a_run_still_going_refuses(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, &format!("{QUERY}; DELETE FROM t"));
    let m = o.model(cx);
    crate::support::wait_real(cx, "the question", |cx| {
        m.read_with(cx, |m, _| m.confirm().is_some())
    });
    narrow(cx, &m, 0, 1, "ann");
    assert_eq!(refusal(cx, &o, 0), "Wait for the run to finish first.");
}

#[gpui_kit::test]
fn a_result_with_two_columns_of_one_name_says_so(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id AS a, name AS a FROM t");
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    assert_eq!(
        refusal(cx, &o, 0),
        "Two columns are named a; give one another name with AS."
    );
}

// It starts like a query and ends like one, so only how the run classified it stops this.
#[gpui_kit::test]
fn a_query_that_writes_is_not_wrapped(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(
        cx,
        "WITH x AS (SELECT 1) DELETE FROM t WHERE id = 1 RETURNING id, name",
    );
    o.idle(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    assert_eq!(
        refusal(cx, &o, 0),
        "This query may write or lock rows, so it was not wrapped."
    );
}

#[gpui_kit::test]
fn a_placeholder_stays_one(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let m = o.model(cx);
    let sql = "SELECT id, name FROM t WHERE id < :most";
    let mut params = ParamValues::default();
    params.set(
        ParamName::Named(":most".into()),
        ParamValue::Text("9".into()),
    );
    m.update(cx, |m, cx| m.run_at(sql.into(), 0, params, cx));
    o.idle(cx);
    narrow(cx, &m, 0, 1, "ann");
    let text = ask(cx, &o, 0).unwrap().sql;
    assert!(text.contains(sql), "{text}");
}

#[gpui_kit::test]
fn changed_settings_refuse_until_a_newer_session_ran_it(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    m.update(cx, |m, _| {
        m.apply(Event::SettingsChanged { database: None })
    });
    assert_eq!(ask(cx, &o, 0).unwrap_err(), AddRefused::SessionChanged);
    let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
    drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
    // The first run after the loss may be refused for it.
    for _ in 0..2 {
        o.run(cx, QUERY);
        o.idle(cx);
    }
    narrow(cx, &m, 0, 1, "ann");
    assert!(ask(cx, &o, 0).is_ok());
}

#[gpui_kit::test]
fn another_transaction_mode_takes_it_and_a_new_read_only_does_not(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    let req = ask(cx, &o, 0).unwrap();
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    let changed = HandOverRefused::ChangedSinceRun("lite".into());
    assert_eq!(send(cx, &o, req.clone()), Err(changed));
    assert_eq!(tabs(cx, &o), 1);
    rewrite(&o.fx, "transaction_mode = \"manual\"", "");
    files_changed(cx, &o);
    assert_eq!(send(cx, &o, req), Ok(()));
    assert_eq!(tabs(cx, &o), 2);
}

#[gpui_kit::test]
fn a_closed_result_is_no_longer_there(cx: &mut TestAppContext) {
    let o = queried(cx);
    let m = o.model(cx);
    narrow(cx, &m, 0, 1, "ann");
    assert!(m.update(cx, |m, cx| m.close_result(0, cx)));
    assert!(!m.read_with(cx, |m, _| m.offers_add_to_query(0)));
    assert_eq!(ask(cx, &o, 0).unwrap_err(), AddRefused::Gone);
}
