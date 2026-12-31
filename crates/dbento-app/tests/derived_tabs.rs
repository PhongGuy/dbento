//! Tabs on derived child connections: every way of opening one keeps the child's name.
use crate::support::{Started, click_id, label_of, started};
use dbento_app::definition_panel::DefinitionPanelEvent;
use dbento_app::query_tab::QueryTabEvent;
use dbento_app::shell::Shell;
use dbento_app::sidebar::SidebarEvent;
use dbento_core::{ObjectRef, RelationKind, RelationRef, Workspace};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, TestAppContext, Window};
use std::path::Path;

pub(crate) const PARENT: &str = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n[connections.srv]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\ndatabases = [\"app\", \"booking\"]\n";

pub(crate) fn with_shell<R>(
    cx: &mut TestAppContext,
    s: &Started,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) -> R,
) -> R {
    let shell = s.shell.clone();
    let r = cx
        .update_window(s.win, |_, w, cx| shell.update(cx, |sh, cx| f(sh, w, cx)))
        .unwrap();
    cx.run_until_parked();
    r
}
pub(crate) fn tab_conns(cx: &mut TestAppContext, s: &Started) -> Vec<String> {
    s.shell.read_with(cx, |sh, cx| {
        sh.tabs()
            .iter()
            .map(|t| t.read(cx).model().read(cx).spec().connection.clone())
            .collect()
    })
}

/// Installs `toml` as the workspace, as a reload of an edited dbento.toml does.
pub(crate) fn install(cx: &mut TestAppContext, s: &Started, toml: &str) {
    std::fs::write(s.dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(s.dir.path()).unwrap();
    with_shell(cx, s, |sh, w, cx| sh.install_workspace(ws, w, cx));
}
/// Fails unless the newest notice says that `gone` left the workspace.
pub(crate) fn assert_says_gone(cx: &mut TestAppContext, s: &Started, gone: &str) {
    assert_eq!(
        label_of(cx, s.win, "notice").as_deref(),
        Some(format!("{gone} is no longer in this workspace, so nothing was opened.").as_str()),
        "the notice names the missing connection"
    );
}
// With a tab open on `lite`, `act` aims at a connection the workspace does not have: no tab
// opens, the open one keeps its connection and runs nothing, and a notice names `gone`.
fn assert_refused(
    cx: &mut TestAppContext,
    gone: &str,
    act: impl FnOnce(&mut TestAppContext, &Started),
) {
    let s = started(cx, PARENT);
    with_shell(cx, &s, |sh, w, cx| sh.open_connection_named("lite", w, cx));
    act(cx, &s);
    cx.run_until_parked();
    assert_eq!(tab_conns(cx, &s), ["lite"], "nothing opens on another one");
    let ran = s.shell.read_with(cx, |sh, cx| {
        let model = sh.tabs()[0].read(cx).model().read(cx);
        model.running() || !model.results().is_empty()
    });
    assert!(!ran, "nothing runs on another one");
    assert_says_gone(cx, &s, gone);
}

#[gpui_kit::test]
fn a_new_query_for_a_gone_connection_opens_nothing(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        s.sidebar(cx).update(cx, |_, cx| {
            cx.emit(SidebarEvent::NewQuery {
                connection: "gone".into(),
                sql: "SELECT 1".into(),
            })
        })
    });
}

#[gpui_kit::test]
fn an_index_of_a_gone_connection_neither_opens_nor_runs(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        s.sidebar(cx).update(cx, |_, cx| {
            cx.emit(SidebarEvent::OpenIndex {
                connection: "gone".into(),
                sql: "SELECT 1".into(),
            })
        })
    });
}

#[gpui_kit::test]
fn a_definition_of_a_gone_connection_opens_no_tab(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        let panel = (s.shell).read_with(cx, |sh, _| sh.definition_panel().clone());
        panel.update(cx, |_, cx| {
            cx.emit(DefinitionPanelEvent::OpenInTab {
                connection: "gone".into(),
                sql: "CREATE VIEW v AS SELECT 1".into(),
            })
        })
    });
}

#[gpui_kit::test]
fn viewing_a_definition_on_a_gone_connection_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        let object = ObjectRef::relation(RelationRef::new("main", "v"));
        with_shell(cx, s, |sh, w, cx| sh.view_definition("gone", object, w, cx));
        assert!(!s.shell.read_with(cx, |sh, _| sh.definition_open()));
    });
}

#[gpui_kit::test]
fn a_table_of_a_gone_child_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "srv/nope", |cx, s| {
        let rel = RelationRef::new("public", "t");
        with_shell(cx, s, |sh, w, cx| {
            sh.open_relation_named("srv/nope", &rel, RelationKind::Table, w, cx)
        });
    });
}

#[gpui_kit::test]
fn following_a_reference_on_a_gone_connection_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        let rel = RelationRef::new("main", "t");
        assert!(!with_shell(cx, s, |sh, w, cx| {
            sh.open_filtered("gone", &rel, "x = 1".into(), w, cx)
        }));
    });
}

#[gpui_kit::test]
fn a_tab_asked_for_on_a_gone_connection_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        with_shell(cx, s, |sh, w, cx| sh.open_connection_named("gone", w, cx));
    });
}

#[gpui_kit::test]
fn importing_into_a_gone_connection_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        let rel = RelationRef::new("main", "t");
        with_shell(cx, s, |sh, w, cx| sh.import_data("gone", rel, w, cx));
    });
}

#[gpui_kit::test]
fn switching_a_tab_to_a_gone_connection_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "gone", |cx, s| {
        with_shell(cx, s, |sh, w, cx| {
            let tab = sh.tabs()[0].clone();
            sh.switch_tab_connection(&tab, "gone", w, cx)
        });
    });
}

// PARENT without `lite`, so the first declared connection is another one.
const NO_LITE: &str = "dbento = 1\n[connections.other]\nengine = \"sqlite\"\npath = \"app.db\"\n";

#[gpui_kit::test]
fn a_tab_left_on_a_gone_connection_says_so_when_duplicated_or_retried(cx: &mut TestAppContext) {
    let duplicate = |cx: &mut TestAppContext, s: &Started| {
        with_shell(cx, s, |sh, w, cx| sh.duplicate_tab(0, w, cx))
    };
    let retry = |cx: &mut TestAppContext, s: &Started| {
        let tab = s.shell.read_with(cx, |sh, _| sh.tabs()[0].clone());
        tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Retry));
    };
    for act in [&duplicate as &dyn Fn(&mut TestAppContext, &Started), &retry] {
        assert_refused(cx, "lite", |cx, s| {
            install(cx, s, NO_LITE);
            act(cx, s);
        });
    }
}

// The explorer keeps its selection by name through a reload, so Enter can name a gone one.
#[gpui_kit::test]
fn a_key_of_a_gone_connection_says_so(cx: &mut TestAppContext) {
    assert_refused(cx, "lite", |cx, s| {
        click_id(cx, s.win, dbento_app::explorer::connection_id("lite"));
        (s.sidebar(cx)).update(cx, |sb, cx| sb.select_key("lite", 0, b"k".to_vec(), cx));
        install(cx, s, NO_LITE);
        cx.update_window(s.win, |_, w, cx| w.press("enter", cx))
            .unwrap();
    });
}

#[gpui_kit::test]
fn a_query_on_a_child_opens_on_the_child(cx: &mut TestAppContext) {
    let s = started(cx, PARENT);
    with_shell(cx, &s, |sh, w, cx| {
        sh.open_sql("srv/app", "SELECT 1", w, cx)
    });
    assert_eq!(tab_conns(cx, &s), ["srv/app"]);
    with_shell(cx, &s, |sh, w, cx| {
        sh.open_sql("srv/nope", "SELECT 1", w, cx)
    });
    assert_eq!(
        tab_conns(cx, &s),
        ["srv/app"],
        "an unresolved name opens nothing, not even on the active tab's"
    );
    assert_says_gone(cx, &s, "srv/nope");
}

#[gpui_kit::test]
fn duplicate_and_new_tab_stay_on_the_child(cx: &mut TestAppContext) {
    let s = started(cx, PARENT);
    with_shell(cx, &s, |sh, w, cx| {
        sh.open_connection_named("srv/booking", w, cx)
    });
    with_shell(cx, &s, |sh, w, cx| sh.duplicate_tab(0, w, cx));
    with_shell(cx, &s, |sh, w, cx| sh.new_tab(w, cx));
    assert_eq!(tab_conns(cx, &s), ["srv/booking"; 3]);
}

#[gpui_kit::test]
fn a_relation_and_a_filtered_preview_open_on_the_child(cx: &mut TestAppContext) {
    let s = started(cx, PARENT);
    let rel = RelationRef::new("public", "t");
    with_shell(cx, &s, |sh, w, cx| {
        sh.open_relation_named("srv/app", &rel, RelationKind::View, w, cx)
    });
    let opened = with_shell(cx, &s, |sh, w, cx| {
        sh.open_filtered("srv/app", &rel, "x = 1".into(), w, cx)
    });
    assert!(opened);
    let conns = tab_conns(cx, &s);
    assert!(
        !conns.is_empty() && conns.iter().all(|c| c == "srv/app"),
        "{conns:?}"
    );
}

#[gpui_kit::test]
fn the_explorers_open_relation_event_names_the_child(cx: &mut TestAppContext) {
    let s = started(cx, PARENT);
    let sidebar = s.sidebar(cx);
    sidebar.update(cx, |_, cx| {
        cx.emit(SidebarEvent::OpenRelation {
            connection: "srv/app".into(),
            rel: RelationRef::new("public", "t"),
            kind: RelationKind::View,
        })
    });
    cx.run_until_parked();
    assert_eq!(tab_conns(cx, &s), ["srv/app"]);
}

#[gpui_kit::test]
fn a_saved_query_in_a_child_folder_opens_on_the_child(cx: &mut TestAppContext) {
    let s = started(cx, PARENT);
    let dir = s.dir.path();
    std::fs::create_dir_all(dir.join("queries/srv/app")).unwrap();
    std::fs::write(dir.join("queries/srv/app/q.sql"), "SELECT 3").unwrap();
    let ws = s
        .shell
        .read_with(cx, |sh, _| sh.workspace().cloned().unwrap());
    let q = ws
        .saved_queries()
        .unwrap()
        .queries
        .into_iter()
        .find(|q| q.path() == Path::new("queries/srv/app/q.sql"))
        .unwrap();
    assert_eq!(q.connection(), Some("srv/app"));
    with_shell(cx, &s, |sh, w, cx| sh.open_saved(&q, w, cx));
    assert_eq!(tab_conns(cx, &s), ["srv/app"]);
}
