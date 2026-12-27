//! The keys of an expanded snippet, with and without the completion popup open.
use crate::snippet_editor::{
    BODY, TEXT, editor, expand, expanded, place, press, selected, selection, stop, tab, text, typed,
};
use crate::support::{Opened, opened, present, wait_real};
use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};

fn menu(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    if !present(cx, o.win, "completion-popup") {
        return Vec::new();
    }
    let popup = tab(cx, o).read_with(cx, |t, _| t.completion().clone());
    popup.read_with(cx, |p, _| {
        p.items().iter().map(|i| i.label.clone()).collect()
    })
}
/// The app on a database with table Album, its catalog loaded, and `source` expanded.
fn with_album(cx: &mut TestAppContext, source: &str) -> Opened {
    let o = opened(cx, "CREATE TABLE Album(AlbumId INTEGER);", "", 0);
    place(cx, &o, "SELECT * FROM ", 14);
    typed(cx, &o, "A");
    wait_real(cx, "main's relations", |cx| {
        o.shell.read_with(cx, |s, cx| {
            let tree = s.sidebar().unwrap().read(cx).tree();
            tree.relations("lite", "main").is_some()
        })
    });
    place(cx, &o, "", 0);
    expand(cx, &o, 0..0, source);
    o
}

#[gpui_kit::test]
fn tab_and_shift_tab_walk_the_stops(cx: &mut TestAppContext) {
    let o = expanded(cx);
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "tbl");
    press(cx, &o, "shift-tab");
    assert_eq!(selected(cx, &o), "cols");
    press(cx, &o, "shift-tab");
    assert_eq!(selected(cx, &o), "cols", "the first stop is the end");
    for _ in 0..3 {
        press(cx, &o, "tab");
    }
    assert_eq!((selection(cx, &o), stop(cx, &o)), (27..27, None));
    assert_eq!(text(cx, &o), TEXT, "no key reached the editor");
    press(cx, &o, "tab");
    assert!(text(cx, &o).len() > TEXT.len(), "Tab indents again");
}

#[gpui_kit::test]
fn without_a_session_tab_indents_and_shift_tab_outdents(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "SELECT 1", 0);
    press(cx, &o, "tab");
    let indented = text(cx, &o);
    assert_ne!(indented, "SELECT 1");
    assert_eq!(indented.trim_start(), "SELECT 1");
    press(cx, &o, "shift-tab");
    assert_eq!(text(cx, &o), "SELECT 1");
}

#[gpui_kit::test]
fn enter_breaks_the_line_inside_the_stop(cx: &mut TestAppContext) {
    let o = expanded(cx);
    press(cx, &o, "enter");
    assert!(text(cx, &o).starts_with("SELECT \n"));
    assert!(stop(cx, &o).is_some());
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "tbl");
}

#[gpui_kit::test]
fn escape_ends_the_session_and_leaves_the_text(cx: &mut TestAppContext) {
    let o = expanded(cx);
    press(cx, &o, "escape");
    assert_eq!((text(cx, &o), stop(cx, &o)), (TEXT.into(), None));
    press(cx, &o, "tab");
    assert_ne!(text(cx, &o), TEXT, "Tab indents again");
}

#[gpui_kit::test]
fn tab_accepts_a_partial_row_and_steps_over_a_complete_one(cx: &mut TestAppContext) {
    let o = with_album(cx, "SELECT * FROM ${1:tbl} WHERE ${2:cond}");
    typed(cx, &o, "Alb");
    assert_eq!(menu(cx, &o), ["Album"]);
    press(cx, &o, "tab");
    assert_eq!(text(cx, &o), "SELECT * FROM Album WHERE cond");
    assert_eq!(stop(cx, &o), Some(14..19), "the row landed in the stop");
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "cond");

    press(cx, &o, "shift-tab");
    typed(cx, &o, "Album");
    assert_eq!(menu(cx, &o), ["Album"], "the row repeats the typed text");
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "cond");
    assert!(menu(cx, &o).is_empty());
}

#[gpui_kit::test]
fn without_a_stop_tab_accepts_a_row_that_repeats_the_text(cx: &mut TestAppContext) {
    let o = with_album(cx, "SELECT * FROM ");
    typed(cx, &o, "Album");
    assert_eq!(menu(cx, &o), ["Album"]);
    press(cx, &o, "tab");
    assert_eq!(text(cx, &o), "SELECT * FROM Album");
    assert!(menu(cx, &o).is_empty());
}

#[gpui_kit::test]
fn enter_accepts_a_row_inside_a_stop(cx: &mut TestAppContext) {
    let o = with_album(cx, "SELECT * FROM ${1:tbl} WHERE ${2:cond}");
    typed(cx, &o, "Alb");
    press(cx, &o, "enter");
    assert_eq!(text(cx, &o), "SELECT * FROM Album WHERE cond");
    assert_eq!(stop(cx, &o), Some(14..19));
}

#[gpui_kit::test]
fn escape_closes_the_popup_before_it_ends_the_session(cx: &mut TestAppContext) {
    let o = with_album(cx, "SELECT * FROM ${1:tbl} WHERE ${2:cond}");
    typed(cx, &o, "Alb");
    assert_eq!(menu(cx, &o), ["Album"]);
    press(cx, &o, "escape");
    assert!(menu(cx, &o).is_empty());
    assert_eq!(stop(cx, &o), Some(14..17));
    press(cx, &o, "escape");
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn shift_tab_goes_back_past_an_open_popup_and_closes_it(cx: &mut TestAppContext) {
    let o = with_album(cx, "SELECT ${1:cols} FROM ${2:tbl}");
    press(cx, &o, "tab");
    typed(cx, &o, "Alb");
    assert_eq!(menu(cx, &o), ["Album"]);
    press(cx, &o, "shift-tab");
    assert_eq!(selected(cx, &o), "cols");
    assert!(menu(cx, &o).is_empty());
}

// The caret ends where it was, so nothing but the key itself can close the popup.
#[gpui_kit::test]
fn shift_tab_on_the_first_stop_closes_the_popup(cx: &mut TestAppContext) {
    let o = with_album(cx, "SELECT * FROM ${1:tbl} WHERE ${2:cond}");
    typed(cx, &o, "Alb");
    assert_eq!(menu(cx, &o), ["Album"]);
    press(cx, &o, "shift-tab");
    assert_eq!(selected(cx, &o), "Alb");
    assert!(menu(cx, &o).is_empty());
}

#[gpui_kit::test]
fn tab_in_the_search_panel_leaves_the_stop_alone(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "", 0);
    expand(cx, &o, 0..0, BODY);
    press(cx, &o, "ctrl-f");
    present(cx, o.win, "editor");
    let e = editor(cx, &o);
    let focused = cx
        .update_window(o.win, |_, w, cx| e.read(cx).focus_handle(cx).is_focused(w))
        .unwrap();
    assert!(!focused, "the search panel took the focus");
    let before = selection(cx, &o);
    press(cx, &o, "tab");
    press(cx, &o, "shift-tab");
    assert_eq!((text(cx, &o), selection(cx, &o)), (TEXT.into(), before));
}
