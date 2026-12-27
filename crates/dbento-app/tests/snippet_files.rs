//! Snippet files while the app runs: read at open, followed on disk, reported in the banner,
//! and gone with their workspace.
use crate::snippet_editor::{BODY, expand, place, press, selected, stop, text};
use crate::snippet_store::{retype, rows, write_snippet};
use crate::support::{
    Opened, click_id, file_opened, files_changed, fixture, init, init_then, init_tokio, label_of,
    open_connection_row, opened, present, services, start, wait_real,
};
use dbento_app::launch::Target;
use dbento_app::shell::Shell;
use dbento_app::workspace_reload::enable_watching;
use dbento_core::snippet::SnippetOrigin;
use dbento_core::{Engine, WatchEvent};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use std::path::Path;

const BAD: &str = "SELECT ${1";
const LINE: &str = "workspace-banner-snippets";
const BAD_LINE: &str =
    "snippets/bad.sql is not offered: line 1, column 8: this stop has no closing `}`.";

/// The text of the workspace snippet `word`, None when it is not offered.
fn offered(cx: &mut TestAppContext, shell: &Entity<Shell>, word: &str) -> Option<String> {
    shell.read_with(cx, |s, cx| {
        let offers = s
            .snippet_store()
            .read(cx)
            .set()
            .offers(Engine::Sqlite, word, true);
        let mut files = offers
            .iter()
            .filter(|s| s.origin() == SnippetOrigin::Workspace);
        files.next().map(|s| s.body().text().to_owned())
    })
}
fn on_shell(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<Shell>,
    act: impl FnOnce(&mut Shell, &mut gpui_kit::Window, &mut gpui_kit::Context<Shell>),
) {
    cx.update_window(win, |_, w, cx| shell.update(cx, |s, cx| act(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}
fn remove(ws: &Path, name: &str) {
    std::fs::remove_file(ws.join("snippets").join(name)).unwrap();
}

#[gpui_kit::test]
fn files_are_read_when_the_workspace_opens(cx: &mut TestAppContext) {
    init(cx);
    init_tokio(cx);
    let (fx, files) = (fixture("", ""), tempfile::tempdir().unwrap());
    write_snippet(fx.dir.path(), "zap.sql", "SELECT 1");
    let target = Some(Target::Workspace(fx.dir.path().into()));
    let (win, shell) = start(cx, services(files.path()), target).unwrap();
    present(cx, win, "connection-list");
    open_connection_row(cx, win, "lite");
    let o = Opened {
        fx,
        files,
        win,
        shell,
    };
    retype(cx, &o, "", "zap");
    let zap = ("zap".to_owned(), "workspace snippet".to_owned());
    assert_eq!(rows(cx, &o), [zap]);
    press(cx, &o, "enter");
    assert_eq!(text(cx, &o), "SELECT 1");
    assert!(!present(cx, o.win, "workspace-banner"));
}

#[gpui_kit::test]
fn a_broken_dbento_toml_does_not_stop_snippets(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    std::fs::write(o.fx.dir.path().join("dbento.toml"), "dbento = ").unwrap();
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 1");
    files_changed(cx, &o);
    assert!(present(cx, o.win, "workspace-banner-error"), "control");
    assert_eq!(offered(cx, &o.shell, "zap").as_deref(), Some("SELECT 1"));
}

#[gpui_kit::test]
fn problems_are_counted_listed_and_dismissed_until_they_change(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let ws = o.fx.dir.path();
    write_snippet(ws, "bad.sql", BAD);
    write_snippet(ws, "zap.sql", "SELECT 1");
    files_changed(cx, &o);
    assert_eq!(label_of(cx, o.win, LINE).as_deref(), Some(BAD_LINE));
    assert!(
        !present(cx, o.win, "workspace-banner-snippets-all"),
        "one is all"
    );
    assert!(
        !present(cx, o.win, "workspace-banner-reload"),
        "an edit is noticed"
    );
    assert!(
        offered(cx, &o.shell, "zap").is_some(),
        "the good file loads"
    );

    write_snippet(ws, "c.sql", "x");
    files_changed(cx, &o);
    let line = label_of(cx, o.win, LINE).unwrap();
    assert_eq!(line, format!("{BAD_LINE} 1 more problem."));
    write_snippet(ws, "d.sql", "x");
    files_changed(cx, &o);
    let line = label_of(cx, o.win, LINE).unwrap();
    assert_eq!(line, format!("{BAD_LINE} 2 more problems."));
    click_id(cx, o.win, "workspace-banner-snippets-all");
    let list = label_of(cx, o.win, "confirm-detail").unwrap();
    // A blank line between them, since a long problem wraps.
    let files: Vec<_> = list
        .split("\n\n")
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    assert_eq!(
        files,
        ["snippets/bad.sql", "snippets/c.sql", "snippets/d.sql"]
    );
    click_id(cx, o.win, "save-error-ok");

    click_id(cx, o.win, "workspace-banner-snippets-dismiss");
    assert!(!present(cx, o.win, "workspace-banner"));
    files_changed(cx, &o);
    assert!(
        !present(cx, o.win, "workspace-banner"),
        "the same list stays hidden"
    );
    remove(ws, "d.sql");
    files_changed(cx, &o);
    assert!(present(cx, o.win, LINE), "another list shows");
    remove(ws, "c.sql");
    write_snippet(ws, "bad.sql", "SELECT 2");
    files_changed(cx, &o);
    assert!(!present(cx, o.win, "workspace-banner"), "all fixed");
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_file_that_cannot_be_read_offers_reload(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let o = opened(cx, "", "", 0);
    let file = o.fx.dir.path().join("snippets/zap.sql");
    let mode = |bits| {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 1");
    mode(0o000);
    // Root reads anything, so there is nothing to see.
    if std::fs::read(&file).is_ok() {
        return;
    }
    files_changed(cx, &o);
    assert!(present(cx, o.win, LINE));
    mode(0o644);
    click_id(cx, o.win, "workspace-banner-reload");
    assert!(
        offered(cx, &o.shell, "zap").is_some(),
        "Reload read it again"
    );
    assert!(!present(cx, o.win, "workspace-banner"));
}

#[gpui_kit::test]
fn an_unwatched_folder_says_so_until_it_is_watched_again(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let generation = o.shell.read_with(cx, |s, _| s.watch_generation());
    let tell = |cx: &mut TestAppContext, problem: Option<&str>| {
        let event = WatchEvent::SnippetsWatch {
            problem: problem.map(str::to_owned),
        };
        on_shell(cx, o.win, &o.shell, |s, w, cx| {
            s.watch_event(generation, event, w, cx);
        });
    };
    tell(cx, Some("no more watches."));
    assert_eq!(
        label_of(cx, o.win, "workspace-banner-snippets-watch").as_deref(),
        Some(
            "Not watching snippets/ for changes: no more watches. Use Reload after changing them."
        )
    );
    assert!(
        !present(cx, o.win, "workspace-banner-watch"),
        "the rest is watched"
    );
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 1");
    click_id(cx, o.win, "workspace-banner-reload");
    assert!(offered(cx, &o.shell, "zap").is_some());
    write_snippet(o.fx.dir.path(), "unseen.sql", "SELECT 2");
    tell(cx, None);
    assert!(!present(cx, o.win, "workspace-banner"));
    assert_eq!(
        offered(cx, &o.shell, "unseen").as_deref(),
        Some("SELECT 2"),
        "what changed unwatched is read once watching works"
    );
}

#[gpui_kit::test]
fn a_failed_watch_of_the_workspace_speaks_for_the_snippets_too(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let generation = o.shell.read_with(cx, |s, _| s.watch_generation());
    let why = || "no more watches".to_owned();
    on_shell(cx, o.win, &o.shell, |s, w, cx| {
        let event = WatchEvent::SnippetsWatch {
            problem: Some(why()),
        };
        s.watch_event(generation, event, w, cx);
    });
    assert!(present(cx, o.win, "workspace-banner-snippets-watch"));
    on_shell(cx, o.win, &o.shell, |s, w, cx| {
        s.watch_event(generation, WatchEvent::Failed { reason: why() }, w, cx);
    });
    assert!(present(cx, o.win, "workspace-banner-watch"));
    assert!(present(cx, o.win, "workspace-banner-reload"));
    assert!(!present(cx, o.win, "workspace-banner-snippets-watch"));
}

#[gpui_kit::test]
fn a_switch_during_a_load_shows_only_the_new_workspace(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let other = fixture("", "");
    write_snippet(o.fx.dir.path(), "mine.sql", "SELECT 1");
    write_snippet(o.fx.dir.path(), "bad.sql", BAD);
    write_snippet(other.dir.path(), "theirs.sql", "SELECT 2");
    let dir = other.dir.path().to_path_buf();
    on_shell(cx, o.win, &o.shell, |s, w, cx| {
        s.workspace_files_changed(w, cx);
        s.open_workspace(dir, w, cx);
    });
    assert_eq!(offered(cx, &o.shell, "mine"), None);
    assert_eq!(offered(cx, &o.shell, "theirs").as_deref(), Some("SELECT 2"));
    assert!(!present(cx, o.win, "workspace-banner"));
}

#[gpui_kit::test]
fn a_load_that_outlives_its_workspace_installs_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write_snippet(o.fx.dir.path(), "mine.sql", "SELECT 1");
    let nowhere = o.fx.dir.path().join("nowhere");
    on_shell(cx, o.win, &o.shell, |s, w, cx| {
        s.workspace_files_changed(w, cx);
        s.open_workspace(nowhere, w, cx);
    });
    assert_eq!(offered(cx, &o.shell, "mine"), None);
}

#[gpui_kit::test]
fn closing_the_workspace_drops_its_snippets_and_problems(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 1");
    write_snippet(o.fx.dir.path(), "bad.sql", BAD);
    files_changed(cx, &o);
    assert!(present(cx, o.win, LINE), "control");
    on_shell(cx, o.win, &o.shell, |s, w, cx| {
        s.workspace_files_changed(w, cx);
        s.close_workspace(w, cx);
    });
    wait_real(cx, "the workspace to close", |cx| {
        o.shell.read_with(cx, |s, _| s.workspace().is_none())
    });
    assert_eq!(offered(cx, &o.shell, "zap"), None);
    assert!(!present(cx, o.win, "workspace-banner"));
}

#[gpui_kit::test]
fn a_single_opened_file_reads_no_snippets(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.sqlite");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    write_snippet(dir.path(), "zap.sql", "SELECT 1");
    write_snippet(dir.path(), "bad.sql", BAD);
    let o = file_opened(cx, &file);
    wait_real(cx, "the file", |cx| {
        o.shell.read_with(cx, |s, _| s.workspace().is_some())
    });
    assert_eq!(offered(cx, &o.shell, "zap"), None);
    assert!(!present(cx, o.win, "workspace-banner"));
}

#[gpui_kit::test]
fn an_open_popup_and_an_active_snippet_outlive_a_reload(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    retype(cx, &o, "", "selw");
    let before = rows(cx, &o);
    write_snippet(o.fx.dir.path(), "selw.sql", "hostile");
    files_changed(cx, &o);
    assert_eq!((rows(cx, &o), before.len()), (before, 1));
    press(cx, &o, "enter");
    assert_eq!(selected(cx, &o), "*", "the built-in's first stop");
    place(cx, &o, "", 0);
    expand(cx, &o, 0..0, BODY);
    files_changed(cx, &o);
    assert_eq!(stop(cx, &o), Some(7..11));
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "tbl");
}

// The real watcher: every change on disk arrives by itself, and reading the files starts
// nothing.
#[gpui_kit::test]
fn files_added_changed_broken_fixed_and_removed_are_followed(cx: &mut TestAppContext) {
    init_then(cx, enable_watching);
    init_tokio(cx);
    let (fx, files) = (fixture("", ""), tempfile::tempdir().unwrap());
    let ws = fx.dir.path();
    let target = Some(Target::Workspace(ws.into()));
    let (win, shell) = start(cx, services(files.path()), target).unwrap();
    let until = |cx: &mut TestAppContext, what: &str, want: Option<&str>| {
        wait_real(cx, what, |cx| offered(cx, &shell, "zap").as_deref() == want);
    };
    write_snippet(ws, "zap.sql", "SELECT 1");
    until(cx, "the added file", Some("SELECT 1"));
    write_snippet(ws, "zap.sql", "SELECT 2");
    until(cx, "the changed file", Some("SELECT 2"));
    write_snippet(ws, "zap.sql", BAD);
    until(cx, "the broken file to go", None);
    wait_real(cx, "the banner", |cx| present(cx, win, LINE));
    write_snippet(ws, "zap.sql", "SELECT 3");
    until(cx, "the fixed file", Some("SELECT 3"));
    wait_real(cx, "the banner to go", |cx| !present(cx, win, LINE));

    let quiet = |cx: &mut TestAppContext, ms: u64| {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < end {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        shell.read_with(cx, |s, _| s.reloads_run())
    };
    let settled = quiet(cx, 1500);
    assert_eq!(quiet(cx, 1000), settled, "reads start no reload");
    remove(ws, "zap.sql");
    until(cx, "the removed file to go", None);
}
