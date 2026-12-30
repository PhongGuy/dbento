//! A real app process ended by signals keeps the SQL typed up to the last moment and records
//! the write it was running. The app runs in a child of this test binary, without a display and
//! in folders of its own.
use crate::exit_stop::{Reaped, child_dir, finish, spawn_child_of, wait_ready};
use crate::quit_history::{SLOW_WRITE, entries};
use crate::support;
use dbento_app::app::{AppPaths, start};
use dbento_app::drafts::Drafts;
use dbento_app::launch::Target;
use dbento_app::shell::Shell;
use dbento_app::tab_model::CUT_WRITE;
use dbento_app::{exit, quit_save};
use dbento_core::HistoryOutcome;
use gpui_kit::{AnyWindowHandle, AppContext as _, AsyncApp, Entity};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// How many texts the child has typed when it says it is ready.
const READY_AT: u32 = 12;

/// The app over the workspace in `dir` as `main` runs it, until a signal ends it; `act` drives
/// its window, where the `lite` connection is open.
fn app_until_a_signal(
    dir: &Path,
    act: impl AsyncFnOnce(AnyWindowHandle, Entity<Shell>, &mut AsyncApp) + 'static,
) {
    let requests = exit::quit_on_signals();
    let dir = dir.to_owned();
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
            act(win, shell, cx).await;
        })
        .detach();
    });
    if let Some(code) = exit::signalled() {
        std::process::exit(code);
    }
}

async fn pause(cx: &AsyncApp) {
    cx.background_executor()
        .timer(Duration::from_millis(100))
        .await;
}

#[test]
fn child_that_keeps_typing() {
    let Some(dir) = child_dir("child_that_keeps_typing") else {
        return;
    };
    app_until_a_signal(&dir.clone(), async move |win, shell, cx| {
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
            pause(cx).await;
        }
    });
}

#[test]
fn child_with_a_running_write() {
    let Some(dir) = child_dir("child_with_a_running_write") else {
        return;
    };
    app_until_a_signal(&dir.clone(), async move |_, shell, cx| {
        let model = cx.update(|cx| shell.read(cx).tab().unwrap().read(cx).model().clone());
        model.update(cx, |m, cx| m.run(SLOW_WRITE.into(), cx));
        while !model.read_with(cx, |m, _| m.running() && !m.results().is_empty()) {
            pause(cx).await;
        }
        std::fs::write(dir.join("ready"), "").unwrap();
    });
}

/// The folders of a child, with a SQLite connection `lite` in its workspace.
fn prepared() -> tempfile::TempDir {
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
    dir
}

/// Starts the typing child, sends it `signals` back to back and gives the exit code and the
/// drafts it left, after checking that it had written none before.
fn typed_until(signals: &[&str]) -> (Option<i32>, Vec<String>, String) {
    let dir = prepared();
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

#[test]
fn a_signal_leaves_one_entry_for_a_running_write() {
    for signals in [&["TERM"][..], &["TERM", "HUP"]] {
        let dir = prepared();
        let name = "child_with_a_running_write";
        let mut child = spawn_child_of("quit_signals", name, dir.path());
        wait_ready(dir.path());
        send(&child, signals);
        let (status, out) = finish(&mut child, Duration::from_secs(10));
        assert_eq!(status.code(), Some(143), "{signals:?}: {out}");
        let told = entries(&dir.path().join("state"));
        let [entry] = told.as_slice() else {
            panic!("{signals:?}: one write leaves one entry, not {told:?}: {out}");
        };
        let message = CUT_WRITE.to_owned();
        assert_eq!(entry.sql(), SLOW_WRITE, "{signals:?}");
        let in_doubt = HistoryOutcome::Failed { message };
        assert_eq!(entry.outcome(), &in_doubt, "{signals:?}");
    }
}
