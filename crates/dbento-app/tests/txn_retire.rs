//! Quit, Close others, a workspace switch and Disconnect ask the transaction question for
//! every tab they would end, and go on only once each transaction has ended, or for a quit's
//! Roll back once the wait is capped.
use crate::support::{
    app_sqlite, click_id, files_changed, fixture, label_of, present, rewrite, wait_real,
};
use crate::txn_prompts::{asked, open_txn, rows, tabs};
use dbento_app::app::{AppPaths, Services};
use dbento_app::approvals::APPROVAL_POLL;
use dbento_app::launch::Target;
use dbento_app::shell::{QUIT_CAP, Shell, TXN_END_CAP};
use dbento_core::{ApprovalRequest, ApprovalStore, Writes};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[gpui_kit::test]
fn quit_asks_and_roll_back_lets_the_window_close(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.title_close(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(asked(cx, &o).starts_with("Closing Dbento"));
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the window to close", |cx| {
        cx.update(|cx| cx.windows().is_empty())
    });
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn closing_every_tab_asks_and_commit_commits_first(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tabs_except(None, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(asked(cx, &o).starts_with("Closing these tabs"));
    assert_eq!(tabs(cx, &o), 1, "nothing closes before the answer");
    click_id(cx, o.win, "txn-ask-commit");
    wait_real(cx, "the tabs to close", |cx| tabs(cx, &o) == 0);
    assert_eq!(rows(&o), 2);
}

#[gpui_kit::test]
fn a_workspace_switch_asks_and_cancel_stays(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let other = fixture("", "");
    let switch = |cx: &mut TestAppContext| {
        let (shell, dir) = (o.shell.clone(), other.dir.path().to_path_buf());
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.switch_workspace(dir, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap();
    let here = || canon(o.fx.dir.path());
    let current = |cx: &mut TestAppContext| {
        o.shell
            .read_with(cx, |s, _| s.workspace().map(|w| canon(w.dir())))
    };
    switch(cx);
    assert!(asked(cx, &o).starts_with("Switching workspaces"));
    click_id(cx, o.win, "txn-ask-cancel");
    assert_eq!(current(cx), Some(here()));
    assert!(o.model(cx).read_with(cx, |m, _| m.txn().open()));
    switch(cx);
    asked(cx, &o);
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the switch", |cx| {
        current(cx) == Some(canon(other.dir.path()))
    });
    assert_eq!(rows(&o), 1);
}

#[gpui_kit::test]
fn disconnect_asks_only_for_its_connection(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    let disconnect = |cx: &mut TestAppContext, conn: &'static str| {
        let shell = o.shell.clone();
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.disconnect(conn, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    disconnect(cx, "nopg");
    assert!(!present(cx, o.win, "txn-ask-cancel"));
    assert!(m.read_with(cx, |m, _| m.txn().open()));
    disconnect(cx, "lite");
    assert!(asked(cx, &o).starts_with("Disconnecting"));
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the disconnect", |cx| {
        m.read_with(cx, |m, _| m.events().is_none())
    });
    assert_eq!(rows(&o), 1);
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn a_tab_that_cannot_commit_at_the_answer_stops_the_quit_and_says_so(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.title_close(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    asked(cx, &o);
    // The connection turns read-only while the question is up, so Commit is refused.
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    wait_real(cx, "the read-only fence", |cx| {
        m.read_with(cx, |m, _| !m.can_commit())
    });
    click_id(cx, o.win, "txn-ask-commit");
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    assert!(
        label_of(cx, o.win, "confirm-detail")
            .unwrap()
            .starts_with("Closing Dbento did not go ahead")
    );
    assert!(!cx.update(|cx| cx.windows().is_empty()), "the window stays");
    assert!(m.read_with(cx, |m, _| m.txn().open()));
}

#[gpui_kit::test]
fn a_file_opened_by_the_system_asks_and_cancel_keeps_the_transaction(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let d = tempfile::tempdir().unwrap();
    let p = app_sqlite(d.path());
    let request = |cx: &mut TestAppContext| {
        let (shell, p) = (o.shell.clone(), p.clone());
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_requested(p, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    let file = |cx: &mut TestAppContext| {
        o.shell
            .read_with(cx, |s, _| s.file().map(|f| f.path.clone()))
    };
    request(cx);
    assert!(asked(cx, &o).starts_with("Opening a file"));
    click_id(cx, o.win, "txn-ask-cancel");
    assert_eq!(file(cx), None, "nothing opened");
    assert_eq!(tabs(cx, &o), 1);
    assert!(o.model(cx).read_with(cx, |m, _| m.txn().open()));
    request(cx);
    asked(cx, &o);
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the file to open", |cx| file(cx) == Some(p.clone()));
    assert_eq!(rows(&o), 1);
}

// A TCP relay to Postgres that can go silent, dropping bytes both ways as a lost network does.
fn relay(host: &str, port: u16) -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let local = listener.local_addr().unwrap().port();
    let (silent, target) = (Arc::new(AtomicBool::new(false)), format!("{host}:{port}"));
    let quiet = Arc::clone(&silent);
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(server) = TcpStream::connect(&target) else {
                continue;
            };
            let back = (server.try_clone().unwrap(), client.try_clone().unwrap());
            for (mut from, mut to) in [(client, server), back] {
                let quiet = Arc::clone(&quiet);
                std::thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    while let Ok(n @ 1..) = from.read(&mut buf) {
                        if !quiet.load(Ordering::SeqCst) && to.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (local, silent)
}

struct PgTxn {
    win: AnyWindowHandle,
    shell: Entity<Shell>,
    silent: Arc<AtomicBool>,
    dirs: (tempfile::TempDir, tempfile::TempDir),
    rt: tokio::runtime::Handle,
    db: Option<dbento_testkit::PgDb>,
}

// The container's drop needs a runtime, even while a failed test unwinds.
impl Drop for PgTxn {
    fn drop(&mut self) {
        let _enter = self.rt.enter();
        self.db.take();
    }
}

// A window on a manual Postgres connection reached through `relay`, with a transaction open.
fn pg_txn(cx: &mut TestAppContext) -> PgTxn {
    crate::support::init(cx);
    crate::support::init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let db = rt.block_on(dbento_testkit::pg_db());
    let (port, silent) = relay(db.host(), db.port());
    let (ws, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = {port}\n\
         database = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{}\" }}\ntransaction_mode = \"manual\"\n",
        db.database(),
        db.user(),
        dbento_testkit::SECRET_VAR
    );
    std::fs::write(ws.path().join("dbento.toml"), toml).unwrap();
    let password = db.password().to_owned();
    let services = Services {
        env: Arc::new(move |v| (v == dbento_testkit::SECRET_VAR).then(|| password.clone())),
        ..crate::support::services(files.path())
    };
    let target = Some(Target::Workspace(ws.path().into()));
    let (win, shell) = crate::support::start(cx, services, target).unwrap();
    assert!(present(cx, win, "connection-list"), "the workspace opens");
    crate::support::open_connection_row(cx, win, "pg");
    let tab = shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 1", w, cx));
        w.click("run-all", cx);
    })
    .unwrap();
    let m = tab.read_with(cx, |t, _| t.model().clone());
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
    cx.update(|cx| tab.update(cx, |t, cx| t.mark_saved(cx)));
    let dirs = (ws, files);
    PgTxn {
        win,
        shell,
        silent,
        dirs,
        rt,
        db: Some(db),
    }
}

fn quit(cx: &mut TestAppContext, p: &PgTxn) {
    let shell = p.shell.clone();
    cx.update_window(p.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.title_close(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

fn question(cx: &mut TestAppContext, win: AnyWindowHandle) -> String {
    wait_real(cx, "the question", |cx| present(cx, win, "txn-ask-cancel"));
    label_of(cx, win, "confirm-detail").unwrap()
}

#[gpui_kit::test]
fn a_quit_whose_roll_back_never_answers_closes_within_the_cap(cx: &mut TestAppContext) {
    let p = pg_txn(cx);
    p.silent.store(true, Ordering::SeqCst);
    quit(cx, &p);
    question(cx, p.win);
    click_id(cx, p.win, "txn-ask-rollback");
    assert!(
        !cx.update(|cx| cx.windows().is_empty()),
        "the quit waits for the roll back"
    );
    cx.executor().advance_clock(TXN_END_CAP);
    wait_real(cx, "the window to close", |cx| {
        cx.executor().advance_clock(QUIT_CAP);
        cx.update(|cx| cx.windows().is_empty())
    });
}

#[gpui_kit::test]
fn no_approval_is_asked_while_the_window_waits_to_close(cx: &mut TestAppContext) {
    let p = pg_txn(cx);
    p.silent.store(true, Ordering::SeqCst);
    quit(cx, &p);
    question(cx, p.win);
    click_id(cx, p.win, "txn-ask-rollback");
    cx.executor().advance_clock(TXN_END_CAP);
    wait_real(cx, "the close to begin", |cx| {
        label_of(cx, p.win, "status-session").as_deref() == Some("closing sessions")
    });
    let (ws, files) = &p.dirs;
    let request = ApprovalRequest::new(
        ws.path(),
        "pg",
        crate::support::approval_target(ws.path(), "pg"),
        "CREATE TABLE x (a int)",
        Writes::Yes,
        vec![],
    );
    let store = ApprovalStore::open(&AppPaths::in_dir(files.path()).approvals).unwrap();
    store.request(&request).unwrap();
    // The silent server holds the close open past these polls.
    for _ in 0..3 {
        cx.executor().advance_clock(APPROVAL_POLL);
        assert!(!present(cx, p.win, "approval-dialog"));
    }
    wait_real(cx, "the window to close", |cx| {
        cx.executor().advance_clock(QUIT_CAP);
        cx.update(|cx| cx.windows().is_empty())
    });
}

#[gpui_kit::test]
fn a_commit_that_never_answers_says_so_and_does_not_quit(cx: &mut TestAppContext) {
    let p = pg_txn(cx);
    p.silent.store(true, Ordering::SeqCst);
    quit(cx, &p);
    question(cx, p.win);
    click_id(cx, p.win, "txn-ask-commit");
    cx.run_until_parked();
    cx.executor().advance_clock(TXN_END_CAP);
    wait_real(cx, "the error", |cx| present(cx, p.win, "save-error-ok"));
    let detail = label_of(cx, p.win, "confirm-detail").unwrap();
    assert!(detail.contains("did not answer within"), "{detail}");
    assert!(!cx.update(|cx| cx.windows().is_empty()), "the window stays");
    click_id(cx, p.win, "save-error-ok");
    // The question is free again, so the next quit asks once more.
    quit(cx, &p);
    question(cx, p.win);
}

// Closes every tab with the transaction question up and an end already under way on the
// silenced session, as an idle rollback or a toolbar Commit leaves it, then answers `answer`.
fn close_all_crossing(cx: &mut TestAppContext, under_way_commit: bool, answer: &'static str) {
    let p = pg_txn(cx);
    let tab = p.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let m = tab.read_with(cx, |t, _| t.model().clone());
    let shell = p.shell.clone();
    cx.update_window(p.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tabs_except(None, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    question(cx, p.win);
    p.silent.store(true, Ordering::SeqCst);
    let sent = m.update(cx, |m, cx| m.end_txn(under_way_commit, cx));
    assert!(sent.is_some(), "the earlier end is sent");
    click_id(cx, p.win, answer);
    wait_real(cx, "the error", |cx| present(cx, p.win, "save-error-ok"));
    let detail = label_of(cx, p.win, "confirm-detail").unwrap();
    assert!(
        detail.starts_with("Closing these tabs did not go ahead"),
        "{detail}"
    );
    assert!(detail.contains("the other way"), "{detail}");
    assert_eq!(
        p.shell.read_with(cx, |s, _| s.tabs().len()),
        1,
        "the tab stays"
    );
    assert!(
        m.read_with(cx, |m, _| m.txn().open()),
        "the transaction stays open"
    );
}

#[gpui_kit::test]
fn a_commit_answered_while_a_rollback_is_under_way_does_not_count_as_ended(
    cx: &mut TestAppContext,
) {
    close_all_crossing(cx, false, "txn-ask-commit");
}

#[gpui_kit::test]
fn a_roll_back_answered_while_a_commit_is_under_way_is_named_as_crossed(cx: &mut TestAppContext) {
    close_all_crossing(cx, true, "txn-ask-rollback");
}

#[gpui_kit::test]
fn the_idle_rollback_waits_while_the_transaction_question_is_up(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let m = o.model(cx);
    let start = std::time::SystemTime::now();
    let now = Arc::new(std::sync::Mutex::new(start));
    let read = Arc::clone(&now);
    m.update(cx, |m, _| {
        m.set_clock(Arc::new(move || *read.lock().unwrap()))
    });
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tabs_except(None, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    asked(cx, &o);
    *now.lock().unwrap() = start + dbento_app::txn::IDLE_ROLLBACK * 2;
    cx.executor().advance_clock(dbento_app::txn::TXN_TICK * 3);
    cx.run_until_parked();
    assert!(
        m.read_with(cx, |m, _| m.txn().open() && !m.txn().ending()),
        "no idle rollback while the question is up"
    );
    click_id(cx, o.win, "txn-ask-commit");
    wait_real(cx, "the tabs to close", |cx| tabs(cx, &o) == 0);
    assert_eq!(rows(&o), 2);
}

#[gpui_kit::test]
fn a_second_close_quits_while_a_toolbar_commit_never_answers(cx: &mut TestAppContext) {
    let p = pg_txn(cx);
    let tab = p.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let m = tab.read_with(cx, |t, _| t.model().clone());
    p.silent.store(true, Ordering::SeqCst);
    let sent = m.update(cx, |m, cx| m.end_txn(true, cx));
    assert!(sent.is_some(), "the toolbar Commit is sent");
    quit(cx, &p);
    question(cx, p.win);
    click_id(cx, p.win, "txn-ask-rollback");
    wait_real(cx, "the error", |cx| present(cx, p.win, "save-error-ok"));
    let detail = label_of(cx, p.win, "confirm-detail").unwrap();
    assert!(detail.contains("Close again to quit"), "{detail}");
    assert!(!cx.update(|cx| cx.windows().is_empty()), "the window stays");
    click_id(cx, p.win, "save-error-ok");
    quit(cx, &p);
    wait_real(cx, "the window to close", |cx| {
        cx.executor().advance_clock(QUIT_CAP);
        cx.update(|cx| cx.windows().is_empty())
    });
}
