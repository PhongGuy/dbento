//! Closing the window, switching workspaces and a late pick name everything they would end in
//! one question: what is typed in a dialog, what is written to a file and what is imported.
use std::path::PathBuf;

use crate::late_open;
use crate::support::filter::{FIELD, open_field, typed};
use crate::support::loaded_filter::{queried, rest, shown};
use crate::support::team::{TeamStarted, start_on, team_fx_with};
use crate::support::{
    Fx, Opened, app_sqlite, click_id, fill, fixture, form, gear, label_of, launched, opened,
    present, script_launch, wait_real,
};
use crate::{import_dialog, support};
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::connection_id;
use dbento_app::export::file_options;
use dbento_app::open_work::{self, Work};
use dbento_app::shell::Shell;
use dbento_app::tab_model::TabModel;
use dbento_app::team_dialog::{TeamDialogMode, TeamField};
use dbento_core::export::ExportFormat;
use dbento_core::{Engine, RelationKind, RelationRef};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Entity, TestAppContext, Window};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 200000000) SELECT x FROM r";

pub(crate) fn act(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<Shell>,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let shell = shell.clone();
    cx.update_window(win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}
fn close(cx: &mut TestAppContext, o: &Opened) {
    act(cx, o.win, &o.shell, |s, w, cx| s.title_close(w, cx));
}
fn switch(cx: &mut TestAppContext, o: &Opened, to: &Fx) {
    let dir = to.dir.path().to_path_buf();
    act(cx, o.win, &o.shell, |s, w, cx| {
        s.switch_workspace(dir, w, cx)
    });
}
/// The question's sentences, or None while none is up. A prompt to commit may lie beside it, so
/// the detail is the one that shares most of its path with the question's own button.
pub(crate) fn asked(cx: &mut TestAppContext, win: AnyWindowHandle) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let keep = w.try_find("discard-keep")?;
        let shared = |e: &gpui_kit::test::ElementSnapshot| {
            let both = e.path().iter().zip(keep.path());
            both.take_while(|(a, b)| a == b).count()
        };
        let details = w.find_all("confirm-detail").into_iter();
        let detail = details.max_by_key(shared)?;
        detail.label().map(str::to_owned)
    })
    .unwrap()
}
pub(crate) fn closed(cx: &mut TestAppContext) -> bool {
    cx.update(|cx| cx.windows().is_empty())
}
fn type_text(cx: &mut TestAppContext, win: AnyWindowHandle, text: &str) {
    cx.update_window(win, |_, w, cx| w.input(text, cx)).unwrap();
    cx.run_until_parked();
}
fn folder(cx: &mut TestAppContext, o: &Opened) -> PathBuf {
    o.shell
        .read_with(cx, |s, _| s.workspace().unwrap().dir().to_path_buf())
}
/// Parks a long read of `m` at its row cap and exports the whole of it to `out`.
pub(crate) fn export_whole(cx: &mut TestAppContext, m: &Entity<TabModel>, out: PathBuf) {
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(1_000));
        m.run(HUGE.into(), cx);
    });
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    start_export(cx, m, out);
}
fn start_export(cx: &mut TestAppContext, m: &Entity<TabModel>, out: PathBuf) {
    let options = file_options(Engine::Sqlite, false);
    let started = m.update(cx, |m, cx| {
        m.start_export(0, ExportFormat::Csv, out, options, cx)
    });
    assert!(started, "the export starts");
    wait_real(cx, "progress", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_some_and(|n| n > 0))
    });
}
fn stop_export(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, _| m.cancel_export());
    wait_real(cx, "the export to stop", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_none())
    });
}
/// Whether the table still takes a write, so no import holds it.
fn unlocked(o: &Opened) -> bool {
    let db = rusqlite::Connection::open(support::db(&o.fx)).unwrap();
    db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_ok()
}
pub(crate) fn commit_prompt(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
}

const FORM: &str = "Closing Dbento drops unsaved changes in the connection form.";

#[gpui_kit::test]
fn closing_the_window_asks_about_a_typed_connection_form(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let opens: [fn(&mut TestAppContext, &Opened); 3] = [
        |cx, o| click_id(cx, o.win, "connection-new"),
        |cx, o| gear(cx, o.win, "nopg"),
        |cx, o| {
            cx.update_window(o.win, |_, w, cx| w.right_click(connection_id("nopg"), cx))
                .unwrap();
            cx.run_until_parked();
            click_id(cx, o.win, "menu-duplicate");
        },
    ];
    for (ix, open) in opens.into_iter().enumerate() {
        open(cx, &o);
        let name = form(cx, &o).read_with(cx, |f, _| f.input(Field::Name).clone());
        cx.update_window(o.win, |_, w, cx| {
            name.update(cx, |i, cx| i.focus(w, cx));
            w.render_frame(cx);
            w.press("ctrl-a", cx);
            w.input("mine", cx);
        })
        .unwrap();
        cx.run_until_parked();
        close(cx, &o);
        assert_eq!(asked(cx, o.win).as_deref(), Some(FORM), "form {ix}");
        click_id(cx, o.win, "discard-keep");
        type_text(cx, o.win, "!");
        let text = name.read_with(cx, |i, _| i.value().to_string());
        assert_eq!(text, "mine!", "form {ix} keeps its text and its focus");
        click_id(cx, o.win, "conn-cancel");
        click_id(cx, o.win, "discard-close");
        assert!(!present(cx, o.win, "conn-name"), "form {ix} is closed");
    }
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    fill(cx, &o, Field::Name, "mine");
    close(cx, &o);
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
}

#[gpui_kit::test]
fn a_typed_password_is_never_in_the_question(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    gear(cx, o.win, "nopg");
    let password = form(cx, &o).read_with(cx, |f, _| f.input(Field::Password).clone());
    fill(cx, &o, Field::Password, "Q9z-secret");
    close(cx, &o);
    assert_eq!(asked(cx, o.win).as_deref(), Some(FORM));
    let title = label_of(cx, o.win, "confirm-dialog").unwrap_or_default();
    assert!(!title.contains("Q9z"), "{title}");
    let typed = |cx: &mut TestAppContext| password.read_with(cx, |i, _| i.value().to_string());
    assert_eq!(typed(cx), "Q9z-secret", "nothing goes before the answer");
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    assert_eq!(typed(cx), "", "the password is emptied");
}

#[gpui_kit::test]
fn closing_names_a_running_export(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let first = o.model(cx);
    let to = |name: &str| o.files.path().join(name);
    export_whole(cx, &first, to("a.csv"));
    close(cx, &o);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing Dbento cancels the export to a.csv.")
    );
    click_id(cx, o.win, "discard-keep");
    assert!(first.read_with(cx, |m, _| m.exporting().is_some()), "Keep");
    let mut all = vec![first];
    for (name, says) in [
        ("b.csv", "the exports to a.csv and b.csv."),
        ("c.csv", "the export to a.csv and 2 others."),
    ] {
        act(cx, o.win, &o.shell, |s, w, cx| s.open_connection(0, w, cx));
        let m = o.model(cx);
        export_whole(cx, &m, to(name));
        all.push(m);
        close(cx, &o);
        let want = format!("Closing Dbento cancels {says}");
        assert_eq!(asked(cx, o.win), Some(want));
        click_id(cx, o.win, "discard-keep");
    }
    for m in &all {
        stop_export(cx, m);
    }
}

#[gpui_kit::test]
fn a_switch_names_a_running_export(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let other = fixture("", "");
    let m = o.model(cx);
    let out = o.files.path().join("huge.csv");
    export_whole(cx, &m, out.clone());
    let before = folder(cx, &o);
    switch(cx, &o, &other);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Switching workspaces cancels the export to huge.csv.")
    );
    assert_eq!(folder(cx, &o), before);
    click_id(cx, o.win, "discard-close");
    assert_ne!(folder(cx, &o), before, "Close switches");
    wait_real(cx, "the export to stop", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_none())
    });
    assert!(!out.exists());
}

pub(crate) fn at_risk(cx: &mut TestAppContext, win: AnyWindowHandle) -> Vec<Work> {
    cx.update_window(win, |_, w, cx| {
        let held = open_work::held(w, cx);
        held.into_iter().map(|h| h.work).collect()
    })
    .unwrap()
}

/// Exports the loaded rows to `rows.csv` and stops the executor before they are written.
pub(crate) fn writing_loaded(cx: &mut TestAppContext, o: &Opened) -> PathBuf {
    let out = o.files.path().join("rows.csv");
    let to = out.clone();
    click_id(cx, o.win, "result-export");
    click_id(cx, o.win, "export-save");
    cx.simulate_new_path_selection(move |_| Some(to));
    let writing = [Work::LoadedExport("rows.csv".into())];
    while at_risk(cx, o.win) != writing {
        assert!(cx.executor().tick(), "the export never started");
    }
    assert!(!out.exists(), "it is still to be written");
    out
}

#[gpui_kit::test]
fn closing_names_a_loaded_export_still_writing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1 AS one");
    o.idle(cx);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |t, cx| t.mark_saved(cx));
    let out = writing_loaded(cx, &o);
    // One update, so the writing cannot end before the question is worded.
    close(cx, &o);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing Dbento cancels the export to rows.csv.")
    );
    click_id(cx, o.win, "discard-keep");
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(at_risk(cx, o.win), [], "a finished export is no risk");
}

#[gpui_kit::test]
fn closing_names_a_running_import(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    import_dialog::run(cx, &o, &import_dialog::million());
    wait_real(cx, "the run", |cx| present(cx, o.win, "import-progress"));
    close(cx, &o);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing Dbento cancels the import into t.")
    );
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    wait_real(cx, "the rollback", |_| unlocked(&o));
    assert_eq!(import_dialog::table(&o), "");
}

#[gpui_kit::test]
fn a_stopped_import_is_not_asked_about(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    import_dialog::run(cx, &o, &import_dialog::million());
    wait_real(cx, "the run", |cx| present(cx, o.win, "import-progress"));
    click_id(cx, o.win, "import-stop");
    assert_eq!(at_risk(cx, o.win), []);
}

#[gpui_kit::test]
fn closing_names_an_import_waiting_for_commit(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    import_dialog::run(cx, &o, "id,name\n1,a\n");
    commit_prompt(cx, &o);
    close(cx, &o);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing Dbento rolls back the import into t, which waits for Commit.")
    );
    click_id(cx, o.win, "discard-keep");
    click_id(cx, o.win, "apply-commit");
    wait_real(cx, "the rows", |_| import_dialog::table(&o) == "1:a");
    wait_real(cx, "the import to end", |cx| at_risk(cx, o.win).is_empty());
}

/// Opens each dialog that takes text and belongs to the workspace, with what a question says of
/// it once `x` was typed.
type Typing = (fn(&mut TestAppContext, &Opened), &'static str, &'static str);
const TYPING: [Typing; 3] = [
    (
        |cx, o| act(cx, o.win, &o.shell, |s, w, cx| s.new_folder(None, w, cx)),
        "save-name",
        "drops the text typed in \"New folder\".",
    ),
    (
        |cx, o| {
            let rel = RelationRef::new("main", "t");
            act(cx, o.win, &o.shell, |s, w, cx| {
                s.new_index("lite", rel, w, cx)
            });
        },
        "new-index-dialog",
        "drops the new index you are filling in.",
    ),
    (
        |cx, o| {
            support::open_connection_row(cx, o.win, "lite");
            o.run(cx, "SELECT :n AS v");
            let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
            tab.update(cx, |t, cx| t.mark_saved(cx));
        },
        "params-dialog",
        "drops the query parameters you typed.",
    ),
];

#[gpui_kit::test]
fn closing_names_typed_text(cx: &mut TestAppContext) {
    for (open, id, says) in TYPING {
        let o = launched(cx, T, "");
        open(cx, &o);
        wait_real(cx, id, |cx| present(cx, o.win, id));
        type_text(cx, o.win, "x");
        close(cx, &o);
        assert_eq!(asked(cx, o.win), Some(format!("Closing Dbento {says}")));
        click_id(cx, o.win, "discard-keep");
        assert!(present(cx, o.win, id), "Keep keeps {id}");
        type_text(cx, o.win, "y");
        close(cx, &o);
        assert!(asked(cx, o.win).is_some(), "{id} asks again");
        click_id(cx, o.win, "discard-close");
        wait_real(cx, "the window to close", closed);
    }
}

#[gpui_kit::test]
fn a_switch_names_typed_text(cx: &mut TestAppContext) {
    let other = fixture("", "");
    for (open, id, says) in TYPING {
        let o = launched(cx, T, "");
        let before = folder(cx, &o);
        open(cx, &o);
        wait_real(cx, id, |cx| present(cx, o.win, id));
        type_text(cx, o.win, "x");
        switch(cx, &o, &other);
        let want = format!("Switching workspaces {says}");
        assert_eq!(asked(cx, o.win), Some(want));
        assert_eq!(folder(cx, &o), before);
        click_id(cx, o.win, "discard-close");
        assert_ne!(folder(cx, &o), before, "Close switches");
        assert!(!present(cx, o.win, id), "{id} goes with its workspace");
    }
}

fn team_dialog(cx: &mut TestAppContext, s: &TeamStarted, mode: TeamDialogMode) {
    act(cx, s.win, &s.shell, |s, w, cx| {
        s.open_team_dialog(mode, w, cx)
    });
    wait_real(cx, "the dialog", |cx| present(cx, s.win, "team-server"));
}
fn fill_team(cx: &mut TestAppContext, s: &TeamStarted, field: TeamField, text: &str) {
    act(cx, s.win, &s.shell, |s, w, cx| {
        let input = s.team_dialog().unwrap().read(cx).input(field).clone();
        input.update(cx, |i, cx| i.set_value(text.to_owned(), w, cx));
    });
}

#[gpui_kit::test]
fn closing_names_what_is_typed_in_the_team_dialog(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    team_dialog(cx, &s, TeamDialogMode::Join);
    fill_team(cx, &s, TeamField::Password, "Q9z-team");
    act(cx, s.win, &s.shell, |s, w, cx| s.title_close(w, cx));
    assert_eq!(
        asked(cx, s.win).as_deref(),
        Some("Closing Dbento drops what you typed in Team workspace.")
    );
    click_id(cx, s.win, "discard-keep");
    let password = s.shell.read_with(cx, |s, cx| {
        let dialog = s.team_dialog().unwrap().read(cx);
        dialog.input(TeamField::Password).clone()
    });
    let typed = |cx: &mut TestAppContext| password.read_with(cx, |i, _| i.value().to_string());
    assert_eq!(typed(cx), "Q9z-team", "Keep keeps it");
    act(cx, s.win, &s.shell, |s, w, cx| s.title_close(w, cx));
    click_id(cx, s.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    assert_eq!(typed(cx), "", "the password is emptied");
}

#[gpui_kit::test]
fn closing_names_a_team_sign_in_under_way(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    team_dialog(cx, &s, TeamDialogMode::Join);
    fill_team(cx, &s, TeamField::Server, fx.stub.uri());
    fill_team(cx, &s, TeamField::User, "ada");
    fill_team(cx, &s, TeamField::Password, "pw");
    // One update, so the call cannot end before the question is worded.
    cx.update_window(s.win, |_, w, cx| {
        w.click("team-sign-in", cx);
        s.shell.update(cx, |s, cx| s.title_close(w, cx));
    })
    .unwrap();
    assert_eq!(
        asked(cx, s.win).as_deref(),
        Some("Closing Dbento stops the team sign-in or join.")
    );
}

#[gpui_kit::test]
fn an_import_ending_under_the_question_leaves_it_up(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    let rows = (1..=100_000).fold(String::from("id,name\n"), |s, i| s + &format!("{i},n\n"));
    import_dialog::run(cx, &o, &rows);
    close(cx, &o);
    assert!(asked(cx, o.win).is_some(), "the import still runs");
    commit_prompt(cx, &o);
    assert!(!present(cx, o.win, "import-dialog"), "its dialog closed");
    assert!(
        present(cx, o.win, "discard-keep"),
        "the question is still up"
    );
    click_id(cx, o.win, "apply-rollback");
    wait_real(cx, "the import to end", |cx| at_risk(cx, o.win).is_empty());
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
}

#[gpui_kit::test]
fn parameters_withdrawn_under_the_question_leave_it_up(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :n AS v");
    wait_real(cx, "the prompt", |cx| present(cx, o.win, "params-dialog"));
    type_text(cx, o.win, "7");
    close(cx, &o);
    assert!(asked(cx, o.win).is_some());
    o.model(cx).update(cx, |m, cx| m.answer_params(None, cx));
    cx.run_until_parked();
    assert!(
        !present(cx, o.win, "params-dialog"),
        "its own dialog closed"
    );
    assert!(
        present(cx, o.win, "discard-keep"),
        "the question is still up"
    );
}

#[gpui_kit::test]
fn a_statements_question_withdrawn_under_the_question_leaves_it_up(cx: &mut TestAppContext) {
    let o = opened(cx, "CREATE TABLE t(x);", "", 0);
    o.run(cx, "DELETE FROM t");
    wait_real(cx, "the statement's question", |cx| {
        present(cx, o.win, "confirm-run")
    });
    close(cx, &o);
    assert!(asked(cx, o.win).is_some());
    o.model(cx).update(cx, |m, _| m.cancel());
    wait_real(cx, "the run to end", |cx| {
        o.model(cx).read_with(cx, |m, _| !m.running())
    });
    assert!(!present(cx, o.win, "confirm-run"), "its own dialog closed");
    assert!(
        present(cx, o.win, "discard-keep"),
        "the question is still up"
    );
}

#[gpui_kit::test]
fn work_begun_under_the_question_asks_again(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    export_whole(cx, &m, o.files.path().join("a.csv"));
    close(cx, &o);
    stop_export(cx, &m);
    start_export(cx, &m, o.files.path().join("b.csv"));
    click_id(cx, o.win, "discard-close");
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing Dbento cancels the export to b.csv.")
    );
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
}

/// A window on `fx` whose `lite` tab shows a read parked at its row cap.
fn parked(cx: &mut TestAppContext, fx: &Fx) -> (support::ScriptLaunch, Entity<TabModel>) {
    let l = script_launch(cx, None, &[], &[], &[]);
    let dir = fx.ws.dir().to_path_buf();
    act(cx, l.win, &l.shell, |s, w, cx| {
        s.open_workspace(dir, w, cx);
        s.open_sql("lite", HUGE, w, cx).unwrap();
    });
    let m = l
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(1_000));
        m.run(HUGE.into(), cx);
    });
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    (l, m)
}
fn pick_late(cx: &mut TestAppContext, d: &tempfile::TempDir) -> PathBuf {
    let db = app_sqlite(d.path());
    let to = db.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![to]));
    cx.run_until_parked();
    db
}
const TO_HUGE: &str = "Opening a file cancels the export to huge.csv.";

#[gpui_kit::test]
fn an_export_begun_after_the_discard_asks_again(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, "read_only = true"), tempfile::tempdir().unwrap());
    let (l, m) = parked(cx, &fx);
    act(cx, l.win, &l.shell, |s, w, cx| s.new_folder(None, w, cx));
    type_text(cx, l.win, "x");
    late_open::agreed(cx, l.win, &l.shell, d.path());
    assert!(!present(cx, l.win, "save-name"), "agreed, so it is closed");
    start_export(cx, &m, l.files.path().join("huge.csv"));
    pick_late(cx, &d);
    assert_eq!(asked(cx, l.win).as_deref(), Some(TO_HUGE));
    click_id(cx, l.win, "discard-keep");
    assert!(l.shell.read_with(cx, |s, _| s.file().is_none()));
    assert!(m.read_with(cx, |m, _| m.exporting().is_some()), "Keep");
    stop_export(cx, &m);
}

#[gpui_kit::test]
fn an_agreed_export_is_not_asked_about_twice(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, "read_only = true"), tempfile::tempdir().unwrap());
    let (l, m) = parked(cx, &fx);
    start_export(cx, &m, l.files.path().join("huge.csv"));
    let script = support::script_file(d.path(), "q.sql", b"SELECT 1");
    act(cx, l.win, &l.shell, |s, w, cx| {
        s.open_requested(script, w, cx)
    });
    assert_eq!(asked(cx, l.win).as_deref(), Some(TO_HUGE));
    click_id(cx, l.win, "discard-close");
    support::wait_picker(cx, l.win);
    click_id(cx, l.win, "target-choose");
    assert!(m.read_with(cx, |m, _| m.exporting().is_some()), "running");
    let db = pick_late(cx, &d);
    assert_eq!(asked(cx, l.win), None);
    let file = (l.shell).read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
    assert_eq!(file, Some(db));
}

#[gpui_kit::test]
fn everything_at_risk_shares_one_question(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    assert!(o.model(cx).update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    act(cx, o.win, &o.shell, |s, w, cx| s.open_connection(0, w, cx));
    let m = o.model(cx);
    export_whole(cx, &m, o.files.path().join("huge.csv"));
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    fill(cx, &o, Field::Name, "mine");
    act(cx, o.win, &o.shell, |s, w, cx| s.new_folder(None, w, cx));
    type_text(cx, o.win, "x");
    close(cx, &o);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some(
            "Closing Dbento drops it. \
             Closing Dbento drops unsaved changes in the connection form. \
             Closing Dbento drops the text typed in \"New folder\". \
             Closing Dbento cancels the export to huge.csv."
        )
    );
    assert_eq!(
        label_of(cx, o.win, "discard-close").as_deref(),
        Some("Discard")
    );
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
}

#[gpui_kit::test]
fn untouched_dialogs_do_not_ask(cx: &mut TestAppContext) {
    let other = fixture("", "");
    for (open, id, _) in TYPING {
        let o = launched(cx, T, "");
        let before = folder(cx, &o);
        open(cx, &o);
        wait_real(cx, id, |cx| present(cx, o.win, id));
        switch(cx, &o, &other);
        assert_eq!(asked(cx, o.win), None, "{id}");
        assert_ne!(folder(cx, &o), before, "{id}");
        close(cx, &o);
        wait_real(cx, "the window to close", closed);
    }
    let o = launched(cx, "", "");
    click_id(cx, o.win, "connection-new");
    form(cx, &o);
    close(cx, &o);
    wait_real(cx, "the window to close", closed);
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    let (server, username) = ("https://a.example".to_owned(), "ada".to_owned());
    team_dialog(cx, &s, TeamDialogMode::SignIn { server, username });
    act(cx, s.win, &s.shell, |s, w, cx| s.title_close(w, cx));
    wait_real(cx, "the window to close", closed);
}

#[gpui_kit::test]
fn a_closed_dialog_is_not_asked_about(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    act(cx, o.win, &o.shell, |s, w, cx| s.new_folder(None, w, cx));
    type_text(cx, o.win, "x");
    // One update, so the closed dialog is still mounted when the window is asked to close.
    cx.update_window(o.win, |_, w, cx| {
        w.close_dialog(cx);
        o.shell.update(cx, |s, cx| s.title_close(w, cx));
    })
    .unwrap();
    wait_real(cx, "the window to close", closed);
}

#[gpui_kit::test]
fn a_switch_leaves_a_running_import_going(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    let other = fixture("", "");
    let before = folder(cx, &o);
    import_dialog::run(cx, &o, &import_dialog::million());
    wait_real(cx, "the run", |cx| present(cx, o.win, "import-progress"));
    switch(cx, &o, &other);
    assert_ne!(folder(cx, &o), before, "nothing it ends is asked about");
    let sent = |cx: &mut TestAppContext| support::label_of(cx, o.win, "import-progress");
    // Rows already on their way when the workspace closed could move it once, not twice.
    for _ in 0..2 {
        let before = sent(cx);
        assert!(before.is_some(), "still running");
        wait_real(cx, "more rows", |cx| sent(cx) != before);
    }
    assert!(sent(cx).is_some(), "still running");
    click_id(cx, o.win, "import-stop");
    wait_real(cx, "the rollback", |_| unlocked(&o));
}

// The download's endpoint takes the connection and never answers, so it runs until it is told
// to stop.
#[cfg(feature = "s3")]
#[gpui_kit::test]
fn a_switch_leaves_a_running_download_going(cx: &mut TestAppContext) {
    use dbento_app::downloads::DownloadRequest;
    use dbento_core::ObjectKey;
    let o = launched(cx, "", "");
    let other = fixture("", "");
    let before = folder(cx, &o);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (_ws, spec) = crate::downloads::stall_spec(listener.local_addr().unwrap().port());
    let to = o.files.path().join("k.txt");
    let d = o.shell.read_with(cx, |s, _| s.downloads().clone());
    d.update(cx, |d, cx| {
        d.start(
            DownloadRequest::new(spec, ObjectKey::new("b", "k.txt"), to),
            cx,
        )
    });
    switch(cx, &o, &other);
    assert_ne!(folder(cx, &o), before, "nothing it ends is asked about");
    // The session has connected by the time the endpoint hears of it, so a cancel had its chance.
    listener.accept().unwrap();
    cx.run_until_parked();
    assert_eq!(d.read_with(cx, |d, _| d.running()), ["k.txt"]);
    drop(d.update(cx, |d, cx| d.close_all(cx)));
}

/// While Close asks again about an export begun under the first question, the operating system
/// opens another file: the second question takes it as the first would.
#[gpui_kit::test]
fn a_file_handed_over_during_the_second_question_is_the_one_opened(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, "read_only = true"), tempfile::tempdir().unwrap());
    let (l, m) = parked(cx, &fx);
    start_export(cx, &m, l.files.path().join("a.csv"));
    let files = ["one", "two"].map(|name| {
        let dir = d.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        app_sqlite(&dir)
    });
    let request = |cx: &mut TestAppContext, file: &PathBuf| {
        let file = file.clone();
        act(cx, l.win, &l.shell, |s, w, cx| {
            s.open_requested(file, w, cx)
        });
    };
    request(cx, &files[0]);
    assert!(asked(cx, l.win).is_some());
    stop_export(cx, &m);
    start_export(cx, &m, l.files.path().join("huge.csv"));
    click_id(cx, l.win, "discard-close");
    assert_eq!(asked(cx, l.win).as_deref(), Some(TO_HUGE), "asked again");
    request(cx, &files[1]);
    click_id(cx, l.win, "discard-close");
    let file = (l.shell).read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
    assert_eq!(file.as_ref(), Some(&files[1]));
}

#[gpui_kit::test]
fn a_switch_leaves_a_waiting_import_alone(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    let other = fixture("", "");
    let before = folder(cx, &o);
    import_dialog::run(cx, &o, "id,name\n1,a\n");
    commit_prompt(cx, &o);
    act(cx, o.win, &o.shell, |s, w, cx| s.new_connection(w, cx));
    form(cx, &o);
    fill(cx, &o, Field::Name, "mine");
    switch(cx, &o, &other);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Switching workspaces drops unsaved changes in the connection form.")
    );
    click_id(cx, o.win, "discard-close");
    assert_ne!(folder(cx, &o), before);
    assert!(!present(cx, o.win, "conn-name"), "the named form is closed");
    click_id(cx, o.win, "apply-commit");
    wait_real(cx, "the rows", |_| import_dialog::table(&o) == "1:a");
}

/// A way out that would end the tab.
#[derive(Debug, Clone, Copy)]
enum Out {
    Tab,
    Window,
    Workspace,
}

#[gpui_kit::test]
fn a_filter_typed_over_loaded_rows_is_never_asked_about(cx: &mut TestAppContext) {
    // Resting, applied, and refused; each with the field still open.
    for (text, rests, rows) in [("ann", false, 3), ("ann", true, 2), ("=", true, 3)] {
        for out in [Out::Tab, Out::Window, Out::Workspace] {
            let case = format!("{text:?}, rested {rests}, {out:?}");
            let o = queried(cx);
            let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
            tab.update(cx, |t, cx| t.mark_saved(cx));
            click_id(cx, o.win, (FIELD, 1usize));
            type_text(cx, o.win, text);
            if rests {
                rest(cx);
            }
            assert_eq!(open_field(cx, &o), Some(1), "{case}");
            assert_eq!(
                (typed(cx, &o).as_str(), shown(cx, &o)),
                (text, rows),
                "{case}"
            );
            match out {
                Out::Tab => {
                    let count =
                        |cx: &mut TestAppContext| o.shell.read_with(cx, |s, _| s.tabs().len());
                    let before = count(cx);
                    act(cx, o.win, &o.shell, |s, w, cx| s.close_tab_at(0, w, cx));
                    assert_eq!(asked(cx, o.win), None, "{case}");
                    assert_eq!(count(cx), before - 1, "{case}");
                }
                Out::Window => {
                    close(cx, &o);
                    wait_real(cx, &format!("no question, {case}"), |cx| {
                        cx.update_window(o.win, |_, _, _| ()).is_err()
                    });
                }
                Out::Workspace => {
                    let (other, before) = (fixture("", ""), folder(cx, &o));
                    switch(cx, &o, &other);
                    assert_eq!(asked(cx, o.win), None, "{case}");
                    assert_ne!(folder(cx, &o), before, "{case}");
                }
            }
        }
    }
}
