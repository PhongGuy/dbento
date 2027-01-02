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
    // Whether it counts as let go by `now`, though no release was reported. The system's word on
    // the press, where it gives one, goes before the silence.
    fn let_go(&self, now: Instant, repeat: Option<bool>) -> bool {
        let silent = now.saturating_duration_since(self.at) >= SILENCE;
        self.unseen && repeat.map_or(silent, |repeat| !repeat)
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
                    if window.window_handle() == home
                        && spent(&slot, &event.keystroke, repeat(), window, cx)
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

// Whether the key press being handled is a repeat, where the system can be asked. AppKit raises
// an exception when any event but a key press is asked, so the type is checked first.
#[cfg(target_os = "macos")]
fn repeat() -> Option<bool> {
    use objc2_app_kit::{NSApplication, NSEventType};
    let main = objc2::MainThreadMarker::new()?;
    let event = NSApplication::sharedApplication(main).currentEvent()?;
    (event.r#type() == NSEventType::KeyDown).then(|| event.isARepeat())
}
#[cfg(not(target_os = "macos"))]
fn repeat() -> Option<bool> {
    None
}

// Takes note of a press and says whether it is the rest of one a dialog already ended. `repeat`
// is the system's word on whether the key was down already.
fn spent(
    slot: &Slot,
    press: &Keystroke,
    repeat: Option<bool>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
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
    match slot
        .as_mut()
        .filter(|h| h.key == key && !h.let_go(now, repeat))
    {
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

#[cfg(test)]
mod tests {
    use super::{Slot, spent};
    use futures_util::FutureExt as _;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Context, Empty, IntoElement, Keystroke, Render,
        TestAppContext, Window,
    };
    use std::time::Duration;

    struct Blank;
    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            Empty
        }
    }

    /// A window where Cmd+Enter went down in a dialog that has closed since.
    struct Closed {
        win: AnyWindowHandle,
        slot: Slot,
    }
    impl Closed {
        fn new(cx: &mut TestAppContext) -> Self {
            cx.update(crate::theme::init_kit);
            let opening = cx.update(|cx| {
                let options = gpui_kit::WindowOptions::default();
                gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| Blank))
            });
            cx.run_until_parked();
            let (win, _) = opening.now_or_never().unwrap().unwrap();
            let slot = Slot::default();
            let this = Self { win, slot };
            cx.update_window(win, |_, w, cx| w.open_dialog(cx, |dialog, _, _| dialog))
                .unwrap();
            assert!(!this.press(cx, "super-enter", Some(false)), "it acts");
            cx.update_window(win, |_, w, cx| w.close_dialog(cx))
                .unwrap();
            this
        }
        /// Whether a press the system calls a repeat or not, or says nothing of, is used up.
        fn press(&self, cx: &mut TestAppContext, key: &'static str, repeat: Option<bool>) -> bool {
            let (slot, key) = (Slot::clone(&self.slot), Keystroke::parse(key).unwrap());
            cx.update_window(self.win, move |_, w, cx| spent(&slot, &key, repeat, w, cx))
                .unwrap()
        }
    }

    #[gpui_kit::test]
    fn quick_cmd_taps_all_count_when_the_system_says_they_are_fresh(cx: &mut TestAppContext) {
        let closed = Closed::new(cx);
        for tap in 0..5 {
            cx.executor().advance_clock(Duration::from_millis(100));
            assert!(!closed.press(cx, "super-enter", Some(false)), "tap {tap}");
        }
    }

    #[gpui_kit::test]
    fn a_repeat_the_system_reports_stays_used_up_however_late(cx: &mut TestAppContext) {
        for key in ["super-enter", "enter"] {
            let closed = Closed::new(cx);
            for _ in 0..2 {
                cx.executor().advance_clock(Duration::from_secs(3));
                assert!(closed.press(cx, key, Some(true)), "{key}");
            }
        }
    }

    #[gpui_kit::test]
    fn silence_decides_where_the_system_says_nothing(cx: &mut TestAppContext) {
        for (gap, used_up) in [(1999, true), (2000, false)] {
            let closed = Closed::new(cx);
            cx.executor().advance_clock(Duration::from_millis(gap));
            assert_eq!(closed.press(cx, "enter", None), used_up, "{gap} ms");
        }
    }
}
