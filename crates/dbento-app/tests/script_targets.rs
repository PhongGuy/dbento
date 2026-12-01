//! Recent workspaces as script targets: their connections, saved-query binding under queries/,
//! a tab already open, and a connection gone before the pick.
use std::path::PathBuf;

use crate::support::{
    active_binding, app_sqlite, click_id, fixture, label_of, script_file, script_launch,
    wait_picker,
};
use dbento_app::app::{RecentFile, TabState, WorkspaceSession};
use dbento_app::launch::Target;
use dbento_app::shell::script_target_gone;
use dbento_core::FileKind;
use gpui_kit::TestAppContext;

#[gpui_kit::test]
fn a_launched_script_opens_on_the_picked_workspace_connection(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let db = app_sqlite(d.path());
    let recent = [RecentFile::new(db.clone(), FileKind::Sqlite, false)];
    let l = script_launch(
        cx,
        Some(Target::File(q.clone())),
        &[fx.ws.dir()],
        &recent,
        &[],
    );
    wait_picker(cx, l.win);
    assert_eq!(
        label_of(cx, l.win, ("target-group", 0usize)),
        Some(fx.ws.dir().display().to_string())
    );
    assert_eq!(
        label_of(cx, l.win, ("target-row", 0usize)).as_deref(),
        Some("lite")
    );
    assert_eq!(
        label_of(cx, l.win, ("target-row", 1usize)).as_deref(),
        Some("nopg")
    );
    assert_eq!(
        label_of(cx, l.win, ("target-group", 1usize)).as_deref(),
        Some("Recent files")
    );
    assert_eq!(
        label_of(cx, l.win, ("target-row", 2usize)),
        Some(db.display().to_string())
    );
    click_id(cx, l.win, ("target-row", 0usize));
    let ws = l
        .shell
        .read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()));
    assert_eq!(ws.as_deref(), Some(fx.ws.dir()));
    let want = (Some(q), None, "q.sql".to_owned(), "SELECT 1".to_owned());
    assert_eq!(active_binding(cx, &l.shell), Some(want));
    let running = l.shell.read_with(cx, |s, cx| {
        let model = s.tab().unwrap().read(cx).model().read(cx);
        (model.running(), model.results().len())
    });
    assert_eq!(running, (false, 0), "a script never runs on open");
}

#[gpui_kit::test]
fn a_script_under_the_workspace_queries_binds_as_a_saved_query(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let q = script_file(&fx.ws.dir().join("queries/lite"), "x.sql", b"SELECT 2");
    let l = script_launch(cx, Some(Target::File(q)), &[fx.ws.dir()], &[], &[]);
    wait_picker(cx, l.win);
    click_id(cx, l.win, ("target-row", 0usize));
    let got = active_binding(cx, &l.shell).expect("a tab opened");
    assert_eq!(
        (got.0, got.1),
        (None, Some(PathBuf::from("queries/lite/x.sql")))
    );
}

#[gpui_kit::test]
fn a_script_already_open_in_the_workspace_activates_its_tab(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let session = WorkspaceSession {
        workspace: fx.ws.dir().to_path_buf(),
        tabs: vec![TabState {
            connection: "lite".into(),
            draft: "d0".into(),
            outside_file: Some(q.clone()),
            ..Default::default()
        }],
        active: Some(0),
        ..Default::default()
    };
    let l = script_launch(
        cx,
        Some(Target::File(q.clone())),
        &[fx.ws.dir()],
        &[],
        &[session],
    );
    wait_picker(cx, l.win);
    click_id(cx, l.win, ("target-row", 0usize));
    assert_eq!(
        l.shell.read_with(cx, |s, _| s.tabs().len()),
        1,
        "no second tab"
    );
    assert_eq!(active_binding(cx, &l.shell).and_then(|a| a.0), Some(q));
}

#[gpui_kit::test]
fn a_connection_gone_before_the_pick_opens_no_tab(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let l = script_launch(cx, Some(Target::File(q)), &[fx.ws.dir()], &[], &[]);
    wait_picker(cx, l.win);
    let toml = "dbento = 1\n[connections.other]\nengine = \"sqlite\"\npath = \"o.db\"\n";
    std::fs::write(fx.dir.path().join("dbento.toml"), toml).unwrap();
    click_id(cx, l.win, ("target-row", 0usize));
    assert_eq!(
        label_of(cx, l.win, "notice"),
        Some(script_target_gone("lite"))
    );
    assert!(l.shell.read_with(cx, |s, _| s.tabs().is_empty()));
}
