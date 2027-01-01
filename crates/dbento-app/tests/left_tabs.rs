//! Tabs whose connection is gone when their workspace opens: kept in the saved session, named
//! once in a notice, and back with their text when the connection is.
use std::path::{Path, PathBuf};

use crate::support::{click_id, label_of, present, services, settle_reload, start};
use dbento_app::app::{AppPaths, LeftOutTab, SavedState, TabState, TableState, WorkspaceSession};
use dbento_app::connection_dialog::Field;
use dbento_app::drafts::{Draft, Drafts};
use dbento_app::launch::Target;
use dbento_app::palette::PaletteCommand;
use dbento_app::persist::{load_json, save_json};
use dbento_app::restore::{
    discard_question, left_out, left_out_notice, plan_restore, rename_left_out,
};
use dbento_app::shell::{STALE_DIALOG, Shell};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

fn tab(conn: &str, draft: &str, number: Option<usize>) -> TabState {
    TabState {
        connection: conn.into(),
        draft: draft.into(),
        number,
        ..Default::default()
    }
}
fn left(conn: &str, draft: &str, told: bool) -> LeftOutTab {
    LeftOutTab {
        tab: tab(conn, draft, None),
        told,
    }
}
fn session(tabs: Vec<TabState>, active: usize, left_out: Vec<LeftOutTab>) -> WorkspaceSession {
    WorkspaceSession {
        workspace: "/ws".into(),
        tabs,
        active: Some(active),
        left_out,
        ..Default::default()
    }
}
fn draft(id: &str, conn: &str, sql: &str) -> Draft {
    Draft::new(id, Path::new("/ws"), conn, None, sql)
}

#[test]
fn left_out_tabs_are_the_carried_ones_then_new_ones_then_orphans() {
    let s = session(
        vec![tab("orders", "b", Some(2)), tab("lite", "a", None)],
        1,
        vec![left("old", "c", true), left("lite", "d", true)],
    );
    let drafts = [
        draft("b", "orders", "SELECT b"),
        draft("c", "old", "SELECT c"),
        draft("e", "gone", "SELECT e"),
        draft("f", "lite", "SELECT f"),
    ];
    let got = left_out(Some(&s), &drafts, &["lite"]);
    let want = [
        left("old", "c", true),
        LeftOutTab {
            tab: tab("orders", "b", Some(2)),
            told: false,
        },
        left("gone", "e", false),
    ];
    assert_eq!(got, want);
}

#[test]
fn a_carried_tab_comes_back_once_and_the_active_tab_stays_the_active_one() {
    let mut carried = left("orders", "c", true);
    carried.tab.number = Some(5);
    // The draft of `b` is named by both lists, as after an older Dbento wrote the file.
    let s = session(
        vec![
            tab("gone", "x", None),
            tab("orders", "b", None),
            tab("lite", "a", None),
        ],
        2,
        vec![left("orders", "b", true), carried],
    );
    let drafts = vec![draft("c", "orders", "SELECT c")];
    let (tabs, active) = plan_restore(Some(&s), drafts, &["lite", "orders"]);
    let ids: Vec<_> = tabs.iter().map(|t| t.draft.as_str()).collect();
    assert_eq!(ids, ["b", "a", "c"]);
    assert_eq!(tabs[2].sql.as_deref(), Some("SELECT c"));
    assert_eq!(tabs[2].number, Some(5));
    assert_eq!(active, Some(1));
}

#[test]
fn the_notice_counts_what_is_new_and_names_three_connections() {
    let says = |conns: &[&str]| {
        let tabs: Vec<_> = conns.iter().map(|c| left(c, "d", false)).collect();
        left_out_notice(&tabs)
    };
    assert_eq!(says(&[]), None);
    assert_eq!(left_out_notice(&[left("orders", "a", true)]), None);
    assert_eq!(
        says(&["orders"]).as_deref(),
        Some(
            "1 tab was left closed because the connection \"orders\" is not in this workspace. \
             It comes back when the connection does. To discard it, use \"Discard left-closed \
             tabs\" in the command palette."
        )
    );
    assert_eq!(
        says(&["orders", "orders"]).as_deref(),
        Some(
            "2 tabs were left closed because the connection \"orders\" is not in this workspace. \
             They come back when it does. To discard them, use \"Discard left-closed tabs\" in \
             the command palette."
        )
    );
    assert_eq!(
        says(&["a", "b", "a"]).as_deref(),
        Some(
            "3 tabs were left closed because the connections \"a\" and \"b\" are not in this \
             workspace. They come back when their connections do. To discard them, use \
             \"Discard left-closed tabs\" in the command palette."
        )
    );
    assert_eq!(
        says(&["a", "b", "c", "d", "e"]).as_deref(),
        Some(
            "5 tabs were left closed because the connections \"a\", \"b\", \"c\" and 2 more are \
             not in this workspace. They come back when their connections do. To discard them, \
             use \"Discard left-closed tabs\" in the command palette."
        )
    );
    let odd = says(&["a\n\u{202e}b"]).unwrap();
    assert!(odd.contains("\"a\\u{a}\\u{202e}b\""), "{odd}");
}

#[test]
fn the_question_counts_the_tabs_and_names_three_connections() {
    let asks = |conns: &[&str]| {
        let tabs: Vec<_> = conns.iter().map(|c| left(c, "d", true)).collect();
        discard_question(&tabs)
    };
    let says = |title: &str, detail: &str| Some((title.to_owned(), detail.to_owned()));
    assert_eq!(asks(&[]), None);
    assert_eq!(
        asks(&["a"]),
        says(
            "Discard 1 closed tab?",
            "The connection \"a\" is not in this workspace. Any unsaved SQL and table filters in \
             this tab are deleted for good. Saved query files are kept."
        )
    );
    assert_eq!(
        asks(&["a", "b", "a"]),
        says(
            "Discard 3 closed tabs?",
            "The connections \"a\" and \"b\" are not in this workspace. Any unsaved SQL and \
             table filters in these tabs are deleted for good. Saved query files are kept."
        )
    );
    let (_, many) = asks(&["a", "b", "c", "d", "e\u{202e}"]).unwrap();
    let names = "The connections \"a\", \"b\", \"c\" and 2 more are not";
    assert!(many.starts_with(names), "{many}");
    let (_, odd) = asks(&["a\u{202e}b"]).unwrap();
    assert!(odd.contains("\"a\\u{202e}b\""), "{odd}");
}

#[test]
fn carried_tabs_follow_a_connection_renamed_in_the_app() {
    let mut tabs = vec![
        left("orders", "a", true),
        left("orders/x", "b", true),
        left("orders2", "c", true),
    ];
    tabs[0].tab.file = Some("queries/orders/q.sql".into());
    rename_left_out(&mut tabs, "orders", "shop", true);
    let names: Vec<_> = tabs.iter().map(|t| t.tab.connection.as_str()).collect();
    assert_eq!(names, ["shop", "shop/x", "orders2"]);
    assert_eq!(
        tabs[0].tab.file.as_deref(),
        Some(Path::new("queries/shop/q.sql"))
    );
}

#[test]
fn an_old_session_loads_and_one_with_nothing_left_out_writes_no_new_key() {
    let old = r#"{"sessions":[{"workspace":"/ws","tabs":[{"connection":"a","draft":"d"}]}]}"#;
    let s: SavedState = serde_json::from_str(old).unwrap();
    assert!(s.sessions[0].left_out.is_empty());
    let text = serde_json::to_string(&s).unwrap();
    assert!(!text.contains("left_out"), "{text}");
}

const LITE: &str = "[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
const ORDERS: &str = "[connections.orders]\nengine = \"sqlite\"\npath = \"orders.db\"\n";
const ONE: &str = "1 tab was left closed because the connection \"orders\" is not in this \
                   workspace. It comes back when the connection does. To discard it, use \
                   \"Discard left-closed tabs\" in the command palette.";

pub(crate) struct App {
    dir: tempfile::TempDir,
    files: tempfile::TempDir,
    pub(crate) win: AnyWindowHandle,
    pub(crate) shell: Entity<Shell>,
}
impl App {
    fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap()
    }
    fn drafts(&self) -> Drafts {
        Drafts::new(AppPaths::in_dir(self.files.path()).drafts)
    }
    fn saved(&self) -> WorkspaceSession {
        let s: SavedState = load_json(&AppPaths::in_dir(self.files.path()).state).value;
        s.session(&self.root()).cloned().unwrap_or_default()
    }
    // Leaves this window as a crash would and starts again with these connections.
    fn restart(&mut self, cx: &mut TestAppContext, conns: &[&str]) {
        declare(self.dir.path(), conns);
        (self.win, self.shell) = launch(cx, self.dir.path(), self.files.path());
    }
    // Per tab: title, SQL and saved query.
    fn tabs(&self, cx: &mut TestAppContext) -> Vec<(String, String, Option<PathBuf>)> {
        self.shell.read_with(cx, |s, cx| {
            let of = |t: &Entity<_>| {
                let t: &dbento_app::query_tab::QueryTab = t.read(cx);
                (t.title(), t.sql(cx), t.file().map(Path::to_path_buf))
            };
            s.tabs().iter().map(of).collect()
        })
    }
    fn notice(&self, cx: &mut TestAppContext) -> Option<String> {
        label_of(cx, self.win, "notice")
    }
    fn close_all(&self, cx: &mut TestAppContext) {
        let shell = self.shell.clone();
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.close_tabs_except(None, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        if present(cx, self.win, "discard-close") {
            click_id(cx, self.win, "discard-close");
        }
    }
    // Chooses "Discard left-closed tabs" as the palette does.
    fn discard(&self, cx: &mut TestAppContext) {
        let shell = self.shell.clone();
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.run_palette_command(PaletteCommand::DiscardLeftTabs, w, cx)
            })
        })
        .unwrap();
        cx.run_until_parked();
    }
    fn reload(&self, cx: &mut TestAppContext, conns: &[&str]) {
        declare(self.dir.path(), conns);
        let shell = self.shell.clone();
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.reload_workspace(w, cx))
        })
        .unwrap();
        settle_reload(cx, &shell);
    }
    // The draft ids of the tabs the saved session carries closed.
    fn left(&self) -> Vec<String> {
        let left = self.saved().left_out;
        left.into_iter().map(|l| l.tab.draft).collect()
    }
    // The ids of the workspace's drafts on disk, sorted.
    pub(crate) fn kept(&self) -> Vec<String> {
        let drafts = self.drafts().load(&self.root());
        let mut ids: Vec<_> = drafts.into_iter().map(|d| d.id).collect();
        ids.sort();
        ids
    }
    fn switch(&self, cx: &mut TestAppContext, dir: &Path) {
        let (shell, dir) = (self.shell.clone(), dir.to_path_buf());
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.switch_workspace(dir, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    }
}
fn declare(dir: &Path, conns: &[&str]) {
    let text = format!("dbento = 1\n{}", conns.concat());
    std::fs::write(dir.join("dbento.toml"), text).unwrap();
}
fn launch(cx: &mut TestAppContext, dir: &Path, files: &Path) -> (AnyWindowHandle, Entity<Shell>) {
    let target = Some(Target::Workspace(dir.into()));
    let (win, shell) = start(cx, services(files), target).unwrap();
    present(cx, win, "connection-list");
    (win, shell)
}
// The app on a workspace declaring `conns`, over a saved session of `tabs`, `active` the active
// one, and the drafts `(id, connection, sql, label)`.
fn app(
    cx: &mut TestAppContext,
    conns: &[&str],
    tabs: Vec<TabState>,
    active: usize,
    drafts: &[(&str, &str, &str, Option<&str>)],
) -> App {
    crate::support::init(cx);
    crate::support::init_tokio(cx);
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let paths = AppPaths::in_dir(files.path());
    let mut state = SavedState::default();
    if !tabs.is_empty() {
        state.put_session(WorkspaceSession {
            workspace: root.clone(),
            ..session(tabs, active, Vec::new())
        });
    }
    save_json(&paths.state, &state).unwrap();
    let store = Drafts::new(paths.drafts);
    for (id, conn, sql, label) in drafts {
        let d = Draft::new(id, &root, conn, None, sql).with_label(*label);
        store.write(&d).unwrap();
    }
    declare(dir.path(), conns);
    let (win, shell) = launch(cx, dir.path(), files.path());
    App {
        dir,
        files,
        win,
        shell,
    }
}

#[gpui_kit::test]
fn a_left_out_tab_survives_every_later_save_and_comes_back_whole(cx: &mut TestAppContext) {
    let mut bound = tab("orders", "d1", None);
    bound.file = Some("queries/orders/q.sql".into());
    let mut table = tab("orders", "d3", None);
    table.table = Some(TableState {
        schema: "main".into(),
        name: "t".into(),
        browse: None,
    });
    let tabs = vec![
        tab("orders", "d0", Some(7)),
        bound,
        tab("lite", "d2", Some(1)),
        table.clone(),
    ];
    let mut a = app(
        cx,
        &[LITE],
        tabs,
        2,
        &[
            ("d0", "orders", "SELECT 'zero'", Some("Mine")),
            ("d1", "orders", "SELECT 'one'", None),
            ("d2", "lite", "SELECT 'two'", None),
            ("d3", "orders", "SELECT 'three'", None),
        ],
    );
    let q = a.dir.path().join("queries/orders");
    std::fs::create_dir_all(&q).unwrap();
    std::fs::write(q.join("q.sql"), "SELECT 'saved'").unwrap();
    let texts = |a: &App, cx: &mut TestAppContext| -> Vec<String> {
        a.tabs(cx).into_iter().map(|t| t.1).collect()
    };
    assert_eq!(texts(&a, cx), ["SELECT 'two'"]);
    assert_eq!(a.shell.read_with(cx, |s, _| s.active()), Some(0));

    // A new tab counts on past the closed one's number.
    let shell = a.shell.clone();
    cx.update_window(a.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_connection_named("lite", w, cx))
    })
    .unwrap();
    assert_eq!(a.tabs(cx)[1].0, "Query 8");

    a.close_all(cx);
    assert!(a.tabs(cx).is_empty());
    let other = tempfile::tempdir().unwrap();
    declare(other.path(), &[LITE]);
    a.switch(cx, other.path());
    let root = a.root();
    a.switch(cx, &root);
    a.restart(cx, &[LITE]);
    assert_eq!(a.saved().left_out.len(), 3);
    assert_eq!(a.drafts().load(&root).len(), 3, "their drafts are kept");

    a.restart(cx, &[LITE, ORDERS]);
    let rel = PathBuf::from("queries/orders/q.sql");
    let back = [
        ("Mine".to_owned(), "SELECT 'zero'".to_owned(), None),
        ("q.sql".to_owned(), "SELECT 'one'".to_owned(), Some(rel)),
        ("main.t".to_owned(), "SELECT 'three'".to_owned(), None),
    ];
    assert_eq!(a.tabs(cx), back);
    let saved = a.saved();
    assert!(saved.left_out.is_empty(), "no longer carried");
    assert_eq!(saved.tabs[0].number, Some(7));
    assert_eq!(saved.tabs[2].table, table.table);
    a.restart(cx, &[LITE, ORDERS]);
    assert_eq!(a.tabs(cx), back, "they come back once");
}

#[gpui_kit::test]
fn the_notice_tells_of_the_same_tab_once_and_of_a_new_one_again(cx: &mut TestAppContext) {
    let tabs = vec![tab("orders", "d0", Some(1)), tab("lite", "d1", Some(2))];
    let mut a = app(cx, &[LITE], tabs, 0, &[("d0", "orders", "SELECT 0", None)]);
    assert_eq!(a.notice(cx).as_deref(), Some(ONE));
    a.restart(cx, &[LITE]);
    assert_eq!(a.notice(cx), None, "told already");
    a.restart(cx, &[ORDERS]);
    assert_eq!(a.tabs(cx).len(), 1, "orders is back");
    let says = a.notice(cx).unwrap_or_default();
    assert!(says.contains("connection \"lite\""), "{says}");
    a.restart(cx, &[LITE]);
    assert_eq!(a.notice(cx).as_deref(), Some(ONE), "left out anew");
}

#[gpui_kit::test]
fn every_tab_left_out_leaves_an_empty_strip_that_still_carries_them(cx: &mut TestAppContext) {
    let tabs = vec![tab("orders", "d0", Some(1)), tab("orders", "d1", Some(2))];
    let mut a = app(cx, &[LITE], tabs, 1, &[("d0", "orders", "SELECT 0", None)]);
    assert!(a.tabs(cx).is_empty());
    assert_eq!(a.shell.read_with(cx, |s, _| s.active()), None);
    assert!(a.notice(cx).unwrap_or_default().starts_with("2 tabs were"));
    a.restart(cx, &[LITE, ORDERS]);
    let titles: Vec<_> = a.tabs(cx).into_iter().map(|t| (t.0, t.1)).collect();
    assert_eq!(
        titles,
        [
            ("Query 1".to_owned(), "SELECT 0".to_owned()),
            ("Query 2".to_owned(), String::new())
        ]
    );
}

#[gpui_kit::test]
fn a_draft_no_session_names_is_told_of_once_and_comes_back(cx: &mut TestAppContext) {
    let gone = [("d0", "orders", "SELECT 0", Some("Mine"))];
    let mut a = app(cx, &[LITE], Vec::new(), 0, &gone);
    assert_eq!(a.notice(cx).as_deref(), Some(ONE));
    a.restart(cx, &[LITE]);
    assert_eq!(a.notice(cx), None);
    a.restart(cx, &[LITE, ORDERS]);
    assert_eq!(
        a.tabs(cx),
        [("Mine".to_owned(), "SELECT 0".to_owned(), None)]
    );
}

#[gpui_kit::test]
fn a_rename_in_the_app_takes_the_closed_tabs_along(cx: &mut TestAppContext) {
    let tabs = vec![tab("orders", "d0", Some(1))];
    let mut a = app(cx, &[LITE], tabs, 0, &[("d0", "orders", "SELECT 0", None)]);
    // The connection returns by a hand edit while the workspace is open, then is renamed.
    declare(a.dir.path(), &[LITE, ORDERS]);
    let shell = a.shell.clone();
    cx.update_window(a.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.reload_workspace(w, cx))
    })
    .unwrap();
    settle_reload(cx, &shell);
    cx.update_window(a.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.edit_connection("orders", w, cx))
    })
    .unwrap();
    let input = shell.read_with(cx, |s, cx| {
        let form = s.connection_form().expect("the dialog").read(cx);
        form.input(Field::Name).clone()
    });
    cx.update_window(a.win, |_, w, cx| {
        input.update(cx, |i, cx| i.set_value("shop", w, cx))
    })
    .unwrap();
    click_id(cx, a.win, "conn-save");
    assert_eq!(a.saved().left_out[0].tab.connection, "shop");
    a.restart(
        cx,
        &[
            LITE,
            &ORDERS.replace("connections.orders", "connections.shop"),
        ],
    );
    assert_eq!(a.tabs(cx)[0].1, "SELECT 0");
}

#[gpui_kit::test]
fn a_draftless_tab_on_a_database_of_a_connection_comes_back(cx: &mut TestAppContext) {
    const SRV: &str = "[connections.srv]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\n\
                       port = 9\ndatabase = \"x\"\nuser = \"x\"\ndatabases = [\"app\"]\n";
    let rel = PathBuf::from("queries/srv/q.sql");
    let mut table = tab("srv/app", "d0", None);
    table.table = Some(TableState {
        schema: "public".into(),
        name: "t".into(),
        browse: None,
    });
    let mut bound = tab("srv/app", "d1", None);
    bound.file = Some(rel.clone());
    let mut a = app(cx, &[LITE], vec![table, bound], 0, &[]);
    let q = a.dir.path().join(&rel);
    std::fs::create_dir_all(q.parent().unwrap()).unwrap();
    std::fs::write(&q, "SELECT 'saved'").unwrap();
    assert_eq!(a.saved().left_out.len(), 2, "carried while srv is gone");
    a.restart(cx, &[LITE, SRV]);
    let titles: Vec<_> = a.tabs(cx).into_iter().map(|t| (t.0, t.2)).collect();
    assert_eq!(
        titles,
        [
            ("public.t".to_owned(), None),
            ("q.sql".to_owned(), Some(rel))
        ]
    );
    assert!(a.saved().left_out.is_empty(), "no longer carried");
}

#[gpui_kit::test]
fn another_workspace_carries_none_of_them(cx: &mut TestAppContext) {
    let a = app(cx, &[LITE], vec![tab("orders", "d0", Some(1))], 0, &[]);
    let other = tempfile::tempdir().unwrap();
    declare(other.path(), &[LITE]);
    a.switch(cx, other.path());
    let s: SavedState = load_json(&AppPaths::in_dir(a.files.path()).state).value;
    let there = std::fs::canonicalize(other.path()).unwrap();
    assert!(s.session(&there).unwrap().left_out.is_empty());
    assert_eq!(a.saved().left_out.len(), 1);
}

const DISCARD: &str = "discard-left-tabs";
const KEEP: &str = "keep-left-tabs";
const NONE_LEFT: &str = "No left-closed tabs to discard.";
const BAD_TOML: &str = "dbento.toml can't be read right now. Fix it, then discard the tabs.";

// Two tabs left closed on `orders`, and `d2` open on `lite`.
pub(crate) fn two_left(cx: &mut TestAppContext) -> App {
    let tabs = vec![
        tab("orders", "d0", Some(1)),
        tab("orders", "d1", Some(2)),
        tab("lite", "d2", Some(3)),
    ];
    let drafts = [
        ("d0", "orders", "SELECT 0", None),
        ("d1", "orders", "SELECT 1", None),
        ("d2", "lite", "SELECT 2", None),
    ];
    app(cx, &[LITE], tabs, 2, &drafts)
}

#[gpui_kit::test]
fn the_notice_names_the_command(cx: &mut TestAppContext) {
    let label = PaletteCommand::DiscardLeftTabs.label();
    assert_eq!(label, "Discard left-closed tabs\u{2026}");
    assert!(PaletteCommand::ALL.contains(&PaletteCommand::DiscardLeftTabs));
    let a = app(cx, &[LITE], vec![tab("orders", "d0", None)], 0, &[]);
    let says = a.notice(cx).unwrap_or_default();
    let named = format!("\"{}\"", label.trim_end_matches('\u{2026}'));
    assert!(says.contains(&named), "{says}");
}

#[gpui_kit::test]
fn discarding_left_tabs_removes_their_drafts_and_they_stay_gone(cx: &mut TestAppContext) {
    let mut a = two_left(cx);
    let q = a.dir.path().join("queries/orders/q.sql");
    std::fs::create_dir_all(q.parent().unwrap()).unwrap();
    std::fs::write(&q, "SELECT 'saved'").unwrap();
    a.discard(cx);
    let detail = label_of(cx, a.win, "confirm-detail").unwrap_or_default();
    assert!(detail.contains("\"orders\" is not in"), "{detail}");
    assert_eq!(
        a.kept(),
        ["d0", "d1", "d2"],
        "nothing goes before the answer"
    );
    click_id(cx, a.win, DISCARD);
    assert!(a.left().is_empty());
    assert_eq!(a.kept(), ["d2"], "the open tab keeps its draft");
    assert!(q.exists(), "saved queries stay");
    assert_eq!(a.tabs(cx).len(), 1);
    a.discard(cx);
    assert!(!present(cx, a.win, DISCARD), "nothing is left to ask about");
    assert_eq!(a.notice(cx).as_deref(), Some(NONE_LEFT));
    a.restart(cx, &[LITE, ORDERS]);
    let texts: Vec<_> = a.tabs(cx).into_iter().map(|t| t.1).collect();
    assert_eq!(texts, ["SELECT 2"]);
}

#[gpui_kit::test]
fn keep_discards_nothing(cx: &mut TestAppContext) {
    let a = two_left(cx);
    let nothing_gone = |a: &App| {
        assert_eq!(a.left(), ["d0", "d1"]);
        assert_eq!(a.kept(), ["d0", "d1", "d2"]);
    };
    a.discard(cx);
    click_id(cx, a.win, KEEP);
    assert!(!present(cx, a.win, "confirm-dialog"));
    nothing_gone(&a);
    for key in ["escape", "enter"] {
        a.discard(cx);
        assert!(present(cx, a.win, DISCARD), "{key}");
        cx.update_window(a.win, |_, w, cx| w.press(key, cx))
            .unwrap();
        assert!(!present(cx, a.win, "confirm-dialog"), "{key}");
        nothing_gone(&a);
    }
}

#[gpui_kit::test]
fn a_connection_back_while_asking_keeps_its_tabs(cx: &mut TestAppContext) {
    let tabs = vec![tab("orders", "d0", None), tab("gone", "d1", None)];
    let drafts = [
        ("d0", "orders", "SELECT 0", None),
        ("d1", "gone", "SELECT 1", None),
    ];
    let mut a = app(cx, &[LITE], tabs, 0, &drafts);
    a.discard(cx);
    assert!(present(cx, a.win, DISCARD));
    a.reload(cx, &[LITE, ORDERS]);
    click_id(cx, a.win, DISCARD);
    assert_eq!(a.left(), ["d0"]);
    assert_eq!(a.kept(), ["d0"]);
    a.discard(cx);
    assert!(!present(cx, a.win, DISCARD), "orders resolves");
    assert_eq!(a.notice(cx).as_deref(), Some(NONE_LEFT));
    a.restart(cx, &[LITE, ORDERS]);
    assert_eq!(a.tabs(cx)[0].1, "SELECT 0");
}

// `orders` resolves when the question is asked, so its tab is not in it.
#[gpui_kit::test]
fn a_connection_gone_while_asking_keeps_the_tab_nobody_asked_about(cx: &mut TestAppContext) {
    let tabs = vec![tab("orders", "d0", None), tab("gone", "d1", None)];
    let drafts = [
        ("d0", "orders", "SELECT 0", None),
        ("d1", "gone", "SELECT 1", None),
    ];
    let a = app(cx, &[LITE], tabs, 0, &drafts);
    a.reload(cx, &[LITE, ORDERS]);
    a.discard(cx);
    assert!(present(cx, a.win, DISCARD));
    a.reload(cx, &[LITE]);
    click_id(cx, a.win, DISCARD);
    assert_eq!(a.left(), ["d0"]);
    assert_eq!(a.kept(), ["d0"]);
}

#[gpui_kit::test]
fn a_discard_whose_connections_all_came_back_says_the_tabs_were_kept(cx: &mut TestAppContext) {
    const SHOP: &str = "[connections.shop]\nengine = \"sqlite\"\npath = \"shop.db\"\n";
    for (conns, says) in [
        (
            &["orders"][..],
            "The connection is back, so the tab was kept.",
        ),
        (
            &["orders", "orders"],
            "The connection is back, so the tabs were kept.",
        ),
        (
            &["orders", "shop"],
            "The connections are back, so the tabs were kept.",
        ),
    ] {
        let ids = ["d0", "d1"];
        let tabs = conns.iter().zip(ids).map(|(c, id)| tab(c, id, None));
        let a = app(cx, &[LITE], tabs.collect(), 0, &[]);
        a.discard(cx);
        a.reload(cx, &[LITE, ORDERS, SHOP]);
        click_id(cx, a.win, DISCARD);
        assert_eq!(a.notice(cx).as_deref(), Some(says));
        assert_eq!(a.left(), ids[..conns.len()]);
    }
}

// The loaded workspace may be older than the file, which may have the connection again.
#[gpui_kit::test]
fn nothing_is_discarded_while_the_toml_cannot_be_read(cx: &mut TestAppContext) {
    const BROKEN: &str = "[connections.orders\n";
    let a = two_left(cx);
    let nothing_gone = |a: &App| {
        assert_eq!(a.left(), ["d0", "d1"]);
        assert_eq!(a.kept(), ["d0", "d1", "d2"]);
    };
    a.discard(cx);
    a.reload(cx, &[LITE, BROKEN]);
    click_id(cx, a.win, DISCARD);
    assert_eq!(a.notice(cx).as_deref(), Some(BAD_TOML), "broken meanwhile");
    nothing_gone(&a);
    a.discard(cx);
    assert!(!present(cx, a.win, DISCARD), "nothing is offered");
    assert_eq!(a.notice(cx).as_deref(), Some(BAD_TOML));
    a.reload(cx, &[LITE]);
    a.discard(cx);
    click_id(cx, a.win, DISCARD);
    assert!(a.left().is_empty(), "the file reads again");
}

#[gpui_kit::test]
fn another_workspace_while_asking_discards_nothing(cx: &mut TestAppContext) {
    let a = two_left(cx);
    let other = tempfile::tempdir().unwrap();
    declare(other.path(), &[LITE]);
    a.discard(cx);
    assert!(present(cx, a.win, DISCARD));
    a.switch(cx, other.path());
    click_id(cx, a.win, DISCARD);
    assert_eq!(a.notice(cx).as_deref(), Some(STALE_DIALOG));
    assert_eq!(a.left(), ["d0", "d1"]);
    assert_eq!(a.kept(), ["d0", "d1", "d2"]);
}

#[gpui_kit::test]
fn a_left_tab_without_a_draft_is_discarded(cx: &mut TestAppContext) {
    let mut a = app(cx, &[LITE], vec![tab("orders", "d0", Some(1))], 0, &[]);
    assert_eq!(a.left(), ["d0"]);
    a.discard(cx);
    click_id(cx, a.win, DISCARD);
    assert!(a.left().is_empty());
    a.restart(cx, &[LITE, ORDERS]);
    assert!(a.tabs(cx).is_empty());
}

#[gpui_kit::test]
fn a_draft_that_cannot_be_removed_keeps_its_tab(cx: &mut TestAppContext) {
    let a = two_left(cx);
    // A folder in the draft's place is the one failure every platform gives.
    let stuck = a.drafts().path_of("d0").unwrap();
    std::fs::remove_file(&stuck).unwrap();
    std::fs::create_dir(&stuck).unwrap();
    a.discard(cx);
    click_id(cx, a.win, DISCARD);
    let one = "1 closed tab could not be discarded.";
    assert_eq!(a.notice(cx).as_deref(), Some(one));
    assert_eq!(a.left(), ["d0"], "the other one is gone");
    assert_eq!(a.kept(), ["d2"]);
    std::fs::remove_dir(&stuck).unwrap();
    a.discard(cx);
    click_id(cx, a.win, DISCARD);
    assert!(a.left().is_empty(), "a second try takes it");
}
