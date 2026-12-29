//! A dialog that outlives a workspace switch acts on nothing in the new workspace, even when a
//! connection there has the same name; a reload of the same folder leaves it working.
use crate::derived_tabs::{install, tab_conns, with_shell};
use crate::support::{
    Started, app_sqlite, click_id, file_opened, label_of, name, palette_pick, palette_rows,
    present, saved_query, started, wait_real,
};
use dbento_app::palette::Mode;
use dbento_app::shell::{STALE_DIALOG, STALE_LIST};
use dbento_core::{Engine, HiddenColumn, RelationRef, WorkspaceItem};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

const APP: &str = "dbento = 1\n[connections.app]\nengine = \"sqlite\"\npath = \"app.db\"\n";
const TREE: &str = "dbento = 1\n[folders.team]\ncolor = \"blue\"\n\n[connections.app]\nengine = \"sqlite\"\npath = \"app.db\"\nfolder = \"team\"\n\n[connections.srv]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n";

#[test]
fn the_notices_say_what_to_do() {
    assert_eq!(
        STALE_LIST,
        "This list was for a workspace that is no longer open. Open it again and pick there."
    );
    assert_eq!(
        STALE_DIALOG,
        "This dialog was for a workspace that is no longer open, so nothing was changed."
    );
}

// app.sqlite in `dir`, with a table the palette can be narrowed to.
fn orders_file(dir: &std::path::Path) -> std::path::PathBuf {
    let path = app_sqlite(dir);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE orders(id INTEGER PRIMARY KEY)")
        .unwrap();
    path
}

// The app on a database file named app.sqlite, whose connection is `app`.
fn on_file(cx: &mut TestAppContext) -> Started {
    let dir = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &orders_file(dir.path()));
    let (files, win, shell) = (o.files, o.win, o.shell);
    present(cx, win, "connection-list");
    Started {
        dir,
        files,
        win,
        shell,
    }
}

// The system hands over another app.sqlite, whose connection is `app` too.
fn hand_over(cx: &mut TestAppContext, s: &Started) -> tempfile::TempDir {
    let other = tempfile::tempdir().unwrap();
    let path = orders_file(other.path());
    with_shell(cx, s, |sh, w, cx| sh.open_requested(path.clone(), w, cx));
    let open = (s.shell).read_with(cx, |sh, _| sh.file().map(|f| f.path.clone()));
    assert_eq!(open, Some(path), "the other file is open");
    let conn = (s.shell).read_with(cx, |sh, _| {
        sh.workspace().unwrap().connections()[0].name().to_owned()
    });
    assert_eq!(conn, "app", "under the same connection name");
    other
}

fn assert_stale(cx: &mut TestAppContext, s: &Started, before: usize, says: &str) {
    assert_eq!(tab_conns(cx, s).len(), before, "nothing opened");
    assert_eq!(label_of(cx, s.win, "notice").as_deref(), Some(says));
}

// Hands over the other file, runs `pick`, and expects no tab and the notice.
fn refused_after_hand_over(
    cx: &mut TestAppContext,
    s: &Started,
    pick: impl FnOnce(&mut TestAppContext),
) {
    let _other = hand_over(cx, s);
    let before = tab_conns(cx, s).len();
    pick(cx);
    assert_stale(cx, s, before, STALE_LIST);
}

fn pick_first(cx: &mut TestAppContext, s: &Started) {
    click_id(cx, s.win, ("pick-connection", 0usize));
}

fn ask_history(cx: &mut TestAppContext, s: &Started) {
    with_shell(cx, s, |sh, w, cx| sh.open_history("old", "SELECT 1", w, cx));
    assert!(present(cx, s.win, "pick-connection-dialog"));
}

fn ask_saved(cx: &mut TestAppContext, s: &Started) {
    let q = saved_query(cx, s, "queries/old/a.sql", "SELECT 2");
    with_shell(cx, s, |sh, w, cx| sh.open_saved(&q, w, cx));
    assert!(present(cx, s.win, "pick-connection-dialog"));
}

fn ask_new_tab(cx: &mut TestAppContext, s: &Started) {
    cx.update_window(s.win, |_, w, cx| w.press("ctrl-t", cx))
        .unwrap();
    assert!(present(cx, s.win, "pick-connection-dialog"));
}

fn palette(cx: &mut TestAppContext, s: &Started, typed: &str) {
    with_shell(cx, s, |sh, w, cx| sh.open_palette(Mode::All, w, cx));
    cx.update_window(s.win, |_, w, cx| w.input(typed, cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_history_pick_opens_nothing_on_another_file_of_the_same_name(cx: &mut TestAppContext) {
    let s = on_file(cx);
    ask_history(cx, &s);
    refused_after_hand_over(cx, &s, |cx| pick_first(cx, &s));
}

#[gpui_kit::test]
fn a_saved_query_pick_opens_nothing_in_another_workspace(cx: &mut TestAppContext) {
    let s = started(cx, APP);
    ask_saved(cx, &s);
    refused_after_hand_over(cx, &s, |cx| pick_first(cx, &s));
}

#[gpui_kit::test]
fn a_new_tab_pick_opens_nothing_in_another_workspace(cx: &mut TestAppContext) {
    let s = started(cx, APP);
    ask_new_tab(cx, &s);
    refused_after_hand_over(cx, &s, |cx| pick_first(cx, &s));
}

#[gpui_kit::test]
fn a_palette_table_opens_nothing_on_another_file_of_the_same_name(cx: &mut TestAppContext) {
    let s = on_file(cx);
    palette(cx, &s, "ord");
    palette_pick(cx, s.win, "Search tables in app");
    let row = "orders \u{b7} app";
    wait_real(cx, "the table", |cx| {
        palette_rows(cx, s.win).iter().any(|r| r == row)
    });
    refused_after_hand_over(cx, &s, |cx| palette_pick(cx, s.win, row));
}

#[gpui_kit::test]
fn a_palette_connection_opens_nothing_on_another_file_of_the_same_name(cx: &mut TestAppContext) {
    let s = on_file(cx);
    palette(cx, &s, "app");
    refused_after_hand_over(cx, &s, |cx| palette_pick(cx, s.win, "app"));
}

#[gpui_kit::test]
fn a_palette_query_opens_nothing_in_another_workspace(cx: &mut TestAppContext) {
    let s = started(cx, APP);
    saved_query(cx, &s, "queries/app/report.sql", "SELECT 3");
    palette(cx, &s, "report");
    let row = "app/report.sql";
    wait_real(cx, "the query", |cx| {
        palette_rows(cx, s.win).iter().any(|r| r == row)
    });
    refused_after_hand_over(cx, &s, |cx| palette_pick(cx, s.win, row));
}

#[gpui_kit::test]
fn a_reload_of_the_same_folder_leaves_every_pick_working(cx: &mut TestAppContext) {
    let s = started(cx, APP);
    saved_query(cx, &s, "queries/app/report.sql", "SELECT 3");
    type Ask = fn(&mut TestAppContext, &Started);
    let asks: [Ask; 3] = [ask_new_tab, ask_history, ask_saved];
    for (n, ask) in asks.into_iter().enumerate() {
        ask(cx, &s);
        install(cx, &s, &format!("{APP}# {n}\n"));
        pick_first(cx, &s);
        assert_eq!(tab_conns(cx, &s).len(), n + 1);
    }
    for (n, row) in ["app", "app/report.sql"].into_iter().enumerate() {
        palette(cx, &s, row);
        install(cx, &s, &format!("{APP}# {row}\n"));
        palette_pick(cx, s.win, row);
        assert_eq!(tab_conns(cx, &s).len(), n + 4, "{row}");
    }
}

// Opens `ask` in one workspace, switches to a second one with the same dbento.toml, answers with
// `reply` and expects the second file untouched.
fn changes_nothing(
    cx: &mut TestAppContext,
    ask: impl FnOnce(&mut TestAppContext, &Started),
    reply: impl FnOnce(&mut TestAppContext, &Started),
) {
    let s = started(cx, TREE);
    ask(cx, &s);
    let other = tempfile::tempdir().unwrap();
    let toml = other.path().join("dbento.toml");
    std::fs::write(&toml, TREE).unwrap();
    let dir = other.path().to_path_buf();
    with_shell(cx, &s, |sh, w, cx| sh.switch_workspace(dir, w, cx));
    let open = (s.shell).read_with(cx, |sh, _| sh.workspace().unwrap().dir().to_path_buf());
    assert_eq!(open, std::fs::canonicalize(other.path()).unwrap());
    reply(cx, &s);
    assert_eq!(std::fs::read_to_string(&toml).unwrap(), TREE);
    assert_stale(cx, &s, 0, STALE_DIALOG);
}

fn team() -> WorkspaceItem {
    WorkspaceItem::Folder("team".parse().unwrap())
}

fn app() -> WorkspaceItem {
    WorkspaceItem::Connection("app".to_owned())
}

#[gpui_kit::test]
fn a_late_delete_removes_nothing_from_another_workspace(cx: &mut TestAppContext) {
    for item in [app(), team()] {
        changes_nothing(
            cx,
            |cx, s| with_shell(cx, s, |sh, w, cx| sh.delete_item(&item, w, cx)),
            |cx, s| click_id(cx, s.win, "delete-ok"),
        );
    }
}

#[gpui_kit::test]
fn a_late_rename_changes_nothing_in_another_workspace(cx: &mut TestAppContext) {
    for item in [app(), team()] {
        changes_nothing(
            cx,
            |cx, s| with_shell(cx, s, |sh, w, cx| sh.rename_item(&item, w, cx)),
            |cx, s| name(cx, s, "renamed"),
        );
    }
}

#[gpui_kit::test]
fn a_late_new_folder_lands_in_no_other_workspace(cx: &mut TestAppContext) {
    changes_nothing(
        cx,
        |cx, s| with_shell(cx, s, |sh, w, cx| sh.new_folder(None, w, cx)),
        |cx, s| name(cx, s, "ops"),
    );
}

#[gpui_kit::test]
fn a_late_ai_login_hides_nothing_in_another_workspace(cx: &mut TestAppContext) {
    let rel = RelationRef::new("public", "t");
    let col = HiddenColumn::parse("public.t.email", Engine::Postgres).unwrap();
    let columns = vec!["id".to_owned(), "email".to_owned()];
    changes_nothing(
        cx,
        |cx, s| {
            with_shell(cx, s, |sh, w, cx| {
                sh.hide_from_ai("srv", &rel, col, columns, w, cx)
            })
        },
        |cx, s| name(cx, s, "dbento_ai"),
    );
}

#[gpui_kit::test]
fn a_connection_form_deletes_nothing_from_another_workspace(cx: &mut TestAppContext) {
    changes_nothing(
        cx,
        |cx, s| {
            with_shell(cx, s, |sh, w, cx| sh.edit_connection("app", w, cx));
            wait_real(cx, "the form", |cx| present(cx, s.win, "conn-name"));
        },
        |cx, s| {
            click_id(cx, s.win, "conn-delete");
            assert!(!present(cx, s.win, "delete-ok"), "it does not even ask");
        },
    );
}

#[gpui_kit::test]
fn a_connection_form_is_never_moved_onto_another_workspace(cx: &mut TestAppContext) {
    changes_nothing(
        cx,
        |cx, s| {
            with_shell(cx, s, |sh, w, cx| sh.edit_connection("app", w, cx));
            wait_real(cx, "the form", |cx| present(cx, s.win, "conn-name"));
        },
        |cx, s| {
            click_id(cx, s.win, "conn-save");
            assert!(!present(cx, s.win, "conn-reload"), "no Reload to offer");
        },
    );
}

#[gpui_kit::test]
fn a_late_ai_check_opens_no_session_in_another_workspace(cx: &mut TestAppContext) {
    let rel = RelationRef::new("public", "t");
    let col = HiddenColumn::parse("public.t.email", Engine::Postgres).unwrap();
    let columns = vec!["id".to_owned(), "email".to_owned()];
    changes_nothing(
        cx,
        |cx, s| {
            with_shell(cx, s, |sh, w, cx| {
                sh.hide_from_ai("srv", &rel, col, columns, w, cx)
            });
            name(cx, s, "dbento_ai");
            wait_real(cx, "the grants", |cx| {
                present(cx, s.win, "ai-guidance-check")
            });
        },
        |cx, s| click_id(cx, s.win, "ai-guidance-check"),
    );
}
