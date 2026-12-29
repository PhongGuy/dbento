//! What a file session refuses and hides, and the welcome view's ways into a file.
use std::path::{Path, PathBuf};

use crate::support::{
    self, click_id, file_opened, file_opened_in, hover, label_of, present, right_click_empty_in,
    wait_real,
};
use dbento_app::app::{AppPaths, RecentFile, SavedState};
use dbento_app::drafts::{Draft, Drafts};
use dbento_app::explorer::{connection_id, part_id};
use dbento_app::persist::{load_json, save_json};
use dbento_app::shell::{FILE_EDIT_REFUSED, FILE_RELOAD_REFUSED, Shell};
use dbento_core::{FileKind, WorkspaceItem, file_session_dir};
use gpui_kit::{AppContext as _, Context, TestAppContext, Window};

fn sqlite(dir: &Path) -> PathBuf {
    let p = dir.join("app.sqlite");
    rusqlite::Connection::open(&p)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    std::fs::canonicalize(&p).unwrap()
}
type Act = fn(&mut Shell, &mut Window, &mut Context<Shell>);
fn act(cx: &mut TestAppContext, o: &support::FileOpened, f: Act) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn connection_edits_are_refused_with_a_notice(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path());
    let o = file_opened(cx, &p);
    let text = |cx: &mut TestAppContext| {
        o.shell
            .read_with(cx, |s, _| s.workspace().map(|w| w.source_text().to_owned()))
    };
    let before = text(cx);
    let acts: [Act; 4] = [
        |s, w, cx| s.new_connection(w, cx),
        |s, w, cx| s.edit_connection("app", w, cx),
        |s, w, cx| s.duplicate_connection("app", w, cx),
        |s, w, cx| s.delete_item(&WorkspaceItem::Connection("app".into()), w, cx),
    ];
    for f in acts {
        act(cx, &o, f);
        assert_eq!(
            label_of(cx, o.win, "notice").as_deref(),
            Some(FILE_EDIT_REFUSED)
        );
        assert!(
            o.shell.read_with(cx, |s, _| s.connection_form().is_none()),
            "no dialog opens"
        );
        assert!(!present(cx, o.win, "confirm-dialog"), "nothing asks");
    }
    assert_eq!(text(cx), before, "the workspace is unchanged");
    assert!(
        !file_session_dir(&o.paths().files, &p).exists(),
        "nothing is written"
    );
}

#[gpui_kit::test]
fn reload_is_refused_with_a_notice(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &sqlite(d.path()));
    act(cx, &o, |s, w, cx| s.reload_workspace(w, cx));
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some(FILE_RELOAD_REFUSED)
    );
}

#[gpui_kit::test]
fn the_explorer_hides_what_a_file_session_refuses(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &sqlite(d.path()));
    assert!(
        present(cx, o.win, connection_id("app")),
        "the connection is listed"
    );
    assert!(!present(cx, o.win, "connection-new"));
    hover(cx, o.win, connection_id("app"));
    assert!(!present(cx, o.win, part_id("edit-connection", "app")));
    right_click_empty_in(cx, o.win);
    for id in ["menu-new-connection", "menu-new-folder", "menu-reload"] {
        assert!(!present(cx, o.win, id), "{id} is hidden");
    }
    let fx = support::fixture("", "");
    let (shell, dir) = (o.shell.clone(), fx.dir.path().to_path_buf());
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_workspace(dir, w, cx))
    })
    .unwrap();
    assert!(
        present(cx, o.win, "connection-new"),
        "a folder opened next is editable again"
    );
}

// Seeds `list` (newest first) into a fresh state folder.
fn seeded(list: &[RecentFile]) -> tempfile::TempDir {
    let files = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_dir(files.path());
    let mut s = SavedState::default();
    for f in list.iter().rev() {
        s.remember_file(f.clone(), &paths.files);
    }
    save_json(&paths.state, &s).unwrap();
    files
}

#[gpui_kit::test]
fn the_welcome_view_offers_open_file_and_the_recent_files(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let d = tempfile::tempdir().unwrap();
    let (p, gone) = (sqlite(d.path()), d.path().join("gone.db"));
    let files = seeded(&[
        RecentFile::new(p.clone(), FileKind::Sqlite, true),
        RecentFile::new(gone.clone(), FileKind::Sqlite, false),
    ]);
    let (win, shell) = support::start(cx, support::services(files.path()), None).unwrap();
    assert!(present(cx, win, "welcome-open-file"));
    assert_eq!(
        label_of(cx, win, ("recent-file", 0usize)),
        Some(p.display().to_string())
    );
    assert_eq!(
        label_of(cx, win, ("recent-file", 1usize)),
        Some(gone.display().to_string())
    );
    assert!(
        present(cx, win, ("recent-file-missing", 1usize)),
        "the missing file is marked"
    );
    assert!(!present(cx, win, ("recent-file-missing", 0usize)));
    click_id(cx, win, ("recent-file", 0usize));
    let opened = shell.read_with(cx, |s, _| s.file().map(|f| (f.path.clone(), f.writable)));
    assert_eq!(opened, Some((p, true)));
}

#[gpui_kit::test]
fn removing_a_recent_file_forgets_its_unlock_and_keeps_its_drafts(cx: &mut TestAppContext) {
    support::init(cx);
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path());
    let files = seeded(&[RecentFile::new(p.clone(), FileKind::Sqlite, true)]);
    let paths = AppPaths::in_dir(files.path());
    let dir = file_session_dir(&paths.files, &p);
    let drafts = Drafts::new(paths.drafts.clone());
    drafts
        .write(&Draft::new(
            &Drafts::new_id(),
            &dir,
            "app",
            None,
            "SELECT 1",
        ))
        .unwrap();
    let (win, shell) = support::start(cx, support::services(files.path()), None).unwrap();
    click_id(cx, win, ("recent-file-remove", 0usize));
    assert!(
        !present(cx, win, ("recent-file", 0usize)),
        "the row is gone"
    );
    assert!(
        shell.read_with(cx, |s, _| s.file().is_none()),
        "removing opens nothing"
    );
    wait_real(cx, "the state write", |_| {
        load_json::<SavedState>(&paths.state)
            .value
            .recent_files
            .is_empty()
    });
    // Anything the click left running in the background has its chance to delete first.
    cx.run_until_parked();
    let kept: Vec<String> = drafts.load(&dir).into_iter().map(|d| d.sql).collect();
    assert_eq!(kept, ["SELECT 1"]);
}

#[gpui_kit::test]
fn a_file_removed_from_the_list_reopens_read_only_with_its_text(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path());
    let files = seeded(&[RecentFile::new(p.clone(), FileKind::Sqlite, true)]);
    let o = file_opened_in(cx, files, &p);
    let writable =
        |cx: &mut TestAppContext| (o.shell).read_with(cx, |s, _| s.file().map(|f| f.writable));
    assert_eq!(writable(cx), Some(true), "unlocked before");
    o.draft_on(cx, "app", "SELECT 'unsaved'");
    o.close_workspace(cx);
    click_id(cx, o.win, ("recent-file-remove", 0usize));
    wait_real(cx, "the state write", |_| o.saved().recent_files.is_empty());
    cx.run_until_parked();
    o.open(cx, &p);
    assert_eq!(writable(cx), Some(false), "the unlock is forgotten");
    assert_eq!(o.sqls(cx), ["SELECT 'unsaved'"]);
}

#[gpui_kit::test]
fn the_empty_space_menu_offers_the_files_session_items(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &sqlite(d.path()));
    right_click_empty_in(cx, o.win);
    // An empty menu is never drawn, so it could not be dismissed.
    for id in ["menu-new-query", "menu-refresh-schema", "menu-disconnect"] {
        assert!(present(cx, o.win, id), "{id} is offered");
    }
}
