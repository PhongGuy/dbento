//! Files the operating system asks the app to open: URL decoding, the queue and its drain.
use std::path::PathBuf;

use crate::support;
use dbento_app::app::{AppPaths, SavedState, start};
use dbento_app::launch::Target;
use dbento_app::os_open::{self, OpenQueue, file_url_path, launch_target};
use dbento_app::persist::save_json;
use gpui_kit::TestAppContext;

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
    let (p, w) = (PathBuf::from("/q/app.sqlite"), PathBuf::from("/w"));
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
    let (_, shell) = cx
        .update(|cx| start(support::services(files.path()), target, cx))
        .unwrap();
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
