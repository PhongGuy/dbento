//! A tab bound to a script outside the workspace: its binding is kept and restored.
use std::path::{Path, PathBuf};

use crate::support::{Opened, restored_outside, wait_real};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::drafts::{Draft, Drafts};
use dbento_app::persist::load_json;
use dbento_app::workspace_reload::DiskBanner;
use gpui_kit::TestAppContext;

struct Shown {
    outside: Option<PathBuf>,
    file: Option<PathBuf>,
    title: String,
    sql: String,
    disk: Option<String>,
    banner: Option<DiskBanner>,
    edited: bool,
}
fn shown(cx: &mut TestAppContext, o: &Opened) -> Shown {
    o.shell.read_with(cx, |s, cx| {
        let t = s.tab().expect("a tab is restored").read(cx);
        Shown {
            outside: t.outside_file().map(Path::to_path_buf),
            file: t.file().map(Path::to_path_buf),
            title: t.title(),
            sql: t.sql(cx),
            disk: t.disk().map(str::to_owned),
            banner: t.disk_banner().cloned(),
            edited: t.edited(cx),
        }
    })
}
fn script(text: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = std::fs::canonicalize(d.path()).unwrap().join("q.sql");
    std::fs::write(&p, text).unwrap();
    (d, p)
}

#[gpui_kit::test]
fn a_readable_script_binds_with_its_text(cx: &mut TestAppContext) {
    let (_d, q) = script(b"SELECT 1");
    let o = restored_outside(cx, &q, None, true);
    let s = shown(cx, &o);
    assert_eq!((s.outside, s.file), (Some(q), None));
    assert_eq!((s.title.as_str(), s.sql.as_str()), ("q.sql", "SELECT 1"));
    assert_eq!(s.disk.as_deref(), Some("SELECT 1"));
    assert_eq!(s.banner, None);
    assert!(!s.edited);
}

#[gpui_kit::test]
fn a_draft_restores_over_the_script(cx: &mut TestAppContext) {
    let (_d, q) = script(b"SELECT 1");
    let o = restored_outside(cx, &q, Some("SELECT 2"), true);
    let s = shown(cx, &o);
    assert_eq!(s.sql, "SELECT 2");
    assert_eq!(s.disk.as_deref(), Some("SELECT 1"));
    assert!(s.edited);
}

#[gpui_kit::test]
fn a_missing_script_binds_with_the_deleted_banner(cx: &mut TestAppContext) {
    let (d, q) = script(b"x");
    std::fs::remove_file(&q).unwrap();
    let o = restored_outside(cx, &q, Some("SELECT 3"), true);
    let s = shown(cx, &o);
    assert_eq!(s.outside, Some(q));
    assert_eq!(s.banner, Some(DiskBanner::Deleted));
    assert_eq!((s.disk, s.sql.as_str()), (None, "SELECT 3"));
    drop(d);
}

#[gpui_kit::test]
fn an_unreadable_script_binds_with_the_unreadable_banner(cx: &mut TestAppContext) {
    let (_d, q) = script(&[0xff, 0xfe]);
    let o = restored_outside(cx, &q, None, true);
    let s = shown(cx, &o);
    assert_eq!(s.outside, Some(q));
    assert!(
        matches!(s.banner, Some(DiskBanner::Unreadable { .. })),
        "{:?}",
        s.banner
    );
}

#[gpui_kit::test]
fn an_orphan_draft_brings_its_binding_into_the_saved_session(cx: &mut TestAppContext) {
    let (_d, q) = script(b"SELECT 1");
    let o = restored_outside(cx, &q, Some("SELECT 9"), false);
    let s = shown(cx, &o);
    assert_eq!(
        (s.outside.as_deref(), s.sql.as_str()),
        (Some(q.as_path()), "SELECT 9")
    );
    let state = AppPaths::in_dir(o.files.path()).state;
    wait_real(cx, "the session save", |_| {
        let saved = load_json::<SavedState>(&state).value;
        saved
            .session(o.fx.ws.dir())
            .and_then(|x| x.tabs.first().cloned())
            .is_some_and(|t| t.outside_file.as_deref() == Some(q.as_path()) && t.file.is_none())
    });
}

#[test]
fn a_draft_names_its_outside_file_only_when_it_has_one() {
    let d = tempfile::tempdir().unwrap();
    let drafts = Drafts::new(d.path().join("drafts"));
    let ws = Path::new("/ws");
    drafts
        .write(&Draft::new("a", ws, "lite", None, "x"))
        .unwrap();
    let bound =
        Draft::new("b", ws, "lite", None, "y").with_outside_file(Some(Path::new("/s/q.sql")));
    drafts.write(&bound).unwrap();
    let text = |id: &str| std::fs::read_to_string(drafts.path_of(id).unwrap()).unwrap();
    assert!(!text("a").contains("outside_file"), "{}", text("a"));
    assert!(text("b").contains("/s/q.sql"), "{}", text("b"));
    let mut loaded: Vec<_> = drafts
        .load(ws)
        .into_iter()
        .map(|d| (d.id, d.outside_file))
        .collect();
    loaded.sort();
    assert_eq!(
        loaded,
        [
            ("a".to_owned(), None),
            ("b".to_owned(), Some(PathBuf::from("/s/q.sql")))
        ]
    );
}
