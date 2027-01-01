//! The keyboard after the focused view goes away: every way the workspace changes leaves the
//! window-wide keys working and the caret where the new content wants it, without a click.
use crate::support::team::{start_on, team_fx_with};
use crate::support::{
    Opened, click_id, files_changed, fixture, launched, opened, present, rewrite, wait_real,
};
use crate::txn_prompts::open_txn;
use dbento_app::explorer::{connection_id, part_id};
use dbento_app::team_dialog::{TeamDialogEvent, TeamDialogMode};
use dbento_core::RelationKind;
use gpui_kit::base::actions::Confirm;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Focusable as _, TestAppContext};
use std::path::{Path, PathBuf};
use std::time::Duration;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";
const BROWSE: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";

// Longer than a dialog's closing animation, after which it gives back the focus it took.
fn settle(cx: &mut TestAppContext, win: AnyWindowHandle) {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.executor().advance_clock(Duration::from_millis(400));
    }
    cx.run_until_parked();
}
fn keys(cx: &mut TestAppContext, win: AnyWindowHandle, keys: &str) {
    cx.simulate_keystrokes(win, keys);
    cx.run_until_parked();
}
// A focused button answers Enter on the key's release, which `simulate_keystrokes` never sends.
fn press(cx: &mut TestAppContext, win: AnyWindowHandle, key: &str) {
    cx.update_window(win, |_, w, cx| w.press(key, cx)).unwrap();
    settle(cx, win);
}
fn answer_second(cx: &mut TestAppContext, win: AnyWindowHandle) {
    press(cx, win, "tab");
    press(cx, win, "enter");
}
// The palette opens and closes again by keyboard alone, and the focus survives that too.
fn palette_answers(cx: &mut TestAppContext, win: AnyWindowHandle) {
    settle(cx, win);
    for round in ["first", "second"] {
        keys(cx, win, "secondary-p");
        assert!(present(cx, win, "palette"), "{round}: Ctrl+P opens it");
        keys(cx, win, "escape");
        settle(cx, win);
        assert!(!present(cx, win, "palette"), "{round}: Escape closes it");
    }
}
// On the welcome view, which has no palette, the folder prompt stands in for it.
fn folder_prompt_answers(cx: &mut TestAppContext, win: AnyWindowHandle, pick: Option<&Path>) {
    settle(cx, win);
    keys(cx, win, "secondary-k secondary-o");
    assert!(cx.did_prompt_for_paths(), "the folder prompt opens");
    let pick = pick.map(|p| vec![p.to_path_buf()]);
    cx.simulate_path_prompt_response(move |_| pick);
    cx.run_until_parked();
}
fn dir_of(cx: &mut TestAppContext, o: &Opened) -> Option<PathBuf> {
    o.shell
        .read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()))
}
fn assert_in(cx: &mut TestAppContext, o: &Opened, dir: &Path) {
    let real = std::fs::canonicalize(dir).unwrap();
    assert_eq!(dir_of(cx, o), Some(real), "the switch happened");
}
fn sql(cx: &mut TestAppContext, o: &Opened) -> String {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx))
}
fn typing_lands_in_the_editor(cx: &mut TestAppContext, o: &Opened) {
    cx.simulate_input(o.win, "zq");
    cx.run_until_parked();
    assert!(sql(cx, o).contains("zq"), "typed into {:?}", sql(cx, o));
}
// A table tab with a staged edit, which any switch asks about, and the caret in its editor.
fn staged(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, T, "", 0);
    stage(cx, &o);
    o
}
fn stage(cx: &mut TestAppContext, o: &Opened) {
    browse(cx, o);
    let m = o.model(cx);
    let staged = m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx));
    assert!(staged, "the cell stages");
    cx.run_until_parked();
}
fn browse(cx: &mut TestAppContext, o: &Opened) {
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, BROWSE);
}
fn question(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-close"));
    settle(cx, o.win);
}
// Selects the first row's `name` cell with the grid focused.
fn grid_cell(cx: &mut TestAppContext, o: &Opened) {
    let table = o.shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().clone();
        pane.read(cx).table().clone()
    });
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(0, 2, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    cx.run_until_parked();
}
fn database(files: &Path) -> PathBuf {
    let db = files.join("other.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(T)
        .unwrap();
    db
}

#[gpui_kit::test]
fn a_switch_without_a_question_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.simulate_input(o.win, "select 1");
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    assert_in(cx, &o, other.dir.path());
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_switch_to_restored_tabs_puts_the_caret_in_the_editor(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    palette_answers(cx, o.win);
    let home = o.fx.dir.path().to_path_buf();
    folder_prompt_answers(cx, o.win, Some(&home));
    assert_in(cx, &o, &home);
    settle(cx, o.win);
    typing_lands_in_the_editor(cx, &o);
    palette_answers(cx, o.win);
    typing_lands_in_the_editor(cx, &o);
}

#[gpui_kit::test]
fn discard_by_keyboard_keeps_the_keys(cx: &mut TestAppContext) {
    let o = staged(cx);
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    question(cx, &o);
    answer_second(cx, o.win);
    assert_in(cx, &o, other.dir.path());
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn discard_by_click_keeps_the_keys(cx: &mut TestAppContext) {
    let o = staged(cx);
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    question(cx, &o);
    click_id(cx, o.win, "discard-close");
    settle(cx, o.win);
    assert_in(cx, &o, other.dir.path());
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn discard_into_restored_tabs_puts_the_caret_in_the_editor(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let other = fixture(T, "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    stage(cx, &o);
    let home = o.fx.dir.path().to_path_buf();
    folder_prompt_answers(cx, o.win, Some(&home));
    question(cx, &o);
    answer_second(cx, o.win);
    assert_in(cx, &o, &home);
    typing_lands_in_the_editor(cx, &o);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_switch_past_the_transaction_question_keeps_the_keys(cx: &mut TestAppContext) {
    let o = open_txn(cx);
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "txn-ask-cancel")
    });
    settle(cx, o.win);
    answer_second(cx, o.win);
    let real = std::fs::canonicalize(other.dir.path()).unwrap();
    wait_real(cx, "the switch", |cx| dir_of(cx, &o) == Some(real.clone()));
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_file_handed_over_by_the_system_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let db = database(o.files.path());
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_requested(db, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(o.shell.read_with(cx, |s, _| s.workspace().is_some()));
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_file_opened_from_the_welcome_view_and_its_recents_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let db = database(o.files.path());
    keys(cx, o.win, "secondary-k f");
    settle(cx, o.win);
    click_id(cx, o.win, "welcome-open-file");
    cx.simulate_path_prompt_response(move |_| Some(vec![db]));
    cx.run_until_parked();
    palette_answers(cx, o.win);
    keys(cx, o.win, "secondary-k f");
    settle(cx, o.win);
    click_id(cx, o.win, ("recent-file", 0usize));
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_recent_folder_from_the_title_menu_puts_the_caret_in_the_editor(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    settle(cx, o.win);
    click_id(cx, o.win, "title-workspace");
    settle(cx, o.win);
    click_id(cx, o.win, ("title-workspace-recent", 0usize));
    settle(cx, o.win);
    assert_in(cx, &o, o.fx.dir.path());
    typing_lands_in_the_editor(cx, &o);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_joined_team_folder_keeps_the_keys(cx: &mut TestAppContext) {
    let fx = team_fx_with("write", false);
    let s = start_on(cx, &fx.ws, Some(fx.hooks()));
    let other = fixture("", "");
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| {
            sh.open_team_dialog(TeamDialogMode::Join, w, cx)
        })
    })
    .unwrap();
    settle(cx, s.win);
    let dialog = s
        .shell
        .read_with(cx, |sh, _| sh.team_dialog().cloned())
        .unwrap();
    let folder = other.dir.path().to_path_buf();
    dialog.update(cx, |_, cx| cx.emit(TeamDialogEvent::Joined(folder)));
    cx.run_until_parked();
    let real = std::fs::canonicalize(other.dir.path()).unwrap();
    let dir = s
        .shell
        .read_with(cx, |sh, _| sh.workspace().map(|w| w.dir().to_path_buf()));
    assert_eq!(dir, Some(real));
    palette_answers(cx, s.win);
}

#[gpui_kit::test]
fn closing_the_workspace_and_opening_one_from_the_welcome_view_keeps_the_keys(
    cx: &mut TestAppContext,
) {
    let o = opened(cx, "", "", 0);
    keys(cx, o.win, "secondary-k f");
    assert!(present(cx, o.win, "welcome-open"));
    folder_prompt_answers(cx, o.win, None);
    let home = o.fx.dir.path().to_path_buf();
    folder_prompt_answers(cx, o.win, Some(&home));
    assert_in(cx, &o, &home);
    settle(cx, o.win);
    typing_lands_in_the_editor(cx, &o);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_refused_switch_gives_the_focus_back_to_the_editor(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let broken = tempfile::tempdir().unwrap();
    std::fs::write(broken.path().join("dbento.toml"), "dbento = [").unwrap();
    let gone = broken.path().join("gone");
    for dir in [broken.path(), &gone] {
        folder_prompt_answers(cx, o.win, Some(dir));
        wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
        settle(cx, o.win);
        keys(cx, o.win, "escape");
        settle(cx, o.win);
        assert!(!present(cx, o.win, "save-error-ok"));
        assert_in(cx, &o, o.fx.dir.path());
    }
    typing_lands_in_the_editor(cx, &o);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_switch_that_fails_on_the_welcome_view_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    keys(cx, o.win, "secondary-k f");
    let gone = o.files.path().join("gone");
    folder_prompt_answers(cx, o.win, Some(&gone));
    assert!(present(cx, o.win, "welcome-error"));
    folder_prompt_answers(cx, o.win, None);
}

#[gpui_kit::test]
fn a_cancelled_switch_leaves_the_caret_where_it_was(cx: &mut TestAppContext) {
    let o = staged(cx);
    // A tab of its own, since typing over the staged edits would ask about them.
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_sql("lite", "", w, cx).is_some())
    })
    .unwrap();
    cx.run_until_parked();
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, None);
    typing_lands_in_the_editor(cx, &o);
    for answer in ["escape", "enter"] {
        folder_prompt_answers(cx, o.win, Some(other.dir.path()));
        question(cx, &o);
        press(cx, o.win, answer);
        assert_in(cx, &o, o.fx.dir.path());
        let before = sql(cx, &o).matches("zq").count();
        typing_lands_in_the_editor(cx, &o);
        assert_eq!(sql(cx, &o).matches("zq").count(), before + 1, "{answer}");
    }
}

#[gpui_kit::test]
fn a_switch_from_the_side_panels_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let mut next = Vec::new();
    for place in ["filter", "history", "value", "inspector"] {
        browse(cx, &o);
        let input = match place {
            "filter" => Some(o.shell.read_with(cx, |s, cx| {
                s.sidebar().unwrap().read(cx).filter_state().clone()
            })),
            "history" => {
                keys(cx, o.win, "secondary-shift-h");
                Some(o.shell.read_with(cx, |s, cx| {
                    s.history_panel().unwrap().read(cx).search_state().clone()
                }))
            }
            "value" => {
                grid_cell(cx, &o);
                keys(cx, o.win, "secondary-shift-j");
                assert!(present(cx, o.win, "value-panel"));
                None
            }
            _ => {
                grid_cell(cx, &o);
                keys(cx, o.win, "secondary-shift-d");
                assert!(present(cx, o.win, "inspector-panel"));
                click_id(cx, o.win, "inspector-panel");
                None
            }
        };
        if let Some(input) = input {
            cx.update_window(o.win, |_, w, cx| input.update(cx, |i, cx| i.focus(w, cx)))
                .unwrap();
        }
        // A folder never opened before, so its table tab is not a restored one, unrun.
        next.push(fixture(T, ""));
        let dir = next.last().unwrap().dir.path().to_path_buf();
        folder_prompt_answers(cx, o.win, Some(&dir));
        assert_in(cx, &o, &dir);
        palette_answers(cx, o.win);
    }
}

#[gpui_kit::test]
fn a_switch_with_a_cell_editor_open_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    browse(cx, &o);
    grid_cell(cx, &o);
    keys(cx, o.win, "f2");
    cx.simulate_input(o.win, "new");
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    question(cx, &o);
    answer_second(cx, o.win);
    assert_in(cx, &o, other.dir.path());
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_panel_closed_with_the_focus_in_it_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    browse(cx, &o);
    let before = sql(cx, &o);
    grid_cell(cx, &o);
    keys(cx, o.win, "secondary-shift-d");
    click_id(cx, o.win, "inspector-panel");
    keys(cx, o.win, "secondary-shift-d");
    assert!(!present(cx, o.win, "inspector-panel"));
    palette_answers(cx, o.win);
    keys(cx, o.win, "secondary-shift-h");
    let search = o.shell.read_with(cx, |s, cx| {
        s.history_panel().unwrap().read(cx).search_state().clone()
    });
    cx.update_window(o.win, |_, w, cx| search.update(cx, |i, cx| i.focus(w, cx)))
        .unwrap();
    keys(cx, o.win, "secondary-shift-h");
    settle(cx, o.win);
    // What was typed for the panel must not land in the SQL.
    cx.simulate_input(o.win, "x");
    assert_eq!(sql(cx, &o), before);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_disconnect_or_a_removed_connection_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    browse(cx, &o);
    grid_cell(cx, &o);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.disconnect("lite", w, cx))
    })
    .unwrap();
    palette_answers(cx, o.win);
    std::fs::write(o.fx.dir.path().join("dbento.toml"), "dbento = 1\n").unwrap();
    files_changed(cx, &o);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_reconnect_from_the_grid_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    browse(cx, &o);
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    grid_cell(cx, &o);
    click_id(cx, o.win, "conn-reconnect");
    wait_real(cx, "the question", |cx| present(cx, o.win, "reconnect-ok"));
    click_id(cx, o.win, "reconnect-ok");
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn an_alive_focus_is_left_alone(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let filter = o.shell.read_with(cx, |s, cx| {
        s.sidebar().unwrap().read(cx).filter_state().clone()
    });
    cx.update_window(o.win, |_, w, cx| filter.update(cx, |i, cx| i.focus(w, cx)))
        .unwrap();
    settle(cx, o.win);
    palette_answers(cx, o.win);
    cx.simulate_input(o.win, "li");
    assert_eq!(filter.read_with(cx, |i, _| i.value().to_string()), "li");
}

// Confirms the open dialog, which gives the focus back only once its closing animation ends (a
// cancelled one does at once), then lets `ms` pass.
fn confirm_for(cx: &mut TestAppContext, win: AnyWindowHandle, ms: u64) {
    cx.update_window(win, |_, w, cx| {
        w.dispatch_action(Box::new(Confirm { secondary: false }), cx)
    })
    .unwrap();
    cx.run_until_parked();
    pass(cx, win, ms);
}
fn pass(cx: &mut TestAppContext, win: AnyWindowHandle, ms: u64) {
    cx.update_window(win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_millis(ms));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_dialog_opened_while_another_closes_gives_the_caret_back(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.update(|cx| cx.set_reduce_motion(false));
    let gone = o.files.path().join("gone");
    let refused = |cx: &mut TestAppContext| {
        let (shell, gone) = (o.shell.clone(), gone.clone());
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.switch_workspace(gone, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    refused(cx);
    settle(cx, o.win);
    // The first dialog's end, 300 ms after its close, falls into the second one's closing.
    confirm_for(cx, o.win, 100);
    refused(cx);
    pass(cx, o.win, 185);
    assert!(present(cx, o.win, "save-error-ok"), "the second dialog");
    confirm_for(cx, o.win, 60);
    settle(cx, o.win);
    assert!(!present(cx, o.win, "save-error-ok"));
    typing_lands_in_the_editor(cx, &o);
}

#[gpui_kit::test]
fn a_dialog_that_outlives_a_switch_keeps_the_keys_until_it_closes(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let home = o.fx.dir.path().to_path_buf();
    let other = fixture("", "");
    // From another workspace, then from the welcome view, back to the restored tab.
    for from_welcome in [false, true] {
        if from_welcome {
            keys(cx, o.win, "secondary-k f");
        } else {
            folder_prompt_answers(cx, o.win, Some(other.dir.path()));
        }
        settle(cx, o.win);
        let (shell, dir) = (o.shell.clone(), home.clone());
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_settings(w, cx))
        })
        .unwrap();
        settle(cx, o.win);
        let shell2 = shell.clone();
        cx.update_window(o.win, |_, w, cx| {
            shell2.update(cx, |s, cx| s.switch_workspace(dir, w, cx))
        })
        .unwrap();
        settle(cx, o.win);
        assert_in(cx, &o, &home);
        let before = sql(cx, &o);
        cx.simulate_input(o.win, "x");
        assert_eq!(sql(cx, &o), before, "nothing typed behind the dialog");
        // The first Escape may only empty the settings search that took the letter.
        keys(cx, o.win, "escape");
        settle(cx, o.win);
        if shell.read_with(cx, |s, _| s.settings_view().is_some()) {
            keys(cx, o.win, "escape");
            settle(cx, o.win);
        }
        assert!(shell.read_with(cx, |s, _| s.settings_view().is_none()));
        typing_lands_in_the_editor(cx, &o);
        palette_answers(cx, o.win);
    }
}

#[gpui_kit::test]
fn a_question_answered_over_a_dialog_leaves_the_keys_to_that_dialog(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let home = o.fx.dir.path().to_path_buf();
    let other = fixture("", "");
    folder_prompt_answers(cx, o.win, Some(other.dir.path()));
    settle(cx, o.win);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_settings(w, cx))
    })
    .unwrap();
    settle(cx, o.win);
    // As a question answered by Confirm leaves it until its closing animation ends: nothing has
    // the focus when the switch it agreed to runs.
    cx.update_window(o.win, |_, w, cx| {
        w.blur(cx);
        shell.update(cx, |s, cx| s.switch_workspace(home.clone(), w, cx));
    })
    .unwrap();
    settle(cx, o.win);
    assert_in(cx, &o, &home);
    let before = sql(cx, &o);
    cx.simulate_input(o.win, "x");
    assert_eq!(sql(cx, &o), before, "nothing typed behind the dialog");
}

#[gpui_kit::test]
fn closing_the_workspace_with_the_focus_in_the_side_bar_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let rail = o.shell.read_with(cx, |s, _| s.rail().clone());
    cx.update_window(o.win, |_, w, cx| {
        rail.focus_handle(cx).focus(w, cx);
        o.shell.update(cx, |s, cx| s.close_workspace(w, cx));
    })
    .unwrap();
    folder_prompt_answers(cx, o.win, None);
}

// Opens the menu of `on` with the right button and picks `item`, by the pointer or the keyboard.
fn pick(cx: &mut TestAppContext, o: &Opened, on: impl Into<ElementId>, item: Item) {
    let on = on.into();
    cx.update_window(o.win, |_, w, cx| w.right_click(on, cx))
        .unwrap();
    wait_real(cx, item.0, |cx| present(cx, o.win, item.0));
    match item.1 {
        None => click_id(cx, o.win, item.0),
        Some(downs) => {
            for _ in 0..downs {
                keys(cx, o.win, "down");
            }
            keys(cx, o.win, "enter");
        }
    }
    wait_real(cx, "the menu closes", |cx| !present(cx, o.win, item.0));
}
// A menu item's id and, when it is picked with the keyboard, how many steps down it is.
type Item = (&'static str, Option<usize>);

#[gpui_kit::test]
fn a_tab_closed_from_its_menu_keeps_the_keys(cx: &mut TestAppContext) {
    for by_key in [None, Some(1)] {
        for in_grid in [true, false] {
            let o = opened(cx, T, "", 0);
            browse(cx, &o);
            // The neighbours first, then the last tab, which leaves no editor to go to.
            let mut left = o.shell.read_with(cx, |s, _| s.tabs().len());
            grid_cell(cx, &o);
            while left > 0 {
                if !in_grid {
                    let editor = (o.shell).read_with(cx, |s, cx| {
                        s.tab().unwrap().read(cx).editor().focus_handle(cx)
                    });
                    cx.update_window(o.win, |_, w, cx| editor.focus(w, cx))
                        .unwrap();
                }
                let active = o.shell.read_with(cx, |s, _| s.active().unwrap());
                pick(cx, &o, ("tab", active), ("tab-menu-close", by_key));
                left -= 1;
                assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), left);
                palette_answers(cx, o.win);
            }
        }
    }
}

#[gpui_kit::test]
fn a_result_closed_from_its_menu_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT 1; SELECT 2");
    o.idle(cx);
    for (ix, item) in [(0usize, "result-menu-close"), (1, "result-menu-close-all")] {
        click_id(cx, o.win, ("statement-result", ix));
        click_id(cx, o.win, "cell-0-0");
        pick(cx, &o, ("statement-result", ix), (item, None));
        palette_answers(cx, o.win);
    }
}

#[gpui_kit::test]
fn a_row_removed_from_the_grid_menu_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    browse(cx, &o);
    let m = o.model(cx);
    pick(cx, &o, "cell-0-0", ("grid-menu-add-row", None));
    let rows = m.read_with(cx, |m, _| m.edits().inserted());
    assert_eq!(rows, 1);
    // The editor of a cell in that row holds the focus, and both go with the row.
    cx.update_window(o.win, |_, w, cx| w.double_click("cell-0-1", cx))
        .unwrap();
    cx.run_until_parked();
    let pane = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
    let editor = pane.read_with(cx, |p, cx| p.cell_editor().focus_handle(cx));
    let focused = cx
        .update_window(o.win, |_, w, _| editor.is_focused(w))
        .unwrap();
    assert!(focused, "the cell's editor is open");
    pick(cx, &o, "cell-0-0", ("grid-menu-revert-row", None));
    assert_eq!(m.read_with(cx, |m, _| m.edits().inserted()), 0);
    palette_answers(cx, o.win);
}

#[gpui_kit::test]
fn a_disconnect_from_the_explorer_menu_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    wait_real(cx, "the tables", |cx| {
        present(cx, o.win, ("tree-row", 1usize))
    });
    click_id(cx, o.win, ("tree-row", 1usize));
    pick(cx, &o, connection_id("lite"), ("menu-disconnect", None));
    palette_answers(cx, o.win);
}

// The menu's own owner goes while it is open, so it has no one to hand the focus back to.
#[gpui_kit::test]
fn a_tab_that_goes_under_its_open_menu_keeps_the_keys(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    browse(cx, &o);
    grid_cell(cx, &o);
    cx.update_window(o.win, |_, w, cx| w.right_click("cell-0-0", cx))
        .unwrap();
    assert!(present(cx, o.win, "grid-menu-copy-csv"));
    let active = o.shell.read_with(cx, |s, _| s.active().unwrap());
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.close_tab_at(active, w, cx))
    })
    .unwrap();
    settle(cx, o.win);
    assert!(!present(cx, o.win, "grid-menu-copy-csv"));
    palette_answers(cx, o.win);
}
