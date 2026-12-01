//! Add to workspace: a file session's connection written into a workspace the user picks.
use std::path::{Path, PathBuf};

use crate::support::{self, FileOpened, click_id, file_opened_in, label_of, present, wait_real};
use dbento_app::app::RecentFile;
use dbento_app::shell::already_in;
use dbento_core::{FileKind, Workspace};
use gpui_kit::TestAppContext;

fn sqlite(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    rusqlite::Connection::open(p)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    std::fs::canonicalize(p).unwrap()
}
// A canonical workspace folder whose dbento.toml is `dbento = 1` plus `extra`.
fn workspace(extra: &str) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("dbento.toml"), format!("dbento = 1\n{extra}")).unwrap();
    let p = std::fs::canonicalize(d.path()).unwrap();
    (d, p)
}
// `file` as a file session with `ws` as the only recent workspace and `writable` remembered.
fn opened(cx: &mut TestAppContext, ws: &Path, file: &Path, writable: bool) -> FileOpened {
    let files = tempfile::tempdir().unwrap();
    let recent = [RecentFile::new(
        file.to_path_buf(),
        FileKind::Sqlite,
        writable,
    )];
    support::seed_state(files.path(), &[ws], &recent, &[]);
    file_opened_in(cx, files, file)
}
fn add_to_first(cx: &mut TestAppContext, o: &FileOpened) {
    click_id(cx, o.win, "add-to-workspace");
    wait_real(cx, "the picker", |cx| present(cx, o.win, "target-dialog"));
    click_id(cx, o.win, ("target-row", 0usize));
}
// The prefix Windows canonical paths carry, which a user should never see or have stored.
const VERBATIM: &str = r"\\?\";

fn toml(ws: &Path) -> String {
    std::fs::read_to_string(ws.join("dbento.toml")).unwrap()
}

#[gpui_kit::test]
fn a_file_inside_the_workspace_is_added_by_a_relative_path(cx: &mut TestAppContext) {
    let (_w, ws) = workspace("");
    let file = sqlite(&ws.join("data/x.sqlite"));
    let o = opened(cx, &ws, &file, false);
    add_to_first(cx, &o);
    wait_real(cx, "the question", |cx| present(cx, o.win, "added-stay"));
    let text = toml(&ws);
    assert!(text.contains("path = \"data/x.sqlite\""), "{text}");
    let w = Workspace::open(&ws).unwrap();
    let c = w.declared("x").expect("x is declared");
    assert!(c.read_only(), "a locked file is added read-only");
    assert_eq!(c.file_path(), Some(file.as_path()));
    click_id(cx, o.win, "added-stay");
    assert!(
        o.shell.read_with(cx, |s, _| s.file().is_some()),
        "Stay keeps the file session"
    );
}

#[gpui_kit::test]
fn a_nested_file_is_written_with_forward_slashes(cx: &mut TestAppContext) {
    let (_w, ws) = workspace("");
    let file = sqlite(&ws.join("sub").join("dir").join("x.sqlite"));
    let o = opened(cx, &ws, &file, false);
    add_to_first(cx, &o);
    wait_real(cx, "the question", |cx| present(cx, o.win, "added-stay"));
    let text = toml(&ws);
    assert!(text.contains("path = \"sub/dir/x.sqlite\""), "{text}");
    let w = Workspace::open(&ws).unwrap();
    assert_eq!(
        w.declared("x").and_then(|c| c.file_path()),
        Some(file.as_path())
    );
}

#[gpui_kit::test]
fn a_file_outside_is_added_by_its_absolute_path_and_keeps_its_unlock(cx: &mut TestAppContext) {
    let (_w, ws) = workspace("");
    let d = tempfile::tempdir().unwrap();
    let file = sqlite(&d.path().join("app.sqlite"));
    let o = opened(cx, &ws, &file, true);
    add_to_first(cx, &o);
    wait_real(cx, "the question", |cx| present(cx, o.win, "added-stay"));
    let text = toml(&ws);
    assert!(!text.contains(VERBATIM), "{text}");
    let w = Workspace::open(&ws).unwrap();
    let c = w.declared("app").expect("app is declared");
    let stored = c.file_path().expect("app has a file");
    assert_eq!(stored, dunce::simplified(&file));
    assert_eq!(std::fs::canonicalize(stored).unwrap(), file);
    assert!(!c.read_only());
}

#[gpui_kit::test]
fn a_taken_name_gets_a_number(cx: &mut TestAppContext) {
    let (_w, ws) = workspace("[connections.app]\nengine = \"sqlite\"\npath = \"other.db\"\n");
    let d = tempfile::tempdir().unwrap();
    let file = sqlite(&d.path().join("app.sqlite"));
    let o = opened(cx, &ws, &file, false);
    add_to_first(cx, &o);
    wait_real(cx, "the question", |cx| present(cx, o.win, "added-stay"));
    let w = Workspace::open(&ws).unwrap();
    assert_eq!(
        w.declared("app-2").and_then(|c| c.file_path()),
        Some(dunce::simplified(&file))
    );
}

#[gpui_kit::test]
fn a_file_already_in_the_workspace_is_not_added_again(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let file = sqlite(&d.path().join("app.sqlite"));
    // A literal string, so a Windows path needs no escapes; the plain form of the canonical
    // file, so a verbatim and a plain spelling must count as the same file.
    let extra = format!(
        "[connections.mine]\nengine = \"sqlite\"\npath = '{}'\n",
        dunce::simplified(&file).display()
    );
    let (_w, ws) = workspace(&extra);
    let before = toml(&ws);
    let o = opened(cx, &ws, &file, false);
    add_to_first(cx, &o);
    let notice = label_of(cx, o.win, "notice");
    assert_eq!(notice, Some(already_in(&ws, "mine")));
    assert!(!notice.unwrap().contains(VERBATIM));
    assert_eq!(toml(&ws), before);
    assert!(!present(cx, o.win, "added-stay"));
}

#[gpui_kit::test]
fn open_switches_to_the_workspace(cx: &mut TestAppContext) {
    let (_w, ws) = workspace("");
    let d = tempfile::tempdir().unwrap();
    let file = sqlite(&d.path().join("app.sqlite"));
    let o = opened(cx, &ws, &file, false);
    add_to_first(cx, &o);
    wait_real(cx, "the question", |cx| present(cx, o.win, "added-open"));
    click_id(cx, o.win, "added-open");
    wait_real(cx, "the workspace", |cx| {
        o.shell.read_with(cx, |s, _| {
            s.file().is_none() && s.workspace().is_some_and(|w| w.dir() == ws.as_path())
        })
    });
}

#[gpui_kit::test]
fn a_folder_without_a_workspace_shows_the_open_error(cx: &mut TestAppContext) {
    let (_w, ws) = workspace("");
    let d = tempfile::tempdir().unwrap();
    let file = sqlite(&d.path().join("app.sqlite"));
    let bare = tempfile::tempdir().unwrap();
    let o = opened(cx, &ws, &file, false);
    click_id(cx, o.win, "add-to-workspace");
    wait_real(cx, "the picker", |cx| present(cx, o.win, "target-dialog"));
    click_id(cx, o.win, "target-choose");
    let folder = bare.path().to_path_buf();
    cx.simulate_path_prompt_response(move |_| Some(vec![folder.clone()]));
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    assert!(
        !bare.path().join("dbento.toml").exists(),
        "no workspace is created"
    );
}

#[cfg(windows)]
#[test]
fn the_already_in_notice_names_the_folder_without_its_verbatim_prefix() {
    assert_eq!(
        already_in(Path::new(r"\\?\C:\Users\me\ws"), "mine"),
        r"Already in C:\Users\me\ws as mine"
    );
}
