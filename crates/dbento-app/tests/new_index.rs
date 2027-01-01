//! The New index dialog: its statement, its reasons, its keys and its hand-over.
use std::time::Duration;

use crate::scroll_layout::{bounds, wheel};
use crate::support::{
    Opened, click_id, files_changed, hover, label_of, launched, opened, present, rewrite, tab_sql,
    wait_real,
};
use dbento_app::catalog::{CatalogData, CatalogQuery, CatalogReply};
use dbento_core::{ColumnMeta, RelationRef};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, ElementId, Focusable as _, InputEvent as _, MouseButton, MouseDownEvent,
    MouseUpEvent, Role, TestAppContext, point, px, size,
};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, \"odd col\" TEXT);";

fn open_on(cx: &mut TestAppContext, o: &Opened, conn: &str, schema: &str) {
    let (shell, rel) = (o.shell.clone(), RelationRef::new(schema, "t"));
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.new_index(conn, rel, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
/// The dialog on `lite`'s table `t` with its columns loaded.
fn form(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    open_on(cx, &o, "lite", "main");
    ready(cx, &o);
    o
}
fn ready(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the columns", |cx| {
        present(cx, o.win, "new-index-dialog") && !present(cx, o.win, "new-index-state")
    });
}
fn press(cx: &mut TestAppContext, o: &Opened, keys: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(keys, cx))
        .unwrap();
    cx.run_until_parked();
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
fn pick(cx: &mut TestAppContext, o: &Opened, row: usize, column: usize) {
    click_id(cx, o.win, ("new-index-column", row));
    click_id(cx, o.win, ("new-index-pick", column));
}
fn preview(cx: &mut TestAppContext, o: &Opened) -> String {
    label_of(cx, o.win, "new-index-preview").unwrap_or_default()
}
fn focused(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) -> bool {
    let id = id.into();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).focused() == Some(true)
    })
    .unwrap()
}
fn tabs(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.shell.read_with(cx, |s, _| s.tabs().len())
}
fn made(o: &Opened) -> bool {
    o.fx.count("SELECT count(*) FROM sqlite_master WHERE name = 'ix'") == 1
}

#[gpui_kit::test]
fn the_form_writes_the_statement_and_run_runs_it(cx: &mut TestAppContext) {
    let o = form(cx, "");
    assert_eq!(preview(cx, &o), "Give the index a name");
    type_text(cx, &o, "ix");
    assert_eq!(preview(cx, &o), "Pick a column");
    pick(cx, &o, 0, 2);
    assert_eq!(preview(cx, &o), "CREATE INDEX main.ix ON t (`odd col`)");
    click_id(cx, o.win, "new-index-add");
    pick(cx, &o, 1, 1);
    click_id(cx, o.win, ("new-index-desc", 1usize));
    click_id(cx, o.win, "new-index-unique");
    let sql = "CREATE UNIQUE INDEX main.ix ON t (`odd col`, name DESC)";
    assert_eq!(preview(cx, &o), sql);
    assert!(
        !present(cx, o.win, "new-index-method"),
        "SQLite has one kind"
    );
    click_id(cx, o.win, "new-index-run");
    wait_real(cx, "the index", |_| made(&o));
    assert!(!present(cx, o.win, "new-index-dialog"));
    assert_eq!((tabs(cx, &o), tab_sql(cx, &o)), (1, sql.to_owned()));
}

#[gpui_kit::test]
fn open_in_tab_does_not_run(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-open");
    assert_eq!(tab_sql(cx, &o), "CREATE INDEX main.ix ON t (id)");
    assert!(!present(cx, o.win, "new-index-dialog"));
    let model = o.model(cx);
    assert!(model.read_with(cx, |m, _| m.results().is_empty()));
    assert!(!made(&o));
}

#[gpui_kit::test]
fn a_blocked_form_hands_nothing_over(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    for id in ["new-index-run", "new-index-open"] {
        click_id(cx, o.win, id);
        assert_eq!(tabs(cx, &o), 0, "{id}");
        assert!(present(cx, o.win, "new-index-dialog"));
    }
    press(cx, &o, "secondary-enter");
    assert_eq!(tabs(cx, &o), 0);
}

#[gpui_kit::test]
fn enter_in_the_name_does_not_run_and_ctrl_enter_does(cx: &mut TestAppContext) {
    let o = form(cx, "");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    type_text(cx, &o, "ix");
    press(cx, &o, "enter");
    assert!(present(cx, o.win, "new-index-dialog"));
    assert_eq!(tabs(cx, &o), 0);
    press(cx, &o, "secondary-enter");
    wait_real(cx, "the index", |_| made(&o));
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn ctrl_enter_works_from_a_button_too(cx: &mut TestAppContext) {
    let o = form(cx, "");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    type_text(cx, &o, "ix");
    press(cx, &o, "tab");
    assert!(focused(cx, &o, ("new-index-column", 0usize)));
    press(cx, &o, "secondary-enter");
    wait_real(cx, "the index", |_| made(&o));
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn a_second_submit_finds_nothing(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        let dialog = shell.read(cx).new_index_dialog().expect("it is open");
        dialog.update(cx, |d, cx| {
            d.submit(true, w, cx);
            d.submit(true, w, cx);
        });
    })
    .unwrap();
    wait_real(cx, "the index", |_| made(&o));
    o.idle(cx);
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn focus_follows_the_rows(cx: &mut TestAppContext) {
    let o = form(cx, "");
    assert!(focused(cx, &o, "new-index-name"));
    press(cx, &o, "tab");
    assert!(focused(cx, &o, ("new-index-column", 0usize)));
    click_id(cx, o.win, "new-index-add");
    assert!(focused(cx, &o, ("new-index-column", 1usize)), "a new row");
    click_id(cx, o.win, "new-index-add");
    click_id(cx, o.win, ("new-index-remove", 1usize));
    assert!(
        focused(cx, &o, ("new-index-column", 1usize)),
        "the next row"
    );
    click_id(cx, o.win, ("new-index-remove", 1usize));
    assert!(
        focused(cx, &o, ("new-index-column", 0usize)),
        "the row before"
    );
    // Column, order and remove of row 0, then row 1's column.
    click_id(cx, o.win, "new-index-add");
    click_id(cx, o.win, "new-index-name");
    for _ in 0..4 {
        press(cx, &o, "tab");
    }
    assert!(focused(cx, &o, ("new-index-column", 1usize)));
}

#[gpui_kit::test]
fn escape_closes_and_a_click_outside_does_not(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    cx.update_window(o.win, |_, w, cx| {
        let position = point(px(8.), px(300.));
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Default::default(),
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(preview(cx, &o), "Pick a column", "the name is still there");
    press(cx, &o, "escape");
    wait_real(cx, "the close", |cx| {
        !present(cx, o.win, "new-index-dialog")
    });
}

#[gpui_kit::test]
fn a_refused_hand_over_keeps_the_form_and_says_why(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    click_id(cx, o.win, "new-index-run");
    assert_eq!(
        label_of(cx, o.win, "new-index-refused").as_deref(),
        Some("lite is now read-only, so nothing was opened.")
    );
    assert_eq!(preview(cx, &o), "CREATE INDEX main.ix ON t (id)");
    assert_eq!(tabs(cx, &o), 0);
}

#[gpui_kit::test]
fn a_refresh_while_the_columns_load_does_not_strand_the_form(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    let (shell, rel) = (o.shell.clone(), RelationRef::new("main", "t"));
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.new_index("lite", rel, w, cx);
            let sidebar = s.sidebar().cloned().unwrap();
            sidebar.update(cx, |s, cx| s.refresh_quietly("lite", cx));
        })
    })
    .unwrap();
    ready(cx, &o);
}

#[gpui_kit::test]
fn a_later_refresh_does_not_empty_the_form(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    let sidebar = o.shell.read_with(cx, |s, _| s.sidebar().cloned().unwrap());
    sidebar.update(cx, |s, cx| s.refresh_connection("lite", cx));
    assert!(!present(cx, o.win, "new-index-state"));
    assert_eq!(preview(cx, &o), "CREATE INDEX main.ix ON t (id)");
}

#[gpui_kit::test]
fn a_connection_that_cannot_take_it_gets_a_notice(cx: &mut TestAppContext) {
    let o = launched(cx, T, "read_only = true");
    open_on(cx, &o, "lite", "main");
    assert!(!present(cx, o.win, "new-index-dialog"));
    assert!(label_of(cx, o.win, "notice").is_some_and(|t| t.contains("lite is read-only")));
}

#[gpui_kit::test]
fn hidden_characters_show_in_the_preview(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "i\u{202e}x");
    pick(cx, &o, 0, 0);
    let shown = preview(cx, &o);
    assert!(
        !shown.contains('\u{202e}') && shown.contains("202"),
        "{shown}"
    );
}

#[gpui_kit::test]
fn other_engines_and_missing_connections_get_a_notice(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    let duck = "[connections.duck]\nengine = \"duckdb\"\npath = \"data/d.duckdb\"\n";
    rewrite(&o.fx, "", duck);
    files_changed(cx, &o);
    for (conn, says) in [
        ("duck", "New index works on Postgres and SQLite so far"),
        ("gone", "gone is no longer in this workspace"),
    ] {
        open_on(cx, &o, conn, "main");
        assert!(!present(cx, o.win, "new-index-dialog"), "{conn}");
        let notice = label_of(cx, o.win, "notice").unwrap_or_default();
        assert!(notice.contains(says), "{conn}: {notice}");
    }
}

#[gpui_kit::test]
fn an_open_dialog_is_kept(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    open_on(cx, &o, "lite", "main");
    assert_eq!(preview(cx, &o), "Pick a column", "the name is still there");
}

#[gpui_kit::test]
fn a_name_with_outer_spaces_warns_and_still_runs(cx: &mut TestAppContext) {
    let o = form(cx, "");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    type_text(cx, &o, "ix");
    assert!(!present(cx, o.win, "new-index-warning"));
    type_text(cx, &o, " ");
    assert_eq!(
        label_of(cx, o.win, "new-index-warning").as_deref(),
        Some("This name starts or ends with a space")
    );
    assert_eq!(preview(cx, &o), "CREATE INDEX main.\"ix \" ON t (id)");
    click_id(cx, o.win, "new-index-open");
    assert_eq!(tabs(cx, &o), 1);
}

/// Answers `nopg`'s column load for `public.t`, which no server ever will.
fn pg_columns(cx: &mut TestAppContext, o: &Opened) {
    let sidebar = o.shell.read_with(cx, |s, _| s.sidebar().cloned().unwrap());
    sidebar.update(cx, |s, cx| {
        let reply = CatalogReply {
            generation: s.tree().generation(),
            query: CatalogQuery::Columns {
                rel: RelationRef::new("public", "t"),
            },
            result: Ok(CatalogData::Columns(vec![
                ColumnMeta::new("qty", "integer", true, None, None),
                ColumnMeta::new("note", "text", true, None, None),
            ])),
        };
        s.apply_replies("nopg", vec![reply], cx);
    });
    ready(cx, o);
}
fn pg_form(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, "", "");
    open_on(cx, &o, "nopg", "public");
    pg_columns(cx, &o);
    o
}
#[gpui_kit::test]
fn postgres_methods_turn_off_what_they_cannot_do(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, ("new-index-desc", 0usize));
    click_id(cx, o.win, "new-index-unique");
    assert_eq!(
        preview(cx, &o),
        "CREATE UNIQUE INDEX ix ON public.t (qty DESC)"
    );
    assert!(!present(cx, o.win, "new-index-method-note"));
    click_id(cx, o.win, "new-index-method-hash");
    let hash = "CREATE INDEX ix ON public.t USING hash (qty)";
    assert_eq!(preview(cx, &o), hash, "unique and DESC are cleared");
    assert!(!present(cx, o.win, ("new-index-order", 0usize)));
    assert_eq!(
        label_of(cx, o.win, "new-index-method-note").as_deref(),
        Some("A hash index takes one column, and cannot be unique or sorted.")
    );
    click_id(cx, o.win, "new-index-unique");
    click_id(cx, o.win, "new-index-add");
    assert_eq!(preview(cx, &o), hash, "neither does anything");
    click_id(cx, o.win, "new-index-method-gin");
    assert_eq!(
        label_of(cx, o.win, "new-index-method-note").as_deref(),
        Some("A gin index cannot be unique or sorted.")
    );
    click_id(cx, o.win, "new-index-method-btree");
    click_id(cx, o.win, "new-index-concurrently");
    assert_eq!(
        preview(cx, &o),
        "CREATE INDEX CONCURRENTLY ix ON public.t (qty)"
    );
}

#[gpui_kit::test]
fn manual_mode_says_so_and_turns_concurrently_off(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    rewrite(&o.fx, "", "transaction_mode = \"manual\"");
    files_changed(cx, &o);
    open_on(cx, &o, "nopg", "public");
    pg_columns(cx, &o);
    assert!(present(cx, o.win, "new-index-manual"));
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-concurrently");
    assert_eq!(preview(cx, &o), "CREATE INDEX ix ON public.t (qty)");
    assert!(
        label_of(cx, o.win, "new-index-concurrently-note")
            .is_some_and(|t| t.starts_with("Not available in manual transaction mode"))
    );
}

#[gpui_kit::test]
fn a_failed_column_load_shows_and_retries(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    open_on(cx, &o, "nopg", "public");
    wait_real(cx, "the failure", |cx| {
        present(cx, o.win, "new-index-retry")
    });
    type_text(cx, &o, "ix");
    click_id(cx, o.win, "new-index-run");
    assert_eq!(tabs(cx, &o), 0);
    click_id(cx, o.win, "new-index-retry");
    pg_columns(cx, &o);
    pick(cx, &o, 0, 1);
    assert_eq!(preview(cx, &o), "CREATE INDEX ix ON public.t (note)");
}

#[gpui_kit::test]
fn manual_mode_is_named_on_sqlite_too(cx: &mut TestAppContext) {
    let o = form(cx, "transaction_mode = \"manual\"");
    assert!(present(cx, o.win, "new-index-manual"));
    assert!(!present(cx, o.win, "new-index-concurrently"));
}

#[gpui_kit::test]
fn the_postgres_controls_carry_roles(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    click_id(cx, o.win, "new-index-method-hash");
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        for id in [
            "new-index-method-btree",
            "new-index-method-note",
            "new-index-concurrently",
            "new-index-concurrently-note",
        ] {
            let role = w.find(id).role();
            assert!(
                role.is_some_and(|r| r != Role::GenericContainer),
                "{id}: {role:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_short_window_keeps_the_footer_in_view(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    for _ in 0..3 {
        click_id(cx, o.win, "new-index-add");
    }
    cx.simulate_window_resize(o.win, size(px(900.), px(480.)));
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        for id in ["new-index-close", "new-index-open", "new-index-run"] {
            let b = w.find(id).bounds();
            assert!(b.bottom() <= px(480.), "{id} ends at {b:?}");
        }
        let body = w.find("new-index-body").bounds();
        assert!(body.size.height > px(60.), "{body:?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn nothing_is_cut_at_the_side_in_the_smallest_window(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    click_id(cx, o.win, "new-index-add");
    let (width, height) = dbento_app::app::MIN_WINDOW;
    cx.simulate_window_resize(o.win, size(px(width), px(height)));
    let edge = bounds(cx, o.win, "new-index-name").right();
    assert!(edge < bounds(cx, o.win, "new-index-body").right());
    for id in [
        ("new-index-order", 0usize).into(),
        ("new-index-remove", 0usize).into(),
        "new-index-method".into(),
        ElementId::from("new-index-preview"),
    ] {
        let right = bounds(cx, o.win, id.clone()).right();
        assert!(right <= edge, "{id:?} ends at {right:?}, past {edge:?}");
    }
}

#[gpui_kit::test]
fn a_checkbox_is_no_wider_than_its_label(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    for id in ["new-index-unique", "new-index-concurrently"] {
        let width = bounds(cx, o.win, id).size.width;
        assert!(width < px(160.), "{id} is {width:?} wide");
    }
}

/// Whether row `n`'s column button lies wholly inside the visible part of the form.
fn row_in_view(cx: &mut TestAppContext, o: &Opened, n: usize) -> bool {
    let row = bounds(cx, o.win, ("new-index-column", n));
    let body = bounds(cx, o.win, "new-index-body");
    row.top() >= body.top() && row.bottom() <= body.bottom()
}

#[gpui_kit::test]
fn a_new_row_scrolls_into_view_in_a_short_window(cx: &mut TestAppContext) {
    let o = form(cx, "");
    for _ in 0..9 {
        click_id(cx, o.win, "new-index-add");
    }
    cx.simulate_window_resize(o.win, size(px(900.), px(480.)));
    assert!(!row_in_view(cx, &o, 9), "the window is short enough");
    press(cx, &o, "tab");
    press(cx, &o, "tab");
    press(cx, &o, "tab");
    press(cx, &o, "enter");
    assert!(
        focused(cx, &o, ("new-index-column", 10usize)),
        "the add button took Enter"
    );
    assert!(row_in_view(cx, &o, 10));
}

#[gpui_kit::test]
fn the_row_that_takes_focus_scrolls_into_view(cx: &mut TestAppContext) {
    // The Postgres form has enough below its rows to scroll the last one to the top.
    let o = pg_form(cx);
    for _ in 0..5 {
        click_id(cx, o.win, "new-index-add");
    }
    cx.simulate_window_resize(o.win, size(px(900.), px(480.)));
    // The last row goes to the top edge, which hides the one before it.
    let down = bounds(cx, o.win, ("new-index-remove", 5usize)).top()
        - bounds(cx, o.win, "new-index-body").top();
    wheel(cx, o.win, "new-index-body", 0., -f32::from(down));
    assert!(!row_in_view(cx, &o, 4), "the row before is hidden");
    click_id(cx, o.win, ("new-index-remove", 5usize));
    assert!(focused(cx, &o, ("new-index-column", 4usize)));
    assert!(row_in_view(cx, &o, 4));
}

#[gpui_kit::test]
fn a_long_column_name_is_cut_and_stays_readable(cx: &mut TestAppContext) {
    let long = "a_column_name_that_is_far_too_long_for_its_button_in_the_form";
    let o = launched(cx, &format!("CREATE TABLE t({long} TEXT);"), "");
    open_on(cx, &o, "lite", "main");
    ready(cx, &o);
    pick(cx, &o, 0, 0);
    // Narrower than the app allows, since the test font leaves more room than the real one.
    let narrow = size(px(400.), px(dbento_app::app::MIN_WINDOW.1));
    for window in [None, Some(narrow)] {
        if let Some(window) = window {
            cx.simulate_window_resize(o.win, window);
        }
        let (button, order) = (
            bounds(cx, o.win, ("new-index-column", 0usize)),
            bounds(cx, o.win, ("new-index-order", 0usize)),
        );
        assert!(
            button.right() <= order.left(),
            "{window:?}: {button:?} {order:?}"
        );
    }
    assert_eq!(
        label_of(cx, o.win, ("new-index-column", 0usize)).as_deref(),
        Some(long)
    );
    hover(cx, o.win, ("new-index-column", 0usize));
    // Tooltips show after a hover delay.
    cx.executor().advance_clock(Duration::from_secs(2));
    assert_eq!(
        label_of(cx, o.win, "new-index-column-tip").as_deref(),
        Some(long)
    );
}

#[gpui_kit::test]
fn retry_leaves_focus_in_the_dialog(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    open_on(cx, &o, "nopg", "public");
    wait_real(cx, "the failure", |cx| {
        present(cx, o.win, "new-index-retry")
    });
    assert!(
        label_of(cx, o.win, "new-index-state").is_some_and(|t| t != "Loading columns..."),
        "the reason is shown"
    );
    click_id(cx, o.win, "new-index-retry");
    assert!(focused(cx, &o, "new-index-name"));
    press(cx, &o, "escape");
    wait_real(cx, "the close", |cx| {
        !present(cx, o.win, "new-index-dialog")
    });
}

#[gpui_kit::test]
fn retry_asks_for_the_columns_again(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    open_on(cx, &o, "nopg", "public");
    wait_real(cx, "the failure", |cx| {
        present(cx, o.win, "new-index-retry")
    });
    let (shell, rel) = (o.shell.clone(), RelationRef::new("public", "t"));
    let failed = |cx: &gpui_kit::App| {
        let sidebar = shell.read(cx).sidebar().unwrap().read(cx);
        sidebar.tree().columns_error("nopg", &rel).is_some()
    };
    // Read in the click's own update, before a second failure can arrive.
    let (before, after) = cx
        .update_window(o.win, |_, w, cx| {
            let before = failed(cx);
            w.click("new-index-retry", cx);
            (before, failed(cx))
        })
        .unwrap();
    assert!(before && !after, "{before} {after}");
}

#[gpui_kit::test]
fn a_one_column_method_keeps_the_rows_and_blocks_until_one_is_left(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-add");
    pick(cx, &o, 1, 1);
    click_id(cx, o.win, "new-index-method-hash");
    assert_eq!(preview(cx, &o), "This index method takes one column");
    for (n, name) in ["qty", "note"].into_iter().enumerate() {
        let label = label_of(cx, o.win, ("new-index-column", n));
        assert_eq!(label.as_deref(), Some(name));
    }
    click_id(cx, o.win, "new-index-run");
    assert_eq!(tabs(cx, &o), 0);
    click_id(cx, o.win, ("new-index-remove", 0usize));
    assert_eq!(
        preview(cx, &o),
        "CREATE INDEX ix ON public.t USING hash (note)"
    );
    click_id(cx, o.win, "new-index-open");
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn the_add_button_says_why_it_is_off(cx: &mut TestAppContext) {
    let o = pg_form(cx);
    let why = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.find("new-index-add").description().map(str::to_owned)
        })
        .unwrap()
    };
    assert_eq!(why(cx), None);
    click_id(cx, o.win, "new-index-method-hash");
    assert_eq!(
        why(cx).as_deref(),
        Some("A hash index takes only one column")
    );
}

#[gpui_kit::test]
fn two_calls_in_one_update_open_one_dialog(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            for _ in 0..2 {
                s.new_index("lite", RelationRef::new("main", "t"), w, cx);
            }
        });
    })
    .unwrap();
    cx.run_until_parked();
    ready(cx, &o);
    press(cx, &o, "escape");
    wait_real(cx, "the close", |cx| {
        !present(cx, o.win, "new-index-dialog")
    });
}

#[gpui_kit::test]
fn the_run_keys_follow_the_users_keymap(cx: &mut TestAppContext) {
    let o = form(cx, "");
    let keymap = o.files.path().join("keymap.json");
    std::fs::write(keymap, r#"{"index.run": ["f8"]}"#).unwrap();
    cx.update(dbento_app::keymap::reload);
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    press(cx, &o, "secondary-enter");
    assert_eq!(tabs(cx, &o), 0, "the default is unbound");
    press(cx, &o, "f8");
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn the_run_keys_work_after_a_click_on_plain_text(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-left-out");
    press(cx, &o, "secondary-enter");
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn a_refusal_shows_in_a_short_window(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    cx.simulate_window_resize(o.win, size(px(900.), px(480.)));
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    click_id(cx, o.win, "new-index-run");
    let (why, close) = (
        bounds(cx, o.win, "new-index-refused"),
        bounds(cx, o.win, "new-index-close"),
    );
    assert!(why.bottom() <= close.top(), "{why:?} above {close:?}");
    assert!(close.bottom() <= px(480.), "{close:?}");
}

/// Whether the shown tab's SQL editor has focus.
fn editor_focused(cx: &mut TestAppContext, o: &Opened) -> bool {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        let editor = shell.read(cx).tab().unwrap().read(cx).editor().clone();
        editor.read(cx).focus_handle(cx).is_focused(w)
    })
    .unwrap()
}

#[gpui_kit::test]
fn closing_gives_focus_back_and_the_dialog_opens_again(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert!(editor_focused(cx, &o), "the tab starts with focus");
    for key in ["escape", "new-index-close"] {
        open_on(cx, &o, "lite", "main");
        ready(cx, &o);
        assert_eq!(preview(cx, &o), "Give the index a name", "a new form");
        type_text(cx, &o, "ix");
        if key == "escape" {
            press(cx, &o, key);
        } else {
            click_id(cx, o.win, key);
        }
        wait_real(cx, "the close", |cx| {
            !present(cx, o.win, "new-index-dialog")
        });
        assert!(editor_focused(cx, &o), "{key}");
    }
}

#[gpui_kit::test]
fn run_and_open_leave_focus_in_the_new_tab(cx: &mut TestAppContext) {
    let o = form(cx, "");
    for (n, id) in ["new-index-open", "new-index-run"].into_iter().enumerate() {
        if n > 0 {
            open_on(cx, &o, "lite", "main");
            ready(cx, &o);
        }
        type_text(cx, &o, "ix");
        pick(cx, &o, 0, 0);
        click_id(cx, o.win, id);
        assert_eq!(tabs(cx, &o), n + 1, "{id}");
        assert!(editor_focused(cx, &o), "{id}");
    }
    wait_real(cx, "the index", |_| made(&o));
}

#[gpui_kit::test]
fn a_dialog_on_its_way_out_does_not_block_a_new_one(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    // With motion on, a closed dialog stays mounted until its exit has played.
    cx.update(|cx| cx.set_reduce_motion(false));
    open_on(cx, &o, "lite", "main");
    ready(cx, &o);
    let open = |cx: &mut TestAppContext| {
        let dialog = o.shell.read_with(cx, |s, _| s.new_index_dialog());
        dialog.expect("it is open").entity_id()
    };
    let first = open(cx);
    let (shell, rel) = (o.shell.clone(), RelationRef::new("main", "t"));
    cx.update_window(o.win, |_, w, cx| {
        w.close_dialog(cx);
        shell.update(cx, |s, cx| s.new_index("lite", rel, w, cx));
    })
    .unwrap();
    cx.run_until_parked();
    assert_ne!(open(cx), first);
}

#[gpui_kit::test]
fn a_wide_tables_column_menu_uses_a_short_windows_height(cx: &mut TestAppContext) {
    let columns: Vec<String> = (0..60).map(|n| format!("c{n} TEXT")).collect();
    let o = launched(cx, &format!("CREATE TABLE t({});", columns.join(", ")), "");
    open_on(cx, &o, "lite", "main");
    ready(cx, &o);
    let height = px(480.);
    cx.simulate_window_resize(o.win, size(px(900.), height));
    click_id(cx, o.win, ("new-index-column", 0usize));
    let menu = bounds(cx, o.win, "popup-menu");
    assert!(
        menu.top() >= px(0.) && menu.bottom() <= height,
        "{menu:?} in a {height:?} window"
    );
    assert!(
        menu.size.height > height * 0.75,
        "the menu stops at {:?} of {height:?}",
        menu.size.height
    );
    press(cx, &o, "end");
    press(cx, &o, "enter");
    assert_eq!(
        label_of(cx, o.win, ("new-index-column", 0usize)).as_deref(),
        Some("c59"),
        "the last row is within reach"
    );
}
