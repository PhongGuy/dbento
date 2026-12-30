//! A request to open something that comes while a question is up waits for the answer, then goes
//! its normal way. The newest replaces an older one, and none answers a question.
use std::path::PathBuf;

use crate::at_stake::{act, asked, closed};
use crate::open_editors::{clicked, type_in_field};
use crate::support::team::team_fx_with;
use crate::support::{
    Fx, Opened, app_sqlite, click_id, fixture, form, label_of, launched, present, script_file,
    wait_real,
};
use crate::txn_prompts;
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::open_work::{self, Hold, ImportStage, Work};
use dbento_app::persist::load_json;
use dbento_app::shell::TXN_END_CAP;
use dbento_app::team_dialog::{TeamDialogEvent, TeamDialogMode};
use dbento_core::RelationKind;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";
const SWITCHING: &str = "Switching workspaces drops it.";

fn staged(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let staged = o.model(cx).update(cx, |m, cx| m.stage_cell(0, 1, "z", cx));
    assert!(staged, "the edit is staged");
    cx.run_until_parked();
    o
}
fn close(cx: &mut TestAppContext, o: &Opened) {
    act(cx, o.win, &o.shell, |s, w, cx| s.title_close(w, cx));
}
fn switch(cx: &mut TestAppContext, o: &Opened, to: &Fx) {
    let dir = to.ws.dir().to_path_buf();
    act(cx, o.win, &o.shell, |s, w, cx| {
        s.switch_workspace(dir, w, cx)
    });
}
fn request(cx: &mut TestAppContext, o: &Opened, path: PathBuf) {
    act(cx, o.win, &o.shell, |s, w, cx| {
        s.open_requested(path, w, cx)
    });
}
/// Work that only the end of the window would lose, so a switch asks nothing about it.
fn importing(cx: &mut TestAppContext, win: AnyWindowHandle) -> Hold {
    let (table, stage) = ("t".to_owned(), ImportStage::Waiting);
    let import = Work::Import { table, stage };
    cx.update_window(win, |_, w, cx| open_work::hold(import, |_| true, w, cx))
        .unwrap()
}
fn file(cx: &mut TestAppContext, o: &Opened) -> Option<PathBuf> {
    (o.shell).read_with(cx, |s, _| s.file().map(|f| f.path.clone()))
}
fn folder(cx: &mut TestAppContext, o: &Opened) -> Option<PathBuf> {
    (o.shell).read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()))
}
fn is_open(cx: &mut TestAppContext, o: &Opened, fx: &Fx) -> bool {
    folder(cx, o).as_deref() == Some(fx.ws.dir())
}

#[gpui_kit::test]
fn a_switch_under_the_close_question_opens_after_keep_with_its_own(cx: &mut TestAppContext) {
    let (o, other) = (staged(cx), fixture("", ""));
    close(cx, &o);
    let closing = asked(cx, o.win);
    assert_eq!(closing.as_deref(), Some("Closing Dbento drops it."));
    switch(cx, &o, &other);
    assert_eq!(asked(cx, o.win), closing, "the first question stays");
    assert!(is_open(cx, &o, &o.fx));
    click_id(cx, o.win, "discard-keep");
    assert_eq!(asked(cx, o.win).as_deref(), Some(SWITCHING));
    assert!(is_open(cx, &o, &o.fx), "it asks before it opens");
    click_id(cx, o.win, "discard-close");
    assert!(is_open(cx, &o, &other));
}

#[gpui_kit::test]
fn a_waiting_switch_opens_at_once_when_nothing_is_at_stake_any_more(cx: &mut TestAppContext) {
    let (o, other) = (staged(cx), fixture("", ""));
    close(cx, &o);
    switch(cx, &o, &other);
    o.model(cx).update(cx, |m, cx| m.revert_edits(cx));
    click_id(cx, o.win, "discard-keep");
    assert_eq!(asked(cx, o.win), None);
    assert!(is_open(cx, &o, &other));
}

#[gpui_kit::test]
fn the_newest_waiting_request_replaces_an_older_one(cx: &mut TestAppContext) {
    let (first, second) = (fixture("", ""), fixture("", ""));
    let d = tempfile::tempdir().unwrap();
    let db = app_sqlite(d.path());
    for file_last in [false, true] {
        let o = staged(cx);
        close(cx, &o);
        if file_last {
            switch(cx, &o, &first);
            request(cx, &o, db.clone());
        } else {
            request(cx, &o, db.clone());
            switch(cx, &o, &first);
            switch(cx, &o, &second);
        }
        click_id(cx, o.win, "discard-keep");
        let says = if file_last {
            "Opening a file drops it."
        } else {
            SWITCHING
        };
        assert_eq!(asked(cx, o.win).as_deref(), Some(says));
        click_id(cx, o.win, "discard-close");
        let file = o
            .shell
            .read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
        assert_eq!(file, file_last.then(|| db.clone()));
        assert!(file_last || is_open(cx, &o, &second));
        assert_eq!(asked(cx, o.win), None, "the older one is gone");
    }
}

#[gpui_kit::test]
fn keep_on_the_waiting_requests_own_question_ends_it(cx: &mut TestAppContext) {
    let (o, other) = (staged(cx), fixture("", ""));
    close(cx, &o);
    switch(cx, &o, &other);
    click_id(cx, o.win, "discard-keep");
    click_id(cx, o.win, "discard-keep");
    assert_eq!(asked(cx, o.win), None);
    assert!(is_open(cx, &o, &o.fx));
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn a_waiting_request_goes_with_the_window_and_stays_in_the_recent_list(cx: &mut TestAppContext) {
    let (o, other) = (staged(cx), fixture("", ""));
    close(cx, &o);
    switch(cx, &o, &other);
    click_id(cx, o.win, "discard-close");
    wait_real(cx, "the window to close", closed);
    let saved: SavedState = load_json(&AppPaths::in_dir(o.files.path()).state).value;
    let dir = other.ws.dir().to_path_buf();
    assert!(saved.recent_workspaces.contains(&dir));
    assert_ne!(saved.last_workspace, Some(dir), "it never opened");
}

#[gpui_kit::test]
fn a_switch_under_the_transaction_question_waits_for_its_answer(cx: &mut TestAppContext) {
    let (o, other) = (txn_prompts::open_txn(cx), fixture("", ""));
    act(cx, o.win, &o.shell, |s, w, cx| s.close_tab_at(0, w, cx));
    let first = txn_prompts::asked(cx, &o);
    switch(cx, &o, &other);
    assert_eq!(
        txn_prompts::asked(cx, &o),
        first,
        "the first question stays"
    );
    click_id(cx, o.win, "txn-ask-cancel");
    let own = txn_prompts::asked(cx, &o);
    assert!(own.starts_with("Switching workspaces"), "{own}");
    assert_eq!(txn_prompts::rows(&o), 1, "nothing was answered for it");
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the switch", |cx| is_open(cx, &o, &other));
}

#[gpui_kit::test]
fn a_file_under_the_files_own_question_shares_its_answer(cx: &mut TestAppContext) {
    let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let o = staged(cx);
    request(cx, &o, app_sqlite(d1.path()));
    assert!(asked(cx, o.win).is_some());
    request(cx, &o, app_sqlite(d2.path()));
    click_id(cx, o.win, "discard-keep");
    assert_eq!(asked(cx, o.win), None, "Keep was about either file");
}

#[gpui_kit::test]
fn a_script_target_picked_under_a_question_waits(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    let d = tempfile::tempdir().unwrap();
    let (script, db) = (
        script_file(d.path(), "q.sql", b"SELECT 1"),
        app_sqlite(d.path()),
    );
    request(cx, &o, script);
    crate::support::wait_picker(cx, o.win);
    click_id(cx, o.win, "target-choose");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let staged = o.model(cx).update(cx, |m, cx| m.stage_cell(0, 1, "z", cx));
    assert!(staged, "the edit is staged");
    close(cx, &o);
    let to = db.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![to]));
    cx.run_until_parked();
    click_id(cx, o.win, "discard-keep");
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Opening a file drops it.")
    );
    click_id(cx, o.win, "discard-close");
    let file = o
        .shell
        .read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
    assert_eq!(file, Some(db));
}

#[gpui_kit::test]
fn a_waiting_request_opens_once_the_error_over_the_window_is_read(cx: &mut TestAppContext) {
    let o = staged(cx);
    close(cx, &o);
    assert!(asked(cx, o.win).is_some());
    let other = fixture("", "");
    switch(cx, &o, &other);
    // Its Commit is sent under the question and never answered.
    let import = importing(cx, o.win);
    let _silent = import.commit_sent();
    click_id(cx, o.win, "discard-close");
    cx.executor().advance_clock(TXN_END_CAP);
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    assert!(is_open(cx, &o, &o.fx), "it waits for the error too");
    assert!(label_of(cx, o.win, "confirm-detail").is_some());
    click_id(cx, o.win, "save-error-ok");
    assert_eq!(asked(cx, o.win).as_deref(), Some(SWITCHING));
    click_id(cx, o.win, "discard-close");
    assert!(is_open(cx, &o, &other));
}

#[gpui_kit::test]
fn a_switch_waits_though_the_workspace_has_nothing_at_stake(cx: &mut TestAppContext) {
    // An unchanged form is at stake for nobody, but closing it would close the question too.
    for with_form in [false, true] {
        let (o, other) = (launched(cx, T, ""), fixture("", ""));
        let _import = importing(cx, o.win);
        if with_form {
            click_id(cx, o.win, "connection-new");
            form(cx, &o);
        }
        close(cx, &o);
        let closing = asked(cx, o.win);
        assert!(closing.is_some(), "the import is at stake");
        switch(cx, &o, &other);
        assert_eq!(asked(cx, o.win), closing, "still up, form: {with_form}");
        assert!(is_open(cx, &o, &o.fx), "nothing opens under it");
        click_id(cx, o.win, "discard-keep");
        assert!(is_open(cx, &o, &other), "form: {with_form}");
    }
}

#[gpui_kit::test]
fn a_request_during_the_wait_for_a_commit_opens_after_it_failed(cx: &mut TestAppContext) {
    let (other, d) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (script, db) = (
        script_file(d.path(), "q.sql", b"SELECT 1"),
        app_sqlite(d.path()),
    );
    for what in ["folder", "file", "script"] {
        let o = launched(cx, T, "");
        if what == "script" {
            request(cx, &o, script.clone());
            crate::support::wait_picker(cx, o.win);
            click_id(cx, o.win, "target-choose");
        }
        let import = importing(cx, o.win);
        let answer = import.commit_sent();
        close(cx, &o);
        match what {
            "folder" => switch(cx, &o, &other),
            "file" => request(cx, &o, db.clone()),
            _ => {
                let to = db.clone();
                cx.simulate_path_prompt_response(move |_| Some(vec![to]));
                cx.run_until_parked();
            }
        }
        assert!(is_open(cx, &o, &o.fx), "the {what} waits");
        answer.try_send(false).unwrap();
        drop(import);
        wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
        assert!(is_open(cx, &o, &o.fx), "the {what} waits for the error");
        click_id(cx, o.win, "save-error-ok");
        if what == "folder" {
            assert!(is_open(cx, &o, &other));
        } else {
            assert_eq!(file(cx, &o).as_ref(), Some(&db), "the {what}");
        }
    }
}

#[gpui_kit::test]
fn a_request_for_what_is_open_ends_an_older_waiting_one(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let [db, older] = ["open", "older"].map(|name| {
        let dir = d.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        app_sqlite(&dir)
    });
    for in_file in [false, true] {
        let o = launched(cx, T, "");
        if in_file {
            request(cx, &o, db.clone());
            assert_eq!(file(cx, &o).as_ref(), Some(&db));
        }
        let _import = importing(cx, o.win);
        close(cx, &o);
        request(cx, &o, older.clone());
        if in_file {
            request(cx, &o, db.clone());
        } else {
            switch(cx, &o, &o.fx);
        }
        click_id(cx, o.win, "discard-keep");
        assert_eq!(file(cx, &o), in_file.then(|| db.clone()));
        assert_eq!(asked(cx, o.win), None);
    }
}

#[gpui_kit::test]
fn a_joined_folder_is_in_the_recent_list_whatever_becomes_of_its_question(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    for keep in [false, true] {
        let o = staged(cx);
        cx.update(|cx| dbento_app::team::install(fx.hooks(), cx));
        act(cx, o.win, &o.shell, |s, w, cx| {
            s.open_team_dialog(TeamDialogMode::Join, w, cx)
        });
        let dialog = (o.shell).read_with(cx, |s, _| s.team_dialog().cloned());
        let other = fixture("", "");
        let to = other.dir.path().to_path_buf();
        (dialog.unwrap()).update(cx, |_, cx| cx.emit(TeamDialogEvent::Joined(to)));
        assert_eq!(asked(cx, o.win).as_deref(), Some(SWITCHING));
        if keep {
            click_id(cx, o.win, "discard-keep");
        }
        // Without an answer the close withdraws the question.
        close(cx, &o);
        click_id(cx, o.win, "discard-close");
        wait_real(cx, "the window to close", closed);
        let saved: SavedState = load_json(&AppPaths::in_dir(o.files.path()).state).value;
        let dir = other.ws.dir().to_path_buf();
        assert!(saved.recent_workspaces.contains(&dir), "keep: {keep}");
        assert_ne!(saved.last_workspace, Some(dir), "it never opened");
    }
}

#[gpui_kit::test]
fn a_switch_waits_for_the_tabs_own_question(cx: &mut TestAppContext) {
    for discard in [false, true] {
        let (o, other) = (clicked(cx, ""), fixture("", ""));
        type_in_field(cx, &o, 2, "zz");
        click_id(cx, o.win, "run-all");
        let running = asked(cx, o.win);
        assert_eq!(
            running.as_deref(),
            Some("Running drops text in the open field \"pic\" that cannot be staged.")
        );
        switch(cx, &o, &other);
        assert_eq!(asked(cx, o.win), running, "no second question");
        assert!(is_open(cx, &o, &o.fx));
        if discard {
            click_id(cx, o.win, "discard-edits");
        } else {
            click_id(cx, o.win, "discard-keep");
            assert_eq!(
                asked(cx, o.win).as_deref(),
                Some(
                    "Switching workspaces drops text in the open field \"pic\" that cannot be staged."
                )
            );
        }
        assert!(!present(cx, o.win, "discard-edits"), "the first is gone");
        // The run that Discard let through may still be asked about.
        if present(cx, o.win, "discard-close") {
            click_id(cx, o.win, "discard-close");
        }
        assert!(is_open(cx, &o, &other), "discard: {discard}");
        assert_eq!(asked(cx, o.win), None, "nothing is left over it");
    }
}
