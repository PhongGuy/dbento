//! Recording a command's shortcut in Settings: the recording state, the keystroke interceptor
//! that captures every stroke before any binding sees it, and the keys area of a command row.

use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, Keystroke, Modifiers,
    ModifiersChangedEvent, ParentElement as _, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TestSupportExt as _, Window, div, px,
};

use super::SettingsView;
use crate::key_record::{self, Rejection, Verdict};
use crate::keymap::{self, chip_keys};
use crate::ui::{Notice, NoticeKind};
use crate::user_keymap::{self, Clash, KeymapEdit};
use crate::{theme, ui};

/// Where a recorded key goes in the command's key list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordSlot {
    /// Replaces effective key `k` (the chip's index).
    Replace(usize),
    /// Appends a key.
    Add,
}

/// One row's recording in progress; dropping it drops its interceptor and blur listener.
pub struct Recording {
    id: &'static str,
    slot: RecordSlot,
    strokes: Vec<Keystroke>,
    captured: Option<String>,
    held: Modifiers,
    rejected: Option<Rejection>,
    clashes: Vec<Clash>,
    kit_clash: bool,
    _intercept: Subscription,
    _blur: Subscription,
}

impl Recording {
    /// The command being recorded.
    pub fn id(&self) -> &'static str {
        self.id
    }

    /// Where the key will go.
    pub fn slot(&self) -> RecordSlot {
        self.slot
    }

    /// The stored string of the strokes so far; None before the first.
    pub fn captured(&self) -> Option<&str> {
        self.captured.as_deref()
    }

    /// Why the last stroke was refused, until a stroke is taken.
    pub fn rejected(&self) -> Option<Rejection> {
        self.rejected
    }

    /// The app commands the capture collides with.
    pub fn clashes(&self) -> &[Clash] {
        &self.clashes
    }

    /// Whether a kit binding uses the capture.
    pub fn kit_clash(&self) -> bool {
        self.kit_clash
    }

    fn conflicted(&self) -> bool {
        !self.clashes.is_empty() || self.kit_clash
    }

    /// The modifiers held now, from the recorder's modifiers-changed events.
    pub fn held(&self) -> Modifiers {
        self.held
    }

    // A chord holds two strokes at most, so a third starts it over. A stroke whose string
    // would not read back the same is refused and the earlier strokes stay.
    fn take(&mut self, stroke: Keystroke) {
        let mut next = if self.strokes.len() >= 2 {
            Vec::new()
        } else {
            self.strokes.clone()
        };
        next.push(stroke);
        match key_record::key_string(&next, keymap::HOST_OS) {
            Ok(text) => {
                self.strokes = next;
                self.captured = Some(text);
                self.rejected = None;
            }
            Err(why) => self.rejected = Some(why),
        }
    }
}

impl SettingsView {
    /// The recording in progress, if any.
    pub fn recording(&self) -> Option<&Recording> {
        self.recording.as_ref()
    }

    /// The command whose row shows "Saved": the last successful recorder write, until another
    /// recording starts.
    pub fn saved(&self) -> Option<&'static str> {
        self.saved
    }

    /// Ends any recording, then records for `id`. Does nothing without a keymap path, for an id
    /// not in `keymap::commands`, or for a context-split id the file does not override.
    pub fn start_recording(
        &mut self,
        id: &'static str,
        slot: RecordSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_recording(cx);
        self.saved = None;
        let known = keymap::commands(cx).iter().any(|(c, _, _)| *c == id);
        let split_unowned =
            key_record::context_split(id) && keymap::overrides(cx).get(id).is_none();
        if keymap::keymap_path(cx).is_none() || !known || split_unowned {
            return;
        }
        let view = cx.weak_entity();
        let home = window.window_handle();
        // Runs before any binding is matched, so a consumed stroke reaches no app or kit binding.
        // It holds the view weakly and goes quiet once the view is gone.
        let intercept = cx.intercept_keystrokes(move |event, window, cx| {
            if event.keystroke.is_modifier_key() {
                return;
            }
            let Some(view) = view.upgrade() else { return };
            if window.window_handle() != home {
                view.update(cx, |v, cx| v.cancel_recording(cx));
                return;
            }
            cx.stop_propagation();
            let stroke = event.keystroke.clone();
            view.update(cx, |v, cx| v.take_stroke(stroke, window, cx));
        });
        let blur = cx.on_blur(&self.recorder_focus, window, |this, _, cx| {
            this.cancel_recording(cx);
        });
        self.recording = Some(Recording {
            id,
            slot,
            strokes: Vec::new(),
            captured: None,
            held: Modifiers::default(),
            rejected: None,
            clashes: Vec::new(),
            kit_clash: false,
            _intercept: intercept,
            _blur: blur,
        });
        // The recorder must be in the next frame before it takes focus, so notify first.
        cx.notify();
        self.recorder_focus.focus(window, cx);
    }

    /// Drops the recording and its subscriptions; nothing is written.
    pub fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.take().is_some() {
            cx.notify();
        }
    }

    // One captured stroke, judged by the key rules. Ending from the keyboard hands focus back
    // to the search field, so a second Escape closes the dialog as it does on open.
    fn take_stroke(&mut self, stroke: Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rec) = self.recording.as_mut() else {
            return;
        };
        match key_record::verdict(&stroke) {
            Verdict::Ignore => return,
            Verdict::Cancel => {
                self.end_to_search(window, cx);
            }
            Verdict::Save if rec.captured.is_none() => return,
            Verdict::Save => self.save(window, cx),
            Verdict::Reject(why) => rec.rejected = Some(why),
            Verdict::Take => {
                rec.take(stroke);
                // Judged against the key list a save would write, so the preview matches it.
                if let Some(captured) = rec.captured.clone() {
                    let keys = planned_keys(rec.id, rec.slot, &captured, cx);
                    rec.clashes =
                        user_keymap::clashes(&keymap::overrides(cx), rec.id, &keys, &captured);
                    rec.kit_clash = keymap::kit_uses(&rec.strokes, cx);
                }
            }
        }
        cx.notify();
    }

    // Writes the capture into the command's effective keys, then rebinds at once so the new
    // key works on the next stroke. A refused write is toasted and the file is left as it was.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rec) = self.end_to_search(window, cx) else {
            return;
        };
        let (Some(captured), Some(path)) = (rec.captured, keymap::keymap_path(cx)) else {
            return;
        };
        let edit = KeymapEdit::Set {
            id: rec.id.to_owned(),
            keys: planned_keys(rec.id, rec.slot, &captured, cx),
        };
        match user_keymap::edit_file(&path, &edit) {
            Ok(()) => {
                self.saved = Some(rec.id);
                keymap::reload(cx);
            }
            Err(err) => ui::notice(
                window,
                cx,
                Notice {
                    text: err.to_string(),
                    kind: NoticeKind::Warning,
                },
            ),
        }
    }

    // Ends the recording before the search field takes focus, so the blur listener finds
    // nothing left to cancel.
    fn end_to_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Recording> {
        let rec = self.recording.take();
        self.focus_search(window, cx);
        rec
    }

    // A command row's keys: its chips, or the recorder while this row records.
    pub(super) fn keys_area(
        &self,
        id: &str,
        keys: &[SharedString],
        unbound_id: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let area = h_flex()
            .id(SharedString::from(format!("settings-key-{id}")))
            .test_support()
            .flex_shrink(1.)
            .min_w_0()
            .justify_end();
        let Some(rec) = self.recording.as_ref().filter(|r| r.id == id) else {
            let chips = ui::key_chips(keys.iter().map(|k| chip_keys(k)), cx)
                .flex_shrink(1.)
                .min_w_0()
                .flex_wrap()
                .justify_end()
                .when(keys.is_empty(), |d| {
                    d.child(
                        div()
                            .id(unbound_id)
                            .test_support()
                            .text_color(theme::dim(cx))
                            .child("unbound"),
                    )
                });
            return area.child(chips).into_any_element();
        };
        let says: SharedString = match rec.captured() {
            Some(keys) => chip_keys(keys).into(),
            None => "Press keys…".into(),
        };
        let conflicted = rec.conflicted();
        let border = if conflicted {
            cx.theme().warning
        } else {
            cx.theme().ring
        };
        let recorder = div()
            .id(SharedString::from(format!("settings-key-{id}-recorder")))
            .role(Role::Label)
            .aria_label(says.clone())
            .test_support()
            .track_focus(&self.recorder_focus)
            .on_modifiers_changed(cx.listener(|this, e: &ModifiersChangedEvent, _, cx| {
                if let Some(rec) = this.recording.as_mut() {
                    rec.held = e.modifiers;
                    cx.notify();
                }
            }))
            .px_2()
            .min_h(px(22.))
            .border_1()
            .border_color(border)
            .rounded(px(4.))
            .child(says);
        let conflict = conflicted.then(|| self.conflict_line(id, rec, cx));
        area.gap_2()
            .children(conflict)
            .child(recorder)
            .into_any_element()
    }

    // Names who else uses the capture, with the choice to save over them or give up.
    fn conflict_line(&self, id: &str, rec: &Recording, cx: &mut Context<Self>) -> AnyElement {
        let mut users: Vec<String> = rec
            .clashes
            .iter()
            .map(|c| match c.context {
                Some(context) => format!("{} ({context})", c.label),
                None => c.label.to_owned(),
            })
            .collect();
        if rec.kit_clash {
            users.push("text fields and lists".to_owned());
        }
        let hint: SharedString = format!("Also used by {}", users.join(", ")).into();
        h_flex()
            .id(SharedString::from(format!("settings-key-{id}-conflict")))
            .role(Role::Group)
            .test_support()
            .gap_2()
            .min_w_0()
            .child(
                div()
                    .id(SharedString::from(format!("settings-key-{id}-hint")))
                    .role(Role::Label)
                    .aria_label(hint.clone())
                    .test_support()
                    .min_w_0()
                    .text_color(cx.theme().warning)
                    .child(hint),
            )
            .child(
                ui::secondary(Button::new(SharedString::from(format!(
                    "settings-key-{id}-save-anyway"
                ))))
                .xsmall()
                .label("Save anyway")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.save(window, cx);
                    cx.notify();
                })),
            )
            .child(
                ui::secondary(Button::new(SharedString::from(format!(
                    "settings-key-{id}-cancel"
                ))))
                .xsmall()
                .label("Cancel")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.end_to_search(window, cx);
                    cx.notify();
                })),
            )
            .into_any_element()
    }
}

// The key list a save would write: the command's effective keys with the capture in its slot,
// each key once and in effective order.
fn planned_keys(id: &str, slot: RecordSlot, captured: &str, cx: &gpui_kit::App) -> Vec<String> {
    let mut keys: Vec<String> = keymap::commands(cx)
        .into_iter()
        .find(|(c, _, _)| *c == id)
        .map(|(_, _, keys)| keys.iter().map(ToString::to_string).collect())
        .unwrap_or_default();
    match slot {
        RecordSlot::Replace(k) if k < keys.len() => keys[k] = captured.to_owned(),
        RecordSlot::Replace(_) | RecordSlot::Add => keys.push(captured.to_owned()),
    }
    let mut seen = std::collections::HashSet::new();
    keys.retain(|k| seen.insert(k.clone()));
    keys
}
