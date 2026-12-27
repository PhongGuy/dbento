//! Expanding a snippet into a SQL editor, and the live session that follows its stops while
//! the user types in them. The session ends itself once the caret or an edit leaves the stop.

use std::ops::Range;

use dbento_core::snippet::{SnippetBody, SnippetSession, Step};
use gpui_kit::component::input::{EditorState, InputEditsEvent, Rope, RopeExt as _};
use gpui_kit::{Context, Entity, Focusable as _, Subscription, Window};

/// The snippet session of one editor.
pub struct EditorSnippets {
    editor: Entity<EditorState>,
    live: Option<Live>,
    _subscriptions: [Subscription; 2],
}

// A session and the text its offsets belong to.
struct Live {
    session: SnippetSession,
    text: Rope,
    // Set once the expansion's own edit has been reported; edits before that are not the user's.
    armed: bool,
    // Set when the first stop is the whole body, where undoing the expansion looks like an edit
    // inside the stop.
    before: Option<Before>,
}

// The document before an expansion: its length, and the text replaced at byte `at`.
struct Before {
    len: usize,
    at: usize,
    replaced: String,
}

impl Live {
    // Whether `text` is the document as it was before the expansion.
    fn is_undone(&self, text: &Rope) -> bool {
        let Some(Before { len, at, replaced }) = &self.before else {
            return false;
        };
        // The length goes first, so ordinary typing never reads the document. The bounds are
        // checked here because `try_slice` panics past the end; a split character is its error.
        let end = *at + replaced.len();
        text.len() == *len
            && end <= *len
            && (text.try_slice(*at..end)).is_ok_and(|now| now == replaced.as_str())
    }
}

impl EditorSnippets {
    /// Over `editor`, listening to its edits and its caret.
    pub fn new(editor: &Entity<EditorState>, cx: &mut Context<Self>) -> Self {
        EditorSnippets {
            editor: editor.clone(),
            live: None,
            _subscriptions: [
                cx.subscribe(editor, |this, _, e: &InputEditsEvent, cx| {
                    this.on_edits(e, cx);
                }),
                cx.observe(editor, |this, _, cx| this.judge_caret(cx)),
            ],
        }
    }

    /// Replaces `range` with `body` as one undo step, focuses the editor and selects the
    /// first stop. Later lines take the indentation of the line `range` starts on. A session
    /// already running is replaced.
    pub fn expand(
        &mut self,
        range: Range<usize>,
        body: &SnippetBody,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.live = self.editor.update(cx, |e, cx| {
            let body = body.indented(&indent_before(e.text(), range.start));
            let at = range.start;
            let session = SnippetSession::start(at, &body);
            // The first stop in visiting order, which is the final one when it stands alone.
            let first = body.stops()[0].clone();
            let before = (first == (0..body.text().len())).then(|| Before {
                len: e.text().len(),
                at,
                replaced: e.text().slice(range.clone()).to_string(),
            });

            e.begin_undo_group();
            e.set_selected_range(range, cx);
            e.replace(body.text().to_owned(), window, cx);
            e.set_selected_range(at + first.start..at + first.end, cx);
            e.end_undo_group();
            e.focus(window, cx);

            session.map(|session| Live {
                session,
                text: e.text().clone(),
                armed: false,
                before,
            })
        });
    }

    /// The active stop, None without a session.
    pub fn current(&self) -> Option<Range<usize>> {
        self.live.as_ref().map(|live| live.session.current())
    }

    /// Selects the next stop, ending the session on the final one. False when it did nothing
    /// and the key belongs to the editor.
    pub fn go_next(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        self.go(window, cx, SnippetSession::advance)
    }

    /// Selects the previous stop, or the first again. False when it did nothing and the key
    /// belongs to the editor.
    pub fn go_back(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        self.go(window, cx, |session| Step::Stop(session.back()))
    }

    /// Ends the session and leaves the text.
    pub fn end(&mut self) {
        self.live = None;
    }

    fn go(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        step: impl FnOnce(&mut SnippetSession) -> Step,
    ) -> bool {
        let Some(live) = &mut self.live else {
            return false;
        };
        let editor = self.editor.read(cx);
        if editor.is_composing() || !editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        // Text set without an edit report leaves the stops stale, so never jump to one.
        if editor.text().len() != live.text.len() {
            self.live = None;
            return false;
        }
        let stop = match step(&mut live.session) {
            Step::Stop(stop) => stop,
            Step::Final(stop) => {
                self.live = None;
                stop
            }
            // A step this editor does not know: leave the key and the text alone.
            _ => {
                self.live = None;
                return false;
            }
        };
        self.editor
            .update(cx, |e, cx| e.set_selected_range(stop, cx));
        true
    }

    fn on_edits(&mut self, event: &InputEditsEvent, cx: &mut Context<Self>) {
        let (Some(live), Some((_, last))) = (&mut self.live, event.edits().last()) else {
            return;
        };
        // The expansion's own edit is reported after the session exists: it arms the session.
        if !live.armed {
            live.armed = *last == live.text;
            return;
        }
        for (edit, after) in event.edits() {
            let stop = live.session.current();
            let whole = edit.start_byte == 0
                && edit.old_end_byte == live.text.len()
                && edit.new_end_byte == after.len();
            let part = if whole {
                within(&live.text, after, &stop)
            } else {
                Some((edit.start_byte, edit.old_end_byte, edit.new_end_byte))
            };
            if !part.is_some_and(|(start, old, new)| live.session.edited(start, old, new)) {
                self.live = None;
                return;
            }
            if live.is_undone(after) {
                self.live = None;
                return;
            }
            live.text = after.clone();
        }
        self.judge_caret(cx);
    }

    // Ends the session once a selection reaches outside the stop or a second cursor appears.
    fn judge_caret(&mut self, cx: &mut Context<Self>) {
        let Some(live) = &self.live else {
            return;
        };
        let editor = self.editor.read(cx);
        // A keystroke reports its caret before its edit, so a length the session has not seen
        // means the stop is about to be resized; the edit report judges the caret then.
        if editor.is_composing() || editor.text().len() != live.text.len() {
            return;
        }
        let stop = live.session.current();
        let selections = editor.selections();
        let inside = |range: &Range<usize>| stop.start <= range.start && range.end <= stop.end;
        if selections.len() > 1 || !selections.iter().all(|(range, _)| inside(range)) {
            self.live = None;
        }
    }
}

/// The spaces and tabs that start the line holding `at`, cut at `at`.
fn indent_before(text: &Rope, at: usize) -> String {
    let start = text.line_start_offset(text.offset_to_point(at).row);
    text.slice(start..at)
        .chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .collect()
}

/// An input-method commit reports the whole document replaced. It belongs to `stop` only when
/// the text on both sides is unchanged; the length difference is then the stop's.
fn within(before: &Rope, after: &Rope, stop: &Range<usize>) -> Option<(usize, usize, usize)> {
    let tail = before.len().checked_sub(stop.end)?;
    let end = after.len().checked_sub(tail)?;
    let same = end >= stop.start
        && after.is_char_boundary(stop.start)
        && after.is_char_boundary(end)
        && before.slice(..stop.start) == after.slice(..stop.start)
        && before.slice(stop.end..) == after.slice(end..);
    same.then_some((stop.start, stop.end, end))
}
