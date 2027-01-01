//! The value panel: its dock slot, toggles, following the cursor, views and image lifetime.
use crate::support;
use crate::support::loaded_filter::{arrive, narrow, shown};
use crate::support::{
    Opened, click_id, fixture, label_of, launched, opened, palette_pick, palette_rows, png,
    present, ready, value_of, wait_idle, wait_prompt, wait_real,
};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::keymap::VALUE_PANEL_LABEL;
use dbento_app::launch::Target;
use dbento_app::object_view::hex_line;
use dbento_app::palette::{Mode, PaletteCommand};
use dbento_app::persist::{load_json, save_json};
use dbento_app::results_pane::{CursorCell, ResultView, ResultsPane};
use dbento_app::staged::GridRow;
use dbento_app::tab_model::TabModel;
use dbento_app::value_panel::ValuePanel;
use dbento_app::value_view::{
    Declared, HIDDEN_CHARACTERS, IMAGE_LIMITS, JsonCheck, REPLACE_FILE_CAP, TOO_DEEP_TO_FORMAT,
    TOO_LARGE_TO_EDIT, ValueKind, ValueTab, check_json, copy_cell, prepare,
};
use dbento_core::{CellRef, EditValue, RelationKind};
use gpui_kit::component::input::EditorState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, TestAppContext, VisualTestContext,
};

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
    let (win, _) = support::start(
        cx,
        support::services(files.path()),
        Some(Target::Workspace(fx.dir.path().into())),
    )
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
pub(crate) fn select(cx: &mut TestAppContext, o: &Opened, row: usize, data: usize) {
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

// Counts the panel's notifies from here on; a cached panel re-renders only after one.
fn count_notifies(
    cx: &mut TestAppContext,
    o: &Opened,
) -> (std::rc::Rc<std::cell::Cell<usize>>, gpui_kit::Subscription) {
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let (p, seen) = (panel(cx, o), std::rc::Rc::clone(&count));
    let sub = cx.update(|cx| cx.observe(&p, move |_, _| seen.set(seen.get() + 1)));
    (count, sub)
}

#[gpui_kit::test]
fn a_notify_without_a_change_does_not_re_render_the_panel(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    let (count, _sub) = count_notifies(cx, &o);
    // A wheel scroll notifies the table on every frame it moves.
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    for _ in 0..5 {
        table.update(cx, |_, cx| cx.notify());
    }
    pane(cx, &o).update(cx, |_, cx| cx.notify());
    o.model(cx).update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(
        count.get(),
        0,
        "an unchanged cell must not re-render the panel"
    );
}

#[gpui_kit::test]
fn moving_to_another_cell_re_renders_the_panel(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    let (count, _sub) = count_notifies(cx, &o);
    select(cx, &o, 0, 3);
    assert!(count.get() > 0, "a new cell must re-render the panel");
}

// Draws a frame without the refresh that bypasses view caches, as the app's own frames do,
// and reads `id`'s label from it.
fn drawn_label(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| {
        w.draw(cx).clear(cx);
        w.try_find(id).and_then(|e| e.label().map(str::to_owned))
    })
    .unwrap()
}
fn drawn(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> bool {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| {
        w.draw(cx).clear(cx);
        w.try_find(id).is_some()
    })
    .unwrap()
}
fn renders(cx: &mut TestAppContext, o: &Opened) -> u64 {
    panel(cx, o).read_with(cx, |p, _| p.renders())
}

#[gpui_kit::test]
fn scrolling_the_grid_does_not_re_render_the_panel(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    drawn(cx, &o, "value-panel");
    let before = renders(cx, &o);
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    for _ in 0..5 {
        table.update(cx, |_, cx| cx.notify());
        assert!(drawn(cx, &o, "value-panel"), "the panel stays on screen");
    }
    assert_eq!(
        renders(cx, &o),
        before,
        "a table notify must not re-render the panel"
    );
}

#[gpui_kit::test]
fn a_drawn_panel_follows_a_move_to_another_cell(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 1);
    drawn(cx, &o, "value-panel");
    select(cx, &o, 0, 3);
    assert_eq!(
        drawn_label(cx, &o, "value-panel-count").as_deref(),
        Some("5 chars \u{b7} 5 bytes"),
        "the drawn count is the new cell's"
    );
}

// A save starting and ending changes only the why line, so on an unchanged cell only the
// panel's own notify gate can redraw it.
#[gpui_kit::test]
fn a_save_starting_and_ending_notifies_the_panel_on_the_same_cell(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "other", cx)));
    select(cx, &o, 0, 4);
    assert!(drawn(cx, &o, "value-panel"), "the panel is on screen");
    let (count, _sub) = count_notifies(cx, &o);
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, &m);
    let started = count.get();
    assert!(started > 0, "a save starting must notify the panel");
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
    assert!(count.get() > started, "a save ending must notify the panel");
}

#[gpui_kit::test]
fn a_drawn_panel_follows_typing_and_a_save_on_the_same_cell(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "other", cx)));
    select(cx, &o, 0, 4);
    assert!(!drawn(cx, &o, "value-panel-dirty"), "no draft yet");
    type_draft(cx, &o, "[6]");
    assert!(drawn(cx, &o, "value-panel-dirty"), "typing shows the draft");
    assert!(drawn(cx, &o, "value-panel-apply"), "typing offers Apply");
    assert_eq!(
        drawn_label(cx, &o, "value-panel-why"),
        None,
        "nothing blocks yet"
    );
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, &m);
    assert_eq!(
        drawn_label(cx, &o, "value-panel-why").as_deref(),
        Some("Saving changes: the draft is kept but cannot be applied"),
        "the drawn why line follows the save starting"
    );
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
    assert_eq!(
        drawn_label(cx, &o, "value-panel-why"),
        None,
        "the drawn why line clears when the save ends"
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

/// `values` plus row 3 holding CRLF and a bidi override, and row 4 holding 1.2 MB of text.
fn editable_values() -> String {
    format!(
        "{} INSERT INTO v(id, note) VALUES (3, 'a' || char(13, 10) || 'b' || char(8238)), \
         (4, hex(zeroblob(600000)));",
        values(&png(4, 3))
    )
}
/// The browse of `v` with the panel open; `extra` goes into the connection's table.
pub(crate) fn browsing_v(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, &editable_values(), extra);
    o.open_relation(cx, "v", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.v\nORDER BY id ASC");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    o
}
pub(crate) fn draft(cx: &mut TestAppContext, o: &Opened) -> Option<Entity<EditorState>> {
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    panel(cx, o).read_with(cx, |p, _| p.draft().cloned())
}
fn draft_text(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    draft(cx, o).map(|e| e.read_with(cx, |e, _| e.value().to_string()))
}
fn pinned(cx: &mut TestAppContext, o: &Opened) -> Option<CursorCell> {
    panel(cx, o).read_with(cx, |p, _| p.pinned())
}
/// Replaces the draft's whole text by typing into it, as a user does.
pub(crate) fn type_draft(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let e = draft(cx, o).expect("a draft editor");
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| {
            e.focus(w, cx);
            e.select_all(w, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
pub(crate) fn press(cx: &mut TestAppContext, o: &Opened, id: &'static str) {
    assert!(present(cx, o.win, id), "{id} is not shown");
    click_id(cx, o.win, id);
}
fn staged(cx: &mut TestAppContext, o: &Opened, row: u64, col: usize) -> Option<EditValue> {
    o.model(cx)
        .read_with(cx, |m, _| m.edits().cell(row, col).cloned())
}
fn nothing_staged(cx: &mut TestAppContext, o: &Opened) -> bool {
    o.model(cx).read_with(cx, |m, _| m.edits().is_empty())
}
const AT_J0: CursorCell = CursorCell {
    stmt: 0,
    row: GridRow::Loaded(0),
    col: 4,
};

#[gpui_kit::test]
fn opening_json_cells_on_a_browse_result_stages_nothing(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    for (row, col, stored) in [(0, 4, "[1,2]"), (0, 1, DOC), (1, 4, "{}")] {
        select(cx, &o, row, col);
        assert_eq!(kind(cx, &o), Some(ValueKind::Json));
        assert_eq!(
            draft_text(cx, &o).as_deref(),
            Some(stored),
            "the stored text, unformatted"
        );
        assert!(!present(cx, o.win, "value-panel-apply"));
        click_id(cx, o.win, "value-panel-tab-text");
        click_id(cx, o.win, "value-panel-tab-json");
    }
    assert!(
        nothing_staged(cx, &o),
        "opening or switching tabs staged an edit"
    );
}

#[gpui_kit::test]
fn an_edit_stages_one_typed_value_on_its_cell(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[1, 2, 3]");
    assert_eq!(
        draft_text(cx, &o).as_deref(),
        Some("[1, 2, 3]"),
        "no bracket was auto-closed"
    );
    assert_eq!(pinned(cx, &o), Some(AT_J0));
    click_id(cx, o.win, "value-panel-tab-hex");
    assert!(
        present(cx, o.win, "value-panel-dirty"),
        "the marker shows on every tab"
    );
    // Moving the cursor keeps the draft on its own cell.
    select(cx, &o, 1, 3);
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.showing()), Some(AT_J0));
    press(cx, &o, "value-panel-apply");
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
    assert_eq!(
        staged(cx, &o, 0, 4),
        Some(EditValue::Text("[1, 2, 3]".into()))
    );
    assert_eq!(staged(cx, &o, 1, 3), None);
    settle(cx, &o);
    assert_eq!(pinned(cx, &o), None);
    assert!(!present(cx, o.win, "value-panel-dirty"));
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.showing()),
        Some(CursorCell {
            stmt: 0,
            row: GridRow::Loaded(1),
            col: 3
        }),
        "applied, the panel follows the cursor again"
    );
}

#[gpui_kit::test]
fn a_restaged_cell_reopens_the_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 3);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("plain"));
    let m = o.model(cx);
    // The grid's in-cell editor stages through the same model call; same length both times.
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 3, "x1", cx)));
    settle(cx, &o);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("x1"));
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 3, "x2", cx)));
    settle(cx, &o);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("x2"));
}

#[gpui_kit::test]
fn an_applied_edit_commits_through_the_prompt(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "{\"b\": 2}");
    press(cx, &o, "value-panel-apply");
    press(cx, &o, "save-edits");
    let m = o.model(cx);
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    assert_eq!(value_of(&o.fx, "v", "j", 1), "{\"b\": 2}");
}

#[gpui_kit::test]
fn discard_and_a_new_run_drop_the_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[9]");
    press(cx, &o, "value-panel-discard");
    settle(cx, &o);
    assert_eq!(pinned(cx, &o), None);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[1,2]"));
    assert!(!present(cx, o.win, "value-panel-apply"));
    type_draft(cx, &o, "[8]");
    o.run(cx, "SELECT 'zz' AS n");
    click_id(cx, o.win, "discard-edits");
    o.idle(cx);
    settle(cx, &o);
    assert_eq!(pinned(cx, &o), None);
    assert!(draft(cx, &o).is_none(), "a plain result has no draft");
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn invalid_json_on_a_declared_json_column_stages_nothing(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[1,");
    let JsonCheck::Invalid {
        line,
        column,
        message,
    } = check_json("[1,")
    else {
        panic!("[1, parsed");
    };
    assert_eq!(
        label_of(cx, o.win, "value-panel-error"),
        Some(format!(
            "Invalid JSON at line {line}, column {column}: {message}"
        ))
    );
    click_id(cx, o.win, "value-panel-apply");
    assert!(!panel(cx, &o).update(cx, |p, cx| p.apply(cx)));
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn invalid_json_in_a_text_column_warns_and_still_applies(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 1);
    type_draft(cx, &o, "{\"a\": ");
    let JsonCheck::Invalid {
        line,
        column,
        message,
    } = check_json("{\"a\": ")
    else {
        panic!("parsed");
    };
    assert_eq!(
        label_of(cx, o.win, "value-panel-warning"),
        Some(format!(
            "Not valid JSON at line {line}, column {column}: {message}; the column takes any text"
        ))
    );
    assert!(!present(cx, o.win, "value-panel-error"));
    press(cx, &o, "value-panel-apply");
    assert_eq!(
        staged(cx, &o, 0, 1),
        Some(EditValue::Text("{\"a\": ".into()))
    );
}

#[gpui_kit::test]
fn hidden_characters_open_unchanged_warn_and_stage_nothing(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 2, 3);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("a\r\nb\u{202e}"));
    assert_eq!(
        label_of(cx, o.win, "value-panel-warning").as_deref(),
        Some(HIDDEN_CHARACTERS)
    );
    assert!(!present(cx, o.win, "value-panel-apply"));
    assert_eq!(pinned(cx, &o), None);
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn applying_to_a_deleted_row_fails_closed(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[7]");
    o.model(cx)
        .update(cx, |m, cx| assert!(m.delete_at(GridRow::Loaded(0), cx)));
    assert!(!panel(cx, &o).update(cx, |p, cx| p.apply(cx)));
    assert_eq!(
        label_of(cx, o.win, "value-panel-error").as_deref(),
        Some("This cell can no longer be edited")
    );
    assert_eq!(staged(cx, &o, 0, 4), None);
    assert!(o.model(cx).read_with(cx, |m, _| m.edits().is_deleted(0)));
}

/// The browse of `v` with three inserted rows whose note is r0, r1 and r2.
fn with_three_inserted(
    cx: &mut TestAppContext,
) -> (Opened, Entity<dbento_app::tab_model::TabModel>) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    for note in ["r0", "r1", "r2"] {
        let ix = m.update(cx, |m, cx| m.add_row(cx)).unwrap();
        assert!(
            m.update(cx, |m, cx| m.stage_text(GridRow::Inserted(ix), 3, note, cx)),
            "staged {note}"
        );
    }
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    (o, m)
}
fn inserted_notes(
    cx: &mut TestAppContext,
    m: &Entity<dbento_app::tab_model::TabModel>,
) -> Vec<Option<EditValue>> {
    m.read_with(cx, |m, _| {
        (0..m.edits().inserted())
            .map(|ix| m.edits().new_cell(ix, 3).cloned())
            .collect()
    })
}
fn text(s: &str) -> Option<EditValue> {
    Some(EditValue::Text(s.into()))
}

#[gpui_kit::test]
fn a_draft_on_an_inserted_row_follows_it_when_an_earlier_row_goes(cx: &mut TestAppContext) {
    let (o, m) = with_three_inserted(cx);
    select(cx, &o, 1, 3);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("r1"));
    type_draft(cx, &o, "NEW");
    assert!(
        m.update(cx, |m, cx| m.delete_at(GridRow::Inserted(0), cx)),
        "r0 removed"
    );
    assert!(
        panel(cx, &o).update(cx, |p, cx| p.apply(cx)),
        "applied to its own row"
    );
    assert_eq!(
        inserted_notes(cx, &m),
        vec![text("NEW"), text("r2")],
        "the draft's own row took the text"
    );
}

#[gpui_kit::test]
fn a_draft_on_an_inserted_row_undone_away_fails_closed(cx: &mut TestAppContext) {
    let (o, m) = with_three_inserted(cx);
    select(cx, &o, 2, 3);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("r2"));
    type_draft(cx, &o, "NEW");
    // Undo the note, then the row; adding a row again puts a new row at the same index.
    assert!(m.update(cx, |m, cx| m.undo(cx)), "undone");
    assert!(m.update(cx, |m, cx| m.undo(cx)), "undone");
    let ix = m.update(cx, |m, cx| m.add_row(cx)).unwrap();
    assert_eq!(ix, 2);
    assert!(
        !panel(cx, &o).update(cx, |p, cx| p.apply(cx)),
        "the draft's row is gone"
    );
    assert_eq!(
        label_of(cx, o.win, "value-panel-error").as_deref(),
        Some("This cell can no longer be edited")
    );
    assert_eq!(inserted_notes(cx, &m), vec![text("r0"), text("r1"), None]);
}

#[gpui_kit::test]
fn a_read_only_connection_shows_no_editor(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "read_only = true");
    select(cx, &o, 0, 4);
    assert!(draft(cx, &o).is_none());
    assert_eq!(
        label_of(cx, o.win, "value-panel-why").as_deref(),
        Some("read-only connection")
    );
    assert!(!present(cx, o.win, "value-panel-apply"));
    assert_eq!(
        shown_text(cx, &o).as_deref(),
        Some("[\n  1,\n  2\n]"),
        "the read-only pretty view"
    );
}

#[gpui_kit::test]
fn a_plain_result_says_to_open_the_table(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 4);
    assert!(draft(cx, &o).is_none());
    assert_eq!(
        label_of(cx, o.win, "value-panel-why").as_deref(),
        Some("Open the table to edit its values")
    );
}

#[gpui_kit::test]
fn a_large_text_has_no_editor(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 3, 3);
    assert!(draft(cx, &o).is_none());
    assert_eq!(
        label_of(cx, o.win, "value-panel-why").as_deref(),
        Some(TOO_LARGE_TO_EDIT)
    );
}

#[gpui_kit::test]
fn a_draft_kept_across_a_save_says_it_cannot_be_applied(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "other", cx)));
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[6]");
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, &m);
    assert_eq!(
        label_of(cx, o.win, "value-panel-why").as_deref(),
        Some("Saving changes: the draft is kept but cannot be applied")
    );
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[6]"));
    assert!(!panel(cx, &o).update(cx, |p, cx| p.apply(cx)));
    assert_eq!(staged(cx, &o, 0, 4), None);
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
}

#[gpui_kit::test]
fn format_changes_only_the_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 1);
    press(cx, &o, "value-panel-format");
    assert_eq!(draft_text(cx, &o).as_deref(), Some(DOC_PRETTY));
    assert!(
        present(cx, o.win, "value-panel-apply"),
        "a formatted draft differs"
    );
    assert!(nothing_staged(cx, &o));
    press(cx, &o, "value-panel-discard");
    settle(cx, &o);
    assert_eq!(draft_text(cx, &o).as_deref(), Some(DOC));
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn format_says_when_json_is_too_deep(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    type_draft(cx, &o, &deep);
    press(cx, &o, "value-panel-format");
    assert_eq!(
        label_of(cx, o.win, "value-panel-error").as_deref(),
        Some(TOO_DEEP_TO_FORMAT)
    );
    assert_eq!(draft_text(cx, &o), Some(deep));
}

#[gpui_kit::test]
fn discard_clears_a_stale_format_error_once_the_cursor_cell_is_gone(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, &format!("{}{}", "[".repeat(200), "]".repeat(200)));
    press(cx, &o, "value-panel-format");
    assert!(present(cx, o.win, "value-panel-error"), "format refused");
    // The changed draft holds the panel while the selection goes away under it.
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, _, cx| {
        table.update(cx, |t, cx| t.clear_selection(cx))
    })
    .unwrap();
    press(cx, &o, "value-panel-discard");
    settle(cx, &o);
    assert!(draft(cx, &o).is_none(), "the draft is dropped");
    assert!(
        !present(cx, o.win, "value-panel-error"),
        "the format error outlived its draft"
    );
}

/// With no cell selected, what ends the draft leaves nothing to show, not the value it was over.
#[gpui_kit::test]
fn a_draft_that_ends_without_a_cell_leaves_the_panel_empty(cx: &mut TestAppContext) {
    let text = |s: &str| EditValue::Text(s.into());
    let mut stale = Vec::new();
    for (ends, then) in [
        ("value-panel-apply", text("typed")),
        ("value-panel-discard", text("staged")),
        ("value-panel-set-null", EditValue::Null),
    ] {
        let o = browsing_v(cx, "");
        let m = o.model(cx);
        assert!(m.update(cx, |m, cx| m.stage_cell(0, 3, "staged", cx)));
        select(cx, &o, 0, 3);
        type_draft(cx, &o, "typed");
        let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
        table.update(cx, |t, cx| t.clear_selection(cx));
        cx.run_until_parked();
        assert!(pinned(cx, &o).is_some(), "{ends}: the draft stays");
        press(cx, &o, ends);
        settle(cx, &o);
        assert_eq!(staged(cx, &o, 0, 3), Some(then), "{ends}");
        assert!(draft(cx, &o).is_none(), "{ends}: no draft is left");
        if !present(cx, o.win, "value-panel-empty") {
            stale.push(ends);
        }
    }
    assert!(stale.is_empty(), "still shows a value after {stale:?}");
}

#[gpui_kit::test]
fn set_null_stages_null_even_on_a_large_value(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 3, 3);
    press(cx, &o, "value-panel-set-null");
    assert_eq!(staged(cx, &o, 3, 3), Some(EditValue::Null));
    select(cx, &o, 1, 3);
    assert!(!present(cx, o.win, "value-panel-set-null"), "already NULL");
}

#[gpui_kit::test]
fn set_null_drops_an_open_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[5]");
    press(cx, &o, "value-panel-set-null");
    assert_eq!(staged(cx, &o, 0, 4), Some(EditValue::Null));
    assert_eq!(pinned(cx, &o), None);
}

#[gpui_kit::test]
fn a_read_only_connection_offers_no_set_null_or_format(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "read_only = true");
    select(cx, &o, 0, 4);
    assert!(!present(cx, o.win, "value-panel-set-null"));
    assert!(!present(cx, o.win, "value-panel-format"));
}

#[gpui_kit::test]
fn set_null_is_not_offered_on_a_not_null_column(cx: &mut TestAppContext) {
    let o = launched(
        cx,
        "CREATE TABLE n(id INTEGER PRIMARY KEY, req TEXT NOT NULL, opt TEXT); \
         INSERT INTO n VALUES (1, 'a', 'b');",
        "",
    );
    o.open_relation(cx, "n", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.n\nORDER BY id ASC");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    select(cx, &o, 0, 2);
    assert!(present(cx, o.win, "value-panel-set-null"), "opt takes NULL");
    select(cx, &o, 0, 1);
    assert!(
        !present(cx, o.win, "value-panel-set-null"),
        "req is NOT NULL"
    );
    assert!(!panel(cx, &o).update(cx, |p, cx| p.set_null(cx)));
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn a_refused_format_leaves_a_valid_draft_appliable(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    type_draft(cx, &o, &deep);
    press(cx, &o, "value-panel-format");
    press(cx, &o, "value-panel-apply");
    assert_eq!(staged(cx, &o, 0, 4), text(&deep));
}

#[gpui_kit::test]
fn save_writes_the_whole_value_even_when_capped(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT zeroblob(5242880) AS b");
    o.idle(cx);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    select(cx, &o, 0, 0);
    assert_eq!(
        label_of(cx, o.win, "value-panel-count").as_deref(),
        Some("First 4.0 MiB of 5.0 MiB")
    );
    let out = o.files.path().join("value.bin");
    let (target, ws) = (out.clone(), o.fx.dir.path().to_path_buf());
    press(cx, &o, "value-panel-save-file");
    cx.simulate_new_path_selection(move |dir| {
        assert_eq!(dir, ws.as_path(), "the dialog opens in the workspace");
        Some(target)
    });
    wait_real(cx, "the file", |_| {
        std::fs::metadata(&out).is_ok_and(|m| m.len() == 5_242_880)
    });
    assert!(std::fs::read(&out).unwrap().iter().all(|b| *b == 0));
}

#[gpui_kit::test]
fn replace_from_file_refuses_a_file_over_the_cap_and_stages_a_small_one(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 3);
    assert!(
        !present(cx, o.win, "value-panel-replace-file"),
        "a text column"
    );
    select(cx, &o, 1, 2);
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.bin");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(REPLACE_FILE_CAP + 1)
        .unwrap();
    press(cx, &o, "value-panel-replace-file");
    cx.simulate_path_prompt_response(move |_| Some(vec![big]));
    wait_real(cx, "the refusal", |cx| {
        label_of(cx, o.win, "value-panel-error").is_some()
    });
    assert_eq!(
        label_of(cx, o.win, "value-panel-error").as_deref(),
        Some("The file is larger than 32.0 MiB")
    );
    assert!(nothing_staged(cx, &o));
    let small = dir.path().join("small.bin");
    std::fs::write(&small, [9u8, 8, 7]).unwrap();
    press(cx, &o, "value-panel-replace-file");
    cx.simulate_path_prompt_response(move |_| Some(vec![small]));
    wait_real(cx, "the staged bytes", |cx| staged(cx, &o, 1, 2).is_some());
    assert_eq!(staged(cx, &o, 1, 2), Some(EditValue::Bytes(vec![9, 8, 7])));
}

/// Text in a binary column can be typed over and replaced, so a draft holds the value here too.
#[gpui_kit::test]
fn a_replaced_value_without_a_cell_leaves_the_panel_empty(cx: &mut TestAppContext) {
    let sql = "CREATE TABLE v(id INTEGER PRIMARY KEY, pic BLOB); INSERT INTO v VALUES (1, 'plain')";
    let o = launched(cx, sql, "");
    o.open_relation(cx, "v", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.v\nORDER BY id ASC");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    select(cx, &o, 0, 1);
    type_draft(cx, &o, "typed");
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.clear_selection(cx));
    cx.run_until_parked();
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("small.bin");
    std::fs::write(&small, [9u8, 8, 7]).unwrap();
    press(cx, &o, "value-panel-replace-file");
    cx.simulate_path_prompt_response(move |_| Some(vec![small]));
    wait_real(cx, "the staged bytes", |cx| staged(cx, &o, 0, 1).is_some());
    assert_eq!(staged(cx, &o, 0, 1), Some(EditValue::Bytes(vec![9, 8, 7])));
    assert!(present(cx, o.win, "value-panel-empty"), "it shows no value");
}

#[gpui_kit::test]
fn a_late_replacement_file_stages_nothing_on_another_tab(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    support::exec(
        &o.fx,
        "CREATE TABLE w(id INTEGER PRIMARY KEY, a TEXT, b BLOB); \
         INSERT INTO w VALUES (1, 'x', x'01'), (2, 'y', x'02');",
    );
    select(cx, &o, 1, 2);
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("small.bin");
    std::fs::write(&small, [9u8, 8, 7]).unwrap();
    press(cx, &o, "value-panel-replace-file");
    // Both tabs are on their first run, so only the tab tells their cells apart.
    o.open_relation(cx, "w", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.w\nORDER BY id ASC");
    select(cx, &o, 1, 2);
    cx.simulate_path_prompt_response(move |_| Some(vec![small]));
    wait_real(cx, "the refusal", |cx| {
        label_of(cx, o.win, "value-panel-error").is_some()
    });
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn a_read_only_connection_still_saves_but_never_replaces(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "read_only = true");
    select(cx, &o, 1, 2);
    assert!(present(cx, o.win, "value-panel-save-file"));
    assert!(!present(cx, o.win, "value-panel-replace-file"));
}

#[gpui_kit::test]
fn save_follows_an_inserted_row_by_id_and_refuses_one_that_went(cx: &mut TestAppContext) {
    let (o, m) = with_three_inserted(cx);
    select(cx, &o, 1, 3);
    let out = o.files.path().join("value.txt");
    press(cx, &o, "value-panel-save-file");
    assert!(
        m.update(cx, |m, cx| m.delete_at(GridRow::Inserted(0), cx)),
        "r0 removed while the dialog is open"
    );
    let target = out.clone();
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the file", |_| out.exists());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "r1",
        "the row it was opened on"
    );
    select(cx, &o, 1, 3);
    let gone = o.files.path().join("gone.txt");
    press(cx, &o, "value-panel-save-file");
    assert!(
        m.update(cx, |m, cx| m.delete_at(GridRow::Inserted(1), cx)),
        "the shown row removed"
    );
    let target = gone.clone();
    cx.simulate_new_path_selection(move |_| Some(target));
    wait_real(cx, "the refusal", |cx| {
        label_of(cx, o.win, "value-panel-error").is_some()
    });
    assert_eq!(
        label_of(cx, o.win, "value-panel-error").as_deref(),
        Some("The result changed while choosing the file")
    );
    assert!(!gone.exists(), "nothing written");
}

/// Saves the shown value to `to` through the button and the dialog; the error line, None once
/// the notice says it was saved.
fn save_value(cx: &mut TestAppContext, o: &Opened, to: &std::path::Path) -> Option<String> {
    press(cx, o, "value-panel-save-file");
    let target = to.to_path_buf();
    cx.simulate_new_path_selection(move |_| Some(target));
    let mut error = None;
    wait_real(cx, "the save to end", |cx| {
        error = label_of(cx, o.win, "value-panel-error");
        error.is_some() || label_of(cx, o.win, "notice").is_some()
    });
    error
}

#[gpui_kit::test]
fn a_value_is_not_saved_over_the_open_database(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let db = o.fx.dir.path().join("data/app.db");
    let before = std::fs::read(&db).unwrap();
    assert_eq!(
        save_value(cx, &o, &db).as_deref(),
        Some("Could not save the file: app.db is a database file; choose another name")
    );
    assert_eq!(std::fs::read(&db).unwrap(), before, "the database is whole");
    assert_eq!(shown_text(cx, &o).as_deref(), Some("plain"), "still shown");
    // The line goes when the next save starts, by a notify of its own: a key press redraws less.
    let (count, _sub) = count_notifies(cx, &o);
    let p = panel(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        p.update(cx, |p, cx| p.save_to_file(w, cx));
    })
    .unwrap();
    cx.run_until_parked();
    assert!(count.get() > 0, "the panel is drawn again");
    assert_eq!(label_of(cx, o.win, "value-panel-error"), None);
    cx.simulate_new_path_selection(|_| None);
    // A name that can be written takes the value.
    let out = o.files.path().join("value.txt");
    assert_eq!(save_value(cx, &o, &out), None);
    assert_eq!(std::fs::read(&out).unwrap(), b"plain");
}

#[gpui_kit::test]
fn a_value_is_not_saved_over_an_open_databases_shared_memory(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("other.db");
    // Declared first, so it drops after the connection.
    let _hold = dbento_core::file_look::EngineHold::new();
    let c = rusqlite::Connection::open(&file).unwrap();
    c.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(a); INSERT INTO t VALUES (1)")
        .unwrap();
    let shm = dir.path().join("other.db-shm");
    assert!(shm.exists());
    assert_eq!(
        save_value(cx, &o, &shm).as_deref(),
        Some(
            "Could not save the file: other.db-shm belongs to the database other.db; choose \
             another name"
        )
    );
    c.execute_batch("INSERT INTO t VALUES (2)").unwrap();
    let rows = c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0));
    assert_eq!(rows, Ok(2));
}

#[gpui_kit::test]
fn a_value_replaces_an_ordinary_file_without_a_question(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let old = o.files.path().join("old.txt");
    std::fs::write(&old, "an old text, longer than the value").unwrap();
    assert_eq!(save_value(cx, &o, &old), None);
    assert_eq!(std::fs::read(&old).unwrap(), b"plain");
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_value_saved_through_a_link_keeps_the_link(cx: &mut TestAppContext) {
    let o = with_values(cx);
    select(cx, &o, 0, 3);
    let at = |n: &str| o.files.path().join(n);
    std::fs::write(at("real.txt"), "old").unwrap();
    std::os::unix::fs::symlink(at("real.txt"), at("link.txt")).unwrap();
    assert_eq!(save_value(cx, &o, &at("link.txt")), None);
    assert_eq!(std::fs::read(at("real.txt")).unwrap(), b"plain");
    assert!(
        std::fs::symlink_metadata(at("link.txt"))
            .unwrap()
            .is_symlink()
    );
}

#[gpui_kit::test]
fn a_replace_keeps_a_draft_begun_on_another_cell(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 1, 2);
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("small.bin");
    std::fs::write(&small, [9u8, 8, 7]).unwrap();
    press(cx, &o, "value-panel-replace-file");
    select(cx, &o, 0, 3);
    type_draft(cx, &o, "kept");
    cx.simulate_path_prompt_response(move |_| Some(vec![small]));
    wait_real(cx, "the staged bytes", |cx| staged(cx, &o, 1, 2).is_some());
    assert_eq!(
        draft_text(cx, &o).as_deref(),
        Some("kept"),
        "the other cell's draft stays"
    );
    assert!(pinned(cx, &o).is_some(), "still unapplied");
}

/// Closes or opens the value panel through the shell, as Ctrl+Shift+J does.
fn toggle(cx: &mut TestAppContext, o: &Opened) {
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    cx.run_until_parked();
}
const DROPPED: &str = "Unapplied draft dropped: the cell changed";

#[gpui_kit::test]
fn closing_and_reopening_the_panel_keeps_a_changed_draft_on_its_cell(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[1, 2, 3]");
    let before = draft(cx, &o).expect("a draft").entity_id();
    toggle(cx, &o);
    assert!(!present(cx, o.win, "value-panel"));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 1);
    // The cursor moves while the panel is closed; the draft still pins its own cell.
    select(cx, &o, 1, 3);
    toggle(cx, &o);
    settle(cx, &o);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[1, 2, 3]"));
    assert_eq!(
        draft(cx, &o).map(|e| e.entity_id()),
        Some(before),
        "the same editor came back"
    );
    assert_eq!(pinned(cx, &o), Some(AT_J0));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.showing()), Some(AT_J0));
    assert!(present(cx, o.win, "value-panel-dirty"));
    assert!(!present(cx, o.win, "value-panel-dropped"));
    assert!(nothing_staged(cx, &o), "parking staged nothing");
    press(cx, &o, "value-panel-apply");
    assert_eq!(staged(cx, &o, 0, 4), text("[1, 2, 3]"));
}

#[gpui_kit::test]
fn a_parked_draft_on_an_inserted_row_follows_it_when_an_earlier_row_goes(cx: &mut TestAppContext) {
    let (o, m) = with_three_inserted(cx);
    select(cx, &o, 1, 3);
    type_draft(cx, &o, "NEW");
    toggle(cx, &o);
    assert!(m.update(cx, |m, cx| m.delete_at(GridRow::Inserted(0), cx)));
    toggle(cx, &o);
    settle(cx, &o);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("NEW"));
    assert!(panel(cx, &o).update(cx, |p, cx| p.apply(cx)));
    assert_eq!(inserted_notes(cx, &m), vec![text("NEW"), text("r2")]);
}

#[gpui_kit::test]
fn a_new_run_while_parked_drops_the_draft_and_says_so(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[8]");
    toggle(cx, &o);
    // A run nobody was asked about, as after a commit: one the user starts asks first.
    let m = o.model(cx);
    m.update(cx, |m, cx| m.run("SELECT 'zz' AS n".into(), cx));
    o.idle(cx);
    toggle(cx, &o);
    settle(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "value-panel-dropped").as_deref(),
        Some(DROPPED)
    );
    assert_eq!(pinned(cx, &o), None);
    assert!(!present(cx, o.win, "value-panel-dirty"));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 0);
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn a_cell_staged_from_the_grid_while_parked_drops_the_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 3);
    type_draft(cx, &o, "mine");
    toggle(cx, &o);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 3, "grid", cx)));
    toggle(cx, &o);
    settle(cx, &o);
    assert_eq!(
        label_of(cx, o.win, "value-panel-dropped").as_deref(),
        Some(DROPPED)
    );
    assert_eq!(pinned(cx, &o), None);
    assert_eq!(
        draft_text(cx, &o).as_deref(),
        Some("grid"),
        "a fresh draft over the staged value"
    );
    assert_eq!(staged(cx, &o, 0, 3), text("grid"));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 0);
}

#[gpui_kit::test]
fn a_parked_draft_waits_out_a_save_and_comes_back(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "other", cx)));
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[6]");
    toggle(cx, &o);
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, &m);
    toggle(cx, &o);
    settle(cx, &o);
    assert_eq!(pinned(cx, &o), None, "no restore while saving");
    assert!(!present(cx, o.win, "value-panel-dropped"));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 1);
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
    settle(cx, &o);
    assert_eq!(pinned(cx, &o), Some(AT_J0));
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[6]"));
    assert_eq!(staged(cx, &o, 0, 4), None);
}

fn new_tab(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| s.new_tab(w, cx)))
        .unwrap();
    cx.run_until_parked();
}

fn active_id(cx: &mut TestAppContext, o: &Opened) -> gpui_kit::EntityId {
    o.shell.read_with(cx, |s, _| s.tab().unwrap().entity_id())
}

fn activate_id(cx: &mut TestAppContext, o: &Opened, id: gpui_kit::EntityId) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            let ix = s.tabs().iter().position(|t| t.entity_id() == id).unwrap();
            s.activate(ix, w, cx)
        })
    })
    .unwrap();
    settle(cx, o);
}

#[gpui_kit::test]
fn switching_tabs_and_back_keeps_a_changed_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[4]");
    let a = active_id(cx, &o);
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.drafts_for(a)),
        1,
        "a live draft counts"
    );
    new_tab(cx, &o);
    let b = active_id(cx, &o);
    assert!(present(cx, o.win, "value-panel-empty"));
    assert!(!present(cx, o.win, "value-panel-dirty"));
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| (
            p.drafts_for(a),
            p.drafts_for(b),
            p.drafts_total()
        )),
        (1, 0, 1)
    );
    activate_id(cx, &o, a);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[4]"));
    assert_eq!(pinned(cx, &o), Some(AT_J0));
    assert!(nothing_staged(cx, &o));
}

#[gpui_kit::test]
fn drop_tab_forgets_a_parked_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[5]");
    let a = active_id(cx, &o);
    new_tab(cx, &o);
    panel(cx, &o).update(cx, |p, _| p.drop_tab(a));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 0);
    activate_id(cx, &o, a);
    assert_eq!(pinned(cx, &o), None);
    assert_eq!(
        draft_text(cx, &o).as_deref(),
        Some("[1,2]"),
        "a fresh draft"
    );
    assert!(
        !present(cx, o.win, "value-panel-dropped"),
        "a forgotten draft says nothing"
    );
}

#[gpui_kit::test]
fn drop_all_forgets_live_and_parked_drafts(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[5]");
    new_tab(cx, &o);
    let a = o.shell.read_with(cx, |s, _| s.tabs()[0].entity_id());
    activate_id(cx, &o, a);
    assert_eq!(pinned(cx, &o), Some(AT_J0), "restored live");
    new_tab(cx, &o);
    activate_id(cx, &o, a);
    panel(cx, &o).update(cx, |p, cx| p.drop_all(cx));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 0);
    assert_eq!(pinned(cx, &o), None);
}

/// Asks to close tab `ix` and returns the question's detail once it is on screen.
fn ask_close_tab(cx: &mut TestAppContext, o: &Opened, ix: usize) -> Option<String> {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tab_at(ix, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    label_of(cx, o.win, "confirm-detail")
}
const TAB_DROPS: &str = "Closing the tab drops an unapplied value panel draft.";

#[gpui_kit::test]
fn closing_a_tab_with_only_a_draft_asks_and_drops_it(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[3]");
    toggle(cx, &o);
    assert_eq!(
        ask_close_tab(cx, &o, 0).as_deref(),
        Some(TAB_DROPS),
        "a parked draft asks"
    );
    click_id(cx, o.win, "discard-keep");
    toggle(cx, &o);
    settle(cx, &o);
    assert_eq!(
        ask_close_tab(cx, &o, 0).as_deref(),
        Some(TAB_DROPS),
        "a live draft asks"
    );
    click_id(cx, o.win, "discard-close");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 0);
    assert_eq!(
        panel(cx, &o).read_with(cx, |p, _| p.drafts_total()),
        0,
        "the closed tab's draft went"
    );
}

#[gpui_kit::test]
fn closing_other_tabs_counts_a_parked_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[2]");
    new_tab(cx, &o);
    let keep = o.shell.read_with(cx, |s, _| s.active().unwrap());
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tabs_except(Some(keep), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some(TAB_DROPS)
    );
    click_id(cx, o.win, "discard-close");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 0);
}

#[gpui_kit::test]
fn closing_the_window_with_only_a_parked_draft_asks(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[7]");
    toggle(cx, &o);
    let mut v = VisualTestContext::from_window(o.win, cx);
    assert!(!v.simulate_close(), "the question holds the window");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing Dbento drops an unapplied value panel draft.")
    );
}

#[gpui_kit::test]
fn switching_workspaces_with_only_a_draft_asks(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[9]");
    let other_ws = support::fixture("", "");
    let other = other_ws.dir.path().to_path_buf();
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(other, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-close"));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Switching workspaces drops an unapplied value panel draft.")
    );
    click_id(cx, o.win, "discard-keep");
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[9]"));
}

#[gpui_kit::test]
fn a_workspace_switch_leaves_no_phantom_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[1]");
    new_tab(cx, &o); // one parked draft, plus the active empty tab
    let shell = o.shell.clone();
    let first = support::fixture("", "");
    let to = first.dir.path().to_path_buf();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(to, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-close"));
    click_id(cx, o.win, "discard-close");
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 0);
    // Nothing is at risk now, so a second switch asks nothing.
    let second = support::fixture("", "");
    let to = second.dir.path().to_path_buf();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(to, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        !present(cx, o.win, "confirm-dialog"),
        "a phantom draft asked"
    );
}

#[gpui_kit::test]
fn closing_other_tabs_keeps_the_kept_tabs_draft(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[2]");
    let a = active_id(cx, &o);
    new_tab(cx, &o);
    activate_id(cx, &o, a);
    let keep = o.shell.read_with(cx, |s, _| s.active().unwrap());
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_tabs_except(Some(keep), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        !present(cx, o.win, "confirm-dialog"),
        "the closing tab holds nothing"
    );
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    settle(cx, &o);
    assert_eq!(pinned(cx, &o), Some(AT_J0));
    assert_eq!(draft_text(cx, &o).as_deref(), Some("[2]"));
    assert_eq!(panel(cx, &o).read_with(cx, |p, _| p.drafts_total()), 1);
}

fn result_pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}

#[gpui_kit::test]
fn the_results_toolbar_toggles_the_value_panel(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert!(
        !present(cx, o.win, "result-value-panel"),
        "no result, no toolbar, no button"
    );
    o.run(cx, "SELECT * FROM b");
    o.idle(cx);
    assert!(present(cx, o.win, "result-export"));
    assert!(present(cx, o.win, "result-value-panel"));
    assert_eq!(
        label_of(cx, o.win, "result-value-panel").as_deref(),
        Some(VALUE_PANEL_LABEL)
    );
    assert!(!result_pane(cx, &o).read_with(cx, |p, _| p.value_panel_open()));
    click_id(cx, o.win, "result-value-panel");
    assert!(o.shell.read_with(cx, |s, _| s.value_panel_open()));
    assert!(present(cx, o.win, "value-panel"));
    assert!(
        result_pane(cx, &o).read_with(cx, |p, _| p.value_panel_open()),
        "the button shows the dock's state"
    );
    click_id(cx, o.win, "result-value-panel");
    assert!(!o.shell.read_with(cx, |s, _| s.value_panel_open()));
    assert!(!present(cx, o.win, "value-panel"));
    assert!(!result_pane(cx, &o).read_with(cx, |p, _| p.value_panel_open()));
}

#[gpui_kit::test]
fn the_value_panel_button_takes_the_dock_from_the_inspector(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT * FROM b");
    o.idle(cx);
    click_id(cx, o.win, "inspector-toggle");
    let mirrors = |cx: &mut TestAppContext| {
        result_pane(cx, &o).read_with(cx, |p, _| (p.inspector_open(), p.value_panel_open()))
    };
    assert_eq!(mirrors(cx), (true, false));
    click_id(cx, o.win, "result-value-panel");
    assert_eq!(docks(cx, &o), [false, false, false, false, true]);
    assert_eq!(mirrors(cx), (false, true), "one dock at a time");
}

#[gpui_kit::test]
fn a_new_tab_starts_with_the_value_panel_mirror_set(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| s.new_tab(w, cx)))
        .unwrap();
    cx.run_until_parked();
    assert!(
        result_pane(cx, &o).read_with(cx, |p, _| p.value_panel_open()),
        "a new tab sees the open panel"
    );
}

#[test]
fn the_palette_and_the_button_share_the_label() {
    assert_eq!(PaletteCommand::ToggleValuePanel.label(), VALUE_PANEL_LABEL);
}

/// A changed draft stays on its cell while a filter puts another row in that cell's place.
#[gpui_kit::test]
fn a_filter_leaves_a_draft_and_no_other_row_takes_it(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    select(cx, &o, 0, 3);
    type_draft(cx, &o, "typed");
    assert!(m.update(cx, |m, cx| m.request_clear_browse(cx)));
    cx.run_until_parked();
    let dir = tempfile::tempdir().unwrap();
    for text in ["=2", "=3"] {
        narrow(cx, &m, 0, 0, text);
        assert_eq!(shown(cx, &o), 1, "{text}: row 1 is hidden");
        assert!(!present(cx, o.win, "confirm-detail"), "{text}");
        assert_eq!(draft_text(cx, &o).as_deref(), Some("typed"), "{text}");
        let to = dir.path().join(text);
        assert_eq!(save_value(cx, &o, &to), None, "{text}");
        let wrote = std::fs::read_to_string(&to).unwrap();
        assert_eq!(wrote, "typed", "{text}: no other row's value is saved");
    }
    for text in ["=2", "=3"] {
        narrow(cx, &m, 0, 0, text);
        assert!(!panel(cx, &o).update(cx, |p, cx| p.apply(cx)), "{text}");
        assert!(nothing_staged(cx, &o), "{text}");
    }
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    assert_eq!(draft_text(cx, &o).as_deref(), Some("typed"));
}

/// The panel keeps a changed text on its cell while the rows under it are sorted or added to, so
/// the file gets the text on show and never another row's.
#[gpui_kit::test]
fn a_changed_text_is_saved_as_shown_whatever_moved_its_row(cx: &mut TestAppContext) {
    type Moves = fn(&mut TabModel, &mut Context<TabModel>);
    let sorted: Moves = |m, cx| assert!(m.sort_loaded(0, 0, Some(true), cx));
    let ways: [(&str, Moves); 4] = [
        ("nothing moved", |_, _| ()),
        ("sorted", sorted),
        ("sort cleared", |m, cx| {
            assert!(m.sort_loaded(0, 0, Some(true), cx));
            assert!(m.sort_loaded(0, 0, None, cx));
        }),
        ("a row arrived above", |m, cx| {
            assert!(m.sort_loaded(0, 0, Some(true), cx));
            arrive(
                m,
                "SELECT 9 AS id, '' AS doc, x'' AS pic, 'late' AS note, '' AS j",
            );
        }),
    ];
    let mut wrote = Vec::new();
    for (way, moves) in ways {
        let o = browsing_v(cx, "");
        let m = o.model(cx);
        select(cx, &o, 0, 3);
        type_draft(cx, &o, "typed");
        assert!(m.update(cx, |m, cx| m.request_clear_browse(cx)));
        cx.run_until_parked();
        m.update(cx, |m, cx| {
            moves(m, cx);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(draft_text(cx, &o).as_deref(), Some("typed"), "{way}");
        let to = o.files.path().join("value.txt");
        let error = save_value(cx, &o, &to);
        wrote.push((way, error, std::fs::read_to_string(&to).ok()));
        assert!(!panel(cx, &o).update(cx, |p, cx| p.apply(cx)), "{way}");
        assert!(!panel(cx, &o).update(cx, |p, cx| p.set_null(cx)), "{way}");
        assert!(nothing_staged(cx, &o), "{way}");
    }
    let shown = ways.map(|(way, _)| (way, None, Some("typed".to_owned())));
    assert_eq!(wrote, shown);
}

/// Types a letter after the draft's text, or takes the last one back.
fn at_the_end(cx: &mut TestAppContext, o: &Opened, letter: Option<&str>) {
    let editor = draft(cx, o).expect("a draft editor");
    cx.update_window(o.win, |_, w, cx| {
        editor.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    cx.simulate_keystrokes(o.win, "secondary-end");
    match letter {
        Some(letter) => cx.simulate_input(o.win, letter),
        None => cx.simulate_keystrokes(o.win, "backspace"),
    }
    cx.run_until_parked();
}

/// Taking a change back is a step while typing, so the panel stays on its cell, saves that cell's
/// text and takes the next letter.
#[gpui_kit::test]
fn a_text_taken_back_after_its_row_moved_stays_and_is_saved(cx: &mut TestAppContext) {
    let first = CursorCell { col: 3, ..AT_J0 };
    for sorts in [true, false] {
        for undo in [false, true] {
            let what = format!("sorts: {sorts}, undo: {undo}");
            let o = browsing_v(cx, "");
            let m = o.model(cx);
            select(cx, &o, 0, 3);
            type_draft(cx, &o, "typed");
            assert!(m.update(cx, |m, cx| m.request_clear_browse(cx)));
            cx.run_until_parked();
            if sorts {
                assert!(m.update(cx, |m, cx| m.sort_loaded(0, 0, Some(true), cx)));
            } else {
                narrow(cx, &m, 0, 0, "=3");
            }
            select(cx, &o, 0, 3);
            if undo {
                let editor = draft(cx, &o).unwrap();
                cx.update_window(o.win, |_, w, cx| {
                    editor.read(cx).focus_handle(cx).focus(w, cx);
                })
                .unwrap();
                // Undo may take the typing back in more than one step.
                for _ in 0.."typed".len() {
                    if pinned(cx, &o).is_some() {
                        cx.simulate_keystrokes(o.win, "secondary-z");
                        cx.run_until_parked();
                    }
                }
            } else {
                type_draft(cx, &o, "plain");
            }
            assert_eq!(pinned(cx, &o), None, "{what}: as it was");
            assert_eq!(draft_text(cx, &o).as_deref(), Some("plain"), "{what}");
            at_the_end(cx, &o, Some("X"));
            assert_eq!(draft_text(cx, &o).as_deref(), Some("plainX"), "{what}");
            assert_eq!(pinned(cx, &o), Some(first), "{what}: the same cell");
            at_the_end(cx, &o, None);
            assert_eq!(pinned(cx, &o), None, "{what}: as it was again");
            let to = o.files.path().join("value.txt");
            assert_eq!(save_value(cx, &o, &to), None, "{what}");
            assert_eq!(std::fs::read_to_string(&to).unwrap(), "plain", "{what}");
        }
    }
}

#[gpui_kit::test]
fn a_change_taken_back_while_the_cursor_is_elsewhere_loses_no_letter(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    select(cx, &o, 0, 3);
    type_draft(cx, &o, "plainX");
    select(cx, &o, 2, 3);
    at_the_end(cx, &o, None);
    assert_eq!(draft_text(cx, &o).as_deref(), Some("plain"));
    at_the_end(cx, &o, Some("Y"));
    assert_eq!(draft_text(cx, &o).as_deref(), Some("plainY"));
    assert!(panel(cx, &o).update(cx, |p, cx| p.apply(cx)));
    let typed = Some(EditValue::Text("plainY".into()));
    assert_eq!(staged(cx, &o, 0, 3), typed, "on its own row");
    assert_eq!(staged(cx, &o, 2, 3), None);
}

/// Line endings and hidden characters reach the file as the cell stores them.
#[gpui_kit::test]
fn a_draft_without_a_change_is_saved_byte_for_byte(cx: &mut TestAppContext) {
    let stored = "a\r\nb\u{202e}";
    for sorts in [false, true] {
        let o = browsing_v(cx, "");
        let m = o.model(cx);
        select(cx, &o, 2, 3);
        let to = o.files.path().join("value.txt");
        assert!(draft(cx, &o).is_some(), "it is edited as text");
        assert_eq!(save_value(cx, &o, &to), None);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), stored, "untouched");
        at_the_end(cx, &o, Some("X"));
        if sorts {
            assert!(m.update(cx, |m, cx| m.request_clear_browse(cx)));
            cx.run_until_parked();
            assert!(m.update(cx, |m, cx| m.sort_loaded(0, 0, Some(true), cx)));
            cx.run_until_parked();
        }
        at_the_end(cx, &o, None);
        assert_eq!(pinned(cx, &o), None, "sorts: {sorts}");
        let to = o.files.path().join("again.txt");
        press(cx, &o, "value-panel-save-file");
        let target = to.clone();
        cx.simulate_new_path_selection(move |_| Some(target));
        wait_real(cx, "the file", |_| to.exists());
        let wrote = std::fs::read_to_string(&to).unwrap();
        assert_eq!(wrote, stored, "sorts: {sorts}: typed and taken back");
    }
}

/// Format works on the text alone, so the sorted rows do not reach it.
#[gpui_kit::test]
fn a_changed_json_is_formatted_and_saved_after_a_sort(cx: &mut TestAppContext) {
    let o = browsing_v(cx, "");
    let m = o.model(cx);
    select(cx, &o, 0, 4);
    type_draft(cx, &o, "[7]");
    assert!(m.update(cx, |m, cx| m.request_clear_browse(cx)));
    cx.run_until_parked();
    assert!(m.update(cx, |m, cx| m.sort_loaded(0, 0, Some(true), cx)));
    cx.run_until_parked();
    press(cx, &o, "value-panel-format");
    let shown = draft_text(cx, &o).unwrap();
    assert_eq!(shown, "[\n  7\n]");
    let to = o.files.path().join("value.json");
    assert_eq!(save_value(cx, &o, &to), None);
    assert_eq!(std::fs::read_to_string(&to).unwrap(), shown);
}
