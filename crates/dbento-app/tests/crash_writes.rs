//! A crash waits for the writes already asked for, and ends the process when something is stuck.
//! The app runs in a child of this test binary, without a display and in folders of its own.
use std::path::Path;
use std::time::Duration;

use crate::crash_exit::{leaves, left};
use crate::quit_signals::pause;
use crate::support;
use crate::support::crash_child::{Ended, Folders, child, crashing, everything, until};
use dbento_app::app::{AppPaths, SavedState, start};
use dbento_app::crash::hook::{HOOK_LIMIT, HOOK_WAIT};
use dbento_app::crash::writes::in_flight;
use dbento_app::drafts::Drafts;
use dbento_app::history::HistoryLog;
use dbento_app::launch::Target;
use dbento_app::persist::{load_json, save_json};
use dbento_app::settings::Settings;
use dbento_app::settings_index::SettingsPage;
use dbento_app::settings_store;
use dbento_app::shell::Shell;
use dbento_app::{exit, quit_save};
use dbento_core::{History, HistoryEntry, HistoryFilter, HistoryOutcome};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, AsyncApp, Entity};

/// The slack a slow machine gets on top of what the hook may take.
const SLACK: Duration = Duration::from_millis(1200);
const SQL: &str = "SELECT 'canary-sql'";

/// The app over the workspace in `dir` as `main` runs it, its end after a crash included; `act`
/// ends it.
fn app(
    dir: &Path,
    paths: &AppPaths,
    act: impl AsyncFnOnce(AnyWindowHandle, Entity<Shell>, &mut AsyncApp) + 'static,
) {
    leaves(dir);
    exit::install_panic_hook(Some(paths));
    let requests = exit::quit_on_signals();
    let dir = dir.to_owned();
    gpui_kit::platform::headless().run(move |cx| {
        quit_save::install(cx);
        dbento_app::theme::init_kit(cx);
        dbento_app::theme::install(cx);
        dbento_app::tokio_bridge::init(cx);
        requests.serve(cx);
        let target = Some(Target::Workspace(dir.join("canary-ws")));
        let opening = start(support::services(&dir.join("state")), target, cx);
        cx.spawn(async move |cx| {
            let (win, shell) = opening.await.unwrap();
            while in_flight() > 0 {
                pause(cx).await;
            }
            act(win, shell, cx).await;
        })
        .detach();
    });
}

fn folders() -> Folders {
    let f = Folders::new();
    let toml = "dbento = 1\n[connections.canary-conn]\nengine = \"postgres\"\n\
                host = \"canary-host\"\nport = 1\ndatabase = \"d\"\nuser = \"canary-user\"\n";
    std::fs::write(f.path().join("canary-ws/dbento.toml"), toml).unwrap();
    f
}

fn entry() -> HistoryEntry {
    let (at, ws) = (std::time::SystemTime::now(), Path::new("/canary-ws"));
    let outcome = HistoryOutcome::Cancelled;
    HistoryEntry::new(at, ws, "canary-conn", SQL, Duration::ZERO, outcome)
}

// The hook ended the app, once it had waited; libtest's own failure also gives 101.
fn crashed(f: &Folders, ended: &Ended) {
    assert!(left(f.path()), "the hook ended it: {}", ended.out);
    assert_eq!(ended.status.code(), Some(101), "{}", ended.out);
}

#[test]
fn child_that_changes_and_crashes() {
    let Some((dir, paths)) = child("child_that_changes_and_crashes") else {
        return;
    };
    let history = paths.history.clone();
    app(&dir.clone(), &paths, async move |_, shell, cx| {
        cx.update(|cx| {
            let log = cx.new(|_| HistoryLog::new(history));
            log.update(cx, |log, cx| log.append(vec![entry()], cx));
            shell.update(cx, |s, cx| s.toggle_value_panel(cx));
            crashing(&dir);
            panic!("canary-password in {SQL}");
        })
    });
}

#[test]
fn a_change_made_in_the_turn_of_the_crash_is_saved() {
    let f = folders();
    let ended = f.run("crash_writes", "child_that_changes_and_crashes");
    crashed(&f, &ended);
    // The wait ends with the last write, well before the watchdog would act.
    ended.within(HOOK_WAIT - Duration::from_millis(300));
    let saved = load_json::<SavedState>(&f.paths().state).value;
    assert!(saved.value_panel_open, "the state: {}", ended.out);
    let history = History::open(&f.paths().history).unwrap();
    let kept = history.recent(&HistoryFilter::default(), 10);
    assert_eq!(kept.len(), 1, "the history: {}", ended.out);
    let all = everything(&f, &ended.out);
    assert!(!all.contains("canary"), "{all}");
}

#[test]
fn child_that_awaits_a_panic() {
    let Some((dir, paths)) = child("child_that_awaits_a_panic") else {
        return;
    };
    app(&dir, &paths, async move |_, _, cx| {
        let job = cx.background_spawn(async { panic!("canary-payload") });
        job.await
    });
}

// The awaiting main thread then panics inside a library, which says nothing of the cause.
#[test]
fn a_background_panic_that_ends_the_app_is_named() {
    let f = folders();
    let ended = f.run("crash_writes", "child_that_awaits_a_panic");
    let text = f.report(&ended.out).text();
    assert!(text.contains(" (main thread)\n"), "{text}");
    let cause = "\nShortly before: crates/dbento-app/tests/crash_writes.rs:";
    assert!(text.contains(cause), "{text}");
}

#[test]
fn child_that_runs_until_told() {
    let Some((dir, paths)) = child("child_that_runs_until_told") else {
        return;
    };
    let ready = dir.join("ready");
    app(&dir, &paths, async move |_, _, _| {
        std::fs::write(ready, "").unwrap();
    });
}

#[test]
fn a_term_is_a_quit_and_leaves_nothing() {
    let f = folders();
    let running = f.spawn("crash_writes", "child_that_runs_until_told");
    until("the app", || f.path().join("ready").exists());
    assert_eq!(f.crash_files("lock").len(), 1, "the run has its lock");
    let pid = running.0.id().to_string();
    let sent = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status();
    assert!(sent.unwrap().success(), "TERM was sent");
    let ended = running.end(f.path());
    let left = std::fs::read_dir(f.paths().crashes).unwrap().count();
    assert_eq!(left, 0, "no report and no lock: {}", ended.out);
}

#[test]
fn child_whose_disk_hangs() {
    let Some((dir, paths)) = child("child_whose_disk_hangs") else {
        return;
    };
    let state = paths.state.clone();
    app(&dir.clone(), &paths, async move |_, shell, cx| {
        // A read of a FIFO no one writes to never returns.
        let _ = std::fs::remove_file(&state);
        let made = std::process::Command::new("mkfifo").arg(&state).status();
        assert!(made.unwrap().success(), "mkfifo");
        for _ in 0..5 {
            shell.update(cx, |s, cx| s.toggle_value_panel(cx));
            pause(cx).await;
        }
        assert_eq!(in_flight(), 2, "one job runs and one waits");
        crashing(&dir);
        panic!("canary-payload");
    });
}

#[test]
fn a_write_that_hangs_costs_the_wait_and_no_more() {
    let f = folders();
    let ended = f.run("crash_writes", "child_whose_disk_hangs");
    ended.within(HOOK_LIMIT + SLACK);
    let took = ended.after_crash.unwrap();
    assert!(took >= HOOK_WAIT - Duration::from_millis(100), "{took:?}");
    assert!(f.report(&ended.out).text().contains("crash_writes.rs:"));
}

/// Large enough that its write is still under way when the child looks for it.
fn typed() -> String {
    format!("SELECT '{}'", "x".repeat(2_000_000))
}

/// How far the write of the only draft in a folder is.
#[derive(Debug, PartialEq)]
enum Written {
    Nothing,
    /// Its temporary file is there.
    Part,
    Whole,
}
fn written(drafts: &Path) -> Written {
    let Ok(files) = std::fs::read_dir(drafts) else {
        return Written::Nothing;
    };
    let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
    let names: Vec<_> = names.filter(|n| !n.ends_with(".lock")).collect();
    match names.iter().any(|n| n.ends_with(".json")) {
        true => Written::Whole,
        false if names.is_empty() => Written::Nothing,
        false => Written::Part,
    }
}

#[test]
fn child_that_types_and_crashes() {
    let Some((dir, paths)) = child("child_that_types_and_crashes") else {
        return;
    };
    let drafts = paths.drafts.clone();
    app(&dir.clone(), &paths, async move |win, shell, cx| {
        cx.update_window(win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_connection(0, w, cx));
            let tab = shell.read(cx).tab().unwrap().clone();
            tab.update(cx, |t, cx| t.set_sql(&typed(), w, cx));
        })
        .unwrap();
        let tick = Duration::from_millis(1);
        // The state write of the new tab ends first; the next one is the draft's.
        while in_flight() > 0 {
            cx.background_executor().timer(tick).await;
        }
        // A slow machine may look only when that write is over, and then its file tells of it.
        loop {
            let before = written(&drafts);
            if in_flight() > 0 || before == Written::Whole {
                break;
            }
            let uncounted = before == Written::Part && written(&drafts) == Written::Part;
            assert!(!uncounted, "a write is under way and nothing waits for it");
            cx.background_executor().timer(tick).await;
        }
        crashing(&dir);
        panic!("canary-payload");
    });
}

#[test]
fn a_draft_whose_write_has_begun_is_whole() {
    let f = folders();
    let ended = f.run("crash_writes", "child_that_types_and_crashes");
    assert!(ended.after_crash.is_some(), "{}", ended.out);
    let ws = std::fs::canonicalize(f.path().join("canary-ws")).unwrap();
    let drafts = Drafts::new(f.paths().drafts).load(&ws);
    assert_eq!(drafts.len(), 1, "{}", ended.out);
    assert!(drafts[0].sql == typed(), "the draft was cut");
}

/// What the child changes right before it crashes. Each has a job of its own, started by the app.
const KINDS: [&str; 4] = ["state", "history", "settings", "ai"];
const LOCK: &str = "settings-ai-lock-cell_cut";

/// Opens the AI page of the settings and waits until its limits can be clicked.
async fn open_ai_page(win: AnyWindowHandle, shell: &Entity<Shell>, cx: &mut AsyncApp) {
    cx.update_window(win, |_, w, cx| {
        // A click aims at where its target was last drawn, so the dialog must not slide in.
        cx.set_reduce_motion(true);
        shell.update(cx, |s, cx| s.open_settings_on(SettingsPage::Ai, w, cx));
    })
    .unwrap();
    loop {
        let ready = cx.update_window(win, |_, w, cx| {
            w.render_frame(cx);
            w.try_find(LOCK).is_some_and(|e| e.disabled() != Some(true))
        });
        if ready.unwrap() {
            return;
        }
        pause(cx).await;
    }
}

#[test]
fn child_that_crashes_while_its_file_is_held() {
    let Some((dir, paths)) = child("child_that_crashes_while_its_file_is_held") else {
        return;
    };
    let kind = std::fs::read_to_string(dir.join("kind")).unwrap();
    app(&dir.clone(), &paths, async move |win, shell, cx| {
        if kind == "ai" {
            open_ai_page(win, &shell, cx).await;
        }
        cx.update_window(win, |_, w, cx| {
            match kind.as_str() {
                "state" => shell.update(cx, |s, cx| s.toggle_value_panel(cx)),
                "history" => {
                    let log = shell.read(cx).history_log().clone();
                    log.update(cx, |log, cx| log.append(vec![entry()], cx));
                }
                "settings" => settings_store::store(cx).unwrap().update(cx, |s, cx| {
                    s.change(cx, |s| s.column_filters = !s.column_filters);
                    s.flush(cx);
                }),
                "ai" => w.click(LOCK, cx),
                other => panic!("no such kind: {other}"),
            }
            crashing(&dir);
            panic!("canary-payload");
        })
        .unwrap();
    });
}

/// Whether the change of `kind` is in its file.
fn landed(paths: &AppPaths, kind: &str) -> bool {
    match kind {
        "state" => load_json::<SavedState>(&paths.state).value.value_panel_open,
        "history" => {
            let history = History::open(&paths.history).unwrap();
            history.recent(&HistoryFilter::default(), 10).len() == 1
        }
        "settings" => {
            let saved = load_json::<Settings>(&paths.settings).value;
            saved.column_filters != Settings::default().column_filters
        }
        _ => std::fs::read_to_string(&paths.ai_policy).is_ok_and(|text| {
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            let workspaces = json["workspaces"].as_object().unwrap();
            let mut limits = workspaces.values().map(|w| &w["limits"]);
            limits.any(|l| l["cell_cut"]["locked"] == true)
        }),
    }
}

// Another Dbento holds the file until well after the report is written, so only an exit that waits
// for the job finds the change saved. One kind at a time, or the wait for one would cover another.
#[test]
fn the_exit_waits_for_each_write_the_app_has_started() {
    let mut lost = Vec::new();
    for kind in KINDS {
        let f = folders();
        std::fs::write(f.path().join("kind"), kind).unwrap();
        let paths = f.paths();
        let file = match kind {
            "state" => paths.state.with_file_name("state.json.lock"),
            "history" => paths.history.clone(),
            "settings" => paths.settings.with_file_name("settings.json.lock"),
            _ => paths.ai_policy.with_file_name("ai_policy.json.lock"),
        };
        let held = std::fs::File::create(file).unwrap();
        held.lock().unwrap();
        let running = f.spawn("crash_writes", "child_that_crashes_while_its_file_is_held");
        until(&format!("the crash after a change of {kind}"), || {
            f.path().join("crashing").exists()
        });
        std::thread::sleep(Duration::from_millis(600));
        drop(held);
        let ended = running.end(f.path());
        crashed(&f, &ended);
        ended.within(HOOK_WAIT);
        if !landed(&paths, kind) {
            lost.push((kind, ended.out));
        }
    }
    assert!(lost.is_empty(), "lost: {lost:?}");
}

const TYPED: &str = "SELECT 'typed'";

/// The open window of a child, and its two workspaces.
struct Switching {
    win: AnyWindowHandle,
    shell: Entity<Shell>,
    home: std::path::PathBuf,
    next: std::path::PathBuf,
}
impl Switching {
    /// A new tab over the connection, with `sql` typed in it when there is any.
    fn new_tab(&self, sql: &str, cx: &mut AsyncApp) {
        cx.update_window(self.win, |_, w, cx| {
            self.shell.update(cx, |s, cx| s.open_connection(0, w, cx));
            if !sql.is_empty() {
                let tab = self.shell.read(cx).tab().unwrap().clone();
                tab.update(cx, |t, cx| t.set_sql(sql, w, cx));
            }
        })
        .unwrap();
    }
    async fn settled(&self, cx: &mut AsyncApp) {
        pause(cx).await;
        while in_flight() > 0 {
            pause(cx).await;
        }
    }
    async fn switch(&self, to: &Path, cx: &mut AsyncApp) {
        cx.update_window(self.win, |_, w, cx| {
            let to = to.to_path_buf();
            self.shell.update(cx, |s, cx| s.switch_workspace(to, w, cx));
        })
        .unwrap();
        let there = |s: &Shell| s.workspace().is_some_and(|ws| ws.dir() == to);
        for _ in 0..50 {
            if self.shell.read_with(cx, |s, _| there(s)) {
                return;
            }
            pause(cx).await;
        }
        panic!("no switch to {}", to.display());
    }
    /// Waits for the tabs to be `want`, since a tab given up late is opened late.
    async fn has(&self, want: &[&str], when: &str, cx: &mut AsyncApp) {
        let mut open = Vec::new();
        for _ in 0..50 {
            open = self.shell.read_with(cx, |s, cx| {
                let sqls = s.tabs().iter().map(|t| t.read(cx).sql(cx));
                sqls.collect::<Vec<_>>()
            });
            if open == want {
                return;
            }
            pause(cx).await;
        }
        panic!("{when}: {open:?} and not {want:?}");
    }
}

fn state_mode(paths: &AppPaths, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(paths.state.parent().unwrap(), mode).unwrap();
}

#[test]
fn child_that_switches_while_the_state_cannot_be_saved() {
    let Some((dir, paths)) = child("child_that_switches_while_the_state_cannot_be_saved") else {
        return;
    };
    let dir = std::fs::canonicalize(dir).unwrap();
    app(&dir.clone(), &paths.clone(), async move |win, shell, cx| {
        let (home, next) = (dir.join("canary-ws"), dir.join("next"));
        let a = Switching {
            win,
            shell,
            home,
            next,
        };
        // Drafts can still be saved, or the switch would ask about the typed text.
        std::fs::create_dir_all(&paths.drafts).unwrap();
        state_mode(&paths, 0o500);
        a.new_tab(TYPED, cx);
        a.new_tab("", cx);
        for round in 0..5 {
            a.switch(&a.next, cx).await;
            a.switch(&a.home, cx).await;
            let when = format!("round {round}");
            a.has(&[TYPED, ""], &when, cx).await;
        }
        // The folder can be written again, but the file still lacks what was lost meanwhile.
        a.new_tab("", cx);
        a.settled(cx).await;
        a.switch(&a.next, cx).await;
        a.settled(cx).await;
        state_mode(&paths, 0o700);
        a.switch(&a.home, cx).await;
        a.has(&[TYPED, "", ""], "after the lost save", cx).await;
        // Once a save has them all the file counts again, with what another window put there.
        a.new_tab("", cx);
        a.settled(cx).await;
        let mut saved = load_json::<SavedState>(&paths.state).value;
        let mut session = saved.session(&a.home).unwrap().clone();
        let mut other = session.tabs[1].clone();
        other.draft = "elsewhere-1".into();
        session.tabs.push(other);
        saved.put_session(session);
        save_json(&paths.state, &saved).unwrap();
        a.switch(&a.next, cx).await;
        a.settled(cx).await;
        a.switch(&a.home, cx).await;
        a.has(&[TYPED, "", "", "", ""], "with another window's tab", cx)
            .await;
        std::fs::write(dir.join("switched"), "").unwrap();
        cx.update(|cx| cx.quit());
    });
}

// On the app's own threads, since the test executor runs no job within a turn: here the save of a
// switch can fail before the same turn reads the file.
#[test]
fn a_state_that_cannot_be_saved_costs_no_tab_on_a_switch_back() {
    let f = folders();
    std::fs::create_dir(f.path().join("next")).unwrap();
    let toml = f.path().join("canary-ws/dbento.toml");
    std::fs::copy(toml, f.path().join("next/dbento.toml")).unwrap();
    let ended = f.run(
        "crash_writes",
        "child_that_switches_while_the_state_cannot_be_saved",
    );
    state_mode(&f.paths(), 0o700);
    assert!(f.path().join("switched").exists(), "{}", ended.out);
    assert!(ended.status.success(), "{}", ended.out);
}
