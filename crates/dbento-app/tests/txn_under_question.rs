//! A transaction that opens while the keep-or-discard question is up gets its own question once
//! that one is answered, on every path that ends its session; what was agreed to is not asked
//! about again.
use std::path::{Path, PathBuf};

use crate::at_stake::export_whole;
use crate::support::{
    Opened, app_sqlite, click_id, fixture, label_of, launched, present, script_file, value_of,
    wait_picker, wait_real,
};
use crate::txn_prompts::asked;
use dbento_app::shell::Shell;
use dbento_app::tab_model::TabModel;
use dbento_core::RelationKind;
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext, Window};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'); \
                 CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO u VALUES (1, 'a');";
const MANUAL: &str = "transaction_mode = \"manual\"";

/// The ways out that end a tab's session.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    File,
    Script,
    Switch,
    Welcome,
    Tab,
    Tabs,
    Disconnect,
    Window,
}
const WAYS: [Way; 8] = [
    Way::File,
    Way::Script,
    Way::Switch,
    Way::Welcome,
    Way::Tab,
    Way::Tabs,
    Way::Disconnect,
    Way::Window,
];

fn act(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}

/// Where the ways out lead.
struct Out {
    files: tempfile::TempDir,
    db: PathBuf,
    other: crate::support::Fx,
}
fn out() -> Out {
    let files = tempfile::tempdir().unwrap();
    let db = app_sqlite(files.path());
    let other = fixture("", "");
    Out { files, db, other }
}

fn leave(cx: &mut TestAppContext, o: &Opened, way: Way, to: &Out) {
    let (db, other) = (to.db.clone(), to.other.ws.dir().to_path_buf());
    if way == Way::Script {
        cx.simulate_path_prompt_response(move |_| Some(vec![db]));
        return cx.run_until_parked();
    }
    act(cx, o, |s, w, cx| match way {
        Way::File => s.open_requested(db, w, cx),
        Way::Script => {}
        Way::Switch => s.switch_workspace(other, w, cx),
        Way::Welcome => s.close_workspace(w, cx),
        Way::Tab => s.close_tab_at(s.active().unwrap(), w, cx),
        Way::Tabs => s.close_tabs_except(None, w, cx),
        Way::Disconnect => s.disconnect("lite", w, cx),
        Way::Window => s.title_close(w, cx),
    });
}
/// Whether `way` went ahead for the tab of `m`.
fn gone(cx: &mut TestAppContext, o: &Opened, way: Way, m: &Entity<TabModel>) -> bool {
    let file = |cx: &mut TestAppContext| o.shell.read_with(cx, |s, _| s.file().is_some());
    let dir = |cx: &mut TestAppContext| {
        (o.shell).read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()))
    };
    match way {
        Way::File | Way::Script => file(cx),
        Way::Switch => dir(cx).is_some_and(|d| d != o.fx.ws.dir()),
        Way::Welcome => dir(cx).is_none(),
        Way::Tab | Way::Tabs => m.read_with(cx, |m, _| m.closed()),
        Way::Disconnect => m.read_with(cx, |m, _| m.events().is_none()),
        Way::Window => !cx.update(|cx| cx.windows().contains(&o.win)),
    }
}
/// The app on `T`, for `Script` with the target of a picked script being chosen.
fn start(cx: &mut TestAppContext, way: Way, dir: &Path) -> Opened {
    let o = launched(cx, T, MANUAL);
    if way == Way::Script {
        let script = script_file(dir, "q.sql", b"SELECT 1");
        act(cx, &o, |s, w, cx| s.open_requested(script, w, cx));
        wait_picker(cx, o.win);
        click_id(cx, o.win, "target-choose");
    }
    o
}
/// Runs an UPDATE of `u` in a new tab, kept waiting by the returned connection's lock.
fn updating(cx: &mut TestAppContext, o: &Opened) -> (Entity<TabModel>, rusqlite::Connection) {
    let lock = rusqlite::Connection::open(crate::support::db(&o.fx)).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    act(cx, o, |s, w, cx| {
        let sql = "UPDATE u SET name = 'x' WHERE id = 1";
        let tab = s.open_sql("lite", sql, w, cx).unwrap();
        tab.update(cx, |t, cx| t.run_all(cx));
    });
    let m = o.model(cx);
    wait_real(cx, "the statement", |cx| {
        m.read_with(cx, |m, _| m.running() && !m.txn().open())
    });
    (m, lock)
}
/// Lets the UPDATE end, so its transaction is open while the question is still up.
fn opens_txn(cx: &mut TestAppContext, m: &Entity<TabModel>, lock: rusqlite::Connection) {
    lock.execute_batch("ROLLBACK").unwrap();
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
}

#[gpui_kit::test]
fn a_transaction_opened_under_the_question_gets_its_own(cx: &mut TestAppContext) {
    for way in WAYS {
        for (answer, value) in [
            ("txn-ask-commit", "x"),
            ("txn-ask-rollback", "a"),
            ("txn-ask-cancel", "a"),
        ] {
            let at = format!("{way:?}, {answer}");
            let to = out();
            let o = start(cx, way, to.files.path());
            let (m, lock) = updating(cx, &o);
            leave(cx, &o, way, &to);
            let says = label_of(cx, o.win, "confirm-detail").unwrap_or_default();
            assert!(says.contains("cancels the statement"), "{at}: {says}");
            opens_txn(cx, &m, lock);
            click_id(cx, o.win, "discard-close");
            asked(cx, &o);
            assert!(!gone(cx, &o, way, &m), "{at}: nothing ends unanswered");
            click_id(cx, o.win, answer);
            if answer == "txn-ask-cancel" {
                assert!(!gone(cx, &o, way, &m), "{at}: Cancel stays");
                assert!(m.read_with(cx, |m, _| m.txn().open()), "{at}");
            } else {
                wait_real(cx, &at, |cx| gone(cx, &o, way, &m));
            }
            assert_eq!(value_of(&o.fx, "u", "name", 1), value, "{at}");
        }
    }
}

#[gpui_kit::test]
fn what_was_agreed_is_not_asked_about_after_the_transaction(cx: &mut TestAppContext) {
    for way in WAYS {
        // One tab's close has nothing beside its own statement to agree to.
        if way == Way::Tab {
            continue;
        }
        let to = out();
        let o = start(cx, way, to.files.path());
        o.open_relation(cx, "t", RelationKind::Table);
        o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
        assert!(o.model(cx).update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
        let (m, lock) = updating(cx, &o);
        leave(cx, &o, way, &to);
        let says = label_of(cx, o.win, "confirm-detail").unwrap_or_default();
        assert!(says.contains("drops it."), "{way:?}: {says}");
        opens_txn(cx, &m, lock);
        click_id(cx, o.win, "discard-close");
        asked(cx, &o);
        click_id(cx, o.win, "txn-ask-commit");
        wait_real(cx, &format!("{way:?} asks nothing more"), |cx| {
            gone(cx, &o, way, &m)
        });
        assert_eq!(value_of(&o.fx, "u", "name", 1), "x", "{way:?}");
    }
}

#[gpui_kit::test]
fn an_agreed_export_is_not_asked_about_after_the_transaction(cx: &mut TestAppContext) {
    for way in [Way::Switch, Way::Welcome, Way::Tabs, Way::Window] {
        let to = out();
        let extra = format!(
            "{MANUAL}\n[connections.two]\nengine = \"sqlite\"\npath = \"data/app.db\"\n\
             read_only = true"
        );
        let o = launched(cx, T, &extra);
        act(cx, &o, |s, w, cx| {
            s.open_sql("two", "SELECT 1", w, cx).unwrap();
        });
        let exporting = o.model(cx);
        export_whole(cx, &exporting, o.files.path().join("a.csv"));
        let (m, lock) = updating(cx, &o);
        leave(cx, &o, way, &to);
        let says = label_of(cx, o.win, "confirm-detail").unwrap_or_default();
        assert!(says.contains("the export to a.csv."), "{way:?}: {says}");
        opens_txn(cx, &m, lock);
        click_id(cx, o.win, "discard-close");
        asked(cx, &o);
        let runs = exporting.read_with(cx, |m, _| m.exporting().is_some());
        assert!(runs, "{way:?}: nothing ends unanswered");
        click_id(cx, o.win, "txn-ask-rollback");
        wait_real(cx, &format!("{way:?} asks nothing more"), |cx| {
            gone(cx, &o, way, &m)
        });
    }
}

#[gpui_kit::test]
fn work_begun_under_a_tab_question_asks_again(cx: &mut TestAppContext) {
    for way in [Way::Tab, Way::Tabs, Way::Disconnect] {
        let to = out();
        let o = start(cx, way, to.files.path());
        o.open_relation(cx, "t", RelationKind::Table);
        o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
        let m = o.model(cx);
        assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
        leave(cx, &o, way, &to);
        assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "zz", cx)));
        click_id(cx, o.win, "discard-close");
        assert!(!gone(cx, &o, way, &m), "{way:?} asks about the new edit");
        click_id(cx, o.win, "discard-close");
        wait_real(cx, &format!("{way:?}"), |cx| gone(cx, &o, way, &m));
    }
}

/// The transaction question counts as the waiting file's own: a newer file replaces it there too.
#[gpui_kit::test]
fn a_file_handed_over_during_the_transaction_question_is_the_one_opened(cx: &mut TestAppContext) {
    let (first, second) = (out(), out());
    let o = start(cx, Way::File, first.files.path());
    let (m, lock) = updating(cx, &o);
    leave(cx, &o, Way::File, &first);
    opens_txn(cx, &m, lock);
    click_id(cx, o.win, "discard-close");
    asked(cx, &o);
    leave(cx, &o, Way::File, &second);
    click_id(cx, o.win, "txn-ask-rollback");
    let file =
        |cx: &mut TestAppContext| (o.shell).read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
    wait_real(cx, "the file", |cx| file(cx).is_some());
    assert_eq!(file(cx), Some(second.db));
}

/// The folder is checked again before anything closes, since the answer may come late.
#[gpui_kit::test]
fn a_workspace_gone_under_the_question_is_refused_before_anything_closes(cx: &mut TestAppContext) {
    let to = out();
    let o = start(cx, Way::Switch, to.files.path());
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    leave(cx, &o, Way::Switch, &to);
    std::fs::remove_file(to.other.dir.path().join("dbento.toml")).unwrap();
    click_id(cx, o.win, "discard-close");
    assert!(present(cx, o.win, "save-error-ok"), "it says why");
    assert!(!gone(cx, &o, Way::Switch, &m), "the workspace stays");
    assert_eq!(m.read_with(cx, |m, _| m.edits().len()), 1);
}
