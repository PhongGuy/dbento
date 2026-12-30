//! What a tab still records when the app quits around it, with no time to close its session.

use gpui_kit::Context;

use super::TabModel;
use crate::runner::{Runner, StopReason};

impl TabModel {
    /// Ends the tab's statements for a quit: what the runner has already told is applied, and
    /// a statement still without an end is recorded as a window close records it. It cancels
    /// nothing and waits for nothing, and the tab hears no later event.
    pub(crate) fn end_for_quit(&mut self, cx: &mut Context<Self>) {
        self.pump = None;
        if let Some(events) = self.runner.as_ref().map(Runner::events) {
            // Counted once, so a runner that keeps sending cannot hold up the quit.
            for _ in 0..events.len() {
                let Ok(event) = events.try_recv() else { break };
                self.apply(event);
            }
        }
        self.finish_unfinished(StopReason::Closed);
        self.flush_history(cx);
    }
}
