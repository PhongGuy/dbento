//! A real app process ended by signals keeps the SQL typed up to the last moment. The app runs
//! in a child of this test binary, without a display and in folders of its own.
use crate::exit_stop::{Reaped, child_dir, finish, spawn_child_of, wait_ready};
use crate::support;
use dbento_app::app::{AppPaths, start};
use dbento_app::drafts::Drafts;
use dbento_app::launch::Target;
use dbento_app::{exit, quit_save};
use gpui_kit::AppContext as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// How many texts the child has typed when it says it is ready.
const READY_AT: u32 = 12;

#[test]
fn child_that_keeps_typing() {
    let Some(dir) = child_dir("child_that_keeps_typing") else {
        return;
    };
    let requests = exit::quit_on_signals();
    gpui_kit::platform::headless().run(move |cx| {
        quit_save::install(cx);
        dbento_app::theme::init_kit(cx);
        dbento_app::theme::install(cx);
        dbento_app::tokio_bridge::init(cx);
        requests.serve(cx);
        let target = Some(Target::Workspace(dir.join("ws")));
        let opening = start(support::services(&dir.join("state")), target, cx);
        cx.spawn(async move |cx| {
            let (win, shell) = opening.await.unwrap();
            cx.update_window(win, |_, w, cx| {
                shell.update(cx, |s, cx| s.open_connection(0, w, cx))
            })
            .unwrap();
            // A new text every 100 ms, so the pause a draft waits for never comes.
            for n in 1u32.. {
                let typed = cx.update_window(win, |_, w, cx| {
                    let tab = shell.read(cx).tab().unwrap().clone();
                    tab.update(cx, |t, cx| t.set_sql(&format!("SELECT {n}"), w, cx));
                });
                if typed.is_err() {
                    return;
                }
                if n == READY_AT {
                    std::fs::write(dir.join("ready"), "").unwrap();
                }
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
        })
        .detach();
    });
    if let Some(code) = exit::signalled() {
        std::process::exit(code);
    }
}

/// Starts the typing child, sends it `signals` back to back and gives the exit code and the
/// drafts it left, after checking that it had written none before.
fn typed_until(signals: &[&str]) -> (Option<i32>, Vec<String>, String) {
    let dir = tempfile::tempdir().unwrap();
    for folder in ["ws", "state", "home/run"] {
        std::fs::create_dir_all(dir.path().join(folder)).unwrap();
    }
    std::fs::write(
        dir.path().join("ws/dbento.toml"),
        "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"l.db\"\n",
    )
    .unwrap();
    rusqlite::Connection::open(dir.path().join("ws/l.db"))
        .unwrap()
        .execute_batch("CREATE TABLE t(x)")
        .unwrap();
    let mut child = spawn_child_of("quit_signals", "child_that_keeps_typing", dir.path());
    wait_ready(dir.path());
    assert!(kept(dir.path()).is_empty(), "the pause never came");
    send(&child, signals);
    let (status, out) = finish(&mut child, Duration::from_secs(10));
    (status.code(), kept(dir.path()), out)
}

/// Sends every signal from one shell, so the second does not wait on a new process.
fn send(child: &Reaped, signals: &[&str]) {
    let script: String = signals
        .iter()
        .map(|s| format!("kill -{s} \"$1\";"))
        .collect();
    let sent = Command::new("/bin/sh")
        .args(["-c", &script, "sh", &child.0.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "the signals were sent");
}

fn kept(dir: &Path) -> Vec<String> {
    let ws = std::fs::canonicalize(dir.join("ws")).unwrap();
    Drafts::new(AppPaths::in_dir(&dir.join("state")).drafts)
        .load(&ws)
        .into_iter()
        .map(|d| d.sql)
        .collect()
}

fn assert_kept(signals: &[&str]) {
    let (code, drafts, out) = typed_until(signals);
    assert_eq!(code, Some(143), "{signals:?}: {out}");
    let [sql] = drafts.as_slice() else {
        panic!("{signals:?}: one tab leaves one draft, not {drafts:?}: {out}");
    };
    let last: u32 = sql.strip_prefix("SELECT ").unwrap().parse().unwrap();
    assert!(
        last >= READY_AT,
        "{signals:?}: an older text was kept: {sql}"
    );
}

#[test]
fn a_term_while_typing_keeps_the_text() {
    assert_kept(&["TERM"]);
}

#[test]
fn a_logouts_term_and_hup_together_keep_the_text() {
    assert_kept(&["TERM", "HUP"]);
}
