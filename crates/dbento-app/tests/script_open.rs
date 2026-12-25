//! Opening a .sql script on a database file: the picker comes first, then a tab bound to it.
use crate::support::{
    active_binding, app_sqlite, click_id, label_of, present, script_file, script_launch,
    wait_picker, wait_real,
};
use dbento_app::app::RecentFile;
use dbento_app::confirm::HIDDEN_NOTE;
use dbento_app::labels::sentence;
use dbento_app::launch::Target;
use dbento_app::shell::not_opened;
use dbento_core::FileKind;
use gpui_kit::TestAppContext;

#[gpui_kit::test]
fn a_recent_database_file_is_a_target(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1;\n-- two\n");
    let db = app_sqlite(d.path());
    let recent = [RecentFile::new(db.clone(), FileKind::Sqlite, false)];
    let l = script_launch(cx, Some(Target::File(q.clone())), &[], &recent, &[]);
    wait_picker(cx, l.win);
    let preview = label_of(cx, l.win, "target-preview").unwrap_or_default();
    assert!(preview.starts_with("SELECT 1;"), "{preview}");
    assert!(!present(cx, l.win, "confirm-hidden"));
    assert_eq!(
        label_of(cx, l.win, ("target-group", 0usize)).as_deref(),
        Some("Recent files")
    );
    assert_eq!(
        label_of(cx, l.win, ("target-row", 0usize)),
        Some(db.display().to_string())
    );
    click_id(cx, l.win, ("target-row", 0usize));
    assert_eq!(
        l.shell
            .read_with(cx, |s, _| s.file().map(|f| f.path.clone())),
        Some(db)
    );
    let want = (
        Some(q),
        None,
        "q.sql".to_owned(),
        "SELECT 1;\n-- two\n".to_owned(),
    );
    assert_eq!(active_binding(cx, &l.shell), Some(want));
    let running = l.shell.read_with(cx, |s, cx| {
        let model = s.tab().unwrap().read(cx).model().read(cx);
        (model.running(), model.results().len())
    });
    assert_eq!(running, (false, 0), "a script never runs on open");
}

#[gpui_kit::test]
fn a_hidden_character_in_a_script_shows_escaped_and_opens_as_written(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let text = "SELECT\u{a0}1;\n-- two\n";
    let q = script_file(d.path(), "q.sql", text.as_bytes());
    let db = app_sqlite(d.path());
    let recent = [RecentFile::new(db, FileKind::Sqlite, false)];
    let l = script_launch(cx, Some(Target::File(q)), &[], &recent, &[]);
    wait_picker(cx, l.win);
    let shown = "SELECT\\u{a0}1;\n-- two";
    for id in ["target-preview", "confirm-sql"] {
        assert_eq!(label_of(cx, l.win, id).as_deref(), Some(shown), "{id}");
    }
    assert_eq!(
        label_of(cx, l.win, "confirm-hidden").as_deref(),
        Some(HIDDEN_NOTE)
    );
    click_id(cx, l.win, ("target-row", 0usize));
    let opened = active_binding(cx, &l.shell).map(|binding| binding.3);
    assert_eq!(opened.as_deref(), Some(text));
}

#[gpui_kit::test]
fn choose_database_file_opens_the_chosen_file(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let db = app_sqlite(d.path());
    let l = script_launch(cx, Some(Target::File(q.clone())), &[], &[], &[]);
    wait_picker(cx, l.win);
    assert!(
        !present(cx, l.win, ("target-row", 0usize)),
        "nothing recent to offer"
    );
    click_id(cx, l.win, "target-choose");
    cx.simulate_path_prompt_response(move |_| Some(vec![db.clone()]));
    wait_real(cx, "the file session", |cx| {
        l.shell.read_with(cx, |s, _| s.file().is_some())
    });
    assert_eq!(active_binding(cx, &l.shell).and_then(|a| a.0), Some(q));
}

#[gpui_kit::test]
fn cancelling_after_a_launch_says_so(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let l = script_launch(cx, Some(Target::File(q)), &[], &[], &[]);
    wait_picker(cx, l.win);
    click_id(cx, l.win, "target-cancel");
    assert_eq!(
        label_of(cx, l.win, "welcome-error"),
        Some(sentence(&not_opened("q.sql")))
    );
    assert!(l.shell.read_with(cx, |s, _| s.workspace().is_none()));
}

#[gpui_kit::test]
fn cancelling_after_open_file_says_nothing(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let l = script_launch(cx, None, &[], &[], &[]);
    click_id(cx, l.win, "welcome-open-file");
    cx.simulate_path_prompt_response(move |_| Some(vec![q.clone()]));
    wait_picker(cx, l.win);
    click_id(cx, l.win, "target-cancel");
    assert_eq!(label_of(cx, l.win, "welcome-error"), None);
}

#[gpui_kit::test]
fn a_script_that_is_not_utf8_shows_the_error_and_no_picker(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", &[0xff, 0xfe]);
    let l = script_launch(cx, Some(Target::File(q)), &[], &[], &[]);
    let error = label_of(cx, l.win, "welcome-error").expect("the error shows");
    assert!(error.contains("not UTF-8"), "{error}");
    assert!(!present(cx, l.win, "target-dialog"));
}
