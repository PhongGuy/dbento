//! Expanding a snippet into the editor, and what keeps or ends its session.
use std::ops::Range;

use crate::support::{Opened, click_id, opened};
use dbento_app::editor_snippets::EditorSnippets;
use dbento_app::query_tab::QueryTab;
use dbento_core::snippet::SnippetBody;
use gpui_kit::component::input::EditorState;
use gpui_kit::test::{TestInput, TestWindowExt as _};
use gpui_kit::{AppContext as _, Bounds, ElementInputHandler, Entity, TestAppContext};

/// `cols` at 7..11, `tbl` at 17..20 and an empty stop at 27, the end.
pub(crate) const BODY: &str = "SELECT ${1:cols} FROM ${2:tbl} WHERE ${3}";
pub(crate) const TEXT: &str = "SELECT cols FROM tbl WHERE ";

pub(crate) fn tab(cx: &mut TestAppContext, o: &Opened) -> Entity<QueryTab> {
    o.shell.read_with(cx, |s, _| s.tab().unwrap().clone())
}
pub(crate) fn editor(cx: &mut TestAppContext, o: &Opened) -> Entity<EditorState> {
    tab(cx, o).read_with(cx, |t, _| t.editor().clone())
}
pub(crate) fn snippets(cx: &mut TestAppContext, o: &Opened) -> Entity<EditorSnippets> {
    tab(cx, o).read_with(cx, |t, _| t.snippets().clone())
}
/// `sql` in the focused editor with the caret at `caret`.
pub(crate) fn place(cx: &mut TestAppContext, o: &Opened, sql: &str, caret: usize) {
    let (tab, e) = (tab(cx, o), editor(cx, o));
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(sql, w, cx));
        e.update(cx, |e, cx| {
            e.focus(w, cx);
            e.set_selected_range(caret..caret, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}
pub(crate) fn typed(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}
pub(crate) fn press(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}
pub(crate) fn expand(cx: &mut TestAppContext, o: &Opened, range: Range<usize>, source: &str) {
    let (s, body) = (snippets(cx, o), SnippetBody::parse(source).unwrap());
    cx.update_window(o.win, |_, w, cx| {
        s.update(cx, |s, cx| s.expand(range, &body, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
pub(crate) fn text(cx: &mut TestAppContext, o: &Opened) -> String {
    editor(cx, o).read_with(cx, |e, _| e.value().to_string())
}
pub(crate) fn selection(cx: &mut TestAppContext, o: &Opened) -> Range<usize> {
    editor(cx, o).read_with(cx, |e, _| e.selected_range())
}
pub(crate) fn selected(cx: &mut TestAppContext, o: &Opened) -> String {
    editor(cx, o).read_with(cx, |e, _| e.selected_value().to_string())
}
pub(crate) fn stop(cx: &mut TestAppContext, o: &Opened) -> Option<Range<usize>> {
    snippets(cx, o).read_with(cx, |s, _| s.current())
}
fn go(cx: &mut TestAppContext, o: &Opened, forward: bool) -> bool {
    let s = snippets(cx, o);
    let moved = cx
        .update_window(o.win, |_, w, cx| {
            s.update(cx, |s, cx| {
                if forward {
                    s.go_next(w, cx)
                } else {
                    s.go_back(w, cx)
                }
            })
        })
        .unwrap();
    cx.run_until_parked();
    moved
}
/// The app on an empty database with [`BODY`] expanded over the typed trigger `selw`.
pub(crate) fn expanded(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "", 0);
    typed(cx, &o, "selw");
    expand(cx, &o, 0..4, BODY);
    assert_eq!(text(cx, &o), TEXT, "the trigger was replaced");
    assert_eq!(selection(cx, &o), 7..11, "the first stop is selected");
    o
}

#[gpui_kit::test]
fn every_stop_is_visited_and_follows_what_was_typed(cx: &mut TestAppContext) {
    let o = expanded(cx);
    assert_eq!(stop(cx, &o), Some(7..11), "its own edit armed the session");
    typed(cx, &o, "zz");
    assert_eq!(stop(cx, &o), Some(7..9));
    assert!(go(cx, &o, true));
    assert_eq!(
        (selection(cx, &o), selected(cx, &o)),
        (15..18, "tbl".into())
    );
    assert!(go(cx, &o, false));
    assert_eq!(selected(cx, &o), "zz");
    assert!(go(cx, &o, false), "back on the first stop stays there");
    assert_eq!(selected(cx, &o), "zz");
    go(cx, &o, true);
    go(cx, &o, true);
    assert_eq!(selection(cx, &o), 25..25);
    typed(cx, &o, "zz");
    assert!(go(cx, &o, true));
    assert_eq!(text(cx, &o), "SELECT zz FROM tbl WHERE zz");
    assert_eq!(selection(cx, &o), 27..27);
    assert_eq!(stop(cx, &o), None, "the final stop ends the session");
    assert!(!go(cx, &o, true));
}

#[gpui_kit::test]
fn one_undo_restores_the_trigger_and_redo_brings_only_the_text(cx: &mut TestAppContext) {
    let o = expanded(cx);
    press(cx, &o, "ctrl-z");
    assert_eq!((text(cx, &o), selection(cx, &o)), ("selw".into(), 4..4));
    assert_eq!(stop(cx, &o), None);
    press(cx, &o, "ctrl-y");
    assert_eq!(text(cx, &o), TEXT);
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn undo_inside_a_stop_is_tracked(cx: &mut TestAppContext) {
    let o = expanded(cx);
    typed(cx, &o, "z");
    assert_eq!(stop(cx, &o), Some(7..8));
    press(cx, &o, "ctrl-z");
    assert_eq!((text(cx, &o), stop(cx, &o)), (TEXT.into(), Some(7..11)));
}

#[gpui_kit::test]
fn the_caret_may_move_inside_the_stop_but_not_leave_it(cx: &mut TestAppContext) {
    let o = expanded(cx);
    press(cx, &o, "left");
    assert_eq!((selection(cx, &o), stop(cx, &o)), (7..7, Some(7..11)));
    press(cx, &o, "home");
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn an_edit_outside_the_stop_ends_the_session(cx: &mut TestAppContext) {
    let o = expanded(cx);
    let tab = tab(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.toggle_comment(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(text(cx, &o), format!("-- {TEXT}"));
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn a_second_cursor_ends_the_session(cx: &mut TestAppContext) {
    let o = expanded(cx);
    editor(cx, &o).update(cx, |e, cx| e.add_selection(0..0, cx));
    cx.run_until_parked();
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn replacing_the_whole_text_ends_the_session(cx: &mut TestAppContext) {
    let o = expanded(cx);
    let tab = tab(cx, &o);
    // The same text again, so nothing but the hand-made end can stop the session.
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| {
            t.set_sql(TEXT, w, cx);
            assert_eq!(t.snippets().read(cx).current(), None);
        })
    })
    .unwrap();
}

#[gpui_kit::test]
fn an_unreported_change_ends_the_session_at_the_next_jump(cx: &mut TestAppContext) {
    let o = expanded(cx);
    let e = editor(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| e.set_value("short", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!go(cx, &o, true), "it never jumps to a stale place");
    assert_eq!((stop(cx, &o), selection(cx, &o)), (None, 0..0));
}

#[gpui_kit::test]
fn a_second_expansion_replaces_the_session(cx: &mut TestAppContext) {
    let o = expanded(cx);
    go(cx, &o, true);
    go(cx, &o, true);
    expand(cx, &o, 27..27, "${1:new} ${2:er}");
    assert_eq!(
        (selected(cx, &o), stop(cx, &o)),
        ("new".into(), Some(27..30))
    );
    go(cx, &o, true);
    assert_eq!(selected(cx, &o), "er");
}

#[gpui_kit::test]
fn a_body_with_only_a_final_stop_places_the_caret(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "exa", 3);
    expand(cx, &o, 0..3, "EXPLAIN ${0} x");
    assert_eq!(
        (text(cx, &o), selection(cx, &o)),
        ("EXPLAIN  x".into(), 8..8)
    );
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn later_lines_take_the_indentation_of_the_triggers_line(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "  SELECT 1;\n    selw", 20);
    expand(cx, &o, 16..20, "SELECT ${1}\nFROM ${2:t}");
    assert_eq!(text(cx, &o), "  SELECT 1;\n    SELECT \n    FROM t");
    assert_eq!(selection(cx, &o), 23..23);
    go(cx, &o, true);
    assert_eq!(selected(cx, &o), "t");
}

#[gpui_kit::test]
fn an_ime_composition_and_its_commit_stay_in_the_stop(cx: &mut TestAppContext) {
    let o = expanded(cx);
    let e = editor(cx, &o);
    let handler = |e: &Entity<EditorState>| ElementInputHandler::new(Bounds::default(), e.clone());
    cx.update_window(o.win, |_, w, cx| {
        TestInput::new(handler(&e), w).compose_text(None, "ni", Some(2..2), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(text(cx, &o), "SELECT ni FROM tbl WHERE ");
    assert!(!go(cx, &o, true), "a key while composing is not ours");
    assert_eq!(stop(cx, &o), Some(7..11), "and it ends nothing");
    cx.update_window(o.win, |_, w, cx| {
        TestInput::new(handler(&e), w).commit_text("你", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(text(cx, &o), "SELECT 你 FROM tbl WHERE ");
    assert_eq!(stop(cx, &o), Some(7..10));
    assert!(go(cx, &o, true));
    assert_eq!(selected(cx, &o), "tbl");
}

#[gpui_kit::test]
fn switching_tab_or_connection_keeps_the_session(cx: &mut TestAppContext) {
    let o = expanded(cx);
    tab(cx, &o).update(cx, |t, cx| t.follow_connection(cx));
    cx.run_until_parked();
    assert_eq!(stop(cx, &o), Some(7..11));
    click_id(cx, o.win, "tab-new");
    assert_eq!(stop(cx, &o), None, "the new tab has its own");
    click_id(cx, o.win, ("tab", 0usize));
    assert_eq!(stop(cx, &o), Some(7..11));
    assert!(go(cx, &o, true));
    assert_eq!(selected(cx, &o), "tbl");
}

#[gpui_kit::test]
fn undoing_a_body_that_is_one_stop_ends_the_session(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    const BEFORE: &str = "SELECT 1;\nzzz";
    for source in ["${1:SELECT 2}", "${1}", "${1:a\nb}", "${1:SELECT 2}${0}"] {
        place(cx, &o, BEFORE, BEFORE.len());
        expand(cx, &o, 10..13, source);
        assert!(stop(cx, &o).is_some(), "{source}");
        press(cx, &o, "ctrl-z");
        assert_eq!(text(cx, &o), BEFORE, "{source}");
        assert_eq!(stop(cx, &o), None, "{source}");
        press(cx, &o, "tab");
        let indented = text(cx, &o);
        assert!(indented.len() > BEFORE.len(), "{source}: Tab indents again");
        let words: Vec<_> = indented.split_whitespace().collect();
        assert_eq!(words, ["SELECT", "1;", "zzz"], "{source}");
    }
}

#[gpui_kit::test]
fn typing_as_much_as_the_trigger_held_keeps_a_one_stop_session(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "zzz", 3);
    expand(cx, &o, 0..3, "${1:SELECT 2}");
    for (letter, end) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
        typed(cx, &o, letter);
        assert_eq!(stop(cx, &o), Some(0..end));
    }
    press(cx, &o, "ctrl-z");
    assert!(
        stop(cx, &o).is_some(),
        "undoing the typing alone stays inside"
    );
}

// Two empty stops side by side: the first is the whole body, yet the second is live too.
#[gpui_kit::test]
fn typing_in_a_second_stop_to_the_old_length_is_no_undo(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "top", 3);
    expand(cx, &o, 0..3, "${1}${2}");
    typed(cx, &o, "x");
    press(cx, &o, "tab");
    typed(cx, &o, "yz");
    assert_eq!((text(cx, &o), stop(cx, &o)), ("xyz".into(), Some(1..3)));
}

#[gpui_kit::test]
fn typing_in_a_second_stop_before_multi_byte_text_is_no_undo(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "topé", 3);
    expand(cx, &o, 0..3, "${1}${2}");
    typed(cx, &o, "x");
    press(cx, &o, "tab");
    typed(cx, &o, "yz");
    assert_eq!((text(cx, &o), stop(cx, &o)), ("xyzé".into(), Some(1..3)));
}

#[gpui_kit::test]
fn going_back_from_a_second_stop_and_typing_is_no_undo(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "topé", 3);
    expand(cx, &o, 0..3, "${1}${2}");
    typed(cx, &o, "x");
    press(cx, &o, "tab");
    typed(cx, &o, "y");
    press(cx, &o, "shift-tab");
    assert_eq!(selected(cx, &o), "x");
    typed(cx, &o, "ab");
    assert_eq!((text(cx, &o), stop(cx, &o)), ("abyé".into(), Some(0..2)));
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "y");
}
