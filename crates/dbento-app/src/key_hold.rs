//! Keeps a held Enter, Space or Escape to the dialog it was pressed in: once a dialog opens or
//! closes under the key, its repeats do nothing until it is let go. Bindings run on every repeat
//! and X11 reports each as a fresh press, so the press is judged at the window's root.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::base::{Root, RootPlugin};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::dialog::DialogId;
use gpui_kit::{
    App, Context, Div, Empty, InteractiveElement as _, IntoElement, KeyUpEvent, Keystroke, Render,
    Stateful, Subscription, Window,
};

// Where a release may have reached no one, a key silent this long counts as let go. Meant to
// outlast the delay before a held key first repeats, which each system lets the user set.
const SILENCE: Duration = Duration::from_secs(2);

/// Guards every window opened after this. Runs once, after the kit's own init.
pub fn install(cx: &mut App) {
    Root::register_plugin::<KeyHold>(cx, KeyHold::new);
}

// The key that is down, as far as this window has seen.
struct Held {
    key: &'static str,
    // The dialog on top when it was pressed.
    dialog: Option<DialogId>,
    // A dialog has opened or closed since, so the key does nothing more.
    spent: bool,
    // Its release may go, or have gone, unreported.
    unseen: bool,
    at: Instant,
}

impl Held {
    // Whether it counts as let go by `now`, though no release was reported.
    fn let_go(&self, now: Instant) -> bool {
        self.unseen && now.saturating_duration_since(self.at) >= SILENCE
    }
}

type Slot = Rc<RefCell<Option<Held>>>;

struct KeyHold {
    held: Slot,
    _subs: [Subscription; 3],
}

impl KeyHold {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let held = Slot::default();
        let home = window.window_handle();
        let slot = Rc::clone(&held);
        Self {
            held,
            _subs: [
                // Interceptors hear the keys of every window, and before any binding takes them.
                cx.intercept_keystrokes(move |event, window, cx| {
                    if window.window_handle() == home && spent(&slot, &event.keystroke, window, cx)
                    {
                        cx.stop_propagation();
                    }
                }),
                // A key let go in another window is never reported here.
                cx.observe_window_activation(window, |hold, _, _| *hold.held.borrow_mut() = None),
                // Told when a frame takes the focus from a drawn element to none. A press that
                // starts with none is judged as it comes.
                cx.on_focus_lost(window, |hold, _, _| {
                    if let Some(held) = hold.held.borrow_mut().as_mut() {
                        held.unseen = true;
                    }
                }),
            ],
        }
    }
}

// Takes note of a press and says whether it is the rest of one a dialog already ended.
fn spent(slot: &Slot, press: &Keystroke, window: &mut Window, cx: &mut App) -> bool {
    // A modifier tapped meanwhile does not stop the held key from repeating.
    if press.is_modifier_key() {
        return false;
    }
    let mut slot = slot.borrow_mut();
    let key = match press.key.as_str() {
        "enter" => "enter",
        "space" => "space",
        "escape" => "escape",
        _ => {
            *slot = None;
            return false;
        }
    };
    let now = cx.background_executor().now();
    let dialog = window.active_dialog(cx);
    // macOS may not report the release of a key pressed with Cmd.
    let unseen = press.modifiers.platform
        || !(window.focused(cx)).is_some_and(|focus| focus.is_rendered(window));
    match slot.as_mut().filter(|h| h.key == key && !h.let_go(now)) {
        Some(held) => {
            held.spent |= held.dialog != dialog;
            held.unseen |= unseen;
            held.at = now;
            held.spent
        }
        None => {
            *slot = Some(Held {
                key,
                dialog,
                spent: false,
                unseen,
                at: now,
            });
            false
        }
    }
}

impl RootPlugin for KeyHold {
    // Seen on each frame as well as each press, so a dialog that comes and goes between two
    // repeats ends the press too.
    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(held) = self.held.borrow_mut().as_mut() {
            held.spent |= held.dialog != window.active_dialog(cx);
        }
    }

    // It draws nothing, so the inspector never picks it.
    fn has_open_layers(&self, _: &App) -> bool {
        false
    }

    // The root surface is above the dialogs in the key tree, so a release passes it first
    // whenever a drawn element holds the focus.
    fn style(&self, surface: &mut Stateful<Div>, _: &mut Window, _: &mut App) {
        let slot = Rc::clone(&self.held);
        surface
            .interactivity()
            .capture_key_up(move |event: &KeyUpEvent, _, _| {
                // By key alone: a modifier is often let go before it.
                slot.borrow_mut()
                    .take_if(|held| held.key == event.keystroke.key);
            });
    }
}

impl Render for KeyHold {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}
