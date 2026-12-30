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
    // The last focus drawn was inside the saved queries panel.
    in_queries: bool,
    // The last one drawn outside it, which gets the focus back when the panel goes. Weak, so a
    // view that is dropped still loses its focus.
    outside: Option<WeakFocusHandle>,
}

impl Shell {
    /// Takes the focus off a workspace being closed; the tabs opened next take it from the shell.
    /// A dialog that outlives the workspace keeps it, and hands it to those tabs as it closes.
    pub(super) fn land_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_repair.landing = true;
        self.focus_repair.covered = self.focus_repair.started && window.has_active_dialog(cx);
        self.focus_repair.in_queries = false;
        self.focus_repair.outside = None;
        if !self.focus_repair.covered {
            window.focus(&self.focus, cx);
        }
    }

    /// Whether a dialog that outlived a workspace change covers the tabs, so none may take the
    /// focus, even while nothing has it.
    pub(super) fn covered(&self) -> bool {
        self.focus_repair.covered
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
                let panel = self.queries_panel.as_ref().map(|p| p.focus_handle(cx));
                self.focus_repair.in_queries = panel.is_some_and(|p| p.contains(&focus, window));
                if !self.focus_repair.in_queries {
                    self.focus_repair.outside = Some(focus.downgrade());
                }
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

    // Out of the saved queries panel, back to what had the focus before it, else to the shown
    // tab's editor, which also has it after a workspace change. Any other loss goes to the
    // shell, so keys meant for the view that went away never type into the SQL.
    fn send_focus_home(&self, window: &mut Window, cx: &mut Context<Self>) {
        let repair = &self.focus_repair;
        // Something inside the panel went, not the panel: the focus stays in it.
        if repair.in_queries
            && let Some(panel) = self.queries_panel.as_ref().map(|p| p.read(cx))
            && panel.focus_handle(cx).is_rendered(window)
        {
            let filter = panel.filter_state().focus_handle(cx);
            return window.focus(&filter, cx);
        }
        let before = (repair.outside.as_ref().filter(|_| repair.in_queries))
            .and_then(WeakFocusHandle::upgrade)
            .filter(|before| before.is_rendered(window));
        let editor = (self.tab().filter(|_| repair.landing || repair.in_queries))
            .map(|tab| tab.read(cx).editor().focus_handle(cx))
            .filter(|editor| editor.is_rendered(window));
        window.focus(
            before.as_ref().or(editor.as_ref()).unwrap_or(&self.focus),
            cx,
        );
    }
}
