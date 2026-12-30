//! The repair of a lost focus: a view that goes away with the focus in it, or a dialog that gives
//! it back to one, would leave the window-wide keys with no element to start from.

use super::*;

// How long a window without focus is left alone: a closing dialog drops the focus on purpose and
// gives it back when its animation ends, 250 ms later.
const FOCUSLESS: Duration = Duration::from_millis(300);

/// What the shell remembers between frames to repair the focus.
#[derive(Default)]
pub(super) struct FocusRepair {
    // The workspace changed and no frame since has shown a living focus, so the caret belongs to
    // the new content rather than to whatever a menu or dialog hands it back to.
    landing: bool,
    // A dialog outlives that change and keeps the keys: the tab shown behind it takes none.
    covered: bool,
    // The shell has been drawn. Before that the window has no dialogs, nor can it be asked.
    started: bool,
    // Runs while nothing has the focus.
    wait: Option<Task<()>>,
}

impl Shell {
    /// Takes the focus off a workspace being closed; the tabs opened next take it from the shell.
    /// A dialog that outlives the workspace keeps it, and hands it to those tabs as it closes.
    pub(super) fn land_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_repair.landing = true;
        self.focus_repair.covered = self.focus_repair.started && window.has_active_dialog(cx);
        if !self.focus_repair.covered {
            window.focus(&self.focus, cx);
        }
    }

    /// The focus of a dialog that outlived a workspace change, which no tab may take from it.
    pub(super) fn covering_focus(&self, window: &Window, cx: &App) -> Option<FocusHandle> {
        window.focused(cx).filter(|_| self.focus_repair.covered)
    }

    /// Judges the focus once the frame being rendered is drawn. Moving the focus redraws every
    /// view, so each new place it goes to is judged.
    pub(super) fn watch_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_repair.started = true;
        let seen = window.focused(cx);
        cx.defer_in(window, move |this, window, cx| {
            // Moved since: the frame that draws its new place judges it.
            if window.focused(cx) == seen {
                this.judge_focus(seen, window, cx);
            }
        });
    }

    fn judge_focus(
        &mut self,
        seen: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An open dialog keeps the focus inside itself.
        if window.has_active_dialog(cx) {
            // A wait begun before it opened would end in the middle of its own closing.
            self.focus_repair.wait = None;
            return;
        }
        match seen {
            // The dialog gave the keys back to the shell, which had them before the new tabs came.
            Some(focus) if self.focus_repair.covered && focus == self.focus => {
                self.focus_repair.covered = false;
                self.send_focus_home(window, cx);
            }
            Some(focus) if focus.is_rendered(window) => {
                self.focus_repair.covered = false;
                self.focus_repair.landing = false;
                self.focus_repair.wait = None;
            }
            Some(_) => self.send_focus_home(window, cx),
            None if self.focus_repair.wait.is_none() => {
                self.focus_repair.wait = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(FOCUSLESS).await;
                    let _ = this.update_in(cx, |shell, window, cx| {
                        shell.focus_repair.wait = None;
                        if window.focused(cx).is_none() && !window.has_active_dialog(cx) {
                            shell.send_focus_home(window, cx);
                        }
                    });
                }));
            }
            None => {}
        }
    }

    // After a workspace change to the shown tab's editor, as at a start. Any other loss goes to
    // the shell, so keys meant for the view that went away never type into the SQL.
    fn send_focus_home(&self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = (self.tab().filter(|_| self.focus_repair.landing))
            .map(|tab| tab.read(cx).editor().focus_handle(cx))
            .filter(|editor| editor.is_rendered(window));
        window.focus(editor.as_ref().unwrap_or(&self.focus), cx);
    }
}
