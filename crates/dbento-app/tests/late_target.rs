//! A target that went away while a question was up: the open is refused, and the workspace, its
//! tabs and its sessions stay. A Commit or Roll back that was carried out stands.
use std::path::{Path, PathBuf};

use crate::at_stake::act;
use crate::support::{
    Fx, ScriptLaunch, app_sqlite, click_id, fixture, label_of, present, script_file, script_launch,
    wait_picker, wait_real,
};
use dbento_app::shell::script_target_gone;
use dbento_app::tab_model::TabModel;
use gpui_kit::{Entity, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";

/// Which kind of thing opens.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Connection,
    Database,
    File,
}

/// The app on `fx` with `sql` run in one tab, and what `kind` opens asked for over it.
struct Asked {
    l: ScriptLaunch,
    m: Entity<TabModel>,
    fx: Fx,
    target: PathBuf,
    _dirs: (Fx, tempfile::TempDir),
}

fn asked(cx: &mut TestAppContext, kind: Kind, extra: &str, sql: &str) -> Asked {
    let (fx, other, d) = (
        fixture(T, extra),
        fixture("", ""),
        tempfile::tempdir().unwrap(),
    );
    let l = script_launch(cx, None, &[other.ws.dir()], &[], &[]);
    let script = script_file(d.path(), "q.sql", b"SELECT 1");
    let db = app_sqlite(d.path());
    if kind != Kind::File {
        click_id(cx, l.win, "welcome-open-file");
        cx.simulate_path_prompt_response(move |_| Some(vec![script]));
        cx.run_until_parked();
        wait_picker(cx, l.win);
    }
    let dir = fx.ws.dir().to_path_buf();
    act(cx, l.win, &l.shell, |s, w, cx| {
        s.open_workspace(dir, w, cx);
        let tab = s.open_sql("lite", sql, w, cx).unwrap();
        tab.update(cx, |t, cx| t.run_all(cx));
    });
    let m = l
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    wait_real(cx, "the statement", |cx| {
        m.read_with(cx, |m, _| m.txn().open() || m.running())
    });
    let target = match kind {
        Kind::Connection => {
            click_id(cx, l.win, ("target-row", 0usize));
            other.ws.dir().join("dbento.toml")
        }
        Kind::Database => {
            click_id(cx, l.win, "target-choose");
            let to = db.clone();
            cx.simulate_path_prompt_response(move |_| Some(vec![to]));
            cx.run_until_parked();
            db
        }
        Kind::File => {
            let to = db.clone();
            act(cx, l.win, &l.shell, |s, w, cx| s.open_requested(to, w, cx));
            db
        }
    };
    Asked {
        l,
        m,
        fx,
        target,
        _dirs: (other, d),
    }
}

/// The error over the workspace, which must still be `fx` with its one tab and session.
fn refused(cx: &mut TestAppContext, a: &Asked, what: &str) -> String {
    wait_real(cx, "the refusal", |cx| {
        present(cx, a.l.win, "save-error-ok")
    });
    let (dir, tabs) = a.l.shell.read_with(cx, |s, _| {
        (s.workspace().map(|w| w.dir().to_path_buf()), s.tabs().len())
    });
    assert_eq!(dir.as_deref(), Some(a.fx.ws.dir()), "{what}");
    assert_eq!(tabs, 1, "{what}");
    let live =
        a.m.read_with(cx, |m, _| !m.closed() && m.events().is_some());
    assert!(live, "the session stays: {what}");
    label_of(cx, a.l.win, "confirm-detail").unwrap_or_default()
}

fn drop_target(path: &Path) {
    std::fs::remove_file(path).unwrap();
}

#[gpui_kit::test]
fn a_target_gone_under_the_transaction_question_is_refused(cx: &mut TestAppContext) {
    const INSERT: &str = "INSERT INTO t VALUES (2, 'b')";
    for kind in [Kind::Connection, Kind::Database, Kind::File] {
        for (answer, rows) in [("txn-ask-rollback", 1), ("txn-ask-commit", 2)] {
            let a = asked(cx, kind, "transaction_mode = \"manual\"", INSERT);
            wait_real(cx, "the question", |cx| present(cx, a.l.win, answer));
            drop_target(&a.target);
            click_id(cx, a.l.win, answer);
            refused(cx, &a, &format!("{kind:?} {answer}"));
            assert_eq!(a.fx.count("SELECT count(*) FROM t"), rows, "{kind:?}");
        }
    }
}

#[gpui_kit::test]
fn a_target_gone_under_the_close_question_is_refused(cx: &mut TestAppContext) {
    for kind in [Kind::Connection, Kind::Database, Kind::File] {
        let a = asked(cx, kind, "", crate::support::LONG);
        wait_real(cx, "the question", |cx| {
            present(cx, a.l.win, "discard-close")
        });
        drop_target(&a.target);
        click_id(cx, a.l.win, "discard-close");
        refused(cx, &a, &format!("{kind:?}"));
        assert!(a.m.read_with(cx, |m, _| m.running()), "{kind:?}");
        a.m.update(cx, |m, _| m.cancel());
    }
}

#[gpui_kit::test]
fn a_connection_gone_from_its_workspace_under_the_question_is_refused(cx: &mut TestAppContext) {
    let a = asked(cx, Kind::Connection, "", crate::support::LONG);
    wait_real(cx, "the question", |cx| {
        present(cx, a.l.win, "discard-close")
    });
    let toml = "dbento = 1\n[connections.other]\nengine = \"sqlite\"\npath = \"o.db\"\n";
    std::fs::write(&a.target, toml).unwrap();
    click_id(cx, a.l.win, "discard-close");
    assert_eq!(refused(cx, &a, "gone"), script_target_gone("lite"));
    a.m.update(cx, |m, _| m.cancel());
}
