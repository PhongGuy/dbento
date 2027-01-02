//! A real app process ended by signals keeps the SQL typed up to the last moment and records
//! the write it was running. The app runs in a child of this test binary, without a display and
//! in folders of its own.
use crate::exit_stop::{Reaped, child_dir, finish, spawn_child_of, wait_ready};
use crate::quit_history::{SLOW_WRITE, entries};
use crate::support;
use dbento_app::app::{AppPaths, start};
use dbento_app::drafts::Drafts;
use dbento_app::history::CLOSED_WAIT;
use dbento_app::launch::Target;
use dbento_app::shell::Shell;
use dbento_app::tab_model::CUT_WRITE;
use dbento_app::{exit, quit_save};
use dbento_core::HistoryOutcome;
use dbento_core::update::InstallKind;
use gpui_kit::{AnyWindowHandle, AppContext as _, AsyncApp, Entity};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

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

pub(crate) async fn pause(cx: &AsyncApp) {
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

/// Writes each launch to a file instead of starting anything.
struct Noted(std::path::PathBuf);
impl dbento_app::updates::Launcher for Noted {
    fn restart(&self, _: &Path) -> std::io::Result<()> {
        std::fs::write(&self.0, "restart")
    }
    fn start_installer(&self, _: &Path, _: &[std::ffi::OsString]) -> std::io::Result<()> {
        std::fs::write(&self.0, "installer")
    }
    fn start_again(&self) -> std::io::Result<()> {
        std::fs::write(&self.0, "again")
    }
}

/// The app with a release armed over the AppImage in its folder; with a file `close` there it
/// then closes its window.
#[test]
fn child_with_an_armed_release() {
    use dbento_app::updates::{self, Checker, UpdateHooks};
    let Some(dir) = child_dir("child_with_an_armed_release") else {
        return;
    };
    let kind = InstallKind::AppImage(dir.join("apps/Dbento.AppImage"));
    let stager = crate::update_quit::stages(kind, "appimage", &dir.join("apps"));
    app_until_a_signal(&dir.clone(), async move |win, shell, cx| {
        let offer = crate::update_arm::available("99.0.0");
        let checker: Checker = std::rc::Rc::new(move |_| gpui_kit::Task::ready(Ok(offer.clone())));
        let hooks = UpdateHooks::checking(checker)
            .with_stager(stager)
            .with_launcher(std::rc::Rc::new(Noted(dir.join("launched"))));
        let updates = cx.update(|cx| {
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            updates::install(Some(dir.join("update-state.json")), hooks, cx)
        });
        updates.update(cx, |u, cx| u.check_now(cx));
        while updates.read_with(cx, |u, _| u.offer().is_none()) {
            pause(cx).await;
        }
        updates.update(cx, |u, cx| u.prepare(|_, _| {}, cx));
        while !updates.update(cx, |u, cx| {
            u.arm(cx);
            u.armed()
        }) {
            pause(cx).await;
        }
        std::fs::write(dir.join("ready"), "").unwrap();
        if dir.join("close").exists() {
            cx.update_window(win, |_, w, cx| {
                shell.update(cx, |s, cx| s.close_unasked(w, cx))
            })
            .unwrap();
        }
    });
}

/// Runs the armed child until `signals` or, without any, its own close end it; gives its exit
/// code, the bytes of its AppImage and what it launched.
fn armed_until(signals: &[&str]) -> (Option<i32>, Vec<u8>, Option<String>) {
    let dir = prepared();
    let image = dir.path().join("apps/Dbento.AppImage");
    std::fs::create_dir(dir.path().join("apps")).unwrap();
    std::fs::write(&image, "old image").unwrap();
    if signals.is_empty() {
        std::fs::write(dir.path().join("close"), "").unwrap();
    }
    let mut child = spawn_child_of("quit_signals", "child_with_an_armed_release", dir.path());
    wait_ready(dir.path());
    if !signals.is_empty() {
        send(&child, signals);
    }
    let (status, _) = finish(&mut child, Duration::from_secs(20));
    let launched = std::fs::read_to_string(dir.path().join("launched")).ok();
    (status.code(), std::fs::read(&image).unwrap(), launched)
}

#[test]
fn a_signal_installs_an_armed_release_and_starts_nothing() {
    let new = crate::update_quit::NEW.to_vec();
    // Two signals sent together may arrive in either order, and the first gives the code.
    for (signals, codes) in [
        (&["TERM"][..], &[143][..]),
        (&["HUP"], &[129]),
        (&["TERM", "HUP"], &[143, 129]),
    ] {
        let (code, installed, launched) = armed_until(signals);
        assert!(
            code.is_some_and(|c| codes.contains(&c)),
            "{signals:?}: {code:?}"
        );
        assert_eq!((installed, launched), (new.clone(), None), "{signals:?}");
    }
}

#[test]
fn a_real_close_installs_an_armed_release_and_restarts() {
    let new = crate::update_quit::NEW.to_vec();
    let expected = (Some(0), new, Some("restart".to_owned()));
    assert_eq!(armed_until(&[]), expected);
}

/// Changes a setting, puts a FIFO where `settings.json` was and closes the window.
#[test]
fn child_that_closes_over_a_slow_settings_file() {
    let Some(dir) = child_dir("child_that_closes_over_a_slow_settings_file") else {
        return;
    };
    let settings = AppPaths::in_dir(&dir.join("state")).settings;
    app_until_a_signal(&dir.clone(), async move |win, shell, cx| {
        cx.update(|cx| {
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
        cx.update_window(win, |_, w, cx| {
            let store = dbento_app::settings_store::store(cx).unwrap();
            store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 15));
            let _ = std::fs::remove_file(&settings);
            let made = Command::new("mkfifo").arg(&settings).status();
            assert!(made.unwrap().success());
            std::fs::write(dir.join("ready"), "").unwrap();
            shell.update(cx, |s, cx| s.close_unasked(w, cx));
        })
        .unwrap();
    });
}

// Longer than the end of a session would wait, so the limit must be a closed window's.
#[test]
fn a_closed_window_leaves_a_slow_disk_time_to_save() {
    let slow = Duration::from_millis(2500);
    assert!(quit_save::SESSION_LIMIT < slow && slow < quit_save::CLOSED_LIMIT);
    let dir = prepared();
    let name = "child_that_closes_over_a_slow_settings_file";
    let mut child = spawn_child_of("quit_signals", name, dir.path());
    wait_ready(dir.path());
    let settings = AppPaths::in_dir(&dir.path().join("state")).settings;
    // Opening a FIFO waits for its reader, which then waits until the disk "answers".
    let fifo = settings.clone();
    std::thread::spawn(move || {
        use std::io::Write as _;
        let mut disk = std::fs::OpenOptions::new().write(true).open(fifo).unwrap();
        std::thread::sleep(slow);
        let _ = disk.write_all(b"{}");
    });
    let (status, out) = finish(&mut child, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "{out}");
    let kind = std::fs::metadata(&settings).unwrap().file_type();
    assert!(kind.is_file(), "the setting was lost: {out}");
    let saved = std::fs::read_to_string(&settings).unwrap();
    assert!(saved.contains("15"), "{saved}");
}

/// Runs two writes one after the other. With a file `stay` in its folder the window stays open;
/// without, it closes, after a setting changed if there is a file `setting` or `fifo`. The last
/// puts a FIFO, which nobody writes to, where `settings.json` was.
#[test]
fn child_with_unwritten_history() {
    let Some(dir) = child_dir("child_with_unwritten_history") else {
        return;
    };
    let settings = AppPaths::in_dir(&dir.join("state")).settings;
    app_until_a_signal(&dir.clone(), async move |win, shell, cx| {
        let model = cx.update(|cx| shell.read(cx).tab().unwrap().read(cx).model().clone());
        for sql in WRITES {
            model.update(cx, |m, cx| m.run(sql.into(), cx));
            while model.read_with(cx, |m, _| m.running() || m.results().is_empty()) {
                pause(cx).await;
            }
        }
        // The parent waits for this, so its clock starts with the quit, not with the close.
        let ready = dir.join("ready");
        if dir.join("stay").exists() {
            std::fs::write(ready, "").unwrap();
            return;
        }
        cx.update(|cx| {
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    std::fs::write(&ready, "").unwrap();
                    cx.quit();
                }
            })
            .detach();
        });
        cx.update_window(win, |_, w, cx| {
            let fifo = dir.join("fifo").exists();
            if fifo || dir.join("setting").exists() {
                let store = dbento_app::settings_store::store(cx).unwrap();
                store.update(cx, |s, cx| s.change(cx, |s| s.ui_font.size = 15));
            }
            if fifo {
                let _ = std::fs::remove_file(&settings);
                let made = Command::new("mkfifo").arg(&settings).status();
                assert!(made.unwrap().success());
            }
            shell.update(cx, |s, cx| s.close_unasked(w, cx));
        })
        .unwrap();
    });
}

const WRITES: [&str; 2] = ["INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (2)"];

/// A child with both writes ended and its quit begun (with `stay`, its window open), while this
/// process holds the history as a compaction would.
struct Blocked {
    dir: tempfile::TempDir,
    child: Reaped,
    lock: std::fs::File,
}

fn blocked(flags: &[&str]) -> Blocked {
    let dir = prepared();
    for flag in flags {
        std::fs::write(dir.path().join(flag), "").unwrap();
    }
    let lock = std::fs::File::create(AppPaths::in_dir(&dir.path().join("state")).history).unwrap();
    lock.lock().unwrap();
    let child = spawn_child_of("quit_signals", "child_with_unwritten_history", dir.path());
    wait_ready(dir.path());
    Blocked { dir, child, lock }
}

impl Blocked {
    /// The history, oldest first.
    fn told(&self) -> Vec<String> {
        let told = entries(&self.dir.path().join("state"));
        told.iter().rev().map(|e| e.sql().to_owned()).collect()
    }
}

// Longer than the end of a session would wait, so the wait must be a closed window's.
#[test]
fn a_closed_window_waits_for_the_history_it_still_has_to_write() {
    let mut b = blocked(&[]);
    std::thread::sleep(Duration::from_millis(2500));
    b.lock.unlock().unwrap();
    let (status, out) = finish(&mut b.child, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "{out}");
    assert_eq!(b.told(), WRITES, "{out}");
}

#[test]
fn a_history_that_stays_locked_costs_a_close_a_few_seconds_and_is_told() {
    let mut b = blocked(&["setting"]);
    // From when the child wrote its file, so a parent that wakes late measures no less.
    let quit_at = std::fs::metadata(b.dir.path().join("ready")).unwrap();
    let (status, out) = finish(&mut b.child, Duration::from_secs(20));
    let took = quit_at.modified().unwrap().elapsed().unwrap();
    assert_eq!(status.code(), Some(0), "{out}");
    assert!(
        out.contains("the last query history was not kept: an earlier write has not ended"),
        "{out}"
    );
    // A tenth of a second for the file's clock, three for a busy machine.
    assert!(took > CLOSED_WAIT - Duration::from_millis(100), "{took:?}");
    assert!(
        took < quit_save::CLOSED_LIMIT + Duration::from_secs(3),
        "{took:?}"
    );
    assert!(b.told().is_empty(), "skipped, not written unlocked");
    let settings = AppPaths::in_dir(&b.dir.path().join("state")).settings;
    let saved = std::fs::read_to_string(settings).unwrap();
    assert!(saved.contains("15"), "{saved}");
}

// A guard only: the background write can land by itself while the quit waits for the settings, so
// this does not prove that the two are written side by side; the lane test does.
#[test]
fn settings_that_never_answer_cost_a_close_no_history() {
    let mut b = blocked(&["fifo"]);
    std::thread::sleep(Duration::from_millis(1000));
    b.lock.unlock().unwrap();
    let (status, out) = finish(&mut b.child, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "{out}");
    assert!(
        out.contains("the last changes were not all written before the app quit"),
        "the settings answered: {out}"
    );
    assert_eq!(b.told(), WRITES, "{out}");
}

#[test]
fn a_term_does_not_wait_long_for_a_locked_history() {
    let mut b = blocked(&["stay"]);
    let sent = Instant::now();
    send(&b.child, &["TERM"]);
    let (status, out) = finish(&mut b.child, Duration::from_secs(10));
    let took = sent.elapsed();
    assert_eq!(status.code(), Some(143), "{out}");
    assert!(took < exit::BACKSTOP, "{took:?}: {out}");
    assert!(out.contains("the last query history was not kept"), "{out}");
}
