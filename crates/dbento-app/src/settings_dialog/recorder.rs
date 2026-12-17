//! Recording a command's shortcut in Settings: the recording state, the keystroke interceptor
//! that captures every stroke before any binding sees it, and the keys area of a command row.

use std::collections::BTreeSet;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::actions::Confirm;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Context, Hsla, InteractiveElement as _,
    IntoElement, Keystroke, Modifiers, ModifiersChangedEvent, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    Window, div, pulsating_between, px,
};

use super::SettingsView;
use crate::key_record::{self, Rejection, Verdict};
use crate::keymap::{self, CHORD_OR, chip_keys};
use crate::ui::{Icons, Notice, NoticeKind};
use crate::user_keymap::{self, Clash, KeymapEdit, Overrides};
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

/// What every command row reads from the keymap, gathered once per render.
pub(super) struct RowFacts {
    overrides: Overrides,
    split: BTreeSet<&'static str>,
    has_path: bool,
}

impl RowFacts {
    pub(super) fn gather(cx: &App) -> Self {
        Self {
            overrides: keymap::overrides(cx),
            split: key_record::context_split_ids(),
            has_path: keymap::keymap_path(cx).is_some(),
        }
    }
}

/// A command row's keys area, and the line its row shows underneath, if any.
pub(super) struct KeysArea {
    pub(super) keys: AnyElement,
    pub(super) note: Option<AnyElement>,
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
        let Some(captured) = rec.captured else {
            return;
        };
        let edit = KeymapEdit::Set {
            id: rec.id.to_owned(),
            keys: planned_keys(rec.id, rec.slot, &captured, cx),
        };
        if self.write(&edit, window, cx) {
            self.saved = Some(rec.id);
        }
    }

    // One edit of keymap.json: rebound on success, toasted on failure; false when nothing
    // was written.
    fn write(&mut self, edit: &KeymapEdit, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(path) = keymap::keymap_path(cx) else {
            return false;
        };
        match user_keymap::edit_file(&path, edit) {
            Ok(()) => {
                keymap::reload(cx);
                true
            }
            Err(err) => {
                let text = err.to_string();
                ui::notice(
                    window,
                    cx,
                    Notice {
                        text,
                        kind: NoticeKind::Warning,
                    },
                );
                false
            }
        }
    }

    // Ends the recording before the search field takes focus, so the blur listener finds
    // nothing left to cancel.
    fn end_to_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Recording> {
        let rec = self.recording.take();
        self.focus_search(window, cx);
        rec
    }

    // A command row's keys: its chips, or the recorder while this row records; any hint or
    // conflict goes on its own line under the row.
    pub(super) fn keys_area(
        &self,
        id: &'static str,
        keys: &[SharedString],
        unbound_id: SharedString,
        facts: &RowFacts,
        cx: &mut Context<Self>,
    ) -> KeysArea {
        let area = h_flex()
            .id(SharedString::from(format!("settings-key-{id}")))
            .test_support()
            .flex_shrink(1.)
            .min_w_0()
            .gap_2()
            .justify_end();
        match self.recording.as_ref().filter(|r| r.id == id) {
            Some(rec) => KeysArea {
                keys: area.child(self.recorder(id, rec, cx)).into_any_element(),
                note: self.note(id, rec, cx),
            },
            None => KeysArea {
                keys: area
                    .child(self.idle_keys(id, keys, unbound_id, facts, cx))
                    .into_any_element(),
                note: None,
            },
        }
    }

    // The idle row: a chip per key, then reset, add and remove in fixed slots so they line up
    // across rows. A row the recorder may not change shows its chips only.
    fn idle_keys(
        &self,
        id: &'static str,
        keys: &[SharedString],
        unbound_id: SharedString,
        facts: &RowFacts,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let overridden = facts.overrides.get(id).is_some();
        let locked: Option<SharedString> = if !facts.has_path {
            Some("No config folder".into())
        } else if facts.split.contains(id) && !overridden {
            Some("These keys depend on where focus is; edit keymap.json to change them".into())
        } else {
            None
        };
        let dim = theme::dim(cx);
        let mut chips = h_flex()
            .flex_shrink(1.)
            .min_w_0()
            .flex_wrap()
            .justify_end()
            .gap_1();
        for (k, key) in keys.iter().enumerate() {
            let text: SharedString = chip_keys(key).into();
            let chip_id = SharedString::from(format!("settings-key-{id}-chip-{k}"));
            let chip = ui::key_chip(text.clone(), cx);
            let chip = match &locked {
                Some(tip) => {
                    let tip = tip.clone();
                    div()
                        .id(chip_id)
                        .role(Role::Label)
                        .aria_label(SharedString::from(format!("{text}: {tip}")))
                        .test_support()
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(chip)
                        .into_any_element()
                }
                None => activate(
                    Button::new(chip_id)
                        .ghost()
                        .xsmall()
                        .accessibility_label(text)
                        .tooltip("Record a new shortcut")
                        .child(chip),
                    cx,
                    move |this, window, cx| {
                        this.start_recording(id, RecordSlot::Replace(k), window, cx);
                    },
                )
                .into_any_element(),
            };
            // "or" leads the chip it introduces and the two never part, so no line ends in it.
            let or = (k > 0).then(|| div().px_0p5().text_xs().text_color(dim).child(CHORD_OR));
            chips = chips.child(h_flex().flex_none().gap_1().children(or).child(chip));
        }
        if keys.is_empty() {
            chips = chips.child(
                div()
                    .id(unbound_id)
                    .test_support()
                    .text_color(dim)
                    .child("unbound"),
            );
        }
        let saved = (self.saved == Some(id)).then(|| {
            div()
                .id(SharedString::from(format!("settings-key-{id}-saved")))
                .role(Role::Label)
                .aria_label("Saved")
                .test_support()
                .text_xs()
                .text_color(dim)
                .child("Saved")
        });
        let mut row = h_flex()
            .flex_shrink(1.)
            .min_w_0()
            .gap_1()
            .justify_end()
            .children(saved)
            .child(chips);
        if locked.is_none() {
            let reset = overridden.then(|| {
                let button = icon_button(id, "reset", Icons::RotateCcw, "Reset to default");
                activate(button, cx, move |this, window, cx| {
                    this.write_edit(KeymapEdit::Reset { id: id.to_owned() }, window, cx);
                })
            });
            let add = icon_button(id, "add", Icons::Plus, "Add shortcut");
            let add = activate(add, cx, move |this, window, cx| {
                this.start_recording(id, RecordSlot::Add, window, cx);
            });
            let remove = (!keys.is_empty()).then(|| {
                let button = icon_button(id, "remove", Icons::X, "Remove shortcut");
                activate(button, cx, move |this, window, cx| {
                    let keys = Vec::new();
                    let edit = KeymapEdit::Set {
                        id: id.to_owned(),
                        keys,
                    };
                    this.write_edit(edit, window, cx);
                })
            });
            row = row
                .child(slot(reset))
                .child(slot(Some(add)))
                .child(slot(remove));
        }
        row.into_any_element()
    }

    // The recording box: a pulsing dot and the prompt or the captured strokes, the modifiers
    // held now, and what Enter and Esc do.
    fn recorder(&self, id: &'static str, rec: &Recording, cx: &mut Context<Self>) -> AnyElement {
        let says: SharedString = match rec.captured() {
            Some(keys) => chip_keys(keys).into(),
            None => "Press keys…".into(),
        };
        let (dim, accent) = (theme::dim(cx), cx.theme().ring);
        let border = if rec.conflicted() {
            cx.theme().warning
        } else {
            accent
        };
        let dot = div()
            .size(px(6.))
            .flex_none()
            .rounded_full()
            .bg(accent)
            .with_animation(
                SharedString::from(format!("settings-key-{id}-pulse")),
                Animation::new(Duration::from_millis(1200))
                    .repeat()
                    .with_easing(pulsating_between(0.3, 1.)),
                |dot, delta| dot.opacity(delta),
            );
        let held = held_chip(rec.held()).map(|held| {
            div()
                .id(SharedString::from(format!("settings-key-{id}-held")))
                .role(Role::Label)
                .aria_label(SharedString::from(held.clone()))
                .test_support()
                .child(ui::key_chip(held, cx))
        });
        let (prompt, what): (Vec<AnyElement>, &str) = match rec.captured() {
            Some(keys) => (
                keys.split_whitespace()
                    .map(|stroke| ui::key_chip(chip_keys(stroke), cx).into_any_element())
                    .collect(),
                "Enter save · Esc cancel",
            ),
            None => (vec!["Press keys…".into_any_element()], "Esc cancel"),
        };
        h_flex()
            .id(SharedString::from(format!("settings-key-{id}-recorder")))
            .role(Role::Label)
            .aria_label(says)
            .test_support()
            .track_focus(&self.recorder_focus)
            .on_modifiers_changed(cx.listener(|this, e: &ModifiersChangedEvent, _, cx| {
                if let Some(rec) = this.recording.as_mut() {
                    rec.held = e.modifiers;
                    cx.notify();
                }
            }))
            .flex_none()
            .gap_2()
            .px_2()
            .min_h(px(22.))
            .border_1()
            .border_color(border)
            .rounded(px(4.))
            .child(dot)
            .children(prompt)
            .children(held)
            .child(div().text_xs().text_color(dim).child(what))
            .into_any_element()
    }

    // The line under a recording row: who else uses the capture, or why a stroke was refused.
    fn note(
        &self,
        id: &'static str,
        rec: &Recording,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if rec.conflicted() {
            return Some(self.conflict_line(id, rec, cx));
        }
        rec.rejected().map(|why| {
            let hint = hint_line(id, why.message(keymap::HOST_OS).into(), cx.theme().warning);
            h_flex()
                .w_full()
                .justify_end()
                .child(hint)
                .into_any_element()
        })
    }

    // Reset or remove: written at once, ending any recording and the last "Saved".
    fn write_edit(&mut self, edit: KeymapEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_recording(cx);
        self.saved = None;
        self.write(&edit, window, cx);
        cx.notify();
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
        let hint: SharedString = match rec.rejected() {
            Some(why) => why.message(keymap::HOST_OS).into(),
            None => format!("Also used by {}", users.join(", ")).into(),
        };
        h_flex()
            .id(SharedString::from(format!("settings-key-{id}-conflict")))
            .role(Role::Group)
            .test_support()
            .w_full()
            .gap_2()
            .justify_end()
            .child(hint_line(id, hint, cx.theme().warning))
            .child(
                ui::secondary(Button::new(SharedString::from(format!(
                    "settings-key-{id}-save-anyway"
                ))))
                .flex_none()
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
                .flex_none()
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

// A ghost icon button of a command row, `settings-key-{id}-{part}`, named by its tooltip.
fn icon_button(id: &str, part: &str, icon: IconName, name: &'static str) -> Button {
    Button::new(SharedString::from(format!("settings-key-{id}-{part}")))
        .ghost()
        .xsmall()
        .icon(icon)
        .tooltip(name)
        .accessibility_label(name)
}

// One fixed-width place for a row's icon button, kept when the button is absent so the
// buttons line up from row to row.
fn slot(button: Option<Button>) -> impl IntoElement {
    h_flex()
        .flex_none()
        .w(px(22.))
        .justify_center()
        .children(button)
}

// Why a stroke was refused or who else uses it, wrapping as text does under the row.
fn hint_line(id: &str, text: SharedString, color: Hsla) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("settings-key-{id}-hint")))
        .role(Role::Label)
        .aria_label(text.clone())
        .test_support()
        .flex_shrink(1.)
        .min_w_0()
        .text_right()
        .text_xs()
        .text_color(color)
        .child(text)
}

// Chip text for the modifiers held so far, named as key chips name them; None when none is.
fn held_chip(m: Modifiers) -> Option<String> {
    let mut stroke = Keystroke::parse("a").ok()?;
    stroke.modifiers = m;
    let mut parts = keymap::key_hint(&stroke.unparse(keymap::HOST_OS));
    parts.pop();
    (!parts.is_empty()).then(|| parts.join(" "))
}

// `button` running `act` on a click, and on Enter while focused: the dialog binds Enter to
// Confirm, which would otherwise win over the button's own activation and close Settings.
fn activate(
    button: Button,
    cx: &mut Context<SettingsView>,
    act: impl Fn(&mut SettingsView, &mut Window, &mut Context<SettingsView>) + Clone + 'static,
) -> Button {
    let on_enter = act.clone();
    button
        .on_click(cx.listener(move |this, _, window, cx| act(this, window, cx)))
        .on_action(cx.listener(move |this, _: &Confirm, window, cx| on_enter(this, window, cx)))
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
    // Two spellings of one key ("ctrl-s" and "secondary-s" off macOS) count as the same key.
    let mut seen = Vec::new();
    keys.retain(|k| {
        let strokes = user_keymap::parse_keys_with(k, keymap::HOST_OS)
            .map(|strokes| {
                let pairs: Vec<_> = strokes.into_iter().map(|s| (s.modifiers, s.key)).collect();
                pairs
            })
            .map_err(|_| k.clone());
        let fresh = !seen.contains(&strokes);
        seen.push(strokes);
        fresh
    });
    keys
}
