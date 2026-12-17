//! Files the operating system asks the app to open: URL decoding, the queue and its drain.
use std::path::{Path, PathBuf};

use crate::support;
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::launch::Target;
use dbento_app::os_open::{self, OpenQueue, file_url_path, launch_target};
use dbento_app::persist::save_json;
use dbento_app::shell::Shell;
use gpui_kit::{Entity, TestAppContext};

#[cfg(unix)]
#[test]
fn local_file_urls_decode_to_absolute_paths() {
    for (url, want) in [
        ("file:///tmp/a%20b.db", "/tmp/a b.db"),
        ("file:///tmp/%C3%A6%C3%B8.sqlite", "/tmp/æø.sqlite"),
        ("file://localhost/tmp/x.db", "/tmp/x.db"),
        ("FILE://LocalHost/tmp/x.db", "/tmp/x.db"),
        ("file:///tmp/a%23b.db", "/tmp/a#b.db"),
    ] {
        assert_eq!(file_url_path(url), Some(PathBuf::from(want)), "{url}");
    }
}

#[test]
fn other_urls_are_refused() {
    for url in [
        "https://example.com/x.db",
        "mailto:someone@example.com",
        "x.db",
        "/tmp/x.db",
        "file:relative/x.db",
        "file:/tmp/x.db",
        "file://",
        "file://server/share/x.db",
        "file:///tmp/%FF.db",
        "file:///tmp/a%00b.db",
        "file:///tmp/x.db?y=1",
        "file:///tmp/x.db#top",
    ] {
        assert_eq!(file_url_path(url), None, "{url}");
    }
}

#[cfg(unix)]
#[test]
fn the_last_accepted_url_of_a_callback_wins() {
    let q = OpenQueue::new();
    let urls = [
        "file:///a/one.db",
        "https://x/y",
        "file:///a/two.db",
        "file://host/z.db",
    ];
    assert!(q.push_urls(urls.map(String::from).to_vec()));
    assert_eq!(q.take_latest(), Some(PathBuf::from("/a/two.db")));
    assert_eq!(q.take_latest(), None, "taking empties the queue");
}

#[cfg(unix)]
#[test]
fn a_later_callback_replaces_an_earlier_one() {
    let q = OpenQueue::new();
    assert!(q.push_urls(vec!["file:///a/one.db".into()]));
    assert!(q.push_urls(vec!["file:///a/two.db".into()]));
    assert_eq!(q.take_latest(), Some(PathBuf::from("/a/two.db")));
}

#[test]
fn a_callback_with_nothing_usable_queues_nothing() {
    let q = OpenQueue::new();
    assert!(!q.push_urls(vec!["https://x/y".into(), "file://host/z.db".into()]));
    assert_eq!(q.take_latest(), None);
}

#[test]
fn a_queued_file_wins_over_the_command_line_and_the_last_workspace() {
    let d = tempfile::tempdir().unwrap();
    let (p, w) = (support::app_sqlite(d.path()), PathBuf::from("/w"));
    assert_eq!(
        launch_target(None, Some(p.clone())),
        Some(Target::File(p.clone()))
    );
    assert_eq!(
        launch_target(Some(Target::Workspace(w.clone())), Some(p.clone())),
        Some(Target::File(p))
    );
    assert_eq!(
        launch_target(Some(Target::Workspace(w.clone())), None),
        Some(Target::Workspace(w))
    );
    assert_eq!(launch_target(None, None), None);
}

#[test]
fn a_queued_folder_opens_as_a_workspace() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    assert_eq!(
        launch_target(None, Some(dir.clone())),
        Some(Target::Workspace(dir.clone()))
    );
    let file = Target::File(PathBuf::from("/cli/app.sqlite"));
    assert_eq!(
        launch_target(Some(file), Some(dir.clone())),
        Some(Target::Workspace(dir))
    );
}

#[test]
fn a_queued_path_that_is_gone_is_refused_for_the_command_line() {
    let d = tempfile::tempdir().unwrap();
    let gone = d.path().join("gone.sqlite");
    let w = Target::Workspace(PathBuf::from("/w"));
    assert_eq!(launch_target(Some(w.clone()), Some(gone.clone())), Some(w));
    assert_eq!(launch_target(None, Some(gone)), None);
}

#[cfg(unix)]
#[test]
fn a_queued_path_that_is_neither_file_nor_folder_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let socket = d.path().join("s.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let w = Target::Workspace(PathBuf::from("/w"));
    assert_eq!(launch_target(Some(w.clone()), Some(socket)), Some(w));
}

#[gpui_kit::test]
fn a_folder_queued_before_start_opens_as_the_workspace(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    let q = OpenQueue::new();
    q.push(fx.dir.path().into());
    let target = launch_target(None, q.take_latest());
    let (_, shell) = support::start(cx, support::services(files.path()), target).unwrap();
    assert_eq!(workspace_dir(cx, &shell), Some(real(fx.dir.path())));
    assert!(shell.read_with(cx, |s, _| s.file().is_none()));
}

#[gpui_kit::test]
fn a_drain_opens_a_folder_as_the_running_window_s_workspace(cx: &mut TestAppContext) {
    let o = support::launched(cx, "", "");
    let other = support::fixture("", "");
    let q = OpenQueue::new();
    let shell = o.shell.clone();
    cx.update(|cx| {
        os_open::install(q.clone(), cx);
        os_open::attach(o.win, &shell, cx);
    });
    q.push(other.dir.path().into());
    cx.update(os_open::drain);
    cx.run_until_parked();
    assert_eq!(workspace_dir(cx, &o.shell), Some(real(other.dir.path())));
    assert!(o.shell.read_with(cx, |s, _| s.file().is_none()));
}

#[gpui_kit::test]
fn a_drain_refuses_a_path_that_is_gone(cx: &mut TestAppContext) {
    let o = support::launched(cx, "", "");
    let q = OpenQueue::new();
    let shell = o.shell.clone();
    cx.update(|cx| {
        os_open::install(q.clone(), cx);
        os_open::attach(o.win, &shell, cx);
    });
    q.push(o.fx.dir.path().join("gone.sqlite"));
    cx.update(os_open::drain);
    cx.run_until_parked();
    assert_eq!(workspace_dir(cx, &o.shell), Some(real(o.fx.dir.path())));
    assert!(o.shell.read_with(cx, |s, _| s.file().is_none()));
    assert!(
        !support::present(cx, o.win, "confirm-dialog"),
        "refused without a question"
    );
}

fn workspace_dir(cx: &mut TestAppContext, shell: &Entity<Shell>) -> Option<PathBuf> {
    shell.read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()))
}

fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap()
}

#[gpui_kit::test]
fn a_file_queued_before_start_opens_instead_of_the_last_workspace(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    let saved = SavedState {
        last_workspace: Some(fx.dir.path().into()),
        ..SavedState::default()
    };
    save_json(&AppPaths::in_dir(files.path()).state, &saved).unwrap();
    let d = tempfile::tempdir().unwrap();
    let p = support::app_sqlite(d.path());
    let q = OpenQueue::new();
    q.push(p.clone());
    let target = launch_target(None, q.take_latest());
    let (_, shell) = support::start(cx, support::services(files.path()), target).unwrap();
    assert_eq!(
        shell.read_with(cx, |s, _| s.file().map(|f| f.path.clone())),
        Some(p)
    );
}

#[gpui_kit::test]
fn a_wake_before_the_shell_exists_leaves_the_queue_for_start(cx: &mut TestAppContext) {
    support::init(cx);
    let q = OpenQueue::new();
    cx.update(|cx| os_open::install(q.clone(), cx));
    q.push(PathBuf::from("/q/app.sqlite"));
    cx.update(os_open::drain);
    assert_eq!(q.take_latest(), Some(PathBuf::from("/q/app.sqlite")));
}

#[gpui_kit::test]
fn a_drain_hands_the_newest_file_to_the_running_window(cx: &mut TestAppContext) {
    let o = support::launched(cx, "", "");
    let q = OpenQueue::new();
    let shell = o.shell.clone();
    cx.update(|cx| {
        os_open::install(q.clone(), cx);
        os_open::attach(o.win, &shell, cx);
    });
    let d = tempfile::tempdir().unwrap();
    let p = support::app_sqlite(d.path());
    q.push(PathBuf::from("/nowhere/older.sqlite"));
    q.push(p.clone());
    cx.update(os_open::drain);
    cx.run_until_parked();
    assert_eq!(
        o.shell
            .read_with(cx, |s, _| s.file().map(|f| f.path.clone())),
        Some(p)
    );
    assert_eq!(q.take_latest(), None, "the drain took both");
}

#[gpui_kit::test]
fn attaching_hands_over_a_file_queued_while_the_window_opened(cx: &mut TestAppContext) {
    let o = support::launched(cx, "", "");
    let q = OpenQueue::new();
    cx.update(|cx| os_open::install(q.clone(), cx));
    let d = tempfile::tempdir().unwrap();
    let p = support::app_sqlite(d.path());
    // The request lands after start-up read the queue but before the window is attached,
    // so its wake finds no shell and leaves the path queued.
    q.push(p.clone());
    cx.update(os_open::drain);
    let shell = o.shell.clone();
    cx.update(|cx| os_open::attach(o.win, &shell, cx));
    cx.run_until_parked();
    assert_eq!(
        o.shell
            .read_with(cx, |s, _| s.file().map(|f| f.path.clone())),
        Some(p),
        "attach must hand over a path queued before it"
    );
    assert_eq!(q.take_latest(), None, "attach drained the queue");
}
