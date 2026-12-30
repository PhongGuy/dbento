//! Claims between real processes, each a child of this test binary in folders of its own.
use crate::exit_stop::{Reaped, child_dir, finish, spawn_child_of, wait_ready};
use crate::support;
use dbento_app::app::{AppPaths, SavedState, TabState, WorkspaceSession, start};
use dbento_app::drafts::claim::Claim;
use dbento_app::drafts::{Draft, Drafts};
use dbento_app::launch::Target;
use dbento_app::persist::save_json;
use std::path::Path;
use std::time::{Duration, Instant};

const TABS: usize = 20;

fn store(dir: &Path) -> Drafts {
    Drafts::new(AppPaths::in_dir(&dir.join("state")).drafts)
}
fn folders() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for folder in ["ws", "state", "home/run"] {
        std::fs::create_dir_all(dir.path().join(folder)).unwrap();
    }
    dir
}
pub(crate) fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn child_that_holds_a_draft() {
    let Some(dir) = child_dir("child_that_holds_a_draft") else {
        return;
    };
    let _claim = store(&dir).claim("d0").held().unwrap();
    std::fs::write(dir.join("ready"), "").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn a_killed_process_gives_its_draft_up() {
    let dir = folders();
    let mut child = spawn_child_of("draft_processes", "child_that_holds_a_draft", dir.path());
    wait_ready(dir.path());
    let drafts = store(dir.path());
    assert!(matches!(drafts.claim("d0"), Claim::Busy));
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    assert!(matches!(drafts.claim("d0"), Claim::Held(_)));
}

#[test]
fn child_without_handles() {
    let Some(dir) = child_dir("child_without_handles") else {
        return;
    };
    let drafts = store(&dir);
    drafts
        .write(&Draft::new("d0", &dir, "lite", None, "x"))
        .unwrap();
    std::fs::write(dir.join("state/drafts/d0.lock"), "").unwrap();
    let limit = libc::rlimit {
        rlim_cur: 64,
        rlim_max: 64,
    };
    // SAFETY: the call only reads `limit`, and this process exists for this one test.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut open = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") {
        open.push(f);
    }
    let (kept, new) = (drafts.claim("d0"), drafts.claim("d1"));
    let slot = drafts.new_slot();
    drop(open);
    assert!(matches!(kept, Claim::Unprotected), "{kept:?}");
    assert!(matches!(new, Claim::Unprotected), "{new:?}");
    assert!(!slot.id().is_empty(), "a tab still opens");
}

#[test]
fn a_process_out_of_file_handles_claims_nothing_but_goes_on() {
    let dir = folders();
    let mut child = spawn_child_of("draft_processes", "child_without_handles", dir.path());
    let (status, out) = finish(&mut child, Duration::from_secs(30));
    assert!(status.success() && out.contains("1 passed"), "{out}");
}

/// Opens the workspace when told to, writes the drafts its tabs have to `opened-<pid>`, and
/// stays until told to stop.
#[test]
fn child_that_opens_the_workspace() {
    let Some(dir) = child_dir("child_that_opens_the_workspace") else {
        return;
    };
    let pid = std::process::id();
    std::fs::write(dir.join(format!("up-{pid}")), "").unwrap();
    wait_for("the start", || dir.join("go").exists());
    gpui_kit::platform::headless().run(move |cx| {
        dbento_app::theme::init_kit(cx);
        dbento_app::theme::install(cx);
        dbento_app::tokio_bridge::init(cx);
        let target = Some(Target::Workspace(dir.join("ws")));
        let opening = start(support::services(&dir.join("state")), target, cx);
        cx.spawn(async move |cx| {
            let (_, shell) = opening.await.unwrap();
            // Told again and again, since a slow machine may claim some of the tabs later.
            while !dir.join("stop").exists() {
                let ids: Vec<String> = shell.read_with(cx, |s, cx| {
                    let ids = s.tabs().iter().map(|t| t.read(cx).draft_id());
                    ids.flatten().map(str::to_owned).collect()
                });
                let made = dir.join(format!("made-{pid}"));
                std::fs::write(&made, ids.join("\n")).unwrap();
                std::fs::rename(&made, dir.join(format!("opened-{pid}"))).unwrap();
                let timer = cx.background_executor().timer(Duration::from_millis(20));
                timer.await;
            }
            std::process::exit(0);
        })
        .detach();
    });
}

#[test]
fn two_starts_at_once_open_each_tab_in_one_of_them() {
    let dir = folders();
    let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"l.db\"\n";
    std::fs::write(dir.path().join("ws/dbento.toml"), toml).unwrap();
    rusqlite::Connection::open(dir.path().join("ws/l.db"))
        .unwrap()
        .execute_batch("CREATE TABLE t(x)")
        .unwrap();
    let root = std::fs::canonicalize(dir.path().join("ws")).unwrap();
    let mut ids: Vec<String> = (0..TABS).map(|n| format!("d{n:02}")).collect();
    let tab = |id: &String| TabState {
        connection: "lite".into(),
        draft: id.clone(),
        ..Default::default()
    };
    let mut state = SavedState::default();
    state.put_session(WorkspaceSession {
        workspace: root.clone(),
        tabs: ids.iter().map(tab).collect(),
        active: Some(0),
        ..Default::default()
    });
    save_json(&AppPaths::in_dir(&dir.path().join("state")).state, &state).unwrap();
    for id in &ids {
        let d = Draft::new(id, &root, "lite", None, &format!("SELECT '{id}'"));
        store(dir.path()).write(&d).unwrap();
    }
    let child = || {
        spawn_child_of(
            "draft_processes",
            "child_that_opens_the_workspace",
            dir.path(),
        )
    };
    let children: [Reaped; 2] = [child(), child()];
    let of = |c: &Reaped, what: &str| dir.path().join(format!("{what}-{}", c.0.id()));
    wait_for("the children", || {
        children.iter().all(|c| of(c, "up").exists())
    });
    std::fs::write(dir.path().join("go"), "").unwrap();
    let mut opened: Vec<String> = Vec::new();
    wait_for("both restores", || {
        let texts = children
            .iter()
            .map(|c| std::fs::read_to_string(of(c, "opened")));
        let Ok(texts) = texts.collect::<Result<Vec<_>, _>>() else {
            return false;
        };
        opened = texts
            .iter()
            .flat_map(|t| t.lines())
            .map(str::to_owned)
            .collect();
        opened.len() >= TABS
    });
    std::fs::write(dir.path().join("stop"), "").unwrap();
    opened.sort();
    ids.sort();
    assert_eq!(opened, ids, "each tab opens in one window");
}
