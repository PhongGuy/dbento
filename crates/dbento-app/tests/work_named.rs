//! Work beside the tabs ends only when the question named it, or goes on and says how it ended:
//! exports, a value being saved, and an import on its way to Commit.
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::at_stake::{at_risk, closed, commit_prompt, export_whole, writing_loaded};
use crate::support::{
    LONG, Opened, app_sqlite, click_id, db, file_opened, files_changed, fixture, label_of, opened,
    present, rewrite, wait_real,
};
use crate::value_panel::{browsing_v, press, select};
use crate::{at_stake, import_dialog};
use dbento_app::open_work::Work;
use dbento_app::query_tab::QueryTabEvent;
use dbento_app::shell::{Shell, TXN_END_CAP};
use dbento_app::tab_model::TabModel;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, SharedString, TestAppContext, Window,
};

fn act(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    at_stake::act(cx, o.win, &o.shell, f);
}
fn asked(cx: &mut TestAppContext, win: AnyWindowHandle) -> Option<String> {
    at_stake::asked(cx, win)
}
fn close(cx: &mut TestAppContext, o: &Opened) {
    act(cx, o, |s, w, cx| s.title_close(w, cx));
}
fn exporting(cx: &mut TestAppContext, m: &Entity<TabModel>) -> bool {
    m.read_with(cx, |m, _| m.exporting().is_some())
}
fn stopped(cx: &mut TestAppContext, m: &Entity<TabModel>, out: &Path) {
    wait_real(cx, "the export to stop", |cx| !exporting(cx, m));
    assert!(!out.exists(), "a cancelled export leaves no file");
}

#[gpui_kit::test]
fn closing_a_tab_names_its_running_export(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let (m, out) = (o.model(cx), o.files.path().join("a.csv"));
    export_whole(cx, &m, out.clone());
    let close = |cx: &mut TestAppContext| act(cx, &o, |s, w, cx| s.close_tab_at(0, w, cx));
    close(cx);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing the tab cancels the export to a.csv.")
    );
    click_id(cx, o.win, "discard-keep");
    assert!(exporting(cx, &m), "Keep");
    close(cx);
    click_id(cx, o.win, "discard-close");
    assert!(o.shell.read_with(cx, |s, _| s.tabs().is_empty()));
    stopped(cx, &m, &out);
}

#[gpui_kit::test]
fn closing_several_tabs_names_their_exports(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let mut all = Vec::new();
    for name in ["a.csv", "b.csv"] {
        if !all.is_empty() {
            act(cx, &o, |s, w, cx| s.open_connection(0, w, cx));
        }
        let (m, out) = (o.model(cx), o.files.path().join(name));
        export_whole(cx, &m, out.clone());
        all.push((m, out));
    }
    act(cx, &o, |s, w, cx| s.close_tabs_except(None, w, cx));
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing the tabs cancels the exports to a.csv and b.csv.")
    );
    click_id(cx, o.win, "discard-close");
    for (m, out) in &all {
        stopped(cx, m, out);
    }
}

#[gpui_kit::test]
fn disconnecting_names_a_running_export(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let (m, out) = (o.model(cx), o.files.path().join("a.csv"));
    export_whole(cx, &m, out.clone());
    act(cx, &o, |s, w, cx| s.disconnect("lite", w, cx));
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Disconnecting cancels the export to a.csv.")
    );
    assert!(exporting(cx, &m), "it waits for the answer");
    click_id(cx, o.win, "discard-close");
    stopped(cx, &m, &out);
}

/// Fences the tab off by a changed setting, so the toolbar offers Reconnect.
fn fenced(cx: &mut TestAppContext, o: &Opened) {
    rewrite(&o.fx, "read_only = true\nstatement_timeout = \"5s\"", "");
    files_changed(cx, o);
    assert!(present(cx, o.win, "conn-reconnect"), "Reconnect shows");
}

#[gpui_kit::test]
fn reconnecting_names_a_running_export(cx: &mut TestAppContext) {
    const CANCELS: &str = "Reconnecting cancels the export to a.csv.";
    let o = opened(cx, "", "read_only = true", 0);
    let (m, out) = (o.model(cx), o.files.path().join("a.csv"));
    export_whole(cx, &m, out.clone());
    // Retry reconnects without a question of its own.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Retry));
    assert_eq!(asked(cx, o.win).as_deref(), Some(CANCELS));
    click_id(cx, o.win, "discard-keep");
    assert!(exporting(cx, &m), "Keep");
    // The toolbar's own question names it, and its answer needs no second one.
    fenced(cx, &o);
    click_id(cx, o.win, "conn-reconnect");
    wait_real(cx, "the question", |cx| present(cx, o.win, "reconnect-ok"));
    let says = label_of(cx, o.win, "confirm-detail").unwrap_or_default();
    assert!(says.ends_with(CANCELS), "{says}");
    assert!(exporting(cx, &m), "it waits for the answer");
    click_id(cx, o.win, "reconnect-ok");
    assert_eq!(asked(cx, o.win), None);
    stopped(cx, &m, &out);
}

#[gpui_kit::test]
fn the_reconnect_question_names_a_running_statement(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    o.run(cx, LONG);
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| !m.results().is_empty() && m.running())
    });
    fenced(cx, &o);
    let epoch = m.read_with(cx, |m, _| m.epoch());
    let ask = |cx: &mut TestAppContext| {
        click_id(cx, o.win, "conn-reconnect");
        wait_real(cx, "the question", |cx| present(cx, o.win, "reconnect-ok"));
    };
    ask(cx);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some(
            "An open transaction will be rolled back. Reconnecting cancels the statement \
             running in Query 1."
        )
    );
    click_id(cx, o.win, "reconnect-cancel");
    assert!(m.read_with(cx, |m, _| m.running()), "Cancel leaves it");
    ask(cx);
    click_id(cx, o.win, "reconnect-ok");
    assert_eq!(asked(cx, o.win), None, "it was named already");
    assert_ne!(m.read_with(cx, |m, _| m.epoch()), epoch, "it reconnected");
}

#[gpui_kit::test]
fn an_export_begun_under_the_reconnect_question_is_named(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let (m, out) = (o.model(cx), o.files.path().join("a.csv"));
    fenced(cx, &o);
    click_id(cx, o.win, "conn-reconnect");
    wait_real(cx, "the question", |cx| present(cx, o.win, "reconnect-ok"));
    // Back on the settings the session has, so it runs again behind the question.
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    export_whole(cx, &m, out.clone());
    click_id(cx, o.win, "reconnect-ok");
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Reconnecting cancels the export to a.csv.")
    );
    assert!(exporting(cx, &m), "it waits for the answer");
    click_id(cx, o.win, "discard-close");
    stopped(cx, &m, &out);
}

#[gpui_kit::test]
fn reconnecting_an_idle_tab_asks_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let (m, epoch) = (o.model(cx), o.model(cx).read_with(cx, |m, _| m.epoch()));
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Retry));
    assert_eq!(asked(cx, o.win), None);
    assert_ne!(m.read_with(cx, |m, _| m.epoch()), epoch, "it reconnected");
}

#[gpui_kit::test]
fn unlocking_names_a_running_export(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &app_sqlite(d.path()));
    o.tab_on(cx, "app");
    let m = (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    let out = d.path().join("a.csv");
    export_whole(cx, &m, out.clone());
    at_stake::act(cx, o.win, &o.shell, |s, w, cx| s.unlock_file(w, cx));
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Unlocking cancels the export to a.csv.")
    );
    assert!(exporting(cx, &m), "it waits for the answer");
    click_id(cx, o.win, "discard-close");
    stopped(cx, &m, &out);
}

#[gpui_kit::test]
fn a_loaded_export_outlives_its_tab_and_says_how_it_ended(cx: &mut TestAppContext) {
    for blocked in [false, true] {
        let o = opened(cx, "", "", 0);
        o.run(cx, "SELECT 1 AS one");
        o.idle(cx);
        let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
        tab.update(cx, |t, cx| t.mark_saved(cx));
        drop(tab);
        let out = writing_loaded(cx, &o);
        if blocked {
            // A folder in the file's place, so writing it fails.
            std::fs::create_dir(&out).unwrap();
        }
        // One update, so the writing cannot end before the tab is gone.
        act(cx, &o, |s, w, cx| s.close_tab_at(0, w, cx));
        assert_eq!(asked(cx, o.win), None, "it goes on, so nothing is asked");
        assert!(o.shell.read_with(cx, |s, _| s.tabs().is_empty()));
        wait_real(cx, "the notice", |cx| present(cx, o.win, "notice"));
        let says = label_of(cx, o.win, "notice").unwrap_or_default();
        assert!(says.contains("rows.csv"), "blocked {blocked}: {says}");
        assert_eq!(says == "Exported 1 row to rows.csv", !blocked, "{says}");
        assert_eq!(out.is_file(), !blocked);
    }
}

/// Saves the shown value to `name` and stops the executor before it is written.
fn saving_value(cx: &mut TestAppContext, o: &Opened, name: &str) -> PathBuf {
    let out = o.files.path().join(name);
    let to = out.clone();
    press(cx, o, "value-panel-save-file");
    cx.simulate_new_path_selection(move |_| Some(to));
    let saving = [Work::ValueFile(name.into())];
    while at_risk(cx, o.win) != saving {
        assert!(cx.executor().tick(), "the save never started");
    }
    assert!(!out.exists(), "it is still to be written");
    out
}

#[gpui_kit::test]
fn closing_names_a_value_still_being_saved(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 1, 2);
    let out = saving_value(cx, &o, "photo.png");
    close(cx, &o);
    assert_eq!(
        asked(cx, o.win).as_deref(),
        Some("Closing Dbento cancels the save to photo.png.")
    );
    click_id(cx, o.win, "discard-keep");
    wait_real(cx, "the file", |_| out.exists());
    wait_real(cx, "the save to end", |cx| at_risk(cx, o.win).is_empty());
}

#[gpui_kit::test]
fn a_value_save_outlives_its_tab_and_its_workspace(cx: &mut TestAppContext) {
    let other = fixture("", "");
    for switch in [false, true] {
        let o = browsing_v(cx, "");
        select(cx, &o, 1, 2);
        let out = saving_value(cx, &o, "photo.png");
        let dir = other.ws.dir().to_path_buf();
        act(cx, &o, |s, w, cx| match switch {
            true => s.switch_workspace(dir, w, cx),
            false => s.close_tab_at(0, w, cx),
        });
        assert_eq!(asked(cx, o.win), None, "switch {switch}");
        assert!(o.shell.read_with(cx, |s, _| s.tabs().is_empty()));
        wait_real(cx, "the notice", |cx| present(cx, o.win, "notice"));
        let says = label_of(cx, o.win, "notice").unwrap_or_default();
        assert!(says.ends_with("to photo.png"), "switch {switch}: {says}");
        assert!(out.is_file());
    }
}

#[gpui_kit::test]
fn a_failed_value_save_is_told_once_the_panel_has_moved_on(cx: &mut TestAppContext) {
    for shut in [true, false] {
        let o = browsing_v(cx, "");
        select(cx, &o, 1, 2);
        let out = saving_value(cx, &o, "photo.png");
        // A folder in the file's place, so writing it fails.
        std::fs::create_dir(&out).unwrap();
        let panel = o.shell.read_with(cx, |s, _| s.value_panel().clone());
        let pane =
            (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
        // One update, so the save cannot fail before the panel has moved on.
        let before = panel.read_with(cx, |p, _| p.generation());
        if shut {
            act(cx, &o, |s, _, cx| s.toggle_value_panel(cx));
        } else {
            let table = pane.read_with(cx, |p, _| p.table().clone());
            table.update(cx, |t, cx| t.set_selected_cell(0, 4, cx));
            cx.run_until_parked();
            assert_ne!(panel.read_with(cx, |p, _| p.generation()), before);
        }
        wait_real(cx, "the notice", |cx| present(cx, o.win, "notice"));
        let says = label_of(cx, o.win, "notice").unwrap_or_default();
        assert!(says.starts_with("Could not save the file"), "{says}");
        assert_eq!(label_of(cx, o.win, "value-panel-error"), None);
    }
}

const LOADING: &str = "Closing Dbento cancels the import into t.";
const ONE: &str = "id,name\n1,a\n";

/// The close question over an import of `ONE` that has only begun.
fn asked_while_loading(cx: &mut TestAppContext) -> Opened {
    let o = import_dialog::opened(cx, "");
    import_dialog::dialog(cx, &o, ONE);
    wait_real(cx, "the preview", |cx| {
        present(cx, o.win, SharedString::from("import-preview-cell-0-0"))
    });
    // One update, so the import cannot land before the question is worded.
    cx.update_window(o.win, |_, w, cx| {
        w.click("import-run", cx);
        o.shell.update(cx, |s, cx| s.title_close(w, cx));
    })
    .unwrap();
    o
}

#[gpui_kit::test(iterations = 5)]
fn agreeing_to_a_loading_import_covers_one_that_waits_for_commit(cx: &mut TestAppContext) {
    let o = asked_while_loading(cx);
    // The import lands beside the answer, whichever of the two this thread then reads first.
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let says = w
            .try_find("confirm-detail")
            .and_then(|e| e.label().map(str::to_owned));
        assert_eq!(says.as_deref(), Some(LOADING));
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    cx.update_window(o.win, |_, w, cx| w.click("discard-close", cx))
        .unwrap();
    wait_real(cx, "the window to close", closed);
    assert_eq!(import_dialog::table(&o), "", "it was rolled back");
}

#[gpui_kit::test]
fn an_import_being_rolled_back_is_no_risk(cx: &mut TestAppContext) {
    let o = import_dialog::opened(cx, "");
    import_dialog::run(cx, &o, ONE);
    commit_prompt(cx, &o);
    cx.update_window(o.win, |_, w, cx| w.click("apply-rollback", cx))
        .unwrap();
    // The rollback cannot end while only this thread's work is ticked, so its notice is not up.
    while !at_risk(cx, o.win).is_empty() {
        assert!(cx.executor().tick(), "it is at risk until it has ended");
    }
    let told = cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find("notice").is_some()
    });
    assert!(!told.unwrap(), "nothing is at risk from the answer on");
}

/// A read of the table on its own connection, which a Commit has to wait for.
fn reading(o: &Opened) -> rusqlite::Connection {
    let reader = rusqlite::Connection::open(db(&o.fx)).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM t;")
        .unwrap();
    reader
}

/// An import whose Commit was sent and waits on the returned connection's read of the file.
fn committing(cx: &mut TestAppContext) -> (Opened, rusqlite::Connection) {
    let o = import_dialog::opened(cx, "");
    import_dialog::run(cx, &o, ONE);
    commit_prompt(cx, &o);
    let reader = reading(&o);
    click_id(cx, o.win, "apply-commit");
    (o, reader)
}

#[gpui_kit::test]
fn a_close_waits_for_a_commit_already_sent(cx: &mut TestAppContext) {
    let (o, reader) = committing(cx);
    // The second close, during the wait, does nothing.
    for _ in 0..2 {
        close(cx, &o);
        assert_eq!(asked(cx, o.win), None, "a Commit is never asked about");
        assert!(!closed(cx), "it waits");
        assert_eq!(
            label_of(cx, o.win, "notice").as_deref(),
            Some("Dbento closes once the import into t is committed.")
        );
    }
    reader.execute_batch("ROLLBACK").unwrap();
    wait_real(cx, "the window to close", closed);
    assert_eq!(import_dialog::table(&o), "1:a");
}

#[gpui_kit::test]
fn a_commit_sent_over_the_question_is_waited_for(cx: &mut TestAppContext) {
    let o = asked_while_loading(cx);
    commit_prompt(cx, &o);
    let reader = reading(&o);
    click_id(cx, o.win, "apply-commit");
    click_id(cx, o.win, "discard-close");
    assert!(!closed(cx), "the rows are on their way");
    reader.execute_batch("ROLLBACK").unwrap();
    wait_real(cx, "the window to close", closed);
    assert_eq!(import_dialog::table(&o), "1:a");
}

/// The error over the window, once it is up.
fn error(cx: &mut TestAppContext, o: &Opened) -> String {
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    label_of(cx, o.win, "confirm-detail").unwrap_or_default()
}

#[gpui_kit::test]
fn a_failed_commit_keeps_the_window_open(cx: &mut TestAppContext) {
    let (o, reader) = committing(cx);
    close(cx, &o);
    assert!(!closed(cx));
    // The reader outlasts the driver's wait for the file, so the Commit fails.
    assert_eq!(
        error(cx, &o),
        "Closing Dbento did not go ahead. The import into t did not confirm its Commit."
    );
    assert!(!closed(cx), "the window stays");
    drop(reader);
    assert_eq!(import_dialog::table(&o), "");
    click_id(cx, o.win, "save-error-ok");
    close(cx, &o);
    wait_real(cx, "the next close", closed);
}

#[gpui_kit::test]
fn a_silent_commit_reaches_the_cap_and_the_next_close_quits(cx: &mut TestAppContext) {
    let (o, reader) = committing(cx);
    close(cx, &o);
    cx.executor()
        .advance_clock(TXN_END_CAP - Duration::from_secs(1));
    assert!(!present(cx, o.win, "save-error-ok"), "the wait goes on");
    cx.executor().advance_clock(Duration::from_secs(1));
    assert_eq!(
        error(cx, &o),
        "Closing Dbento did not go ahead. The Commit of the import into t was not answered \
         within 12 s. Close again to quit; whether its rows were saved will then be unknown."
    );
    click_id(cx, o.win, "save-error-ok");
    close(cx, &o);
    // Only the sessions' own threads are waited for: the Commit still has no answer.
    wait_real(cx, "the window to close", closed);
    drop(reader);
}
