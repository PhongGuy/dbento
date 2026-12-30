//! What the window still has to write when it goes, or when the app quits around it.

use super::*;
use crate::quit_save::{Job, report};

impl Shell {
    /// What a quit still has to write, the most wanted first: every tab's draft, the active
    /// tab's ahead, then the layout (with a `window`) and state, then the queued history.
    pub(crate) fn quit_jobs(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Vec<Job> {
        let mut order: Vec<usize> = (0..self.tabs.len()).collect();
        order.sort_by_key(|&ix| self.active != Some(ix));
        let mut jobs: Vec<Job> = Vec::new();
        for ix in order {
            if let Some(op) = self.tabs[ix].update(cx, |t, cx| t.take_draft_op(cx)) {
                jobs.push(Box::new(move || {
                    if let Err(e) = op() {
                        report(&format!("cannot save a draft: {e}"));
                    }
                }));
            }
        }
        if let Some(window) = window {
            self.save_layout(window, cx);
        }
        let state = Arc::clone(&self.state_file);
        jobs.push(Box::new(move || save_state(&state)));
        jobs.push(self.history_log.read(cx).flush_job());
        jobs
    }

    /// Writes what was typed and changed while the sessions closed, now and on this thread,
    /// since the window is about to go.
    pub(super) fn flush_late(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let Err(e) = tab.update(cx, |t, cx| t.flush_draft(cx)) {
                report(&format!("cannot save a draft: {e}"));
            }
        }
        self.flush_saved();
    }
}
