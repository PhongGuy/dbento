//! The keys of an expanded snippet, with and without the completion popup open.
use crate::snippet_editor::{
    BODY, TEXT, editor, expand, expanded, place, press, selected, selection, stop, tab, text, typed,
};
use crate::support::{Opened, opened, present, wait_real};
use gpui_kit::component::input::Escape;
use gpui_kit::test::TestInput;
use gpui_kit::{AppContext as _, Bounds, ElementInputHandler, Focusable as _, TestAppContext};
use std::{cell::Cell, rc::Rc};

fn menu(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    if !present(cx, o.win, "completion-popup") {
        return Vec::new();
    }
    let popup = tab(cx, o).read_with(cx, |t, _| t.completion().clone());
    popup.read_with(cx, |p, _| {
        p.items().iter().map(|i| i.label.clone()).collect()
    })
}
fn editor_focused(cx: &mut TestAppContext, o: &Opened) -> bool {
    let e = editor(cx, o);
    cx.update_window(o.win, |_, w, cx| e.read(cx).focus_handle(cx).is_focused(w))
        .unwrap()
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
fn shift_tab_without_a_stop_outdents_past_an_open_popup(cx: &mut TestAppContext) {
    let o = with_album(cx, "  SELECT * FROM ");
    typed(cx, &o, "Alb");
    assert_eq!(menu(cx, &o), ["Album"]);
    assert_eq!(stop(cx, &o), None);
    press(cx, &o, "shift-tab");
    assert_eq!(text(cx, &o), "SELECT * FROM Alb");
    assert!(menu(cx, &o).is_empty());
}

// Each key is checked on its own: a jump there and back would end where it began.
#[gpui_kit::test]
fn keys_in_the_search_panel_leave_the_stop_alone(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "", 0);
    expand(cx, &o, 0..0, BODY);
    press(cx, &o, "ctrl-f");
    present(cx, o.win, "editor");
    assert!(!editor_focused(cx, &o), "the search panel took the focus");
    let before = (TEXT.to_owned(), 7..11, Some(7..11));
    for key in ["tab", "shift-tab", "escape"] {
        assert!(!editor_focused(cx, &o), "{key} goes to the panel");
        press(cx, &o, key);
        let after = (text(cx, &o), selection(cx, &o), stop(cx, &o));
        assert_eq!(after, before, "after {key}");
    }
    assert!(editor_focused(cx, &o), "Escape closed the panel");
}

#[gpui_kit::test]
fn escape_while_composing_keeps_the_session(cx: &mut TestAppContext) {
    let o = expanded(cx);
    let e = editor(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        let handler = ElementInputHandler::new(Bounds::default(), e.clone());
        TestInput::new(handler, w).compose_text(None, "ni", Some(2..2), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(e.read_with(cx, |e, _| e.is_composing()));
    press(cx, &o, "escape");
    assert!(
        !e.read_with(cx, |e, _| e.is_composing()),
        "it was the input method's"
    );
    assert_eq!(text(cx, &o), "SELECT ni FROM tbl WHERE ");
    assert_eq!(stop(cx, &o), Some(7..9));
}

// The editor passes on an Escape it has no use for, so a listener behind it sees each one
// that the session did not keep.
#[gpui_kit::test]
fn escape_that_ends_the_session_goes_no_further(cx: &mut TestAppContext) {
    let o = expanded(cx);
    let seen = Rc::new(Cell::new(0));
    let count = Rc::clone(&seen);
    cx.update(|cx| {
        cx.on_action(move |_: &Escape, _| count.set(count.get() + 1));
    });
    press(cx, &o, "escape");
    assert_eq!((stop(cx, &o), seen.get()), (None, 0));
    press(cx, &o, "escape");
    assert_eq!(seen.get(), 1, "without a session it passes through");
}
