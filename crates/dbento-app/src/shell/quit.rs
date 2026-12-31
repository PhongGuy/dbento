//! What the window still has to write when it goes, or when the app quits around it.

use super::at_stake::named;
use super::*;
use crate::quit_save::{Job, report, run_bounded};
use std::sync::mpsc;

/// How long a window waits for the disk with its thread: a disk that hangs costs no more.
const WRITE_LIMIT: Duration = Duration::from_secs(3);

/// A tab's title and SQL at one moment.
type TabText = (EntityId, String, String);

impl Shell {
    /// What a quit still has to write, the most wanted first: every tab's draft, the active
    /// tab's ahead, then the queued history, which has the statements still running as cut short,
    /// then the layout (with a `window`) and state, whose write may wait for another process.
    pub(crate) fn quit_jobs(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Vec<Job> {
        // First and in memory only, so the history written below has what is still running.
        for tab in &self.tabs {
            let model = tab.read(cx).model().clone();
            model.update(cx, |m, cx| m.end_for_quit(cx));
        }
        if let Some(view) = self.settings_view() {
            view.update(cx, |v, cx| v.ai_queue_typed(cx));
        }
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
        jobs.extend(self.leaving_jobs());
        if let Some(window) = window {
            self.save_layout(window, cx);
        }
        jobs.push(self.history_log.read(cx).flush_job());
        let state = Arc::clone(&self.state_file);
        jobs.push(Box::new(move || save_state(&state)));
        jobs
    }

    /// Writes every tab's draft, then runs `rest`, all within `WRITE_LIMIT`; the tabs with text to
    /// keep whose draft is not known to be on disk by then.
    pub(super) fn write_drafts(
        &mut self,
        rest: Vec<Job>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<EntityId> {
        let (kept, ended) = mpsc::channel();
        let (mut jobs, mut wanted): (Vec<Job>, _) = (Vec::new(), Vec::new());
        for tab in &self.tabs {
            let id = tab.entity_id();
            let (keeps, op) = tab.update(cx, |t, cx| (t.keeps_text(cx), t.take_draft_op(cx)));
            let Some(op) = op else {
                continue;
            };
            if keeps {
                wanted.push(id);
            }
            let kept = kept.clone();
            jobs.push(Box::new(move || match op() {
                Ok(()) => drop(kept.send(id)),
                Err(e) => report(&format!("cannot save or remove a draft: {e}")),
            }));
        }
        jobs.extend(self.leaving_jobs());
        jobs.extend(rest);
        if !run_bounded(jobs, WRITE_LIMIT) {
            report("the last changes were not all written in time");
        }
        let kept: Vec<EntityId> = ended.try_iter().collect();
        wanted.retain(|id| !kept.contains(id));
        self.follow_drafts(cx);
        self.tell_moved(window, cx);
        wanted
    }

    /// Writes any state change no writer has reached yet, for a window about to close, which may
    /// end the process before a background write lands, or for one about to read the file.
    /// Whether that write went well; `ChangeQueue::kept` tells of one that failed before it.
    pub(super) fn flush_saved(&self) -> bool {
        let state = Arc::clone(&self.state_file);
        let (written, ended) = mpsc::channel();
        let job: Job = Box::new(move || match state.write() {
            Ok(()) => drop(written.send(())),
            Err(e) => report(&format!("cannot save the app state: {e}")),
        });
        run_bounded(vec![job], WRITE_LIMIT) && ended.try_recv().is_ok()
    }

    fn texts(&self, cx: &App) -> Vec<TabText> {
        let text = |tab: &Entity<QueryTab>| {
            let t = tab.read(cx);
            (tab.entity_id(), t.title(), t.sql(cx))
        };
        self.tabs.iter().map(text).collect()
    }

    /// Whether a close of the window has begun: it asks something, or waits for a commit or the
    /// sessions. A question about open transactions counts whatever asked it.
    pub(crate) fn close_under_way(&self) -> bool {
        self.closing
            || self.commit_waiting
            || self.txn_asking
            || self.asking.as_ref().is_some_and(|q| q.window_close)
    }

    /// Begins the wait for the sessions, remembering the text that was written or agreed to be
    /// lost by now; which close it is.
    pub(super) fn begin_closing(&mut self, cx: &mut Context<Self>) -> u64 {
        self.closing = true;
        self.closes += 1;
        self.closing_texts = self.texts(cx);
        self.closes
    }

    /// Writes what was typed and changed while the sessions closed. Whether the window has to
    /// stay, since a question now names text that could not be written.
    pub(super) fn late_text_stays(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.asking.take() {
            Some(q) if q.late => {
                self.asking = Some(q);
                return true;
            }
            Some(q) => q.dialog.dialog.close(window, cx),
            None => {}
        }
        let state = Arc::clone(&self.state_file);
        let unkept = self.write_drafts(vec![Box::new(move || save_state(&state))], window, cx);
        let now = self.texts(cx);
        let typed = |t: &&TabText| unkept.contains(&t.0) && !self.closing_texts.contains(t);
        let lost: Vec<&str> = now
            .iter()
            .filter(typed)
            .map(|(_, t, _)| t.as_str())
            .collect();
        let Some(texts) = named("text", "in", &lost).filter(|_| !self.close_confirmed) else {
            return false;
        };
        let detail = format!(
            "Dbento could not save {texts}, typed while the sessions closed. Closing now loses it."
        );
        let answers = Answers {
            keep: "Keep open",
            go: "Close anyway",
        };
        self.ask_once("Close Dbento?", detail, answers, window, cx, |s, w, _| {
            s.waiting = None;
            w.remove_window();
        });
        if let Some(q) = &mut self.asking {
            q.late = true;
        }
        true
    }

    /// Takes the window back from a close whose sessions may have ended: each tab is as Disconnect
    /// leaves it, the explorer and the team sync start anew, and the workspace files are reread.
    pub(super) fn stay_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closing = false;
        // The wait still under way belongs to a close that is off, so it removes nothing.
        self.closes += 1;
        self.closing_texts.clear();
        for tab in &self.tabs {
            let model = tab.read(cx).model().clone();
            model.update(cx, |m, cx| m.reopen(cx));
        }
        if let Some(sidebar) = &self.sidebar {
            sidebar.update(cx, |s, cx| s.reopen_catalogs(cx));
        }
        if self.file.is_none()
            && let Some(ws) = self.workspace.clone()
        {
            self.start_team(ws.dir(), window, cx);
            // Changes to the files went unheard while the window closed.
            self.reread_workspace_files(window, cx);
            self.check_put_off(window, cx);
        }
        self.sync_links(cx);
        cx.notify();
    }
}
