//! History entries for writes that start as their tab lets its runner go. The model hears no
//! event of a retired runner, so its `Closing` passes them here and the history log gets them.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use async_channel::{Receiver, Sender};
use dbento_core::{Engine, HistoryEntry, HistoryOutcome, Writes};
use futures_util::future::{Either, select};
use gpui_kit::{AsyncApp, Context, Entity, Task};

use super::{Aftermath, TabModel, history_sql};
use crate::history::{HistoryLog, history_outcome};
use crate::runner::{Event, StatementEnd, StopReason};

/// How long a write's own end is waited for before it is recorded in doubt, counted from the first
/// write held, so a later one gets less; well inside the time a quit gives its sessions.
const END_WAIT: Duration = Duration::from_secs(3);

/// A `Closing`'s way to the history: it can be dropped at any time, which records what is held.
pub(super) struct LateLog {
    events: Sender<Event>,
    /// Closes once every entry is written.
    written: Receiver<()>,
}

impl LateLog {
    /// Passes on `event` when it bears on whether a write was saved.
    pub(super) fn tell(&self, event: Event) {
        if matches!(
            event,
            Event::Executing { .. }
                | Event::StatementDone { .. }
                | Event::SettleFailed { .. }
                | Event::RunDone { .. }
        ) {
            let _ = self.events.try_send(event);
        }
    }

    /// Ends the telling and waits until the history file has every entry.
    pub(super) async fn finish(self) {
        drop(self.events);
        let _ = self.written.recv().await;
    }
}

/// A write that started unheard and is not recorded yet.
struct Held {
    run_id: u64,
    stmt: usize,
    sql: String,
    at: SystemTime,
    writes: Writes,
    /// Its outcome and execution time, once its own end told them.
    end: Option<(HistoryOutcome, Duration)>,
}

impl Held {
    /// How its `end`, None for one never told, reads in the history. A write that was cut or left
    /// rows unread is in doubt; only one that read to its end surely finished.
    fn outcome(&self, end: Option<&StatementEnd>, engine: Option<Engine>) -> HistoryOutcome {
        let cut = StatementEnd::Stopped {
            rows: 0,
            reason: StopReason::Closed,
        };
        let end = match end {
            Some(
                end @ (StatementEnd::Complete(_)
                | StatementEnd::Failed(_)
                | StatementEnd::Skipped
                | StatementEnd::Planned),
            ) => end,
            Some(StatementEnd::Truncated(_) | StatementEnd::Stopped { .. }) | None => &cut,
        };
        let after = Aftermath::of(end, engine, Some(self.writes), true, &self.sql);
        history_outcome(end, engine, &after)
    }
}

/// The retired session's unheard writes, under the names it had when it was let go.
struct LateWrites {
    workspace: PathBuf,
    connection: String,
    engine: Option<Engine>,
    /// The statements that already have their entry, by run and index.
    recorded: HashSet<(u64, usize)>,
    /// The text of those recorded as saved, for which a late failure is one more entry.
    saved: HashMap<(u64, usize), String>,
    held: Vec<Held>,
}

impl LateWrites {
    /// Takes in one event and returns the entries that are now settled. An end is held until its
    /// run or the wait is over, since settling it may still fail; a failure told after that is one
    /// more entry, as it is in an open tab.
    fn hear(&mut self, event: Event) -> Vec<HistoryEntry> {
        if let Event::Executing {
            run_id,
            stmt,
            sql,
            writes,
            can_persist,
        } = event
        {
            if can_persist && self.recorded.insert((run_id, stmt)) {
                self.held.push(Held {
                    run_id,
                    stmt,
                    sql,
                    at: SystemTime::now(),
                    writes,
                    end: None,
                });
            }
        } else if let Event::StatementDone {
            run_id,
            stmt,
            end,
            elapsed,
        } = event
        {
            let engine = self.engine;
            if let Some(held) = self.find(run_id, stmt) {
                held.end = Some((held.outcome(Some(&end), engine), elapsed));
            }
        } else if let Event::SettleFailed {
            run_id: Some(run_id),
            stmt: Some(stmt),
            message,
        } = event
        {
            let message = format!("after the statement: {message}");
            let failed = HistoryOutcome::Failed { message };
            if let Some(sql) = self.saved.remove(&(run_id, stmt)) {
                return vec![self.entry(SystemTime::now(), &sql, Duration::ZERO, failed)];
            }
            if let Some((outcome, _)) = self.find(run_id, stmt).and_then(|h| h.end.as_mut())
                && matches!(outcome, HistoryOutcome::Ok { .. })
            {
                *outcome = failed;
            }
        } else if let Event::RunDone { run_id } = event {
            return self.release(|h| h.run_id == run_id);
        }
        Vec::new()
    }

    fn find(&mut self, run_id: u64, stmt: usize) -> Option<&mut Held> {
        self.held
            .iter_mut()
            .find(|h| (h.run_id, h.stmt) == (run_id, stmt))
    }

    /// Entries for the held writes that `ended` picks, in the order they started; one whose end
    /// was never told is in doubt.
    fn release(&mut self, ended: impl Fn(&Held) -> bool) -> Vec<HistoryEntry> {
        let (ended, held) = std::mem::take(&mut self.held).into_iter().partition(ended);
        self.held = held;
        let ended: Vec<Held> = ended;
        ended.into_iter().map(|h| self.settled(h)).collect()
    }

    fn settled(&mut self, held: Held) -> HistoryEntry {
        let (outcome, elapsed) = held.end.clone().unwrap_or_else(|| {
            let waited = held.at.elapsed().unwrap_or_default();
            (held.outcome(None, self.engine), waited)
        });
        let entry = self.entry(held.at, &held.sql, elapsed, outcome);
        if matches!(entry.outcome(), HistoryOutcome::Ok { .. }) {
            self.saved.insert((held.run_id, held.stmt), held.sql);
        }
        entry
    }

    fn entry(
        &self,
        at: SystemTime,
        sql: &str,
        elapsed: Duration,
        outcome: HistoryOutcome,
    ) -> HistoryEntry {
        let sql = history_sql(sql);
        HistoryEntry::new(at, &self.workspace, &self.connection, sql, elapsed, outcome)
    }

    /// Records into `log` what `events` tells, until their sender is gone or the wait is over.
    async fn keep(mut self, events: Receiver<Event>, log: Entity<HistoryLog>, cx: &mut AsyncApp) {
        let mut wait: Option<Task<()>> = None;
        loop {
            let heard = match &mut wait {
                None => events.recv().await,
                Some(over) => match select(std::pin::pin!(events.recv()), over).await {
                    Either::Left((heard, _)) => heard,
                    Either::Right(_) => {
                        wait = None;
                        let doubted = self.release(|_| true);
                        log.update(cx, |log, cx| log.write(doubted, cx)).await;
                        continue;
                    }
                },
            };
            let Ok(event) = heard else { break };
            let settled = self.hear(event);
            log.update(cx, |log, cx| log.write(settled, cx)).await;
            if self.held.is_empty() {
                wait = None;
            } else if wait.is_none() {
                wait = Some(cx.background_executor().timer(END_WAIT));
            }
        }
        let rest = self.release(|_| true);
        log.update(cx, |log, cx| log.write(rest, cx)).await;
    }
}

impl TabModel {
    /// Where the `Closing` of the runner being retired tells its late events; None without a
    /// history. The task behind it holds the log and never this tab. Called before the results or
    /// the spec change, since the entries keep the names the runs had.
    pub(super) fn late_log(&self, cx: &mut Context<Self>) -> Option<LateLog> {
        let log = self.history.clone()?;
        let shown = self.results.iter().map(|r| (self.run_id, r.stmt));
        // A continuation and an explain have no entry a late failure could belong to.
        let ended = self.results.iter().filter(|r| {
            let saved = matches!(
                r.store.end(),
                Some(StatementEnd::Complete(_) | StatementEnd::Truncated(_))
            );
            saved && r.plan.is_none() && self.append.is_none()
        });
        let writes = LateWrites {
            workspace: self.spec.workspace.dir().to_owned(),
            connection: self.spec.connection.clone(),
            engine: self.spec_engine(),
            recorded: shown.chain(self.replaced_write).collect(),
            saved: ended
                .map(|r| ((self.run_id, r.stmt), r.sql.clone()))
                .collect(),
            held: Vec::new(),
        };
        let (events, heard) = async_channel::unbounded();
        let (writing, written) = async_channel::bounded(1);
        cx.spawn(async move |_, cx| {
            writes.keep(heard, log, cx).await;
            drop(writing);
        })
        .detach();
        Some(LateLog { events, written })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use dbento_core::{ExecuteError, History, HistoryFilter, MemoryStore, Outcome, Workspace};
    use gpui_kit::{AppContext as _, TestAppContext, WeakEntity};

    use super::*;
    use crate::runner::RunnerSpec;
    use crate::tab_model::{CUT_WRITE, Closing};

    const INSERT: &str = "INSERT INTO t VALUES (1)";

    fn late(recorded: &[(u64, usize)]) -> LateWrites {
        LateWrites {
            workspace: "/ws".into(),
            connection: "pg".into(),
            engine: Some(Engine::Postgres),
            recorded: recorded.iter().copied().collect(),
            saved: HashMap::new(),
            held: Vec::new(),
        }
    }

    fn starts(run_id: u64, stmt: usize, sql: &str, can_persist: bool) -> Event {
        Event::Executing {
            run_id,
            stmt,
            sql: sql.into(),
            writes: Writes::Yes,
            can_persist,
        }
    }

    fn ends(run_id: u64, stmt: usize, end: StatementEnd) -> Event {
        Event::StatementDone {
            run_id,
            stmt,
            end,
            elapsed: Duration::from_millis(7),
        }
    }

    fn complete() -> StatementEnd {
        StatementEnd::Complete(Outcome::complete(0))
    }

    fn failed(message: &str) -> HistoryOutcome {
        HistoryOutcome::Failed {
            message: message.into(),
        }
    }

    fn ok() -> HistoryOutcome {
        HistoryOutcome::Ok {
            rows: 0,
            truncated: false,
            rows_affected: None,
        }
    }

    /// What `events` leave in the history once no more come, as text and outcome.
    fn told(mut late: LateWrites, events: Vec<Event>) -> Vec<(String, HistoryOutcome)> {
        let mut entries: Vec<HistoryEntry> =
            events.into_iter().flat_map(|e| late.hear(e)).collect();
        entries.extend(late.release(|_| true));
        entries
            .iter()
            .map(|e| (e.sql().to_owned(), e.outcome().clone()))
            .collect()
    }

    #[test]
    fn a_write_heard_of_late_is_recorded_as_its_end_tells() {
        let closed = StatementEnd::Stopped {
            rows: 0,
            reason: StopReason::Closed,
        };
        for (end, wanted) in [
            (None, failed(CUT_WRITE)),
            (Some(closed), failed(CUT_WRITE)),
            (
                Some(StatementEnd::Truncated(Outcome::complete(0))),
                failed(CUT_WRITE),
            ),
            (Some(complete()), ok()),
            // Postgres surely undoes a cancelled INSERT.
            (
                Some(StatementEnd::Failed(ExecuteError::Cancelled)),
                HistoryOutcome::Cancelled,
            ),
        ] {
            let said = format!("{end:?}");
            let mut events = vec![starts(3, 0, "INSERT INTO t VALUES (1);", true)];
            events.extend(end.map(|end| ends(3, 0, end)));
            assert_eq!(told(late(&[]), events), [(INSERT.into(), wanted)], "{said}");
        }
    }

    #[test]
    fn a_finished_write_whose_settling_fails_is_recorded_once_as_failed() {
        let events = vec![
            starts(3, 0, INSERT, true),
            ends(3, 0, complete()),
            boom(3, 0),
            Event::RunDone { run_id: 3 },
        ];
        let wanted = failed("after the statement: boom");
        assert_eq!(told(late(&[]), events), [(INSERT.into(), wanted)]);
    }

    fn boom(run_id: u64, stmt: usize) -> Event {
        Event::SettleFailed {
            run_id: Some(run_id),
            stmt: Some(stmt),
            message: "boom".into(),
        }
    }

    #[test]
    fn a_finished_write_recorded_early_still_gets_its_late_failure() {
        let mut late = late(&[]);
        late.hear(starts(3, 0, INSERT, true));
        late.hear(ends(3, 0, complete()));
        let early = late.release(|_| true);
        assert_eq!(early[0].outcome(), &ok(), "the wait was over");
        let more = late.hear(boom(3, 0));
        assert_eq!(more.len(), 1, "{more:?}");
        assert_eq!(more[0].sql(), INSERT);
        assert_eq!(more[0].outcome(), &failed("after the statement: boom"));
        assert!(late.hear(boom(3, 0)).is_empty(), "told once");
    }

    #[test]
    fn a_recorded_write_and_one_that_cannot_persist_get_no_entry() {
        let events = vec![
            starts(3, 0, "DELETE FROM t", true),
            ends(3, 0, complete()),
            starts(2, 1, "DELETE FROM u", true),
            starts(3, 1, "SELECT 1", false),
            ends(3, 1, complete()),
            ends(3, 2, complete()),
            Event::RunDone { run_id: 3 },
        ];
        assert_eq!(told(late(&[(3, 0), (2, 1)]), events), []);
    }

    #[test]
    fn each_write_of_a_script_gets_its_own_entry_in_order() {
        let mut late = late(&[(3, 0)]);
        for event in [
            starts(3, 1, INSERT, true),
            ends(3, 1, complete()),
            starts(3, 2, "DELETE FROM t", true),
        ] {
            assert!(late.hear(event).is_empty(), "the run is not over");
        }
        let entries = late.hear(Event::RunDone { run_id: 3 });
        let got: Vec<_> = entries.iter().map(|e| (e.sql(), e.outcome())).collect();
        let (done, doubt) = (ok(), failed(CUT_WRITE));
        assert_eq!(got, [(INSERT, &done), ("DELETE FROM t", &doubt)]);
        assert!(late.release(|_| true).is_empty(), "nothing is told twice");
    }

    /// A closed tab whose runner is the returned sender, and the files its history needs.
    struct Retired {
        tab: WeakEntity<TabModel>,
        closing: Closing,
        runner: Sender<Event>,
        dir: tempfile::TempDir,
    }

    /// Lets go of a tab on connection `a` that `heard` these events, which then moves to `b` and is
    /// dropped with its log.
    fn retired(cx: &mut TestAppContext, heard: Vec<Event>) -> Retired {
        let dir = tempfile::tempdir().unwrap();
        let toml = "dbento = 1\n[connections.a]\nengine = \"sqlite\"\npath = \"a.db\"\n\
                    [connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let log = cx.new(|_| HistoryLog::new(dir.path().join("history.jsonl")));
        let spec = RunnerSpec {
            workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
            connection: "a".into(),
            store: Arc::new(MemoryStore::new()),
            env: Arc::new(|_| None),
            ssh: crate::ssh::SshContext::none(),
            untrusted_file: false,
        };
        let model = cx.new(|_| TabModel::new(spec));
        let (runner, events) = async_channel::unbounded();
        let closing = model.update(cx, |m, cx| {
            m.set_history(log);
            heard.into_iter().for_each(|e| m.apply(e));
            let late = m.late_log(cx);
            let mut closing = m.close(cx);
            closing.events = Some(events);
            closing.late = late;
            m.spec.connection = "b".into();
            closing
        });
        Retired {
            tab: model.downgrade(),
            closing,
            runner,
            dir,
        }
    }

    fn entries(dir: &Path) -> Vec<HistoryEntry> {
        History::open(&dir.join("history.jsonl"))
            .unwrap()
            .recent(&HistoryFilter::default(), 10)
    }

    #[gpui_kit::test]
    fn a_write_that_starts_in_the_drain_is_recorded_though_the_tab_is_gone(
        cx: &mut TestAppContext,
    ) {
        let r = retired(cx, Vec::new());
        // One event is queued before the drain begins, the other comes while it runs.
        r.runner.try_send(starts(0, 0, INSERT, true)).unwrap();
        let drained = cx.executor().spawn(r.closing.wait());
        cx.run_until_parked();
        assert!(r.tab.upgrade().is_none(), "the drain keeps no closed tab");
        let next = starts(0, 1, "DELETE FROM t", true);
        r.runner.try_send(next).unwrap();
        drop(r.runner);
        cx.run_until_parked();
        assert!(drained.is_ready(), "the closing resolved");
        let e = entries(r.dir.path());
        assert_eq!(e.len(), 2, "{e:?}");
        for (entry, sql) in e.iter().zip(["DELETE FROM t", INSERT]) {
            assert_eq!((entry.sql(), entry.connection()), (sql, "a"));
            assert_eq!(entry.outcome(), &failed(CUT_WRITE));
        }
    }

    #[gpui_kit::test]
    fn a_write_that_never_ends_is_recorded_before_the_drain_is_over(cx: &mut TestAppContext) {
        let r = retired(cx, Vec::new());
        let drained = cx.executor().spawn(r.closing.wait());
        r.runner.try_send(starts(0, 0, INSERT, true)).unwrap();
        cx.run_until_parked();
        assert_eq!(entries(r.dir.path()).len(), 0, "its own end may still come");
        cx.executor().advance_clock(END_WAIT);
        cx.run_until_parked();
        assert!(!drained.is_ready(), "the runner is still there");
        assert_eq!(entries(r.dir.path())[0].outcome(), &failed(CUT_WRITE));
        r.runner.try_send(ends(0, 0, complete())).unwrap();
        drop(r.runner);
        cx.run_until_parked();
        assert_eq!(entries(r.dir.path()).len(), 1, "one write, one entry");
    }

    #[gpui_kit::test]
    fn a_late_failure_of_a_statement_the_tab_recorded_as_saved_is_one_more_entry(
        cx: &mut TestAppContext,
    ) {
        let cut = StatementEnd::Truncated(Outcome::complete(0));
        let r = retired(cx, vec![starts(0, 0, INSERT, true), ends(0, 0, cut)]);
        r.runner.try_send(boom(0, 0)).unwrap();
        drop(r.runner);
        let drained = cx.executor().spawn(r.closing.wait());
        cx.run_until_parked();
        assert!(drained.is_ready(), "the closing resolved");
        let e = entries(r.dir.path());
        let got: Vec<_> = e.iter().map(|e| (e.sql(), e.outcome())).collect();
        let (late, saved) = (failed("after the statement: boom"), ok());
        assert_eq!(got, [(INSERT, &late), (INSERT, &saved)]);
        assert_eq!(e[0].connection(), "a");
    }

    #[gpui_kit::test]
    fn a_late_failure_of_a_statement_recorded_in_doubt_adds_nothing(cx: &mut TestAppContext) {
        let r = retired(cx, vec![starts(0, 0, INSERT, true)]);
        r.runner.try_send(boom(0, 0)).unwrap();
        drop(r.runner);
        drop(cx.executor().spawn(r.closing.wait()));
        cx.run_until_parked();
        let e = entries(r.dir.path());
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].outcome(), &failed(CUT_WRITE));
    }

    #[gpui_kit::test]
    fn a_dropped_closing_keeps_what_it_had_heard(cx: &mut TestAppContext) {
        let r = retired(cx, Vec::new());
        r.closing
            .late
            .as_ref()
            .unwrap()
            .tell(starts(0, 0, INSERT, true));
        drop(r.closing);
        cx.run_until_parked();
        assert_eq!(entries(r.dir.path())[0].outcome(), &failed(CUT_WRITE));
    }
}
