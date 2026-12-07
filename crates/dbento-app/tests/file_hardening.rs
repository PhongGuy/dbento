//! A file opened from outside distrusts its schema in every session the app opens on it; a
//! workspace connection keeps SQLite's defaults.
use crate::support::{self, app_sqlite, click_id, file_opened, label_of, wait_real};
use dbento_app::tab_model::TabModel;
use dbento_core::CellRef;
use gpui_kit::{Entity, TestAppContext};

fn first_cell(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Option<String> {
    m.read_with(cx, |m, _| {
        // An if-let, since the suite denies wildcard arms over enums.
        let r = m.results().first()?;
        if let Some(CellRef::Text(t)) = r.store.cell(0, 0) {
            Some(t.to_owned())
        } else {
            None
        }
    })
}
fn tab_model(
    cx: &mut TestAppContext,
    shell: &Entity<dbento_app::shell::Shell>,
) -> Entity<TabModel> {
    shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone())
}

#[gpui_kit::test]
fn a_file_sessions_tab_distrusts_the_schema(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &app_sqlite(d.path()));
    o.tab_on(cx, "app");
    o.run(cx, "PRAGMA trusted_schema");
    o.idle(cx);
    let m = tab_model(cx, &o.shell);
    assert_eq!(first_cell(cx, &m).as_deref(), Some("0"));
    assert!(
        m.read_with(cx, |m, _| m.spec().untrusted_file),
        "the spec carries it"
    );
    let explorer = o
        .shell
        .read_with(cx, |s, cx| s.sidebar().unwrap().read(cx).untrusted_file());
    assert!(explorer, "catalog sessions carry it");
}

#[gpui_kit::test]
fn unlocking_keeps_the_schema_distrusted(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &app_sqlite(d.path()));
    o.tab_on(cx, "app");
    click_id(cx, o.win, "unlock-file");
    wait_real(cx, "the unlock", |cx| {
        label_of(cx, o.win, "file-mode").as_deref() == Some("Writable")
    });
    o.run(cx, "PRAGMA trusted_schema");
    o.idle(cx);
    let m = tab_model(cx, &o.shell);
    assert_eq!(first_cell(cx, &m).as_deref(), Some("0"));
}

#[gpui_kit::test]
fn a_workspace_tab_keeps_sqlites_defaults(cx: &mut TestAppContext) {
    let o = support::opened(cx, "", "", 0);
    o.run(cx, "PRAGMA trusted_schema");
    o.idle(cx);
    let m = o.model(cx);
    assert_eq!(first_cell(cx, &m).as_deref(), Some("1"));
    assert!(
        !m.read_with(cx, |m, _| m.spec().untrusted_file),
        "a workspace spec is trusted"
    );
    let explorer = o
        .shell
        .read_with(cx, |s, cx| s.sidebar().unwrap().read(cx).untrusted_file());
    assert!(!explorer, "a workspace explorer is trusted");
}
