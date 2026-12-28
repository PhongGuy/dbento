//! When a tab pays for DDL with a refresh, and what the shell does with it.
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::support::{
    Fx, LONG, Opened, click_id, fixture, init_tokio, label_of, launched, open_connection_row,
    present, spec, wait_real,
};
use dbento_app::explorer::part_id;
use dbento_app::query_tab::QueryTabEvent;
use dbento_app::runner::Event;
use dbento_app::tab_model::{Closing, SchemaChanged, TabModel};
use dbento_app::txn::TXN_TICK;
use dbento_core::{ObjectRef, RelationRef};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const MANUAL: &str = "transaction_mode = \"manual\"";
type Heard = Rc<RefCell<Vec<String>>>;

fn tab(cx: &mut TestAppContext, fx: &Fx) -> (Entity<TabModel>, Heard) {
    init_tokio(cx);
    let spec = spec(fx, "lite");
    let m = cx.new(|_| TabModel::new(spec));
    let heard = Heard::default();
    let sink = Rc::clone(&heard);
    cx.update(|cx| {
        cx.subscribe(&m, move |_, e: &SchemaChanged, _| {
            sink.borrow_mut().push(e.connection().to_owned())
        })
        .detach()
    });
    (m, heard)
}
fn run(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
}
fn has(fx: &Fx, table: &str) -> bool {
    fx.count(&format!(
        "SELECT count(*) FROM sqlite_master WHERE name = '{table}'"
    )) == 1
}
/// Starts a script that creates `z` and then runs until stopped, and waits for `z`.
fn create_then_hang(cx: &mut TestAppContext, fx: &Fx, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| m.run(format!("CREATE TABLE z(x); {LONG}"), cx));
    wait_real(cx, "the second statement", |cx| {
        has(fx, "z") && m.read_with(cx, |m, _| m.running() && m.results().len() == 2)
    });
}
fn closed(closing: Closing) -> Option<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), closing.wait()).await })
        .expect("the session closed")
}

#[gpui_kit::test]
fn a_script_pays_once_and_a_select_never(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let (m, heard) = tab(cx, &fx);
    run(cx, &m, "SELECT 1");
    assert!(heard.borrow().is_empty());
    run(cx, &m, "CREATE TABLE a(x); CREATE TABLE b(x); SELECT 1");
    assert_eq!(*heard.borrow(), ["lite"]);
    run(cx, &m, "SELECT 1");
    assert_eq!(heard.borrow().len(), 1);
}

#[gpui_kit::test]
fn a_failed_statement_still_pays(cx: &mut TestAppContext) {
    // The duplicate shows only while the index builds, so the statement does start.
    let fx = fixture("CREATE TABLE a(x); INSERT INTO a VALUES (1), (1);", "");
    let (m, heard) = tab(cx, &fx);
    run(cx, &m, "CREATE UNIQUE INDEX u ON a(x)");
    assert!(!has(&fx, "u"));
    assert_eq!(*heard.borrow(), ["lite"]);
}

#[gpui_kit::test]
fn a_stopped_script_pays_when_it_is_idle(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let (m, heard) = tab(cx, &fx);
    create_then_hang(cx, &fx, &m);
    assert!(heard.borrow().is_empty(), "not while it runs");
    m.update(cx, |m, _| m.cancel());
    wait_real(cx, "the stop", |cx| m.read_with(cx, |m, _| !m.running()));
    assert_eq!(*heard.borrow(), ["lite"]);
}

#[gpui_kit::test]
fn a_statement_refused_at_the_prompt_owes_nothing(cx: &mut TestAppContext) {
    let fx = fixture("", "color = \"red\"");
    let (m, heard) = tab(cx, &fx);
    m.update(cx, |m, cx| m.run("CREATE TABLE a(x)".into(), cx));
    wait_real(cx, "the question", |cx| {
        m.read_with(cx, |m, _| m.confirm().is_some())
    });
    m.update(cx, |m, cx| m.answer(false, cx));
    wait_real(cx, "the skip", |cx| m.read_with(cx, |m, _| !m.running()));
    assert!(heard.borrow().is_empty() && !has(&fx, "a"));
}

#[gpui_kit::test]
fn manual_mode_pays_at_commit_and_at_roll_back(cx: &mut TestAppContext) {
    let fx = fixture("", MANUAL);
    let (m, heard) = tab(cx, &fx);
    for (n, commit) in [(1, true), (2, false)] {
        run(cx, &m, &format!("CREATE TABLE t{n}(x)"));
        assert!(m.read_with(cx, |m, _| m.txn().open()));
        assert_eq!(heard.borrow().len(), n - 1, "nothing is visible yet");
        let done = m.update(cx, |m, cx| m.end_txn(commit, cx)).unwrap();
        wait_real(cx, "the end", |cx| {
            !done.is_empty() && m.read_with(cx, |m, _| !m.txn().open())
        });
        assert_eq!(heard.borrow().len(), n);
    }
}

#[gpui_kit::test]
fn the_idle_roll_back_pays(cx: &mut TestAppContext) {
    let fx = fixture("", MANUAL);
    let (m, heard) = tab(cx, &fx);
    let (base, offset) = (SystemTime::now(), Arc::new(AtomicU64::new(0)));
    let secs = Arc::clone(&offset);
    m.update(cx, |m, _| {
        m.set_clock(Arc::new(move || {
            base + Duration::from_secs(secs.load(Ordering::SeqCst))
        }))
    });
    run(cx, &m, "CREATE TABLE a(x)");
    assert!(heard.borrow().is_empty());
    for minutes in [14, 16] {
        offset.store(minutes * 60, Ordering::SeqCst);
        cx.executor().advance_clock(TXN_TICK);
        cx.run_until_parked();
    }
    wait_real(cx, "the idle roll back", |cx| {
        m.read_with(cx, |m, _| !m.txn().open())
    });
    assert_eq!(*heard.borrow(), ["lite"]);
}

#[gpui_kit::test]
fn a_lost_session_pays_at_once(cx: &mut TestAppContext) {
    let fx = fixture("", MANUAL);
    let (m, heard) = tab(cx, &fx);
    run(cx, &m, "CREATE TABLE a(x)");
    m.update(cx, |m, cx| {
        m.apply(Event::Stopped {
            message: "gone".into(),
        });
        m.flush_schema(cx);
    });
    assert_eq!(*heard.borrow(), ["lite"]);
}

#[gpui_kit::test]
fn a_retired_session_hands_its_debt_to_its_closing(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let (m, heard) = tab(cx, &fx);
    create_then_hang(cx, &fx, &m);
    let ws = Arc::clone(&fx.ws);
    let closing = m.update(cx, |m, cx| m.reconnect(ws, cx));
    run(cx, &m, "SELECT 1");
    assert!(
        heard.borrow().is_empty(),
        "the new session does not pay early"
    );
    assert_eq!(closed(closing).as_deref(), Some("lite"));
    let quiet = m.update(cx, |m, cx| m.disconnect(cx));
    assert_eq!(closed(quiet), None, "a debt moves once");
}

#[gpui_kit::test]
fn a_start_still_queued_at_close_is_owed(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let (m, heard) = tab(cx, &fx);
    m.update(cx, |m, cx| m.run("CREATE TABLE a(x)".into(), cx));
    // The app is not pumped, so the model never hears that the statement started.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !has(&fx, "a") {
        assert!(Instant::now() < deadline, "the statement never ran");
        std::thread::sleep(Duration::from_millis(5));
    }
    let closing = m.update(cx, |m, cx| m.close(cx));
    assert_eq!(closed(closing).as_deref(), Some("lite"));
    assert!(heard.borrow().is_empty());
}

fn tree(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    (0usize..)
        .map_while(|i| label_of(cx, o.win, ("tree-row", i)))
        .collect()
}
/// The app with `lite` expanded over table `m`, and a tab open on it.
fn explorer(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, "CREATE TABLE m(x);", "");
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    wait_real(cx, "table m", |cx| tree(cx, &o).len() == 3);
    open_connection_row(cx, o.win, "lite");
    o
}

#[gpui_kit::test]
fn typed_ddl_shows_in_the_explorer(cx: &mut TestAppContext) {
    let o = explorer(cx);
    o.run(cx, "CREATE TABLE z(x)");
    wait_real(cx, "table z", |cx| {
        tree(cx, &o).contains(&"lite.main.z".to_owned())
    });
}

#[gpui_kit::test]
fn a_tab_closed_mid_script_still_refreshes(cx: &mut TestAppContext) {
    let o = explorer(cx);
    o.run(cx, &format!("CREATE TABLE z(x); {LONG}"));
    wait_real(cx, "z on disk", |_| has(&o.fx, "z"));
    assert_eq!(tree(cx, &o).len(), 3, "not while it runs");
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tab_at(0, w, cx))
    })
    .unwrap();
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-close"));
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "table z", |cx| {
        tree(cx, &o).contains(&"lite.main.z".to_owned())
    });
}

#[gpui_kit::test]
fn a_reconnected_tab_mid_script_still_refreshes(cx: &mut TestAppContext) {
    let o = explorer(cx);
    o.run(cx, &format!("CREATE TABLE z(x); {LONG}"));
    wait_real(cx, "z on disk", |_| has(&o.fx, "z"));
    assert_eq!(tree(cx, &o).len(), 3, "not while it runs");
    // Retry is the tab's event that reconnects without asking.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Retry));
    wait_real(cx, "table z", |cx| {
        tree(cx, &o).contains(&"lite.main.z".to_owned())
    });
}

fn view_m(cx: &mut TestAppContext, o: &Opened) {
    let object = ObjectRef::relation(RelationRef::new("main", "m"));
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.view_definition("lite", object, w, cx))
    })
    .unwrap();
    wait_real(cx, "the definition", |cx| {
        present(cx, o.win, "definition-editor")
    });
}

#[gpui_kit::test]
fn the_definition_panel_follows_typed_ddl(cx: &mut TestAppContext) {
    let o = explorer(cx);
    view_m(cx, &o);
    o.run(cx, "ALTER TABLE m ADD COLUMN added TEXT");
    wait_real(cx, "the new column", |cx| {
        label_of(cx, o.win, "definition-editor").is_some_and(|t| t.contains("added"))
    });
}

#[gpui_kit::test]
fn ddl_after_a_disconnect_opens_no_catalog_session(cx: &mut TestAppContext) {
    let o = explorer(cx);
    view_m(cx, &o);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.disconnect("lite", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let sidebar = o.shell.read_with(cx, |s, _| s.sidebar().cloned().unwrap());
    let started = sidebar.read_with(cx, |s, _| s.catalogs_started());
    o.run(cx, "CREATE TABLE z(x)");
    o.idle(cx);
    cx.run_until_parked();
    assert!(has(&o.fx, "z"));
    assert_eq!(sidebar.read_with(cx, |s, _| s.catalogs_started()), started);
}
