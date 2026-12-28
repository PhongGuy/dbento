//! Commands from the palette run what their keys run; `?` lists the keymap.
use crate::support;
use crate::support::{Opened, label_of, launched, opened, palette_rows, present, wait_real};
use dbento_app::keymap::{CANCEL_QUERY_KEYS, chip_keys, shortcuts};
use dbento_app::palette::{Mode, PaletteCommand};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

fn open(cx: &mut TestAppContext, o: &Opened, mode: Mode) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_palette(mode, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
fn enter_on(cx: &mut TestAppContext, o: &Opened, first: &str) {
    wait_real(cx, first, |cx| {
        palette_rows(cx, o.win).first().map(String::as_str) == Some(first)
    });
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn reload_runs_from_the_palette_with_no_tab_open(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let toml = o.fx.dir.path().join("dbento.toml");
    let mut text = std::fs::read_to_string(&toml).unwrap();
    text.push_str("\n[connections.extra]\nengine = \"sqlite\"\npath = \"data/x.db\"\n");
    std::fs::write(&toml, text).unwrap();
    open(cx, &o, Mode::Commands);
    type_text(cx, &o, "reload");
    enter_on(cx, &o, "Reload dbento.toml");
    assert!(!present(cx, o.win, "palette"));
    wait_real(cx, "the reload", |cx| {
        o.shell
            .read_with(cx, |s, _| s.workspace().unwrap().connections().len() == 3)
    });
}

#[gpui_kit::test]
fn tab_commands_from_the_palette_do_nothing_with_no_tab_open(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    use PaletteCommand as C;
    for cmd in [
        C::CloseTab,
        C::SaveQuery,
        C::RunStatement,
        C::RunAll,
        C::FormatSql,
        C::CancelQuery,
    ] {
        let shell = o.shell.clone();
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.run_palette_command(cmd, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            o.shell.read_with(cx, |s, _| s.tabs().is_empty()),
            "{cmd:?} opened a tab"
        );
        assert!(!present(cx, o.win, "palette"), "{cmd:?}");
    }
}

#[gpui_kit::test]
fn history_from_the_palette_opens_the_panel(cx: &mut TestAppContext) {
    let o = opened(cx, "CREATE TABLE history_log(id INTEGER);", "", 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    open(cx, &o, Mode::All);
    type_text(cx, &o, "history");
    // The Tables group sits above Commands, so the clicked row is in a later section.
    wait_real(cx, "both groups", |cx| {
        let rows = palette_rows(cx, o.win);
        rows.iter().any(|r| r == "history_log \u{b7} lite")
            && rows.iter().any(|r| r == "Toggle history")
    });
    support::palette_pick(cx, o.win, "Toggle history");
    assert!(o.shell.read_with(cx, |s, _| s.history_open()));
    assert_eq!(
        o.shell.read_with(cx, |s, _| s.tabs().len()),
        1,
        "no table opened"
    );
}

#[gpui_kit::test]
fn format_from_the_palette_formats_the_active_editor(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let raw = "select a,b from t";
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(raw, w, cx))
    })
    .unwrap();
    open(cx, &o, Mode::Commands);
    type_text(cx, &o, "format");
    enter_on(cx, &o, "Format SQL");
    let text = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx));
    assert_ne!(text, raw);
}

#[gpui_kit::test]
fn keyboard_shortcuts_switches_to_the_list(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    open(cx, &o, Mode::Commands);
    type_text(cx, &o, "keyboard");
    enter_on(cx, &o, "Keyboard shortcuts");
    assert!(present(cx, o.win, "palette"));
    let first = cx.update(|cx| shortcuts(cx))[0].label;
    wait_real(cx, "the list", |cx| {
        palette_rows(cx, o.win).first().map(String::as_str) == Some(first)
    });
}

#[gpui_kit::test]
fn the_shortcut_list_shows_cancel_with_its_chip(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    open(cx, &o, Mode::Shortcuts);
    type_text(cx, &o, "cancel query");
    wait_real(cx, "cancel", |cx| {
        palette_rows(cx, o.win).first().map(String::as_str) == Some("Cancel query")
    });
    assert_eq!(
        label_of(cx, o.win, ("palette-keys", 0usize)),
        Some(chip_keys(CANCEL_QUERY_KEYS))
    );
}

#[gpui_kit::test]
fn confirming_a_shortcut_row_closes_the_palette(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    open(cx, &o, Mode::Shortcuts);
    type_text(cx, &o, "cancel query");
    enter_on(cx, &o, "Cancel query");
    assert!(!present(cx, o.win, "palette"));
}

#[gpui_kit::test]
fn a_shortcut_with_several_chords_is_one_row_with_every_chip(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    open(cx, &o, Mode::Shortcuts);
    type_text(cx, &o, "format sql");
    wait_real(cx, "format", |cx| {
        palette_rows(cx, o.win).first().map(String::as_str) == Some("Format SQL")
    });
    let rows = palette_rows(cx, o.win);
    assert_eq!(rows.iter().filter(|r| *r == "Format SQL").count(), 1);
    let chips: Vec<_> = cx
        .update(|cx| shortcuts(cx))
        .into_iter()
        .filter(|s| s.label == "Format SQL")
        .map(|s| chip_keys(&s.keys))
        .collect();
    assert_eq!(chips.len(), 3);
    assert_eq!(
        label_of(cx, o.win, ("palette-keys", 0usize)),
        Some(chips.join(" or "))
    );
}

#[test]
fn the_close_result_commands_are_listed_without_keys() {
    let closes = [
        (PaletteCommand::CloseResult, "Close result"),
        (PaletteCommand::CloseAllResults, "Close all results"),
        (
            PaletteCommand::CloseOtherResults,
            "Close results in other tabs",
        ),
    ];
    for (c, label) in closes {
        assert_eq!(c.label(), label);
        assert!(c.action().is_none(), "{label}");
    }
    let all = PaletteCommand::ALL;
    let at = all.iter().position(|x| *x == closes[0].0).unwrap();
    assert_eq!(all[at - 1], PaletteCommand::CountRows);
    assert_eq!(all[at..at + 3], closes.map(|(c, _)| c));
}

#[gpui_kit::test]
fn the_palette_closes_the_shown_result_or_all_of_them(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let choose = |cx: &mut TestAppContext, label: &str| {
        open(cx, &o, Mode::Commands);
        type_text(cx, &o, label);
        enter_on(cx, &o, label);
        o.model(cx).read_with(cx, |m, _| {
            let open = |ix: &usize| m.open_result(*ix).is_some();
            (0..m.results().len()).filter(open).collect::<Vec<_>>()
        })
    };
    // With no result there is nothing to close or to tell.
    assert!(choose(cx, "Close result").is_empty());
    assert!(!present(cx, o.win, "notice"));
    o.run(cx, "SELECT 1; SELECT 2; SELECT 3");
    o.idle(cx);
    support::click_id(cx, o.win, ("statement-result", 1usize));
    assert_eq!(choose(cx, "Close result"), [0, 2]);
    assert!(choose(cx, "Close all results").is_empty());
    // A write has no columns, so no grid; its tab and message close all the same.
    o.run(cx, "CREATE TABLE u(x); UPDATE u SET x = 1 WHERE x = 2");
    o.idle(cx);
    assert_eq!(choose(cx, "Close result"), [0], "the last one shows");
    assert!(choose(cx, "Close result").is_empty());
    let hidden = o.model(cx).read_with(cx, |m, _| m.pane_closed());
    assert!(hidden, "the editor has the page");
}

#[gpui_kit::test]
fn close_results_in_other_tabs_from_the_palette_keeps_the_active_tab(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let results = |cx: &mut TestAppContext, ix: usize| {
        o.shell.read_with(cx, |s, cx| {
            s.tabs()[ix].read(cx).model().read(cx).results().len()
        })
    };
    o.run(cx, "SELECT 1");
    o.idle(cx);
    support::click_id(cx, o.win, "tab-new");
    o.run(cx, "SELECT 2");
    o.idle(cx);
    open(cx, &o, Mode::Commands);
    type_text(cx, &o, "close results in other tabs");
    enter_on(cx, &o, "Close results in other tabs");
    assert!(!present(cx, o.win, "palette"));
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 2);
    assert_eq!(results(cx, 1), 1, "the active tab keeps its result");
    assert_eq!(results(cx, 0), 0, "the other tab drops its result");
}

#[gpui_kit::test]
fn close_tab_from_the_palette_asks_on_edited_sql(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("select 42", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        tab.read_with(cx, |t, cx| t.edited(cx)),
        "precondition: edited"
    );
    open(cx, &o, Mode::Commands);
    type_text(cx, &o, "close tab");
    enter_on(cx, &o, "Close tab");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
}

#[gpui_kit::test]
fn run_all_from_the_palette_asks_on_delete_without_where(cx: &mut TestAppContext) {
    let o = opened(
        cx,
        "CREATE TABLE t(id INTEGER); INSERT INTO t VALUES (1),(2);",
        "",
        0,
    );
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("DELETE FROM t", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    open(cx, &o, Mode::Commands);
    type_text(cx, &o, "run all");
    enter_on(cx, &o, "Run all");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    assert_eq!(o.fx.count("SELECT count(*) FROM t"), 2);
}
