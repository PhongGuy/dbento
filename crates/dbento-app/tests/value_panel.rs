//! The value panel: its dock slot, toggles, following the cursor, views and image lifetime.
use crate::support;
use crate::support::{
    Opened, click_id, fixture, label_of, launched, opened, palette_pick, palette_rows, present,
    ready, wait_real,
};
use dbento_app::app::{AppPaths, SavedState, start};
use dbento_app::launch::Target;
use dbento_app::object_view::hex_line;
use dbento_app::palette::Mode;
use dbento_app::persist::{load_json, save_json};
use dbento_app::results_pane::{CursorCell, ResultView, ResultsPane};
use dbento_app::staged::GridRow;
use dbento_app::value_panel::ValuePanel;
use dbento_app::value_view::{Declared, IMAGE_LIMITS, ValueKind, ValueTab, copy_cell, prepare};
use dbento_core::{CellRef, EditValue, RelationKind};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, Focusable as _, TestAppContext};

const T: &str = "CREATE TABLE b(id INTEGER PRIMARY KEY, note TEXT); INSERT INTO b VALUES (1, 'n');";

fn saved(o: &Opened) -> SavedState {
    load_json(&AppPaths::in_dir(o.files.path()).state).value
}
fn docks(cx: &mut TestAppContext, o: &Opened) -> [bool; 5] {
    o.shell.read_with(cx, |s, _| {
        [
            s.history_open(),
            s.inspector_open(),
            s.approvals_open(),
            s.definition_open(),
            s.value_panel_open(),
        ]
    })
}

#[gpui_kit::test]
fn the_value_panel_shares_the_dock_slot(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    assert_eq!(docks(cx, &o), [false, false, false, false, true]);
    assert!(present(cx, o.win, "value-panel"));
    assert!(present(cx, o.win, "value-panel-empty"));
    let s = saved(&o);
    assert!(s.value_panel_open && !s.inspector_open && !s.history_open);
    o.shell.update(cx, |s, cx| s.toggle_inspector(cx));
    assert_eq!(docks(cx, &o), [false, true, false, false, false]);
    assert!(!present(cx, o.win, "value-panel"));
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o.shell.update(cx, |s, cx| s.toggle_history(cx));
    assert_eq!(docks(cx, &o), [true, false, false, false, false]);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o.shell.update(cx, |s, cx| s.toggle_approvals(cx));
    cx.run_until_parked();
    assert_eq!(docks(cx, &o), [false, false, true, false, false]);
    assert!(
        !saved(&o).value_panel_open,
        "the approvals dock is never saved"
    );
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    assert_eq!(docks(cx, &o), [false; 5]);
}

#[gpui_kit::test]
fn the_value_panel_closes_from_its_own_x(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    click_id(cx, o.win, "value-panel-close");
    assert!(!o.shell.read_with(cx, |s, _| s.value_panel_open()));
    assert!(!present(cx, o.win, "value-panel"));
    assert!(!saved(&o).value_panel_open);
}

/// The app started on an empty fixture with `state` as its saved state; the folders it
/// returns must live as long as the window.
fn start_with(
    cx: &mut TestAppContext,
    state: &SavedState,
) -> (gpui_kit::AnyWindowHandle, support::Fx, tempfile::TempDir) {
    support::init(cx);
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    save_json(&AppPaths::in_dir(files.path()).state, state).unwrap();
    let (win, _) = cx
        .update(|cx| {
            start(
                support::services(files.path()),
                Some(Target::Workspace(fx.dir.path().into())),
                cx,
            )
        })
        .unwrap();
    (win, fx, files)
}

#[gpui_kit::test]
fn an_open_value_panel_comes_back_open(cx: &mut TestAppContext) {
    let (win, _fx, _files) = start_with(
        cx,
        &SavedState {
            value_panel_open: true,
            ..SavedState::default()
        },
    );
    assert!(present(cx, win, "value-panel"));
    assert!(present(cx, win, "value-panel-empty"));
}

#[gpui_kit::test]
fn a_saved_inspector_wins_over_a_saved_value_panel(cx: &mut TestAppContext) {
    let both = SavedState {
        inspector_open: true,
        value_panel_open: true,
        ..SavedState::default()
    };
    let (win, _fx, _files) = start_with(cx, &both);
    assert!(present(cx, win, "inspector-panel"));
    assert!(!present(cx, win, "value-panel"));
}

#[test]
fn an_older_state_file_opens_with_the_panel_closed() {
    let s: SavedState = serde_json::from_str(r#"{"inspector_open": true}"#).unwrap();
    assert!(s.inspector_open && !s.value_panel_open);
}

#[gpui_kit::test]
fn ctrl_shift_j_toggles_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-j", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(o.shell.read_with(cx, |s, _| s.value_panel_open()));
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-j", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!o.shell.read_with(cx, |s, _| s.value_panel_open()));
}

#[gpui_kit::test]
fn the_palette_toggles_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_palette(Mode::Commands, w, cx))
    })
    .unwrap();
    cx.update_window(o.win, |_, w, cx| w.input("value panel", cx))
        .unwrap();
    wait_real(cx, "the command row", |cx| {
        palette_rows(cx, o.win)
            .iter()
            .any(|r| r == "Toggle value panel")
    });
    palette_pick(cx, o.win, "Toggle value panel");
    assert!(o.shell.read_with(cx, |s, _| s.value_panel_open()));
}

#[gpui_kit::test]
fn the_inspector_header_opens_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_inspector(cx));
    assert!(present(cx, o.win, "inspector-value-panel"));
    click_id(cx, o.win, "inspector-value-panel");
    assert!(
        o.shell
            .read_with(cx, |s, _| s.value_panel_open() && !s.inspector_open())
    );
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
const DOC: &str = "{\"a\": [1, 2], \"n\": 123456789012345678901234567890}";
const DOC_PRETTY: &str =
    "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"n\": 123456789012345678901234567890\n}";
/// v: id, doc TEXT, pic BLOB, note TEXT, j JSON; row 0 holds JSON, a PNG and text.
fn values(pic: &[u8]) -> String {
    format!(
        "CREATE TABLE v(id INTEGER PRIMARY KEY, doc TEXT, pic BLOB, note TEXT, j JSON); \
         INSERT INTO v VALUES (1, '{DOC}', X'{}', 'plain', '[1,2]'), (2, '{{not json', X'00ff10', NULL, '{{}}');",
        hex(pic)
    )
}
fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn panel(cx: &mut TestAppContext, o: &Opened) -> Entity<ValuePanel> {
    o.shell.read_with(cx, |s, _| s.value_panel().clone())
}
/// Selects table row `row`, data column `data`, and waits for the panel to finish.
fn select(cx: &mut TestAppContext, o: &Opened, row: usize, data: usize) {
    let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(row, data + 1, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    settle(cx, o);
}
fn settle(cx: &mut TestAppContext, o: &Opened) {
    let p = panel(cx, o);
    wait_real(cx, "the value panel", |cx| {
        p.read_with(cx, |p, _| !p.loading())
    });
}
fn kind(cx: &mut TestAppContext, o: &Opened) -> Option<ValueKind> {
    panel(cx, o).read_with(cx, |p, _| p.prepared().map(|p| p.kind.clone()))
}
fn shown_text(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    panel(cx, o).read_with(cx, |p, cx| {
        p.editor().map(|e| e.read(cx).value().to_string())
    })
}
fn with_values(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, &values(&png(4, 3)), "", 0);
    o.run(cx, "SELECT * FROM v");
    o.idle(cx);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o
}

#[gpui_kit::test]
fn the_panel_follows_the_cursor_through_each_kind(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    assert_eq!(kind(cx, &o), Some(ValueKind::Json));
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.tab()),
        Some(ValueTab::Json)
    );
    let pretty = panel(cx, &o).read_with(cx, |p, _| p.prepared().and_then(|p| p.pretty.clone()));
    assert_eq!(pretty.as_deref(), Some(DOC_PRETTY));
    select(cx, &o, 0, 3);
    assert_eq!(kind(cx, &o), Some(ValueKind::Text));
    assert_eq!(shown_text(cx, &o).as_deref(), Some("plain"));
    assert_eq!(
        label_of(cx, o.win, "value-panel-count").as_deref(),
        Some("5 chars \u{b7} 5 bytes")
    );
    select(cx, &o, 0, 4);
    assert_eq!(
        kind(cx, &o),
        Some(ValueKind::Json),
        "a column declared JSON"
    );
    select(cx, &o, 1, 1);
    assert_eq!(
        kind(cx, &o),
        Some(ValueKind::Text),
        "text that does not parse"
    );
    select(cx, &o, 1, 3);
    assert_eq!(kind(cx, &o), Some(ValueKind::Null));
    assert_eq!(
        label_of(cx, o.win, "value-panel-note").as_deref(),
        Some("NULL")
    );
    select(cx, &o, 1, 2);
    assert_eq!(kind(cx, &o), Some(ValueKind::Binary));
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.tab()),
        Some(ValueTab::Hex)
    );
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.showing()),
        Some(CursorCell {
            stmt: 0,
            row: GridRow::Loaded(1),
            col: 2
        })
    );
}

#[gpui_kit::test]
fn a_notify_without_a_cursor_move_copies_nothing(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    let before = panel(cx, &o).read_with(cx, |p, _| (p.generation(), p.copies()));
    o.model(cx).update(cx, |_, cx| cx.notify());
    pane(cx, &o).update(cx, |_, cx| cx.notify());
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |_, cx| cx.notify());
    settle(cx, &o);
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| (p.generation(), p.copies())),
        before
    );
}

#[gpui_kit::test]
fn a_late_result_for_an_old_cell_is_dropped(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let stale = panel(cx, &o).read_with(cx, |p, _| p.generation()) - 1;
    let text = Declared::new("TEXT", None);
    let old = prepare(
        copy_cell(CellRef::Text("stale"), &text, IMAGE_LIMITS.max_encoded),
        &text,
        IMAGE_LIMITS,
    );
    panel(cx, &o).update(cx, |p, cx| p.install(stale, old, cx));
    assert_eq!(kind(cx, &o), Some(ValueKind::Text));
    assert_eq!(shown_text(cx, &o).as_deref(), Some("plain"));
}

#[gpui_kit::test]
fn a_value_over_the_cap_shows_its_prefix_unparsed(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(
        cx,
        "SELECT '[' || replace(hex(zeroblob(2621440)), '0', 'x') AS big",
    );
    o.idle(cx);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    select(cx, &o, 0, 0);
    assert_eq!(kind(cx, &o), Some(ValueKind::Text));
    assert_eq!(
        label_of(cx, o.win, "value-panel-count").as_deref(),
        Some("First 4.0 MiB of 5.0 MiB")
    );
}

#[gpui_kit::test]
fn the_record_view_a_new_run_and_a_cleared_selection_empty_the_panel(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.set_view(ResultView::Record, w, cx))
    })
    .unwrap();
    assert!(present(cx, o.win, "value-panel-empty"));
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.set_view(ResultView::Grid, w, cx))
    })
    .unwrap();
    select(cx, &o, 0, 3);
    // The pane's sync starts every new result unselected, so the panel has nothing to show.
    o.run(cx, "SELECT 'zz' AS n");
    o.idle(cx);
    settle(cx, &o);
    assert!(present(cx, o.win, "value-panel-empty"));
    select(cx, &o, 0, 0);
    assert_eq!(shown_text(cx, &o).as_deref(), Some("zz"));
    let table = pane.read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, _, cx| {
        table.update(cx, |t, cx| t.clear_selection(cx))
    })
    .unwrap();
    assert!(present(cx, o.win, "value-panel-empty"));
}

#[gpui_kit::test]
fn the_panel_follows_the_active_tab(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| s.new_tab(w, cx)))
        .unwrap();
    assert!(present(cx, o.win, "value-panel-empty"));
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.activate(0, w, cx))
    })
    .unwrap();
    settle(cx, &o);
    assert_eq!(shown_text(cx, &o).as_deref(), Some("plain"));
}

#[gpui_kit::test]
fn viewing_json_on_a_browse_result_stages_nothing_and_shows_staged_values(cx: &mut TestAppContext) {
    let o = launched(cx, &values(&png(4, 3)), "");
    o.open_relation(cx, "v", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.v\nORDER BY id ASC");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    select(cx, &o, 0, 1);
    select(cx, &o, 0, 4);
    assert_eq!(kind(cx, &o), Some(ValueKind::Json));
    assert!(
        o.model(cx).read_with(cx, |m, _| m.edits().is_empty()),
        "viewing staged an edit"
    );
    o.model(cx)
        .update(cx, |m, cx| m.stage_cell(0, 3, "staged", cx));
    select(cx, &o, 0, 3);
    assert_eq!(shown_text(cx, &o).as_deref(), Some("staged"));
}

#[gpui_kit::test]
fn an_inserted_row_shows_its_staged_value(cx: &mut TestAppContext) {
    let o = launched(cx, &values(&png(4, 3)), "");
    o.open_relation(cx, "v", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.v\nORDER BY id ASC");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    let m = o.model(cx);
    let ix = m.update(cx, |m, cx| m.add_row(cx)).unwrap();
    assert!(m.update(cx, |m, cx| m.stage_text(
        GridRow::Inserted(ix),
        3,
        "fresh",
        cx
    )));
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    select(cx, &o, 0, 3);
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.showing()),
        Some(CursorCell {
            stmt: 0,
            row: GridRow::Inserted(0),
            col: 3
        })
    );
    assert_eq!(shown_text(cx, &o).as_deref(), Some("fresh"));
}

#[gpui_kit::test]
fn json_opens_pretty_in_its_own_view(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    assert!(present(cx, o.win, "value-panel-json"));
    assert_eq!(shown_text(cx, &o).as_deref(), Some(DOC_PRETTY));
    select(cx, &o, 1, 3);
    assert!(
        !present(cx, o.win, "value-panel-tab-text"),
        "NULL offers no tabs"
    );
}

#[gpui_kit::test]
fn switching_tabs_shows_the_raw_text_and_its_bytes(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    click_id(cx, o.win, "value-panel-tab-text");
    assert_eq!(shown_text(cx, &o).as_deref(), Some(DOC));
    click_id(cx, o.win, "value-panel-tab-hex");
    assert_eq!(
        label_of(cx, o.win, ("value-panel-hex-row", 0usize)),
        Some(hex_line(&DOC.as_bytes()[..16], 0))
    );
    click_id(cx, o.win, "value-panel-tab-json");
    assert_eq!(shown_text(cx, &o).as_deref(), Some(DOC_PRETTY));
}

#[gpui_kit::test]
fn binary_opens_on_hex(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 1, 2);
    assert_eq!(
        label_of(cx, o.win, ("value-panel-hex-row", 0usize)),
        Some(hex_line(&[0, 0xff, 0x10], 0))
    );
    assert!(!present(cx, o.win, "value-panel-tab-json"));
}

#[gpui_kit::test]
fn the_json_view_folds(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    let _ = shown_text(cx, &o);
    let editor = panel(cx, &o)
        .read_with(cx, |p, _| p.editor().cloned())
        .unwrap();
    wait_real(cx, "fold candidates", |cx| {
        editor.read_with(cx, |e, _| !e.fold_candidates().is_empty())
    });
    editor.update(cx, |e, cx| e.fold_all(cx));
    assert!(editor.read_with(cx, |e, _| !e.display_map().folded_ranges().is_empty()));
}

#[gpui_kit::test]
fn hidden_columns_do_not_shift_the_shown_cell(cx: &mut TestAppContext) {
    let o = with_values(cx);
    o.model(cx).update(cx, |m, cx| m.hide_column(0, 0, cx));
    cx.run_until_parked();
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    // Visible column 1 is now `doc`, data column 1.
    cx.update_window(o.win, |_, _, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(0, 1, cx))
    })
    .unwrap();
    settle(cx, &o);
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.showing()),
        Some(CursorCell {
            stmt: 0,
            row: GridRow::Loaded(0),
            col: 1
        })
    );
    assert_eq!(shown_text(cx, &o).as_deref(), Some(DOC_PRETTY));
}

fn in_atlas(cx: &mut TestAppContext, o: &Opened, image: &gpui_kit::RenderImage) -> bool {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.has_image_atlas_entry(image)
    })
    .unwrap()
}

#[gpui_kit::test]
fn a_png_blob_previews_and_leaves_the_atlas_with_its_cell(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 2);
    assert_eq!(
        kind(cx, &o),
        Some(ValueKind::Image(dbento_app::value_view::ImageFormat::Png))
    );
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.tab()),
        Some(ValueTab::Image)
    );
    assert_eq!(
        label_of(cx, o.win, "value-panel-image").as_deref(),
        Some("PNG \u{b7} 4 \u{d7} 3")
    );
    let image = panel(cx, &o)
        .read_with(cx, |p, _| p.image().cloned())
        .unwrap();
    assert!(in_atlas(cx, &o, &image), "the preview was painted");
    select(cx, &o, 0, 3);
    assert!(panel(cx, &o).read_with(cx, |p, _| p.image().is_none()));
    assert!(!in_atlas(cx, &o, &image), "the old preview left the atlas");
}

#[gpui_kit::test]
fn closing_the_panel_releases_the_image(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 2);
    let image = panel(cx, &o)
        .read_with(cx, |p, _| p.image().cloned())
        .unwrap();
    assert!(in_atlas(cx, &o, &image));
    click_id(cx, o.win, "value-panel-close");
    assert!(!in_atlas(cx, &o, &image));
    assert!(panel(cx, &o).read_with(cx, |p, _| p.image().is_none()));
}

#[gpui_kit::test]
fn a_broken_image_falls_back_to_hex_with_its_error(cx: &mut TestAppContext) {
    let broken = b"\x89PNG\r\n\x1a\n\0";
    let o = opened(cx, &values(broken), "", 0);
    o.run(cx, "SELECT * FROM v");
    o.idle(cx);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    select(cx, &o, 0, 2);
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.tab()),
        Some(ValueTab::Hex)
    );
    let error = label_of(cx, o.win, "value-panel-error").unwrap_or_default();
    assert!(error.starts_with("Cannot decode the image"), "{error}");
    assert!(panel(cx, &o).read_with(cx, |p, _| p.image().is_none()));
}

const T2: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic BLOB); \
                  INSERT INTO t VALUES (1, 'a', X'00'), (2, NULL, NULL);";

#[gpui_kit::test]
fn can_set_agrees_with_settable(cx: &mut TestAppContext) {
    let fx = fixture(T2, "");
    let m = ready(cx, &fx, "t");
    m.update(cx, |m, cx| {
        assert!(m.delete_at(GridRow::Loaded(1), cx));
        assert_eq!(m.add_row(cx), Some(0));
    });
    m.read_with(cx, |m, _| {
        let rows = [
            GridRow::Loaded(0),
            GridRow::Loaded(1),
            GridRow::Loaded(9),
            GridRow::Inserted(0),
            GridRow::Inserted(1),
        ];
        for at in rows {
            for col in 0..4 {
                assert_eq!(
                    m.can_set(at, col),
                    m.settable(at, col).is_some(),
                    "{at:?} {col}"
                );
            }
        }
        assert!(m.can_set(GridRow::Loaded(0), 2));
        assert!(!m.can_set(GridRow::Loaded(1), 1), "a deleted row");
    });
}

#[gpui_kit::test]
fn every_staging_change_moves_the_stamp(cx: &mut TestAppContext) {
    let fx = fixture(T2, "");
    let m = ready(cx, &fx, "t");
    let stamp = |cx: &mut TestAppContext| m.read_with(cx, |m, _| m.edits().stamp());
    let s0 = stamp(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "x1", cx)));
    let s1 = stamp(cx);
    // Same length, same cell: the case an address-and-length key cannot tell apart.
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "x2", cx)));
    let s2 = stamp(cx);
    assert!(m.update(cx, |m, cx| m.undo(cx)));
    let s3 = stamp(cx);
    assert!(m.update(cx, |m, cx| m.redo(cx)));
    let s4 = stamp(cx);
    assert!(m.update(cx, |m, cx| m.set_value(
        GridRow::Loaded(0),
        1,
        EditValue::Null,
        cx
    )));
    let s5 = stamp(cx);
    for (a, b) in [(s0, s1), (s1, s2), (s2, s3), (s3, s4), (s4, s5)] {
        assert_ne!(a, b);
    }
    let edits = m.read_with(cx, |m, _| m.edits().clone());
    let mut touched = edits.clone();
    touched.clear_marks();
    assert_eq!(edits, touched, "the stamp is not part of equality");
}
