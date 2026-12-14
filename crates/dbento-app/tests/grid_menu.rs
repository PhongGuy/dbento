//! Which grid menu items a cell or row offers.
use crate::support;
use crate::support::{browsing, fixture, ready, wait_prompt, wait_real};
use dbento_app::grid_menu::{
    GridTarget, MenuEntry, MenuSection, SectionKind, insert_table, menu_entries, menu_sections,
};
use dbento_app::keymap::{COPY_CELLS_KEYS, DELETE_ROW_KEYS, EDIT_CELL_KEYS, chip_keys};
use dbento_app::results_pane::ResultView;
use dbento_app::staged::GridRow::{Inserted, Loaded};
use dbento_core::{Engine, RelationRef};
use gpui_kit::component::table::TableState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Focusable as _, InputEvent as _, Modifiers, MouseButton, MouseDownEvent,
    MouseUpEvent, SharedString, TestAppContext,
};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT); \
                 INSERT INTO t VALUES (1, 'b', 'x'), (2, 'a', NULL);";
const COPIES: [&str; 3] = [
    "grid-menu-copy-insert",
    "grid-menu-copy-update",
    "grid-menu-copy-delete",
];

const COPY_IDS: [&str; 7] = [
    "grid-menu-copy",
    "grid-menu-copy-headers",
    "grid-menu-copy-csv",
    "grid-menu-copy-json",
    "grid-menu-copy-markdown",
    "grid-menu-copy-sql",
    "grid-menu-export",
];

fn kinds(s: &[MenuSection]) -> Vec<SectionKind> {
    s.iter().map(|s| s.kind).collect()
}

fn enabled(entries: &[MenuEntry]) -> Vec<&'static str> {
    entries.iter().filter(|e| e.enabled).map(|e| e.id).collect()
}

#[gpui_kit::test]
fn a_loaded_cell_offers_what_applies_to_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.read_with(cx, |m, cx| {
        let all = menu_entries(m, Some(Loaded(0)), Some(2), cx);
        let ids: Vec<_> = all.iter().map(|e| e.id).collect();
        assert_eq!(
            ids,
            [
                "grid-menu-edit",
                "grid-menu-set-null",
                "grid-menu-set-default",
                "grid-menu-add-row",
                "grid-menu-duplicate-row",
                "grid-menu-delete-row",
                "grid-menu-revert-row",
                "grid-menu-copy-insert",
                "grid-menu-copy-update",
                "grid-menu-copy-delete",
            ]
        );
        assert_eq!(
            all.iter().map(|e| e.label).collect::<Vec<_>>(),
            [
                "Edit",
                "Set NULL",
                "Set DEFAULT",
                "Add row",
                "Duplicate row",
                "Delete row",
                "Revert row",
                "Copy row as INSERT",
                "Copy row as UPDATE",
                "Copy row as DELETE",
            ]
        );
        assert_eq!(
            enabled(&all),
            [
                "grid-menu-edit",
                "grid-menu-set-null",
                "grid-menu-set-default",
                "grid-menu-add-row",
                "grid-menu-duplicate-row",
                "grid-menu-delete-row",
                COPIES[0],
                COPIES[1],
                COPIES[2],
            ],
            "nothing to revert yet"
        );
        assert!(
            !enabled(&menu_entries(m, Some(Loaded(0)), Some(1), cx))
                .contains(&"grid-menu-set-null"),
            "name is NOT NULL"
        );
        assert!(
            !enabled(&menu_entries(m, Some(Loaded(1)), Some(2), cx))
                .contains(&"grid-menu-set-null"),
            "already NULL"
        );
        assert_eq!(
            enabled(&menu_entries(m, Some(Loaded(0)), None, cx)),
            [
                "grid-menu-add-row",
                "grid-menu-duplicate-row",
                "grid-menu-delete-row",
                COPIES[0],
                COPIES[1],
                COPIES[2],
            ],
            "the gutter offers row items"
        );
        assert_eq!(
            enabled(&menu_entries(m, None, None, cx)),
            ["grid-menu-add-row"]
        );
    });
}

#[gpui_kit::test]
fn deleted_and_inserted_rows_change_the_offer(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        assert!(m.delete_row(1, cx));
        assert_eq!(m.add_row(cx), Some(0));
    });
    m.read_with(cx, |m, cx| {
        assert_eq!(
            enabled(&menu_entries(m, Some(Loaded(1)), Some(2), cx)),
            [
                "grid-menu-add-row",
                "grid-menu-duplicate-row",
                "grid-menu-revert-row",
                COPIES[0],
                COPIES[1],
                COPIES[2],
            ],
            "a deleted row"
        );
        assert_eq!(
            enabled(&menu_entries(m, Some(Inserted(0)), Some(2), cx)),
            [
                "grid-menu-edit",
                "grid-menu-set-null",
                "grid-menu-add-row",
                "grid-menu-duplicate-row",
                "grid-menu-delete-row",
                "grid-menu-revert-row",
                COPIES[0],
            ],
            "an inserted row"
        );
    });
}

#[gpui_kit::test]
fn a_read_only_browse_offers_only_copies(cx: &mut TestAppContext) {
    let fx = fixture(T, "read_only = true");
    let m = browsing(cx, &fx, "t", Default::default(), "");
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.edit_block().is_some() && !m.running())
    });
    m.read_with(cx, |m, cx| {
        assert_eq!(
            enabled(&menu_entries(m, Some(Loaded(0)), Some(2), cx)),
            COPIES
        );
    });
}

#[gpui_kit::test]
fn a_free_query_has_no_menu(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    let m = o.model(cx);
    assert!(m.read_with(cx, |m, cx| {
        menu_entries(m, Some(Loaded(0)), Some(1), cx).is_empty()
    }));
}

#[gpui_kit::test]
fn a_save_in_flight_offers_no_row_operations(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    m.read_with(cx, |m, cx| {
        let on = enabled(&menu_entries(m, Some(Loaded(0)), Some(1), cx));
        for id in [
            "grid-menu-add-row",
            "grid-menu-duplicate-row",
            "grid-menu-delete-row",
            "grid-menu-revert-row",
        ] {
            assert!(!on.contains(&id), "{id} while the apply prompt waits");
        }
    });
}

#[gpui_kit::test]
fn edit_and_delete_carry_their_keys(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.read_with(cx, |m, cx| {
        let keyed: Vec<_> = menu_entries(m, Some(Loaded(0)), Some(2), cx)
            .iter()
            .filter_map(|e| e.keys.clone().map(|k| (e.id, k)))
            .collect();
        assert_eq!(
            keyed,
            [
                ("grid-menu-edit", EDIT_CELL_KEYS[0].into()),
                ("grid-menu-delete-row", DELETE_ROW_KEYS.into()),
            ]
        );
    });
}

#[gpui_kit::test]
fn a_free_query_gets_the_copy_section_only(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    o.model(cx).read_with(cx, |m, cx| {
        let s = menu_sections(m, 0, GridTarget::Cell(0, 1), cx);
        assert_eq!(kinds(&s), [SectionKind::Copy]);
        assert_eq!(
            s[0].entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            COPY_IDS
        );
        assert_eq!(enabled(&s[0].entries), COPY_IDS, "single_source names t");
        assert_eq!(s[0].entries[0].keys, Some(COPY_CELLS_KEYS.into()));
        let below = menu_sections(m, 0, GridTarget::Below, cx);
        assert_eq!(
            enabled(&below[0].entries),
            ["grid-menu-export"],
            "nothing to copy below the rows, but the rows export"
        );
    });
    o.run(cx, "SELECT a.id FROM t a JOIN t b ON a.id = b.id");
    o.idle(cx);
    o.model(cx).read_with(cx, |m, cx| {
        let s = menu_sections(m, 0, GridTarget::Header(1), cx);
        assert_eq!(kinds(&s), [SectionKind::Column, SectionKind::Copy]);
        assert!(
            !enabled(&s[1].entries).contains(&"grid-menu-copy-sql"),
            "no single table"
        );
    });
}

#[gpui_kit::test]
fn a_browse_grid_gets_edit_then_copy(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    m.read_with(cx, |m, cx| {
        let s = menu_sections(m, 0, GridTarget::Cell(0, 2), cx);
        assert_eq!(
            kinds(&s),
            [SectionKind::Edit, SectionKind::Filter, SectionKind::Copy]
        );
        assert_eq!(s[0].entries, menu_entries(m, Some(Loaded(0)), Some(1), cx));
        let header = menu_sections(m, 0, GridTarget::Header(2), cx);
        assert_eq!(
            header[1].kind,
            SectionKind::Edit,
            "after the header's Column section"
        );
        let ids: Vec<_> = header[1].entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, ["grid-menu-add-row"]);
    });
}

#[gpui_kit::test]
fn a_query_cell_copies_as_csv_and_a_header_copies_its_column(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let clip = |cx: &mut TestAppContext| cx.read_from_clipboard().and_then(|c| c.text());
    let act = |cx: &mut TestAppContext, right: gpui_kit::ElementId, item: &'static str| {
        cx.update_window(o.win, |_, w, cx| w.right_click(right, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(o.win, |_, w, cx| w.click(item, cx))
            .unwrap();
        cx.run_until_parked();
    };
    cx.update_window(o.win, |_, w, cx| w.right_click("cell-0-1", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        support::label_of(cx, o.win, "grid-menu-copy-keys"),
        Some(chip_keys(COPY_CELLS_KEYS))
    );
    cx.update_window(o.win, |_, w, cx| w.click("grid-menu-copy-csv", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(clip(cx).as_deref(), Some("name\nb"));
    act(cx, ("result-col", 1usize).into(), "grid-menu-copy-json");
    assert_eq!(
        clip(cx).as_deref(),
        Some("[\n  {\"name\": \"b\"},\n  {\"name\": \"a\"}\n]")
    );
}

#[gpui_kit::test]
fn a_mysql_select_offers_its_table_in_the_connections_database(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mysql_db());
    let (_dir, spec) = support::my_spec(&db, "");
    let m = cx.new(|_| dbento_app::tab_model::TabModel::new(spec));
    let sql =
        "CREATE TABLE t (id INT PRIMARY KEY); SELECT * FROM t; SELECT * FROM t JOIN t u USING (id)";
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        assert_eq!(
            insert_table(m, 1),
            Some((Engine::Mysql, RelationRef::new(db.database(), "t")))
        );
        assert_eq!(insert_table(m, 2), None, "a join names no table");
    });
}

#[gpui_kit::test]
fn a_sql_server_select_offers_no_table(cx: &mut TestAppContext) {
    dbento_testkit::skip_without_mssql!();
    support::init(cx);
    support::init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mssql_db());
    let (_dir, spec) = support::ms_spec(&db, "tls = \"off\"");
    let m = cx.new(|_| dbento_app::tab_model::TabModel::new(spec));
    let sql = "CREATE TABLE t (id INT PRIMARY KEY)\nGO\nSELECT * FROM t";
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        let result = m.results().last().unwrap();
        assert_eq!(result.engine, Some(Engine::Mssql));
        assert_eq!(result.sql, "SELECT * FROM t");
        assert_eq!(insert_table(m, m.results().len() - 1), None);
    });
}

#[cfg(feature = "mongodb")]
#[gpui_kit::test]
fn a_mongodb_result_offers_no_sql_insert(cx: &mut TestAppContext) {
    use dbento_testkit::{MG_SECRET_VAR, MgUser};
    use std::sync::Arc;
    support::init(cx);
    support::init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let db = rt.block_on(dbento_testkit::mongo_db());
    let dir = tempfile::tempdir().unwrap();
    let toml = db.connection_toml("mg", MgUser::Writer, "");
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    let password = db.password(MgUser::Writer).unwrap().to_owned();
    let spec = dbento_app::runner::RunnerSpec {
        workspace: Arc::new(dbento_core::Workspace::open(dir.path()).unwrap()),
        connection: "mg".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == MG_SECRET_VAR).then(|| password.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    let m = cx.new(|_| dbento_app::tab_model::TabModel::new(spec));
    let text = "db.t.insertOne({_id: 1, name: \"a\"});\ndb.t.find()";
    m.update(cx, |m, cx| m.run(text.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, cx| {
        let last = m.results().len() - 1;
        assert_eq!(m.results()[last].engine, Some(Engine::Mongodb));
        let s = menu_sections(m, last, GridTarget::Cell(0, 1), cx);
        let ids: Vec<_> = s.iter().flat_map(|s| &s.entries).map(|e| e.id).collect();
        assert!(ids.contains(&"grid-menu-copy-json"));
        assert!(!ids.contains(&"grid-menu-copy-sql"), "{ids:?}");
    });
}

#[gpui_kit::test]
fn escape_on_a_menu_opened_over_another_gives_the_grid_its_keys_back(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.click("cell-1-0", cx))
        .unwrap();
    cx.run_until_parked();
    for cell in ["cell-0-1", "cell-1-0"] {
        cx.update_window(o.win, |_, w, cx| w.right_click(cell, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            support::present(cx, o.win, "grid-menu-copy-csv"),
            "{cell} has a menu"
        );
    }
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(
        !support::present(cx, o.win, "grid-menu-copy-csv"),
        "the menu closed"
    );
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-c", cx))
        .unwrap();
    cx.run_until_parked();
    let clip = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(
        clip.as_deref(),
        Some("2"),
        "the grid copies its selected cell"
    );
}

/// A query run with the grid menu open on its second row's id cell.
fn menu_open(cx: &mut TestAppContext) -> support::Opened {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    cx.update_window(o.win, |_, w, cx| w.right_click("cell-1-0", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(
        support::present(cx, o.win, "grid-menu-copy-csv"),
        "the grid menu offers copy as CSV"
    );
    o
}

#[gpui_kit::test]
fn a_new_run_closes_the_grid_menu(cx: &mut TestAppContext) {
    let o = menu_open(cx);
    let m = o.model(cx);
    m.update(cx, |m, cx| m.run("SELECT name FROM t".into(), cx));
    o.idle(cx);
    cx.run_until_parked();
    assert!(!support::present(cx, o.win, "grid-menu-copy-csv"));
}

#[gpui_kit::test]
fn the_grid_menu_is_gone_after_a_visit_to_the_record_view(cx: &mut TestAppContext) {
    let o = menu_open(cx);
    let pane = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
    for view in [ResultView::Record, ResultView::Grid] {
        cx.update_window(o.win, |_, w, cx| {
            pane.update(cx, |p, cx| p.set_view(view, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    }
    assert!(!support::present(cx, o.win, "grid-menu-copy-csv"));
}

/// Eight rows of two numbers, enough for a range with room around it.
const EIGHT: &str = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 8) \
                     SELECT n, n * 2 AS m FROM c";

/// The grid's table, as the active tab's results pane holds it.
fn grid_table(
    cx: &mut TestAppContext,
    o: &support::Opened,
) -> gpui_kit::Entity<TableState<dbento_app::grid::ResultsDelegate>> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
        .read_with(cx, |p, _| p.table().clone())
}

/// Presses and releases the left button over cell `id` with `modifiers` held.
fn click_with(cx: &mut TestAppContext, o: &support::Opened, id: &str, modifiers: Modifiers) {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let at = w.find(SharedString::from(id.to_owned())).bounds().center();
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers,
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Left,
            position: at,
            modifiers,
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// The kit's cursor, its right-clicked cell and the grid's range corners.
type Marks = (
    Option<(usize, usize)>,
    Option<(usize, usize)>,
    Option<((usize, usize), (usize, usize))>,
);

fn marks(cx: &mut TestAppContext, o: &support::Opened) -> Marks {
    grid_table(cx, o).read_with(cx, |t, _| {
        let range = t.delegate().range.as_ref().map(|r| (r.anchor(), r.focus()));
        (t.selected_cell(), t.right_clicked_cell(), range)
    })
}

/// A run of `EIGHT` with rows 1 to 5 of both columns selected as a range, its cursor on row 5
/// of `m`.
fn ranged(cx: &mut TestAppContext) -> support::Opened {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, EIGHT);
    o.idle(cx);
    click_with(cx, &o, "cell-0-0", Modifiers::default());
    click_with(cx, &o, "cell-4-1", Modifiers::shift());
    let want = (Some((4, 2)), None, Some(((0, 1), (4, 2))));
    assert_eq!(marks(cx, &o), want, "the shift-click grew a range");
    o
}

fn right_click(cx: &mut TestAppContext, o: &support::Opened, id: &'static str) {
    cx.update_window(o.win, |_, w, cx| w.right_click(id, cx))
        .unwrap();
    cx.run_until_parked();
    assert!(
        support::present(cx, o.win, "grid-menu-copy-csv"),
        "{id} has a menu"
    );
}

#[gpui_kit::test]
fn a_right_click_away_from_the_cursor_outlines_only_the_clicked_cell(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    click_with(cx, &o, "cell-0-0", Modifiers::default());
    right_click(cx, &o, "cell-1-1");
    let want = (Some((1, 2)), None, None);
    assert_eq!(
        marks(cx, &o),
        want,
        "the cursor alone outlines the clicked cell"
    );
}

#[gpui_kit::test]
fn a_right_click_inside_a_range_outlines_only_the_clicked_cell(cx: &mut TestAppContext) {
    let o = ranged(cx);
    right_click(cx, &o, "cell-2-0");
    assert_eq!(
        marks(cx, &o),
        (Some((2, 1)), None, Some(((0, 1), (4, 2)))),
        "the cursor sits on the clicked cell and the range stays"
    );
    let pane = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
    assert_eq!(
        pane.read_with(cx, |p, cx| p.selected_rows(cx)),
        5,
        "row items act on the range"
    );
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        marks(cx, &o),
        (Some((4, 2)), None, Some(((0, 1), (4, 2)))),
        "closing the menu puts the cursor back on the range's corner"
    );
}

#[gpui_kit::test]
fn a_click_outside_a_range_menu_moves_the_cursor_there(cx: &mut TestAppContext) {
    let o = ranged(cx);
    // The menu opens rightwards from the click, leaving the first column clear.
    right_click(cx, &o, "cell-2-1");
    click_with(cx, &o, "cell-6-0", Modifiers::default());
    let want = (Some((6, 1)), None, None);
    assert_eq!(marks(cx, &o), want, "the click drops the range and stays");
}

#[gpui_kit::test]
fn copy_from_a_menu_inside_a_range_copies_the_range_and_returns_the_cursor(
    cx: &mut TestAppContext,
) {
    let o = ranged(cx);
    right_click(cx, &o, "cell-2-0");
    cx.update_window(o.win, |_, w, cx| w.click("grid-menu-copy", cx))
        .unwrap();
    cx.run_until_parked();
    let clip = cx.read_from_clipboard().and_then(|c| c.text());
    let rows = "1\t2\n2\t4\n3\t6\n4\t8\n5\t10";
    assert_eq!(clip.as_deref(), Some(rows), "the whole range is copied");
    let want = (Some((4, 2)), None, Some(((0, 1), (4, 2))));
    assert_eq!(marks(cx, &o), want, "the cursor is back on the corner");
}

#[gpui_kit::test]
fn a_rerun_keeps_the_grid_focused(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, EIGHT);
    o.idle(cx);
    click_with(cx, &o, "cell-0-0", Modifiers::default());
    let table = grid_table(cx, &o);
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            table.read(cx).focus_handle(cx).is_focused(w)
        })
        .unwrap()
    };
    assert!(focused(cx), "the click focused the grid");
    o.model(cx).update(cx, |m, cx| m.run(EIGHT.into(), cx));
    o.idle(cx);
    assert!(focused(cx), "the grid keeps focus across the run");
}
