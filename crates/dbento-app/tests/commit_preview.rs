//! The apply prompt's SQL sits in a read-only, highlighted editor with typed literals.
use crate::support;
use crate::support::{label_of, launched, opened, present, wait_real};
use dbento_app::confirm::{code_preview, sql_box, sql_preview};
use dbento_core::RelationKind;
use gpui_kit::component::input::EditorState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    TestAppContext, Window, div, px,
};

#[gpui_kit::test]
fn the_preview_is_a_read_only_sql_editor_holding_the_text(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let sql = "UPDATE main.t SET name = 'z' WHERE id = 1;\nDELETE FROM main.t WHERE id = 2;";
    let state = cx
        .update_window(o.win, |_, w, cx| sql_preview(sql, w, cx))
        .unwrap();
    state.read_with(cx, |s, _| {
        assert_eq!(s.value().to_string(), sql);
        assert!(s.presentation().is_readonly());
        assert_eq!(s.language_name().to_string(), "sql");
    });
}

#[gpui_kit::test]
fn save_shows_typed_statements_in_the_preview_editor(cx: &mut TestAppContext) {
    let o = launched(
        cx,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b');",
        "",
    );
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.click("save-edits", cx))
        .unwrap();
    wait_real(cx, "the prompt", |cx| present(cx, o.win, "confirm-dialog"));
    assert!(present(cx, o.win, "confirm-sql-editor"));
    assert_eq!(
        label_of(cx, o.win, "confirm-sql").as_deref(),
        Some("UPDATE main.t SET name = 'z' WHERE id = 1;")
    );
}

// The read-only editor is a tab stop; Roll back must still hold the first focus.
#[gpui_kit::test]
fn space_on_the_apply_prompt_still_rolls_back(cx: &mut TestAppContext) {
    let o = launched(
        cx,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b');",
        "",
    );
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.click("save-edits", cx))
        .unwrap();
    wait_real(cx, "the prompt", |cx| {
        present(cx, o.win, "confirm-sql-editor")
    });
    cx.update_window(o.win, |_, w, cx| w.press("space", cx))
        .unwrap();
    wait_real(cx, "the prompt to close", |cx| {
        !present(cx, o.win, "confirm-dialog")
    });
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE name = 'z'"), 0);
    assert!(present(cx, o.win, "pending-changes"));
}

fn staged_prompt(cx: &mut TestAppContext) -> support::Opened {
    let o = launched(
        cx,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b');",
        "",
    );
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)),
        "the cell edit stages"
    );
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.click("save-edits", cx))
        .unwrap();
    wait_real(cx, "the prompt", |cx| {
        present(cx, o.win, "confirm-sql-editor")
    });
    o
}

fn focused(cx: &mut TestAppContext, o: &support::Opened, id: &'static str) -> bool {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).focused() == Some(true)
    })
    .unwrap()
}

// Enter answers the focused button, and the prompt opens on Roll back: Enter never writes.
#[gpui_kit::test]
fn enter_on_the_apply_prompt_rolls_back(cx: &mut TestAppContext) {
    let o = staged_prompt(cx);
    assert!(focused(cx, &o, "apply-rollback"));
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    wait_real(cx, "the prompt to close", |cx| {
        !present(cx, o.win, "confirm-dialog")
    });
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE name = 'z'"), 0);
    assert!(present(cx, o.win, "pending-changes"));
}

// Tab moves the ring to Commit and Enter then commits what the ring shows.
#[gpui_kit::test]
fn tab_then_enter_commits_with_the_ring_on_commit(cx: &mut TestAppContext) {
    let o = staged_prompt(cx);
    cx.update_window(o.win, |_, w, cx| w.press("tab", cx))
        .unwrap();
    assert!(focused(cx, &o, "apply-commit"));
    assert!(!focused(cx, &o, "apply-rollback"));
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    wait_real(cx, "the commit", |cx| {
        !present(cx, o.win, "pending-changes")
    });
    assert_eq!(o.fx.count("SELECT count(*) FROM t WHERE name = 'z'"), 1);
}

struct Preview {
    sql: &'static str,
    state: Entity<EditorState>,
}
impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(448.))
            .child(sql_box(self.sql.into(), &self.state, cx))
    }
}

// The box is sized from the line count, so its last statement must not be clipped by the
// editor's own padding, and the text starts where the approval dialog's SQL box starts its.
#[gpui_kit::test]
fn every_preview_line_fits_inside_the_box(cx: &mut TestAppContext) {
    support::init(cx);
    let sql = "UPDATE main.t SET name = 'a' WHERE id = 1;\n\
               UPDATE main.t SET name = 'b' WHERE id = 2;\n\
               DELETE FROM main.t WHERE id = 3;";
    let win = cx.add_window(|w, cx| Preview {
        sql,
        state: sql_preview(sql, w, cx),
    });
    let state = win.update(cx, |p, _, _| p.state.clone()).unwrap();
    for _ in 0..3 {
        cx.update_window(win.into(), |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    let (outer, boxed) = cx
        .update_window(win.into(), |_, w, _| {
            (
                w.find("confirm-sql").bounds(),
                w.find("confirm-sql-editor").bounds(),
            )
        })
        .unwrap();
    let last = sql.rfind('\n').unwrap() + 1;
    let (first, last) = state.read_with(cx, |s, _| {
        (
            s.range_to_bounds(&(0..1))
                .expect("the first line is laid out"),
            s.range_to_bounds(&(last..sql.len()))
                .expect("the last line is laid out"),
        )
    });
    assert!(
        last.bottom() <= boxed.bottom(),
        "last line {last:?} overflows the box {boxed:?}"
    );
    assert!(
        boxed.left() > outer.left() && boxed.right() < outer.right(),
        "the editor {boxed:?} sticks out of the box {outer:?}"
    );
    // The approval dialog's plain SQL box sets its text 9 px in: a 1 px border, 8 px padding.
    let inset = first.left() - outer.left();
    assert!(
        (inset - px(9.)).abs() <= px(1.),
        "text starts {inset:?} into the box"
    );
}

// A statement wider than the dialog wraps inside the box instead of running off its right edge,
// and the box grows to hold every wrapped row.
#[gpui_kit::test]
fn a_long_statement_wraps_inside_the_box(cx: &mut TestAppContext) {
    support::init(cx);
    let sql = "UPDATE ONLY public.orders SET note = 'a fairly long note that runs well past the \
               dialog edge'::text, status = 'shipped'::text WHERE ctid = '(0,2)'::tid AND \
               xmin = '750'::xid;";
    let win = cx.add_window(|w, cx| Preview {
        sql,
        state: code_preview(sql, "sql", Vec::new(), w, cx),
    });
    let state = win.update(cx, |p, _, _| p.state.clone()).unwrap();
    for _ in 0..3 {
        cx.update_window(win.into(), |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    let boxed = cx
        .update_window(win.into(), |_, w, _| w.find("confirm-sql-editor").bounds())
        .unwrap();
    let last = state.read_with(cx, |s, _| {
        s.range_to_bounds(&(sql.len() - 1..sql.len()))
            .expect("the last character is laid out")
    });
    assert!(
        last.right() <= boxed.right(),
        "the statement {last:?} runs past the box {boxed:?}"
    );
    assert!(
        last.bottom() <= boxed.bottom(),
        "the last wrapped row {last:?} falls below the box {boxed:?}"
    );
}
