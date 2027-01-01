//! The palette: Ctrl+P and Ctrl+Shift+P from the editor and the grid, ranked rows, Enter opens.
use crate::support;
use crate::support::{
    Opened, file_opened, files_changed, label_of, launched, opened, present, rewrite, wait_real,
};
use dbento_app::catalog::CatalogQuery;
use dbento_app::keymap::{NEW_TAB_KEYS, chip_keys};
use dbento_app::palette::{Mode, short_message};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};

#[test]
fn a_catalog_error_shows_its_first_line_cut_to_80_characters() {
    assert_eq!(short_message("no such host\nat line 2"), "no such host");
    assert_eq!(short_message(""), "");
    let exact = "é".repeat(80);
    assert_eq!(short_message(&exact), exact);
    let long = "é".repeat(81);
    assert_eq!(short_message(&long), format!("{}\u{2026}", "é".repeat(79)));
}

const SETUP: &str = "CREATE TABLE orders(id INTEGER PRIMARY KEY); \
                     CREATE TABLE customers(id INTEGER PRIMARY KEY); \
                     CREATE VIEW recent_orders AS SELECT id FROM orders;";

/// Loads lite's `main` tables into the explorer's catalog, as an expanded tree would.
fn load_lite(cx: &mut TestAppContext, o: &Opened) {
    let sb = o.shell.read_with(cx, |s, _| s.sidebar().unwrap().clone());
    sb.update(cx, |s, cx| {
        s.ensure_loaded(
            "lite",
            &[
                CatalogQuery::Schemas,
                CatalogQuery::Relations {
                    schema: "main".into(),
                },
            ],
            cx,
        )
    });
    wait_real(cx, "lite's tables", |cx| {
        sb.read_with(cx, |s, _| s.tree().relations("lite", "main").is_some())
    });
}
fn rows(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    (0usize..)
        .map_while(|n| label_of(cx, o.win, ("palette-row", n)))
        .collect()
}
fn press(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
fn in_editor(cx: &mut TestAppContext, o: &Opened, key: &str) {
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| e.update(cx, |e, cx| e.focus(w, cx)))
        .unwrap();
    press(cx, o, key);
}
fn in_grid(cx: &mut TestAppContext, o: &Opened, key: &str) {
    o.run(cx, "SELECT 1 AS a");
    o.idle(cx);
    let table = o.shell.read_with(cx, |s, cx| {
        s.tab()
            .unwrap()
            .read(cx)
            .results_pane()
            .read(cx)
            .table()
            .clone()
    });
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(0, 1, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    press(cx, o, key);
}

#[gpui_kit::test]
fn ctrl_p_in_the_editor_finds_a_table_and_enter_browses_it(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    load_lite(cx, &o);
    in_editor(cx, &o, "ctrl-p");
    wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
    type_text(cx, &o, "ord");
    wait_real(cx, "orders first", |cx| {
        rows(cx, &o).first().map(String::as_str) == Some("orders \u{b7} lite")
    });
    press(cx, &o, "enter");
    assert!(!present(cx, o.win, "palette"));
    wait_real(cx, "the browse tab", |cx| {
        o.shell.read_with(cx, |s, _| s.tabs().len() == 2)
    });
    let recent = o.shell.read_with(cx, |s, _| s.recent_tables().to_vec());
    assert_eq!(recent.len(), 1);
    assert_eq!(
        (recent[0].connection.as_str(), recent[0].rel.name()),
        ("lite", "orders")
    );
}

#[gpui_kit::test]
fn a_lone_schema_table_shows_bare_but_its_qualified_name_still_finds_it(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    load_lite(cx, &o);
    in_editor(cx, &o, "ctrl-p");
    wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
    type_text(cx, &o, "main.ord");
    wait_real(cx, "orders first", |cx| {
        rows(cx, &o).first().map(String::as_str) == Some("orders \u{b7} lite")
    });
}

#[gpui_kit::test]
fn ctrl_p_in_the_grid_opens_the_palette(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    in_grid(cx, &o, "ctrl-p");
    wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
}

#[gpui_kit::test]
fn ctrl_shift_p_in_the_editor_lists_commands_with_chips(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    in_editor(cx, &o, "ctrl-shift-p");
    wait_real(cx, "the commands", |cx| {
        present(cx, o.win, ("palette-row", 2usize))
    });
    assert_eq!(rows(cx, &o)[..3], ["New tab", "Close tab", "Save query"]);
    assert_eq!(
        label_of(cx, o.win, ("palette-keys", 0usize)),
        Some(chip_keys(NEW_TAB_KEYS))
    );
}

#[gpui_kit::test]
fn ctrl_shift_p_in_the_grid_lists_commands(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    in_grid(cx, &o, "ctrl-shift-p");
    wait_real(cx, "the commands", |cx| {
        rows(cx, &o).first().map(String::as_str) == Some("New tab")
    });
}

#[gpui_kit::test]
fn one_escape_closes_a_palette_holding_only_its_prefix(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    for key in ["ctrl-o", "ctrl-shift-p"] {
        in_editor(cx, &o, key);
        wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
        press(cx, &o, "escape");
        assert!(!present(cx, o.win, "palette"), "one Escape after {key}");
        let e = o
            .shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
        cx.update_window(o.win, |_, w, cx| {
            assert!(
                e.read(cx).focus_handle(cx).is_focused(w),
                "focus back after {key}"
            )
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn escape_clears_a_typed_search_then_closes(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    in_editor(cx, &o, "ctrl-shift-p");
    wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
    type_text(cx, &o, "new");
    press(cx, &o, "escape");
    assert!(
        present(cx, o.win, "palette"),
        "the first Escape clears '> new'"
    );
    press(cx, &o, "escape");
    wait_real(cx, "the close", |cx| !present(cx, o.win, "palette"));
}

#[gpui_kit::test]
fn a_connection_row_opens_a_tab_on_it(cx: &mut TestAppContext) {
    let o = launched(cx, SETUP, "");
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_palette(Mode::All, w, cx))
    })
    .unwrap();
    type_text(cx, &o, "lite");
    wait_real(cx, "the connection row", |cx| {
        rows(cx, &o).iter().any(|r| r == "lite")
    });
    let n = rows(cx, &o).iter().position(|r| r == "lite").unwrap();
    support::click_id(cx, o.win, ("palette-row", n));
    assert!(!present(cx, o.win, "palette"));
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
}

#[gpui_kit::test]
fn the_footer_lists_the_prefixes_until_one_is_typed(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    in_editor(cx, &o, "ctrl-p");
    wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
    assert_eq!(
        label_of(cx, o.win, "palette-footer"),
        Some("> commands, # saved queries, ? shortcuts".to_owned())
    );
    assert_eq!(
        label_of(cx, o.win, ("palette-prefix", 1usize)),
        Some("#".to_owned())
    );
    let before = rows(cx, &o);
    assert!(!before.iter().any(|r| r.contains("saved queries")));
    type_text(cx, &o, ">");
    assert!(!present(cx, o.win, "palette-footer"));
}

/// The rows carrying a tint, with its colour, and the ringed rows.
fn looks(cx: &mut TestAppContext, o: &Opened) -> (Vec<(usize, String)>, Vec<usize>) {
    let count = rows(cx, o).len();
    let tints = (0..count)
        .filter_map(|n| Some((n, label_of(cx, o.win, ("palette-tint", n))?)))
        .collect();
    let rings = (0..count)
        .filter(|n| present(cx, o.win, ("palette-ring", *n)))
        .collect();
    (tints, rings)
}

#[gpui_kit::test]
fn a_coloured_connections_rows_are_tinted_and_the_highlight_is_ringed(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "color = \"red\"", 0);
    load_lite(cx, &o);
    in_editor(cx, &o, "ctrl-p");
    wait_real(cx, "the palette", |cx| present(cx, o.win, "palette"));
    type_text(cx, &o, "ord");
    wait_real(cx, "both tables", |cx| {
        rows(cx, &o).get(1).map(String::as_str) == Some("recent_orders \u{b7} lite")
    });
    let red = |n: usize| (n, "red".to_owned());
    assert_eq!(looks(cx, &o), (vec![red(1)], vec![0]));
    press(cx, &o, "down");
    assert_eq!(
        looks(cx, &o),
        (vec![red(0)], vec![1]),
        "the ring follows the arrow keys"
    );
    // The fill reaches the edges of the kit's row, past its padding.
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let (tint, row) = (
            w.find(("palette-tint", 0usize)).bounds(),
            w.find(("palette-row", 0usize)).bounds(),
        );
        let next = w.find(("palette-ring", 1usize)).bounds();
        let pad = w.rem_size() * 0.5;
        assert_eq!(row.left() - tint.left(), pad);
        assert_eq!(tint.right() - row.right(), pad);
        assert_eq!(tint.bottom(), next.top(), "no gap between rows");
    })
    .unwrap();
}

#[gpui_kit::test]
fn turning_backgrounds_off_clears_the_open_palettes_tints(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "color = \"red\"", 0);
    load_lite(cx, &o);
    in_editor(cx, &o, "ctrl-p");
    wait_real(cx, "a tinted row", |cx| {
        present(cx, o.win, ("palette-tint", 1usize))
    });
    let set = |cx: &mut TestAppContext, on: bool| {
        let store = cx
            .update(|cx| dbento_app::settings_store::store(cx))
            .unwrap();
        store.update(cx, |s, cx| s.change(cx, |v| v.color_backgrounds = on));
        cx.run_until_parked();
    };
    set(cx, false);
    assert_eq!(looks(cx, &o), (vec![], vec![]));
    set(cx, true);
    assert!(present(cx, o.win, ("palette-tint", 1usize)));
}

/// The rows the palette shows for the table name "orders", opened over `shell` and closed again.
fn orders_rows(
    cx: &mut TestAppContext,
    win: gpui_kit::AnyWindowHandle,
    shell: &gpui_kit::Entity<dbento_app::shell::Shell>,
) -> Vec<String> {
    cx.update_window(win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_palette(Mode::All, w, cx))
    })
    .unwrap();
    wait_real(cx, "the palette", |cx| present(cx, win, "palette"));
    cx.update_window(win, |_, w, cx| w.input("orders", cx))
        .unwrap();
    let rows = (0usize..)
        .map_while(|n| label_of(cx, win, ("palette-row", n)))
        .filter(|r| r.contains("orders"))
        .collect();
    // The first Escape clears the text, the second closes.
    for _ in 0..2 {
        cx.update_window(win, |_, w, cx| w.press("escape", cx))
            .unwrap();
        cx.run_until_parked();
    }
    rows
}

/// Both files give a connection named `app`, so a table kept from the first would open in the
/// second.
#[gpui_kit::test]
fn a_file_opened_over_another_starts_with_no_recent_tables(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let [a, b] = ["a", "b"].map(|name| {
        let dir = d.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("app.db");
        rusqlite::Connection::open(&p)
            .unwrap()
            .execute_batch(SETUP)
            .unwrap();
        p
    });
    let o = file_opened(cx, &a);
    let rel = dbento_core::RelationRef::new("main", "orders");
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| {
            s.open_relation(0, &rel, dbento_core::RelationKind::Table, w, cx)
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(o.shell.read_with(cx, |s, _| s.recent_tables().len()), 1);
    assert!(
        !orders_rows(cx, o.win, &o.shell).is_empty(),
        "offered while its file is open"
    );
    o.open(cx, &b);
    assert_eq!(o.shell.read_with(cx, |s, _| s.recent_tables().to_vec()), []);
    assert_eq!(orders_rows(cx, o.win, &o.shell), Vec::<String>::new());
}

#[gpui_kit::test]
fn a_reload_keeps_the_recent_tables(cx: &mut TestAppContext) {
    let o = opened(cx, SETUP, "", 0);
    o.open_relation(cx, "orders", dbento_core::RelationKind::Table);
    let recent =
        |cx: &mut TestAppContext| (o.shell).read_with(cx, |s, _| s.recent_tables().to_vec());
    let before = recent(cx);
    assert_eq!(before.len(), 1);
    let more = "[connections.aaa]\nengine = \"sqlite\"\npath = \"data/app.db\"\n";
    rewrite(&o.fx, "", more);
    files_changed(cx, &o);
    let added = (o.shell).read_with(cx, |s, _| s.workspace().unwrap().declared("aaa").is_some());
    assert!(added, "the changed file was installed");
    assert_eq!(recent(cx), before);
}

#[cfg(unix)]
#[gpui_kit::test]
fn the_query_palette_opens_with_what_was_read_and_says_what_was_not(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let queries = o.fx.dir.path().join("queries");
    for rel in ["lite/a.sql", "old/b.sql"] {
        let file = queries.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "SELECT 1").unwrap();
    }
    let Some(_old) = support::Shut::new(queries.join("old")) else {
        return;
    };
    let open = |cx: &mut TestAppContext, mode| {
        let shell = o.shell.clone();
        cx.update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_palette(mode, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    open(cx, Mode::All);
    assert!(present(cx, o.win, "palette"));
    assert!(
        !present(cx, o.win, "notice"),
        "a table search is not held up"
    );
    press(cx, &o, "escape");
    open(cx, Mode::Queries);
    assert_eq!(rows(cx, &o), ["lite/a.sql"]);
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("Could not read queries/old: Permission denied. Its queries are not listed.")
    );
    press(cx, &o, "escape");
    std::fs::remove_file(queries.join("lite/a.sql")).unwrap();
    open(cx, Mode::Queries);
    assert_eq!(
        label_of(cx, o.win, "palette-empty").as_deref(),
        Some("Some query folders could not be read.")
    );
}
