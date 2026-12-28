//! Closing one result: when it may close, what closing does to its stream and edits, and what
//! opens a closed one again. A child module, so it reads `TabModel`'s private state.

use dbento_core::{Engine, Writes, changes_session};
use gpui_kit::Context;

use super::{Discard, SaveState, StatementResult, TabModel, result_ranges};

const COUNTING: &str = "count running";

impl TabModel {
    /// Result `ix` unless it was closed; None past the last one.
    pub fn open_result(&self, ix: usize) -> Option<&StatementResult> {
        self.results.get(ix).filter(|r| !r.closed)
    }

    /// Whether any result is still open.
    pub fn any_open(&self) -> bool {
        self.results.iter().any(|r| !r.closed)
    }

    /// Whether the last open result was closed, so the editor has the tab to itself. The next
    /// result ends it, as does an error only the pane can show, and while such an
    /// error stands the last close does not set it; a run starting changes nothing.
    pub fn pane_closed(&self) -> bool {
        self.pane_closed
    }

    /// Why result `ix` may not close now, in the kept-results notice's words. None when it may,
    /// though one holding staged edits still asks, and for one already closed or never there.
    pub fn close_refusal(&self, ix: usize) -> Option<&'static str> {
        let r = self.open_result(ix)?;
        if self.key_view.is_some() || self.object_view.is_some() || self.message_view.is_some() {
            Some("key or object view")
        } else if self.export.is_some() {
            Some("export running")
        } else if self.counting() == Some(ix) {
            Some(COUNTING)
        } else if self.save != SaveState::Idle || self.applied.is_some() || self.prompt.is_some() {
            Some("staged edits")
        } else if r.store.end().is_some() {
            None
        } else {
            self.cut_refusal(r)
        }
    }

    /// Closes result `ix`: stops it if it still loads, frees its rows and hides it. One holding
    /// staged edits asks to discard them first. True once closed; false when it asked, when
    /// `close_refusal` names a reason, and when there is nothing to close.
    pub fn close_result(&mut self, ix: usize, cx: &mut Context<Self>) -> bool {
        if self.open_result(ix).is_none() || self.close_refusal(ix).is_some() {
            return false;
        }
        if ix == 0 && !self.ask_discard(Discard::Close(ix), cx) {
            return false;
        }
        self.shut(ix);
        cx.notify();
        true
    }

    // Discard was answered for result `ix`. A save, export or count may have begun under the
    // question; the result and its edits then stay, and the tab says why.
    pub(super) fn close_discarding(&mut self, ix: usize) {
        if let Some(reason) = self.close_refusal(ix) {
            self.notice = Some(format!("Kept Result {} ({reason}).", ix + 1));
        } else if self.open_result(ix).is_some() {
            self.shut(ix);
        }
    }

    fn shut(&mut self, ix: usize) {
        // Edits, conflicts and kept rows all describe the first result's rows.
        if ix == 0 {
            self.edits.clear();
            self.edit_history.clear();
            self.banner = None;
            self.clear_conflicts();
            self.kept.clear();
            self.kept_check.clear();
        }
        let loading = self
            .open_result(ix)
            .is_some_and(|r| r.store.end().is_none());
        // A second Stop would fire the cancel that the first one held back.
        if loading && !self.stop_asked && !self.target_queued {
            self.stop_loading();
        }
        if let Some(r) = self.results.get_mut(ix) {
            r.closed = true;
            r.store.release_rows();
        }
        // An error of the session shows in the pane alone, so it keeps the pane open.
        self.pane_closed = !self.any_open() && self.error.is_none() && self.failure.is_none();
    }

    // Why the stream of unended `r` may not be cut. Every doubt refuses: the runner tells of a
    // manual run's transaction and of a script's changed settings only after the fact.
    fn cut_refusal(&self, r: &StatementResult) -> Option<&'static str> {
        if self.txn.open() || self.manual {
            Some("open transaction")
        } else if self.counting().is_some() {
            // Another result's count holds the session, and the cancel would hit it.
            Some(COUNTING)
        } else if self.settings_changed || self.script_changed_settings(r.stmt) {
            Some("session settings changed")
        } else if self.confirm.is_some()
            || r.plan.is_some()
            || !self.only_reads(r)
            || !self.runs_last(r.stmt)
        {
            Some("running")
        } else if !self.no_hidden_txn() {
            Some("may hold a transaction")
        } else {
            None
        }
    }

    // Whether a statement before `stmt` in this run changed what a reopened session would lose,
    // which the runner tells only once the run has ended.
    fn script_changed_settings(&self, stmt: usize) -> bool {
        (self.results.iter()).any(|r| {
            let changes = |engine| changes_session(engine, &r.sql);
            r.stmt < stmt && r.engine.is_none_or(changes)
        })
    }

    // Whether `r` surely writes nothing. A continuation is no `Executing` of its own, so there
    // the browse's first answer stands.
    fn only_reads(&self, r: &StatementResult) -> bool {
        match self.executing.filter(|&(stmt, ..)| stmt == r.stmt) {
            Some((_, _, writes, can_persist)) => {
                writes == Writes::No && !can_persist && r.writes.is_none_or(|w| w == Writes::No)
            }
            None => r.writes == Some(Writes::No),
        }
    }

    // Whether stopping `stmt` skips no later statement: only a run's last one pauses or parks.
    // Until then the text tells, except where one range runs as several statements.
    fn runs_last(&self, stmt: usize) -> bool {
        let parks = self.paused == Some(stmt)
            || self
                .cap
                .as_ref()
                .is_some_and(|c| c.stmt == stmt && !c.ended);
        parks
            || self.append.is_some()
            || self.run_text.as_ref().is_some_and(|(engine, text)| {
                !matches!(engine, Engine::Mssql | Engine::Surrealdb)
                    && result_ranges(*engine, text).len() == stmt + 1
            })
    }

    // Whether the model would know of an open transaction: the engine reports one, the session
    // cannot write, or the engine has none that outlives a statement. SurrealDB sends a BEGIN and
    // all that follows it as one unit, and only a unit of one statement parks.
    fn no_hidden_txn(&self) -> bool {
        let conn = self.spec.workspace.connection(&self.spec.connection);
        self.read_only == Some(true)
            || self.tracks_txn()
            || conn.is_some_and(|c| {
                matches!(
                    c.engine(),
                    Engine::Mongodb | Engine::Surrealdb | Engine::Dynamodb | Engine::S3
                )
            })
    }

    // Opens the result of `stmt` again if it was closed: something its user has not seen landed.
    pub(super) fn open_again(&mut self, stmt: usize) {
        if let Some(r) = (self.results.iter_mut()).find(|r| r.stmt == stmt && r.closed) {
            r.closed = false;
            self.pane_closed = false;
        }
    }

    // Whether statement `stmt`'s result was closed.
    pub(super) fn is_closed(&self, stmt: usize) -> bool {
        self.results.iter().any(|r| r.stmt == stmt && r.closed)
    }
}
