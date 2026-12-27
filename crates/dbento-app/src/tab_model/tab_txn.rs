//! The tab's manual transaction: its mode, Commit and Roll back, and the idle clock that rolls
//! a forgotten transaction back. A child module, so it reads `TabModel`'s private state.

use async_channel::Receiver;
use dbento_core::{Engine, TransactionMode, TxnState};
use gpui_kit::Context;
use std::time::SystemTime;

use super::{Fence, SaveState, TabModel, fence_text};
use crate::runner::Command;
use crate::txn::{
    self, IDLE_ROLLED_BACK, IdleStep, MODE_TXN_OPEN, SAVE_IN_TXN, TXN_TICK, TabTxn, TxnClock,
    TxnOutcome, TxnReport, lost_text,
};

impl TabModel {
    /// The tab's transaction: its mode, the last report and any waiting end.
    pub fn txn(&self) -> &TabTxn {
        &self.txn
    }

    /// Why the Auto / Manual switch is off, or `None` when it may be used.
    pub fn mode_blocked(&self) -> Option<String> {
        if self.txn.open() {
            return Some(MODE_TXN_OPEN.to_owned());
        }
        self.manual_blocked()
    }

    /// Sets the tab's mode; false, changing nothing, while `mode_blocked` says why not.
    pub fn set_txn_mode(&mut self, mode: TransactionMode, cx: &mut Context<Self>) -> bool {
        if self.mode_blocked().is_some() {
            return false;
        }
        self.txn.set_mode(mode);
        cx.notify();
        true
    }

    /// Commit is offered: a healthy open transaction, nothing running or saving, a runner to
    /// send it to, and no fence that turned the connection read-only.
    pub fn can_commit(&self) -> bool {
        self.txn.report().state == TxnState::Open
            && self.end_ready()
            && self.save == SaveState::Idle
            && self.fence
                != Some(Fence::Changed {
                    now_read_only: true,
                })
    }

    /// Roll back is offered: an open or failed transaction, nothing running, and a runner.
    pub fn can_roll_back(&self) -> bool {
        self.txn.open() && self.end_ready()
    }

    /// Asks the runner to commit (`commit`) or roll back; the receiver gets the outcome once.
    /// A rollback first stops a running statement and abandons a save in progress. None when
    /// the end is not allowed.
    pub fn end_txn(
        &mut self,
        commit: bool,
        cx: &mut Context<Self>,
    ) -> Option<Receiver<TxnOutcome>> {
        let allowed = if commit {
            self.can_commit()
        } else {
            self.txn.open() && !self.txn.ending() && self.runner.is_some()
        };
        if !allowed {
            return None;
        }
        if !commit {
            // The runner takes commands in order, so the Stop lands before the Rollback.
            if self.running() {
                self.stop_run();
            }
            self.abort_save(cx);
        }
        let done = self.txn.begin_end(commit);
        if let Some(r) = &self.runner {
            r.send(if commit {
                Command::Commit
            } else {
                Command::Rollback
            });
        }
        cx.notify();
        Some(done)
    }

    /// A waiter on the Commit or Roll back already under way, or None when none is.
    pub fn pending_txn_end(&mut self) -> Option<Receiver<TxnOutcome>> {
        let commit = self.txn.ending_commit()?;
        Some(self.txn.begin_end(commit))
    }

    /// Holds the idle clock still while a question about the transaction is up; a release
    /// restarts it.
    pub fn hold_txn(&mut self, held: bool, cx: &mut Context<Self>) {
        self.txn.hold(held, (self.clock)());
        cx.notify();
    }

    /// The user keeps the transaction open: the idle clock starts again.
    pub fn keep_txn_open(&mut self, cx: &mut Context<Self>) {
        self.txn.keep_open((self.clock)());
        cx.notify();
    }

    /// Replaces the wall clock the idle timer reads.
    pub fn set_clock(&mut self, clock: TxnClock) {
        self.clock = clock;
    }

    /// Runs the idle ticker while a transaction is open and drops it otherwise; the pump calls
    /// it after each burst of events.
    pub fn flush_txn(&mut self, cx: &mut Context<Self>) {
        if !self.txn.open() {
            self.txn_ticker = None;
            return;
        }
        if self.txn_ticker.is_some() {
            return;
        }
        self.txn_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TXN_TICK).await;
                if this.update(cx, |m, cx| m.txn_tick(cx)).is_err() {
                    return;
                }
            }
        }));
    }

    // One tick of the idle clock: a running statement is activity; a deadline passed rolls
    // back at once. Every tick repaints, so the elapsed time moves.
    fn txn_tick(&mut self, cx: &mut Context<Self>) {
        let now = (self.clock)();
        if self.running() {
            self.txn.keep_open(now);
        } else if self.txn.tick(now) == IdleStep::RollBack && self.end_txn(false, cx).is_some() {
            self.notice = Some(IDLE_ROLLED_BACK.into());
        }
        cx.notify();
    }

    // Commit and Roll back both need an end not already on its way, a settled tab and a runner.
    fn end_ready(&self) -> bool {
        !self.txn.ending() && !self.running() && self.runner.is_some()
    }

    // Why Manual may not run on this tab, the open transaction aside: an engine without
    // transaction control, a read-only session or connection, or a table tab.
    fn manual_blocked(&self) -> Option<String> {
        let Some(config) = self.spec.workspace.connection(&self.spec.connection) else {
            return Some(fence_text(Fence::Gone).to_owned());
        };
        let read_only = config.read_only()
            || self.read_only == Some(true)
            || self.fence
                == Some(Fence::Changed {
                    now_read_only: true,
                });
        txn::mode_blocked(config.engine(), read_only, self.browses())
    }

    /// The `manual` flag of a new run: Manual mode on a tab that may hold a transaction.
    pub(super) fn manual_run(&self) -> bool {
        self.txn.mode() == TransactionMode::Manual && self.manual_blocked().is_none()
    }

    /// The mode the spec's connection starts a tab in.
    pub(super) fn default_txn_mode(&self) -> TransactionMode {
        self.spec
            .workspace
            .connection(&self.spec.connection)
            .map_or(TransactionMode::Auto, |c| c.transaction_mode())
    }

    /// The runner's report on the session's transaction; an open one is activity.
    pub(super) fn txn_reported(
        &mut self,
        state: TxnState,
        statements: u64,
        since: Option<SystemTime>,
    ) {
        let report = TxnReport {
            state,
            statements,
            since,
        };
        let undone = self.txn.ending_commit() == Some(false);
        self.txn.observe(report, (self.clock)());
        if !self.txn.open() {
            self.block_ended(undone);
        }
    }

    /// The session died with `statements` in its open block: a waiting end fails and the tab
    /// says what was lost, and with `may_keep` what may have stayed.
    pub(super) fn txn_lost(&mut self, statements: u64, may_keep: bool) {
        self.txn.lost(statements, may_keep);
        self.block_ended(true);
        self.notice = Some(lost_text(statements, may_keep));
    }

    /// A manual run stopped before statement `stmt` because its transaction had ended; the
    /// tab says which statements did not run, in the words of the run's engine.
    pub(super) fn txn_ended(&mut self, stmt: usize) {
        if let Some(engine) = self.run_engine() {
            self.notice = Some(txn::ended_text(engine, stmt));
        }
    }

    // The engine the last run went to, else the connection's.
    fn run_engine(&self) -> Option<Engine> {
        match &self.run_text {
            Some((engine, _)) => Some(*engine),
            None => self
                .spec
                .workspace
                .connection(&self.spec.connection)
                .map(|c| c.engine()),
        }
    }

    /// A Commit, Rollback or begin failed; the transaction stays as it was and the tab says why.
    pub(super) fn txn_failed(&mut self, message: String) {
        self.txn.end_failed(message.clone());
        self.notice = Some(message);
    }

    /// The session went away without the runner saying so: an open transaction is lost, a
    /// waiting end fails, and the tab shows none open.
    pub(super) fn txn_gone(&mut self) {
        if self.txn.open() {
            let may_keep = txn::may_keep_on(self.run_engine());
            self.txn.lost(self.txn.report().statements, may_keep);
            self.txn.observe(TxnReport::IDLE, (self.clock)());
        }
        self.block_ended(false);
        self.txn_ticker = None;
    }

    /// Refuses Save while a transaction is open, saying why; the staged edits stay.
    pub(super) fn save_refused_in_txn(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.txn.open() {
            return false;
        }
        self.banner = Some(SAVE_IN_TXN.into());
        cx.notify();
        true
    }
}
