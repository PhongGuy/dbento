//! The explorer's mark follows the newest news of a connection, whichever tab or catalog
//! session brought it.
use crate::support::{
    Started, click_id, label_of, present, reload, right_click, settle_reload, started, wait_real,
};
use dbento_app::catalog::{CatalogData, CatalogQuery, CatalogReply};
use dbento_app::explorer::{connection_id, part_id};
use dbento_app::link::{LinkNews, LinkState, merged};
use dbento_app::runner::Event;
use dbento_app::schema_tree::{CatalogTree, LoadRequest};
use dbento_app::tab_model::TabModel;
use dbento_core::{SchemaInfo, Workspace};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

const LITE: &str = "dbento = 1\n[connections.db]\nengine = \"sqlite\"\npath = \"app.db\"\n";
#[cfg(feature = "duckdb")]
const DUCK: &str = "dbento = 1\n[connections.db]\nengine = \"duckdb\"\npath = \"app.db\"\n";

fn lite_file(path: &Path) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch("CREATE TABLE t(x INTEGER)")
        .unwrap();
}

/// The row's link: the catalog's and every tab's, merged.
fn shown(cx: &mut TestAppContext, s: &Started) -> LinkState {
    s.sidebar(cx).read_with(cx, |s, _| s.link("db"))
}
/// The catalog session's part of it.
fn catalog(cx: &mut TestAppContext, s: &Started) -> LinkState {
    s.sidebar(cx).read_with(cx, |s, _| s.tree().link("db"))
}
fn failed(link: &LinkState) -> bool {
    matches!(link, LinkState::Failed(_))
}
/// The label of the row's mark, as drawn.
fn mark(cx: &mut TestAppContext, s: &Started) -> Option<String> {
    label_of(cx, s.win, part_id("connection-status", "db"))
}

/// Opens one more tab on the connection from its menu.
fn new_tab(cx: &mut TestAppContext, s: &Started) -> Entity<TabModel> {
    right_click(cx, s, connection_id("db"));
    click_id(cx, s.win, "menu-new-query");
    s.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone())
}

/// Runs `SELECT 1` in the active tab, whose model is `m`, and waits for its end.
fn run(cx: &mut TestAppContext, s: &Started, m: &Entity<TabModel>) {
    let tab = s.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(s.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 1", w, cx))
    })
    .unwrap();
    click_id(cx, s.win, "run-all");
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
}

fn tab_fails(cx: &mut TestAppContext, s: &Started) -> Entity<TabModel> {
    let m = new_tab(cx, s);
    wait_real(cx, "the tab's failure", |cx| {
        m.read_with(cx, |m, _| failed(&m.link()))
    });
    m
}
fn tab_connects(cx: &mut TestAppContext, s: &Started) -> Entity<TabModel> {
    let m = new_tab(cx, s);
    run(cx, s, &m);
    let link = m.read_with(cx, |m, _| m.link());
    assert_eq!(link, LinkState::Connected, "the tab itself");
    m
}
fn tree_fails(cx: &mut TestAppContext, s: &Started) {
    click_id(cx, s.win, part_id("connection-toggle", "db"));
    wait_real(cx, "the tree's failure", |cx| failed(&catalog(cx, s)));
}

/// A failed first tab, then a second that connects once the file is there.
fn a_second_tab_connects(cx: &mut TestAppContext, toml: &str, build: impl Fn(&Path)) {
    let s = started(cx, toml);
    let first = tab_fails(cx, &s);
    assert_eq!(catalog(cx, &s), LinkState::Idle, "the tree never loaded");
    build(&s.dir.path().join("app.db"));
    tab_connects(cx, &s);
    let old = first.read_with(cx, |m, _| m.link());
    let drawn = mark(cx, &s);
    assert_eq!(
        shown(cx, &s),
        LinkState::Connected,
        "drawn {drawn:?}, the first tab still says {old:?}"
    );
}

#[gpui_kit::test]
fn a_second_tab_that_connects_clears_the_first_tabs_failure_on_sqlite(cx: &mut TestAppContext) {
    a_second_tab_connects(cx, LITE, lite_file);
}

#[cfg(feature = "duckdb")]
#[gpui_kit::test]
fn a_second_tab_that_connects_clears_the_first_tabs_failure_on_duckdb(cx: &mut TestAppContext) {
    a_second_tab_connects(cx, DUCK, |path| {
        dbento_testkit::duckdb_file(path, "CREATE TABLE t(x INTEGER)");
    });
}

#[gpui_kit::test]
fn a_tab_that_connects_clears_the_trees_own_failure(cx: &mut TestAppContext) {
    let s = started(cx, LITE);
    tree_fails(cx, &s);
    lite_file(&s.dir.path().join("app.db"));
    tab_connects(cx, &s);
    let tree = catalog(cx, &s);
    let drawn = mark(cx, &s);
    assert_eq!(
        shown(cx, &s),
        LinkState::Connected,
        "drawn {drawn:?}, the tree still says {tree:?}"
    );
}

#[gpui_kit::test]
fn the_failed_tabs_own_run_clears_its_failure(cx: &mut TestAppContext) {
    let s = started(cx, LITE);
    let first = tab_fails(cx, &s);
    lite_file(&s.dir.path().join("app.db"));
    run(cx, &s, &first);
    assert_eq!(shown(cx, &s), LinkState::Connected);
}

#[gpui_kit::test]
fn a_retry_of_the_tree_clears_its_own_failure(cx: &mut TestAppContext) {
    let s = started(cx, LITE);
    tree_fails(cx, &s);
    lite_file(&s.dir.path().join("app.db"));
    assert!(present(cx, s.win, ("tree-retry", 0usize)));
    click_id(cx, s.win, ("tree-retry", 0usize));
    wait_real(cx, "the tree's load", |cx| {
        catalog(cx, &s) == LinkState::Connected
    });
    assert_eq!(shown(cx, &s), LinkState::Connected);
}

#[gpui_kit::test]
fn a_retry_of_the_tree_clears_a_tabs_older_failure(cx: &mut TestAppContext) {
    let s = started(cx, LITE);
    tab_fails(cx, &s);
    tree_fails(cx, &s);
    lite_file(&s.dir.path().join("app.db"));
    click_id(cx, s.win, ("tree-retry", 0usize));
    wait_real(cx, "the tree's load", |cx| {
        catalog(cx, &s) == LinkState::Connected
    });
    let drawn = mark(cx, &s);
    assert_eq!(shown(cx, &s), LinkState::Connected, "drawn {drawn:?}");
}

/// The reverse: the failure is the newer news, so it shows, and the loaded tree stays.
#[gpui_kit::test]
fn a_tab_that_fails_after_the_tree_loaded_shows_the_failure(cx: &mut TestAppContext) {
    let s = started(cx, LITE);
    let path = s.dir.path().join("app.db");
    lite_file(&path);
    click_id(cx, s.win, part_id("connection-toggle", "db"));
    wait_real(cx, "the tree's load", |cx| {
        catalog(cx, &s) == LinkState::Connected
    });
    std::fs::remove_file(&path).unwrap();
    tab_fails(cx, &s);
    assert!(failed(&shown(cx, &s)));
    assert_eq!(catalog(cx, &s), LinkState::Connected);
}

/// Closes tab `ix`, whose SQL counts as saved so nothing is asked.
fn close(cx: &mut TestAppContext, s: &Started, ix: usize) {
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.tabs()[ix].clone().update(cx, |t, cx| t.mark_saved(cx));
            sh.close_tab_at(ix, w, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
}
fn tab_count(cx: &mut TestAppContext, s: &Started) -> usize {
    s.shell.read_with(cx, |sh, _| sh.tabs().len())
}

/// A first tab that failed and a second that connected since.
fn failed_then_connected(cx: &mut TestAppContext) -> (Started, Entity<TabModel>, Entity<TabModel>) {
    let s = started(cx, LITE);
    let first = tab_fails(cx, &s);
    lite_file(&s.dir.path().join("app.db"));
    let second = tab_connects(cx, &s);
    (s, first, second)
}

#[gpui_kit::test]
fn the_failed_tab_keeps_its_own_error_once_another_connects(cx: &mut TestAppContext) {
    let (s, first, _second) = failed_then_connected(cx);
    assert_eq!(shown(cx, &s), LinkState::Connected);
    first.read_with(cx, |m, _| {
        assert!(failed(&m.link()));
        assert!(m.error().is_some());
    });
}

#[gpui_kit::test]
fn closing_the_working_tab_does_not_bring_the_failure_back(cx: &mut TestAppContext) {
    let (s, first, _second) = failed_then_connected(cx);
    close(cx, &s, 1);
    assert_eq!(tab_count(cx, &s), 1);
    assert!(failed(&first.read_with(cx, |m, _| m.link())));
    assert_eq!(shown(cx, &s), LinkState::Idle);
    assert_eq!(mark(cx, &s), None);
}

#[gpui_kit::test]
fn a_failure_after_the_connect_shows_again(cx: &mut TestAppContext) {
    let (s, _first, second) = failed_then_connected(cx);
    assert_eq!(shown(cx, &s), LinkState::Connected);
    std::fs::remove_file(s.dir.path().join("app.db")).unwrap();
    tab_fails(cx, &s);
    assert_eq!(
        second.read_with(cx, |m, _| m.link()),
        LinkState::Connected,
        "the working tab stays up"
    );
    assert!(failed(&shown(cx, &s)));
}

/// The connect and the end of its session reach the model before the explorer hears of either.
#[gpui_kit::test]
fn a_session_that_connects_and_dies_in_one_batch_shows_the_failure(cx: &mut TestAppContext) {
    let (s, first, _second) = failed_then_connected(cx);
    let ws = s
        .shell
        .read_with(cx, |sh, _| Arc::clone(sh.workspace().unwrap()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let session = rt
        .block_on(dbento_core::connect(
            &ws,
            ws.declared("db").unwrap(),
            None,
            dbento_core::SessionOptions::default(),
        ))
        .unwrap();
    first.update(cx, |m, cx| {
        m.apply(Event::Connected {
            read_only: false,
            level: None,
            engine: dbento_core::Engine::Sqlite,
            cancel: session.cancel_handle(),
            session_gen: 1,
        });
        m.apply(Event::Stopped {
            message: "it died".into(),
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(shown(cx, &s), LinkState::Failed("it died".into()));
}

#[gpui_kit::test]
fn an_edited_connection_that_then_fails_shows_the_failure(cx: &mut TestAppContext) {
    let (s, _first, second) = failed_then_connected(cx);
    let moved = LITE.replace("app.db", "gone.db");
    std::fs::write(s.dir.path().join("dbento.toml"), moved).unwrap();
    reload(cx, s.win);
    settle_reload(cx, &s.shell);
    let ws = s
        .shell
        .read_with(cx, |sh, _| Arc::clone(sh.workspace().unwrap()));
    let closing = second.update(cx, |m, cx| m.reconnect(ws, cx));
    drop(closing);
    let news = second.read_with(cx, |m, _| m.news());
    assert_eq!((news.connected_at, news.failed_at), (None, None));
    wait_real(cx, "the edited tab's failure", |cx| {
        second.read_with(cx, |m, _| failed(&m.link()))
    });
    assert!(failed(&shown(cx, &s)));
}

#[gpui_kit::test]
fn a_switched_tab_brings_no_news_of_its_old_connection(cx: &mut TestAppContext) {
    let two = format!("{LITE}[connections.other]\nengine = \"sqlite\"\npath = \"gone.db\"\n");
    let s = started(cx, &two);
    lite_file(&s.dir.path().join("app.db"));
    let m = tab_connects(cx, &s);
    assert!(m.read_with(cx, |m, _| m.news().connected_at.is_some()));
    let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
    m.update(cx, |m, cx| {
        assert!(m.switch_connection("other", ws, cx).is_ok());
        assert_eq!((m.news().connected_at, m.news().failed_at), (None, None));
    });
}

#[test]
fn only_a_failure_older_than_the_last_connect_is_retired() {
    let boom = || LinkState::Failed("boom".into());
    let bad = |at| LinkNews::new(boom(), None, at);
    assert_eq!(merged([bad(Some(1))], 2), LinkState::Idle);
    assert_eq!(merged([bad(Some(3))], 2), boom());
    assert_eq!(merged([bad(Some(1))], 0), boom(), "nothing ever connected");
    assert_eq!(merged([bad(None)], 2), boom(), "an undated failure stays");
    let up = LinkNews::new(LinkState::Connected, Some(2), None);
    assert_eq!(merged([bad(Some(1)), up.clone()], 2), LinkState::Connected);
    assert_eq!(merged([bad(Some(3)), up], 2), boom());
    assert_eq!(merged([], 2), LinkState::Idle);
}

#[gpui_kit::test]
fn a_parent_and_its_child_keep_their_own_marks(cx: &mut TestAppContext) {
    let s = started(cx, LITE);
    let down = || LinkNews::new(LinkState::Failed("down".into()), None, Some(1));
    let up = || LinkNews::new(LinkState::Connected, Some(2), None);
    let sidebar = s.sidebar(cx);
    let mut set = |parent: LinkNews, child: LinkNews| {
        let news = HashMap::from([
            ("db".to_owned(), vec![parent]),
            ("db/app".to_owned(), vec![child]),
        ]);
        sidebar.update(cx, |sb, cx| {
            sb.set_session_links(news, cx);
            (failed(&sb.link("db")), failed(&sb.link("db/app")))
        })
    };
    assert_eq!(set(down(), up()), (true, false), "a child clears no parent");
    let later = LinkNews::new(LinkState::Failed("down".into()), None, Some(3));
    assert_eq!(set(up(), later), (false, true), "nor a parent a child");
}

/// A tree over an `"all"` parent named `srv`.
fn parent_tree() -> (tempfile::TempDir, CatalogTree) {
    let dir = tempfile::tempdir().unwrap();
    let toml = "dbento = 1\n[connections.srv]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\ndatabases = \"all\"\n";
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let mut t = CatalogTree::new();
    t.set_workspace(Arc::new(Workspace::open(dir.path()).unwrap()));
    (dir, t)
}
fn answer(t: &mut CatalogTree, req: LoadRequest, result: Result<CatalogData, String>) {
    t.apply(
        &req.conn,
        CatalogReply {
            generation: req.generation,
            query: req.query,
            result,
        },
    );
}

#[test]
fn the_tree_dates_the_level_its_link_follows() {
    let (_d, mut t) = parent_tree();
    let schemas = |n: &str| CatalogData::Schemas(vec![SchemaInfo::new(n)]);
    assert_eq!(t.news("srv"), LinkNews::default());
    let own = t.ensure("srv", &CatalogQuery::Schemas).unwrap();
    answer(&mut t, own, Ok(schemas("public")));
    assert_eq!(
        t.news("srv"),
        LinkNews::default(),
        "a parent follows its database listing"
    );
    let list = t.ensure("srv", &CatalogQuery::Databases).unwrap();
    answer(&mut t, list, Err("down".into()));
    let parent = t.news("srv");
    assert!(failed(&parent.state) && parent.connected_at.is_none());
    let child = t.ensure("srv/app", &CatalogQuery::Schemas).unwrap();
    answer(&mut t, child, Ok(schemas("public")));
    let child = t.news("srv/app");
    assert_eq!((child.state, child.failed_at), (LinkState::Connected, None));
    assert!(parent.failed_at.unwrap() < child.connected_at.unwrap());
    assert_eq!(
        t.news("srv"),
        parent,
        "the child's load dates only the child"
    );
}
