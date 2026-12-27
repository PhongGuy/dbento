//! What the snippet session needs from the kit's editor, most of it checked in the app's own tab:
//! undo groups restoring selections, the order of caret and edit reports, composition, and key
//! capture.
use std::cell::RefCell;
use std::rc::Rc;

use crate::support::{Opened, open_window, opened};
use gpui_kit::component::input::{Editor, EditorState, InputEditsEvent, OutdentInline};
use gpui_kit::test::{TestInput, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, Bounds, Context, ElementInputHandler, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, TestAppContext, Window,
    div,
};

fn editor(cx: &mut TestAppContext, o: &Opened) -> Entity<EditorState> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone())
}
fn start(cx: &mut TestAppContext, o: &Opened, sql: &str, caret: usize) {
    let e = editor(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| {
            e.set_value(sql.to_owned(), w, cx);
            e.focus(w, cx);
            e.set_selected_range(caret..caret, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}
fn press(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// The editor notified with its caret here.
    Caret(usize),
    /// One edit: start, old end, new end.
    Edit(usize, usize, usize),
}
type Log = Rc<RefCell<Vec<Seen>>>;

fn watch(cx: &mut TestAppContext, e: &Entity<EditorState>) -> (Log, [Subscription; 2]) {
    let log = Log::default();
    let (carets, edits) = (Rc::clone(&log), Rc::clone(&log));
    let subs = cx.update(|cx| {
        [
            cx.observe(e, move |e, cx| {
                carets.borrow_mut().push(Seen::Caret(e.read(cx).cursor()));
            }),
            cx.subscribe(e, move |_, ev: &InputEditsEvent, _| {
                for (edit, _) in ev.edits() {
                    edits.borrow_mut().push(Seen::Edit(
                        edit.start_byte,
                        edit.old_end_byte,
                        edit.new_end_byte,
                    ));
                }
            }),
        ]
    });
    (log, subs)
}
fn edits(log: &Log) -> Vec<Seen> {
    let all = log.borrow();
    all.iter()
        .filter(|s| matches!(s, Seen::Edit(..)))
        .cloned()
        .collect()
}

#[gpui_kit::test]
fn a_grouped_replace_undoes_to_the_old_caret_and_redoes_to_the_new_selection(
    cx: &mut TestAppContext,
) {
    let o = opened(cx, "", "", 0);
    let e = editor(cx, &o);
    start(cx, &o, "", 0);
    cx.update_window(o.win, |_, w, cx| w.input("selw", cx))
        .unwrap();
    cx.run_until_parked();
    let (log, _subs) = watch(cx, &e);
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| {
            e.begin_undo_group();
            e.set_selected_range(0..4, cx);
            e.replace("SELECT a FROM b", w, cx);
            e.set_selected_range(7..8, cx);
            e.end_undo_group();
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(edits(&log), [Seen::Edit(0, 4, 15)], "one replace, one edit");
    let now = |cx: &mut TestAppContext| {
        e.read_with(cx, |e, _| (e.value().to_string(), e.selected_range()))
    };
    assert_eq!(now(cx), ("SELECT a FROM b".to_owned(), 7..8));
    press(cx, &o, "ctrl-z");
    assert_eq!(now(cx), ("selw".to_owned(), 4..4));
    press(cx, &o, "ctrl-y");
    assert_eq!(now(cx), ("SELECT a FROM b".to_owned(), 7..8));
}

#[gpui_kit::test]
fn a_keystroke_reports_the_caret_before_its_one_edit(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let e = editor(cx, &o);
    start(cx, &o, "ab", 2);
    let (log, _subs) = watch(cx, &e);
    cx.update_window(o.win, |_, w, cx| w.input("z", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(edits(&log), [Seen::Edit(2, 2, 3)]);
    let log = log.borrow();
    let edit = log.iter().position(|s| *s == Seen::Edit(2, 2, 3)).unwrap();
    assert!(
        log[..edit].contains(&Seen::Caret(3)),
        "the moved caret is reported before the edit: {log:?}"
    );
}

#[gpui_kit::test]
fn a_composition_reports_no_edit_and_its_commit_replaces_the_document(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let e = editor(cx, &o);
    start(cx, &o, "ab cd", 2);
    let (log, _subs) = watch(cx, &e);
    let handler = |e: &Entity<EditorState>| ElementInputHandler::new(Bounds::default(), e.clone());
    cx.update_window(o.win, |_, w, cx| {
        TestInput::new(handler(&e), w).compose_text(None, "ni", Some(2..2), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(e.read_with(cx, |e, _| e.is_composing()));
    assert!(edits(&log).is_empty());
    assert!(
        log.borrow().iter().any(|s| matches!(s, Seen::Caret(_))),
        "the caret is reported while composing"
    );
    cx.update_window(o.win, |_, w, cx| {
        TestInput::new(handler(&e), w).commit_text("你", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!e.read_with(cx, |e, _| e.is_composing()));
    assert_eq!(e.read_with(cx, |e, _| e.value().to_string()), "ab你 cd");
    assert_eq!(edits(&log), [Seen::Edit(0, 5, 8)]);
}

struct Host {
    editor: Entity<EditorState>,
    seen: usize,
}
impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .capture_action(cx.listener(|h: &mut Host, _: &OutdentInline, _, cx| {
                h.seen += 1;
                cx.stop_propagation();
            }))
            .child(Editor::new(&self.editor))
    }
}

#[gpui_kit::test]
fn a_parent_captures_shift_tab_before_the_editor_outdents(cx: &mut TestAppContext) {
    crate::support::init(cx);
    let (win, host) = open_window(cx, Default::default(), |w, cx| {
        cx.new(|cx| Host {
            editor: cx.new(|cx| EditorState::new(w, cx)),
            seen: 0,
        })
    })
    .unwrap();
    let e = host.read_with(cx, |h, _| h.editor.clone());
    cx.update_window(win, |_, w, cx| {
        e.update(cx, |e, cx| {
            e.set_value("    a", w, cx);
            e.focus(w, cx);
            e.set_selected_range(4..4, cx);
        });
        w.render_frame(cx);
        w.press("shift-tab", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(host.read_with(cx, |h, _| h.seen), 1);
    assert_eq!(e.read_with(cx, |e, _| e.value().to_string()), "    a");
}
