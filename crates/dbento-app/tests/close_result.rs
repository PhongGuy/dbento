//! Closing one result frees its rows and hides it, keeps the later results' numbers, and never
//! costs a transaction, a staged edit or an error.
use crate::support::{
    Fx, LONG, MANY, batches, browsing, fixture, init_tokio, label_of, opened, pg_spec, present,
    ready, spec, wait_prompt, wait_real,
};
use dbento_app::export::file_options;
use dbento_app::result_body::{Unloaded, body_subject, empty_text, result_body};
use dbento_app::results_pane::{displayed, shown};
use dbento_app::runner::{Event, RunnerTuning, StatementEnd, StopNews, StopReason};
use dbento_app::status_bar::run_elapsed;
use dbento_app::tab_model::{Aftermath, COUNT_NO_RESULT, CountState, CountTool, Discard, TabModel};
use dbento_core::export::ExportFormat;
use dbento_core::{
    Engine, ExecuteError, ExplainMode, Outcome, TransactionMode, TxnState, Writes, explain_request,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::sync::Arc;
use std::time::Duration;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a');";
/// A write of 5,000 rows whose RETURNING pauses.
const WRITE: &str = "WITH RECURSIVE r(x) AS (SELECT 10 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
                     INSERT INTO t(id) SELECT x FROM r RETURNING id";

fn model(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    init_tokio(cx);
    cx.new(|_| TabModel::new(spec(fx, "lite")))
}
fn run(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| m.run(sql.into(), cx));
}
fn until(
    cx: &mut TestAppContext,
    m: &Entity<TabModel>,
    what: &str,
    done: impl Fn(&TabModel) -> bool,
) {
    wait_real(cx, what, |cx| m.read_with(cx, |m, _| done(m)));
}
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    until(cx, m, "the run's end", |m| {
        !m.running() && !m.results().is_empty() && m.paused().is_none()
    });
}
fn paused(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, _| m.set_max_rows(None));
    run(cx, m, sql);
    until(cx, m, "the pause", |m| m.paused().is_some());
}
fn capped(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    run(cx, m, sql);
    until(cx, m, "the park", |m| m.parked_at_cap().is_some());
}
/// Waits until statement `stmt` executes, still without a row.
fn loading(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str, stmt: usize) {
    run(cx, m, sql);
    until(cx, m, "the statement to start", |m| {
        m.awaiting_rows(stmt).is_some()
    });
}
fn close(cx: &mut TestAppContext, m: &Entity<TabModel>, ix: usize) -> bool {
    m.update(cx, |m, cx| m.close_result(ix, cx))
}
fn done(m: &TabModel, stmt: usize, end: StatementEnd) -> Event {
    Event::StatementDone {
        run_id: m.run_id(),
        stmt,
        end,
        elapsed: Duration::from_millis(1),
    }
}

/// What a close of one result answers.
#[derive(Clone, Copy)]
enum Answer {
    Closes,
    Asks,
    Refused(&'static str),
}
use Answer::{Asks, Closes, Refused};

type Setup = fn(&mut TestAppContext, &Fx) -> Entity<TabModel>;

#[gpui_kit::test]
fn the_close_table(cx: &mut TestAppContext) {
    let rows: Vec<(&str, Setup, usize, Answer)> = vec![
        (
            "a finished read",
            |cx, fx| after(cx, fx, "SELECT 1"),
            0,
            Closes,
        ),
        ("a failure", |cx, fx| after(cx, fx, "SELEC 1"), 0, Closes),
        (
            "a write without rows",
            |cx, fx| after(cx, fx, "UPDATE t SET name = 'z' WHERE id = 1"),
            0,
            Closes,
        ),
        ("a plan", planned, 0, Closes),
        (
            "an ended result of a script that runs on",
            |cx, fx| {
                on(cx, fx, |cx, m| {
                    loading(cx, m, &format!("SELECT 1; {LONG}"), 1)
                })
            },
            0,
            Closes,
        ),
        (
            "an ended result in an open transaction",
            |cx, fx| after(cx, fx, "BEGIN; SELECT 1"),
            1,
            Closes,
        ),
        (
            "a paused read",
            |cx, fx| on(cx, fx, |cx, m| paused(cx, m, MANY)),
            0,
            Closes,
        ),
        (
            "a read parked at its cap",
            |cx, fx| on(cx, fx, |cx, m| capped(cx, m, MANY)),
            0,
            Closes,
        ),
        (
            "the last read while it loads",
            |cx, fx| on(cx, fx, |cx, m| loading(cx, m, LONG, 0)),
            0,
            Closes,
        ),
        (
            "a paused read after a row change",
            |cx, fx| {
                on(cx, fx, |cx, m| {
                    paused(cx, m, &format!("DELETE FROM t WHERE id = 1; {MANY}"))
                })
            },
            1,
            Closes,
        ),
        (
            "a read with statements after it",
            |cx, fx| {
                on(cx, fx, |cx, m| {
                    loading(cx, m, &format!("{LONG}; SELECT 1"), 0)
                })
            },
            0,
            Refused("running"),
        ),
        (
            "a paused write",
            |cx, fx| on(cx, fx, |cx, m| paused(cx, m, WRITE)),
            0,
            Refused("running"),
        ),
        (
            "a statement waiting on its question",
            asking,
            0,
            Refused("running"),
        ),
        (
            "a paused read in a transaction",
            |cx, fx| on(cx, fx, |cx, m| paused(cx, m, &format!("BEGIN; {MANY}"))),
            1,
            Refused("open transaction"),
        ),
        (
            "a paused read of a manual run",
            |cx, fx| {
                on(cx, fx, |cx, m| {
                    assert!(m.update(cx, |m, cx| m.set_txn_mode(TransactionMode::Manual, cx)));
                    paused(cx, m, MANY);
                })
            },
            0,
            Refused("open transaction"),
        ),
        (
            "a paused read on changed settings",
            |cx, fx| {
                on(cx, fx, |cx, m| {
                    paused(cx, m, MANY);
                    m.update(cx, |m, _| {
                        m.apply(Event::SettingsChanged { database: None })
                    });
                })
            },
            0,
            Refused("session settings changed"),
        ),
        (
            "a paused read whose own script changed a setting",
            |cx, fx| {
                on(cx, fx, |cx, m| {
                    paused(cx, m, &format!("PRAGMA cache_size = 500; {MANY}"))
                })
            },
            1,
            Refused("session settings changed"),
        ),
        (
            "a result while an export runs",
            exporting,
            0,
            Refused("export running"),
        ),
        (
            "a result being counted",
            counting,
            0,
            Refused("count running"),
        ),
        ("a result with staged edits", staged, 0, Asks),
        (
            "a result whose save waits on its prompt",
            |cx, fx| {
                let m = staged(cx, fx);
                assert!(m.update(cx, |m, cx| m.save(cx)));
                wait_prompt(cx, &m);
                m
            },
            0,
            Refused("staged edits"),
        ),
    ];
    for (what, setup, ix, answer) in rows {
        let extra = match what {
            "a statement waiting on its question" => "confirm_writes = true",
            "a result while an export runs" | "a result being counted" => "read_only = true",
            _ => "",
        };
        let fx = fixture(T, extra);
        let m = setup(cx, &fx);
        let refusal = m.read_with(cx, |m, _| m.close_refusal(ix));
        let closed = close(cx, &m, ix);
        m.read_with(cx, |m, _| {
            let r = &m.results()[ix];
            assert_eq!(r.closed, closed, "{what}");
            match answer {
                Closes => {
                    assert_eq!(refusal, None, "{what}");
                    assert!(closed, "{what} closes");
                    assert_eq!(r.store.rows(), 0, "{what} frees its rows");
                }
                Asks => {
                    assert_eq!(refusal, None, "{what}");
                    assert!(!closed, "{what} asks first");
                    let asked = m.discard_question().expect(what);
                    assert_eq!(asked.action, Discard::Close(ix), "{what}");
                    assert_eq!(asked.title, "Discard 1 pending change?");
                }
                Refused(why) => {
                    assert_eq!(refusal, Some(why), "{what}");
                    assert!(!closed, "{what} stays");
                    assert!(m.discard_question().is_none(), "{what}");
                    assert_eq!(m.cancels_fired(), 0, "{what} is left alone");
                }
            }
        });
        m.update(cx, |m, cx| {
            drop(m.close(cx));
        });
    }
}

fn on(
    cx: &mut TestAppContext,
    fx: &Fx,
    start: impl FnOnce(&mut TestAppContext, &Entity<TabModel>),
) -> Entity<TabModel> {
    let m = model(cx, fx);
    start(cx, &m);
    m
}
fn after(cx: &mut TestAppContext, fx: &Fx, sql: &str) -> Entity<TabModel> {
    on(cx, fx, |cx, m| {
        run(cx, m, sql);
        ended(cx, m);
    })
}
fn planned(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    on(cx, fx, |cx, m| {
        let request = explain_request(Engine::Sqlite, "SELECT 1", ExplainMode::Plan).unwrap();
        assert!(
            m.update(cx, |m, cx| m.request_explain(request, 0, cx)),
            "the explain starts"
        );
        ended(cx, m);
    })
}
fn asking(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    on(cx, fx, |cx, m| {
        run(cx, m, "UPDATE t SET name = 'z'");
        until(cx, m, "the question", |m| m.confirm().is_some());
    })
}
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r";
fn exporting(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    on(cx, fx, |cx, m| {
        capped(cx, m, HUGE);
        let out = fx.dir.path().join("x.csv");
        let options = file_options(Engine::Sqlite, false);
        assert!(
            m.update(cx, |m, cx| m.start_export(
                0,
                ExportFormat::Csv,
                out,
                options,
                cx
            )),
            "the export starts"
        );
    })
}
fn counting(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    on(cx, fx, |cx, m| {
        capped(cx, m, HUGE);
        assert!(
            m.update(cx, |m, cx| m.start_count(0, cx)),
            "the count starts"
        );
    })
}
fn staged(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    let m = ready(cx, fx, "t");
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)),
        "the cell stages"
    );
    m
}

#[gpui_kit::test]
fn a_count_refuses_only_the_result_it_counts(cx: &mut TestAppContext) {
    let fx = fixture(T, "read_only = true");
    let m = on(cx, &fx, |cx, m| {
        capped(cx, m, &format!("SELECT 1; {HUGE}"));
        assert!(m.update(cx, |m, cx| m.start_count(1, cx)));
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.close_refusal(1), Some("count running"));
        assert_eq!(m.close_refusal(0), None);
    });
    assert!(close(cx, &m, 0));
    m.read_with(cx, |m, _| {
        assert_eq!(m.counting(), Some(1), "the count goes on");
        assert_eq!(m.cancels_fired(), 0);
    });
}

#[gpui_kit::test]
fn a_closed_result_gives_its_memory_back(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    run(cx, &m, "SELECT * FROM t; SELECT name FROM t");
    ended(cx, &m);
    m.update(cx, |m, cx| m.sort_loaded(1, 0, Some(true), cx));
    assert!(m.read_with(cx, |m, _| m.ledger().total()) > 0);
    assert!(close(cx, &m, 0));
    m.read_with(cx, |m, _| {
        assert!(m.ledger().total() > 0, "the other result keeps its rows");
        assert!(m.any_open() && !m.pane_closed());
    });
    assert!(close(cx, &m, 1));
    m.read_with(cx, |m, _| {
        assert_eq!(m.ledger().total(), 0);
        assert!(!m.any_open() && m.pane_closed());
        assert_eq!(m.results().len(), 2, "the numbers stay");
    });
    assert!(!close(cx, &m, 0), "a closed result closes once");
    assert!(!close(cx, &m, 9), "no such result");
}

#[gpui_kit::test]
fn later_results_land_with_their_numbers_after_a_mid_script_close(cx: &mut TestAppContext) {
    let slow = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 1000000) \
                SELECT count(*) FROM r";
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    loading(cx, &m, &format!("SELECT 1; {slow}; SELECT 3"), 1);
    assert!(close(cx, &m, 0));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        let open: Vec<_> = m.results().iter().map(|r| !r.closed).collect();
        assert_eq!(open, [false, true, true]);
        assert_eq!(m.results()[2].stmt, 2);
        assert!(
            m.results()
                .iter()
                .all(|r| matches!(r.store.end(), Some(StatementEnd::Complete(_))))
        );
        assert_eq!(displayed(m.results(), None), Some(2));
        assert_eq!(displayed(m.results(), Some(0)), Some(2), "a closed pick");
        assert_eq!(m.cancels_fired(), 0);
    });
}

#[gpui_kit::test]
fn closing_a_paused_read_stops_it_and_drops_its_late_rows(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    paused(cx, &m, MANY);
    let rows = m.read_with(cx, |m, _| m.results()[0].store.rows());
    let (_, late) = batches("SELECT 1");
    let n = late.iter().map(|b| b.len() as u64).sum::<u64>();
    assert!(close(cx, &m, 0));
    m.update(cx, |m, cx| {
        for batch in late {
            m.apply(Event::Batch {
                run_id: m.run_id(),
                stmt: 0,
                batch,
            });
        }
        let run_id = m.run_id();
        m.apply(Event::Paused { run_id, stmt: 0 });
        assert!(!m.has_more(), "a closed result pulls nothing");
        assert!(m.scroll_load(0).is_none());
        assert_eq!(m.results()[0].store.rows(), 0);
        assert_eq!(m.results()[0].store.received(), rows + n);
        assert_eq!(m.ledger().total(), 0);
        cx.notify();
    });
    ended(cx, &m);
    until(cx, &m, "its end", |m| m.results()[0].store.end().is_some());
    m.read_with(cx, |m, _| {
        let r = &m.results()[0];
        assert!(r.closed && m.pane_closed(), "the user's stop is no failure");
        let told = matches!(r.store.end(), Some(StatementEnd::Stopped { rows: n, .. }) if *n >= rows)
            || matches!(r.store.end(), Some(StatementEnd::Truncated(o) | StatementEnd::Complete(o)) if o.rows >= rows);
        assert!(told, "the end keeps the real row count: {:?}", r.store.end());
        assert!(!m.can_run_again() && !m.can_rerun());
    });
}

#[gpui_kit::test]
fn a_result_closed_at_its_cap_loads_nothing_more(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    capped(cx, &m, MANY);
    assert!(close(cx, &m, 0));
    m.update(cx, |m, _| {
        m.fetch_next();
        m.fetch_all();
        assert_ne!(
            m.cap_view(0),
            Some(dbento_app::tab_model::CapView::Fetching)
        );
        assert!(m.scroll_load(0).is_none());
        assert!(m.whole_export(0).is_none());
        assert!(m.count_offer(0).is_none());
        assert_eq!(m.count_tool(Some(0)), CountTool::Off(COUNT_NO_RESULT));
        assert_eq!(m.known_total(0), None);
    });
    ended(cx, &m);
    assert!(m.read_with(cx, |m, _| m.pane_closed()));
}

/// The last read of a run, closed while its rows were on their way.
fn closed_loading(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    on(cx, fx, |cx, m| {
        loading(cx, m, LONG, 0);
        assert!(close(cx, m, 0), "the loading read closes");
    })
}
fn boom() -> StatementEnd {
    StatementEnd::Failed(ExecuteError::database("XX000", "boom"))
}

#[gpui_kit::test]
fn a_failure_after_the_close_opens_the_result_again(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = closed_loading(cx, &fx);
    m.update(cx, |m, _| {
        assert!(m.pane_closed());
        m.apply(done(m, 0, boom()));
        assert!(!m.results()[0].closed && !m.pane_closed() && m.any_open());
        assert_eq!(displayed(m.results(), None), Some(0));
    });
}

#[gpui_kit::test]
fn columns_and_rows_after_the_close_are_not_kept(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = closed_loading(cx, &fx);
    let (columns, rows) = batches("SELECT 1");
    m.update(cx, |m, _| {
        let run_id = m.run_id();
        m.apply(Event::StatementStarted {
            run_id,
            stmt: 0,
            sql: LONG.into(),
            columns,
            writes: Writes::No,
        });
        for batch in rows {
            m.apply(Event::Batch {
                run_id,
                stmt: 0,
                batch,
            });
        }
        assert_eq!(m.ledger().total(), 0);
        assert_eq!(m.results()[0].store.rows(), 0);
        assert!(m.pane_closed());
    });
}

#[gpui_kit::test]
fn the_cancel_a_close_sent_is_no_failure(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = closed_loading(cx, &fx);
    m.update(cx, |m, _| {
        m.apply(done(m, 0, StatementEnd::Failed(ExecuteError::Cancelled)));
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Stopped {
                reason: StopReason::User,
                ..
            })
        ));
        assert!(m.results()[0].closed && m.pane_closed());
    });
}

#[gpui_kit::test]
fn a_late_failure_blamed_on_a_closed_result_opens_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = after(cx, &fx, "SELECT 1; SELECT 2");
    assert!(close(cx, &m, 0) && close(cx, &m, 1));
    m.update(cx, |m, _| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(0),
            message: "deferred constraint failed".into(),
        });
        assert!(!m.results()[0].closed && m.results()[1].closed);
        assert!(!m.pane_closed());
        assert!(matches!(m.results()[0].after, Aftermath::Failed(_)));
        assert_ne!(
            empty_text(m.results(), None, false, Unloaded::No, None, 0, None).as_deref(),
            Some("No rows"),
            "freed rows are not an empty result"
        );
    });
}

#[gpui_kit::test]
fn an_acknowledged_failure_stays_closed(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = after(cx, &fx, "SELEC 1");
    assert!(close(cx, &m, 0));
    m.update(cx, |m, _| {
        m.apply(Event::RunDone { run_id: m.run_id() });
        assert!(m.pane_closed());
        assert_eq!(displayed(m.results(), None), None);
    });
}

#[gpui_kit::test]
fn a_write_held_by_a_lost_transaction_opens_again(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = after(cx, &fx, "BEGIN; UPDATE t SET name = 'z' WHERE id = 1");
    m.update(cx, |m, _| {
        m.apply(Event::AfterStop {
            run_id: m.run_id(),
            stmt: 1,
            news: StopNews::Held,
        });
    });
    assert!(close(cx, &m, 0) && close(cx, &m, 1));
    m.update(cx, |m, _| {
        assert_eq!(
            m.txn().report().state,
            TxnState::Open,
            "a close ends nothing"
        );
        // The session settles without a word on how the block went.
        m.apply(Event::Transaction {
            state: TxnState::Unknown,
            statements: 0,
            since: None,
        });
        assert!(m.results()[1].unsure());
        assert!(!m.results()[1].closed && !m.pane_closed());
    });
}

#[gpui_kit::test]
fn a_lost_session_opens_the_pane_for_its_message(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for failed_open in [false, true] {
        let m = after(cx, &fx, "SELECT 1");
        assert!(close(cx, &m, 0));
        m.update(cx, |m, _| {
            assert!(m.pane_closed());
            m.apply(match failed_open {
                true => Event::ConnectFailed {
                    message: "refused".into(),
                    fix: None,
                    retarget: Vec::new(),
                },
                false => Event::Stopped {
                    message: "gone".into(),
                },
            });
            assert!(!m.pane_closed(), "the message needs the pane");
        });
    }
}

#[gpui_kit::test]
fn the_pane_opens_with_the_next_result_and_not_with_the_run(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    m.read_with(cx, |m, _| {
        assert!(!m.pane_closed(), "a tab that never ran keeps its hint")
    });
    run(cx, &m, "SELECT 1");
    ended(cx, &m);
    assert!(close(cx, &m, 0));
    m.update(cx, |m, cx| {
        m.run("SELECT 2".into(), cx);
        assert!(m.pane_closed(), "a run alone opens nothing");
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(!m.pane_closed() && m.any_open());
        assert_eq!(m.results()[0].store.rows(), 1);
    });
}

#[gpui_kit::test]
fn keep_leaves_the_edits_and_discard_closes_with_them(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = staged(cx, &fx);
    assert!(!close(cx, &m, 0));
    let id = m.read_with(cx, |m, _| m.discard_question().unwrap().id);
    m.update(cx, |m, cx| m.answer_discard(id, false, cx));
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits().len(), 1);
        assert!(!m.results()[0].closed);
    });
    assert!(!close(cx, &m, 0));
    let id = m.read_with(cx, |m, _| m.discard_question().unwrap().id);
    let did = m.update(cx, |m, cx| m.answer_discard(id, true, cx));
    assert_eq!(did, Some(Discard::Close(0)));
    m.update(cx, |m, cx| {
        assert!(m.edits().is_empty() && !m.can_undo() && !m.undo(cx));
        assert!(m.edit_banner().is_none() && m.conflicts().is_empty());
        assert!(m.results()[0].closed && m.pane_closed());
        assert!(!m.browse_result() && !m.editable());
        assert!(!m.stage_cell(0, 1, "y", cx), "nothing stages on it");
        assert!(m.continuation().is_none());
    });
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE name = 'z'"), 0);
}

#[gpui_kit::test]
fn a_save_begun_before_the_answer_keeps_the_edits(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = staged(cx, &fx);
    assert!(!close(cx, &m, 0));
    let id = m.read_with(cx, |m, _| m.discard_question().unwrap().id);
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.answer_discard(id, true, cx));
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits().len(), 1);
        assert!(!m.results()[0].closed && m.apply_prompt().is_some());
        assert_eq!(m.notice(), Some("Kept Result 1 (staged edits)."));
    });
}

/// 2,500 rows, so a browse parks at its 1,000-row cap.
const WIDE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
    INSERT INTO t SELECT x, 'n' || x FROM r;";

/// A browse whose stream expired, now loading its next page.
fn continuing(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: Duration::from_millis(100),
        ..RunnerTuning::default()
    };
    let m = browsing(cx, fx, "t", tuning, "");
    until(cx, &m, "the expiry", |m| m.continuation().is_some());
    m
}

#[gpui_kit::test]
fn a_closed_continuation_stays_closed(cx: &mut TestAppContext) {
    let fx = fixture(WIDE, "");
    let m = continuing(cx, &fx);
    m.update(cx, |m, cx| {
        assert!(m.continue_browse(cx));
        assert_eq!(m.close_refusal(0), None);
        assert!(m.close_result(0, cx) && m.pane_closed());
    });
    ended(cx, &m);
    until(cx, &m, "its end", |m| m.results()[0].store.end().is_some());
    m.update(cx, |m, cx| {
        assert!(m.pane_closed() && m.results()[0].store.rows() == 0);
        // The page may land before the close's cancel; its rows are counted, never kept.
        assert!(m.results()[0].store.received() >= 1_000);
        assert!(!m.continue_browse(cx) && !m.load_on_scroll(0, cx));
        assert!(!m.sort_loaded(0, 0, Some(true), cx));
    });
}

#[gpui_kit::test]
fn a_closed_table_whose_columns_changed_does_not_reload_itself(cx: &mut TestAppContext) {
    let fx = fixture(WIDE, "");
    let m = continuing(cx, &fx);
    let run = m.update(cx, |m, cx| {
        assert!(m.continue_browse(cx) && m.close_result(0, cx));
        let run_id = m.run_id();
        // The page that was on its way when the close came answers with another shape.
        m.apply(Event::StatementStarted {
            run_id,
            stmt: 0,
            sql: "SELECT 1".into(),
            columns: batches("SELECT 1 AS other").0,
            writes: Writes::No,
        });
        m.apply(done(m, 0, StatementEnd::Complete(Outcome::complete(0))));
        m.apply(Event::RunDone { run_id });
        m.flush_stale(cx);
        run_id
    });
    // A reload describes the table and runs it again, so give one the time to show.
    for _ in 0..40 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    m.read_with(cx, |m, _| {
        assert_eq!(m.run_id(), run, "nothing ran by itself");
        assert!(m.pane_closed());
    });
}

/// A run of `text` on `conn`, whose server does not exist: every statement but the last has
/// ended, and the last reads, paused at its first rows when `parks`.
fn reading_on(
    cx: &mut TestAppContext,
    conn: &str,
    text: &str,
    parks: bool,
) -> Option<&'static str> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n[connections.c]\n{conn}\n"),
    )
    .unwrap();
    let spec = dbento_app::runner::RunnerSpec {
        workspace: Arc::new(dbento_core::Workspace::open(dir.path()).unwrap()),
        connection: "c".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(|_| None),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    let engine = spec.workspace.connection("c").unwrap().engine();
    let ranges = dbento_core::result_ranges(engine, text);
    let m = cx.new(|_| TabModel::new(spec));
    // All in one update, so no word of the failed connection comes between.
    m.update(cx, |m, cx| {
        m.run(text.into(), cx);
        let (run_id, last) = (m.run_id(), ranges.len() - 1);
        for (stmt, range) in ranges.into_iter().enumerate() {
            m.apply(Event::Executing {
                run_id,
                stmt,
                sql: text[range].trim().into(),
                writes: Writes::No,
                can_persist: false,
            });
            if stmt < last {
                m.apply(done(m, stmt, StatementEnd::Complete(Outcome::complete(0))));
            } else if parks {
                m.apply(Event::Paused { run_id, stmt });
            }
        }
        let refusal = m.close_refusal(last);
        drop(m.close(cx));
        refusal
    })
}

#[gpui_kit::test]
fn each_engine_refuses_only_what_a_cut_could_cost_there(cx: &mut TestAppContext) {
    init_tokio(cx);
    let mssql =
        "engine = \"mssql\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"";
    let surreal = "engine = \"surrealdb\"\nhost = \"127.0.0.1\"\nport = 9\nnamespace = \"x\"\ndatabase = \"x\"\ntls = \"off\"";
    let mongo = "engine = \"mongodb\"\nuri = \"mongodb://127.0.0.1:9/x\"";
    let redis = "engine = \"redis\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"0\"";
    let libsql = "engine = \"libsql\"\nurl = \"http://127.0.0.1:9\"";
    let dynamo = "engine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"http://127.0.0.1:9\"\naccess_key_id = \"x\"";
    let s3 = "engine = \"s3\"\nregion = \"eu-west-1\"\nendpoint = \"http://127.0.0.1:9\"\naccess_key_id = \"x\"";
    let settings = Some("session settings changed");
    let hidden = Some("may hold a transaction");
    for (conn, text, parks, want) in [
        (mssql, "SELECT 1\nGO\nSELECT 2", true, None),
        (mssql, "USE other\nGO\nSELECT 2", true, settings),
        // A GO line can repeat a batch, so only the park tells that nothing follows.
        (mssql, "SELECT 2", false, Some("running")),
        (surreal, "SELECT * FROM a; SELECT * FROM b", true, None),
        (surreal, "USE NS a; SELECT * FROM b", true, settings),
        (surreal, "SELECT * FROM b", false, Some("running")),
        (mongo, "db.a.find(); db.b.find()", true, None),
        (mongo, "use other; db.b.find()", true, settings),
        (redis, "GET a\nSCAN 0", true, hidden),
        (redis, "SELECT 2\nSCAN 0", true, settings),
        (libsql, "SELECT 1; SELECT 2", true, hidden),
        (dynamo, "SELECT * FROM \"a\"", true, None),
        (s3, "ls", false, None),
    ] {
        assert_eq!(reading_on(cx, conn, text, parks), want, "{text} on {conn}");
    }
}

#[gpui_kit::test]
fn a_new_table_before_a_paused_read_does_not_hold_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    paused(cx, &m, &format!("CREATE TABLE u(x); {MANY}"));
    assert_eq!(m.read_with(cx, |m, _| m.close_refusal(1)), None);
}

#[gpui_kit::test]
fn what_an_earlier_run_left_in_the_session_holds_a_paused_read_until_a_reconnect(
    cx: &mut TestAppContext,
) {
    let settings = Some("session settings changed");
    for (extra, first) in [
        ("read_only = true", "CREATE TEMP TABLE x AS SELECT 1 AS a"),
        ("", "CREATE TEMP TABLE x AS SELECT 1 AS a"),
        ("", "PRAGMA cache_size = 500"),
    ] {
        let fx = fixture(T, extra);
        let m = after(cx, &fx, first);
        assert!(close(cx, &m, 0), "{first}: it has ended");
        run(cx, &m, "SELECT 1");
        ended(cx, &m);
        assert!(close(cx, &m, 0), "{first}: a finished read costs nothing");
        paused(cx, &m, MANY);
        assert_eq!(m.read_with(cx, |m, _| m.close_refusal(0)), settings);
        assert!(!close(cx, &m, 0), "{first}");
        // The new session has nothing to lose.
        drop(m.update(cx, |m, cx| m.reconnect(Arc::clone(&fx.ws), cx)));
        paused(cx, &m, MANY);
        assert_eq!(m.read_with(cx, |m, _| m.close_refusal(0)), None, "{first}");
        assert!(close(cx, &m, 0), "{first}");
    }
}

#[gpui_kit::test]
fn a_harmless_earlier_run_does_not_hold_a_paused_read(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = after(cx, &fx, "PRAGMA table_info(t); CREATE TABLE u(x); SELEC 1");
    paused(cx, &m, MANY);
    assert!(close(cx, &m, 0), "nothing of the session is at stake");
}

#[gpui_kit::test]
fn the_last_close_keeps_the_pane_while_it_shows_a_session_error(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    for lost in [
        Event::Stopped {
            message: "gone".into(),
        },
        Event::ConnectFailed {
            message: "refused".into(),
            fix: None,
            retarget: Vec::new(),
        },
    ] {
        let m = after(cx, &fx, "SELECT 1");
        m.update(cx, |m, cx| {
            m.apply(lost);
            assert!(m.close_result(0, cx) && !m.any_open());
            assert!(!m.pane_closed(), "{:?} still shows", m.error());
        });
    }
}

#[gpui_kit::test]
fn the_readers_of_the_results_skip_a_closed_one(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = after(cx, &fx, "SELECT 1; SELEC 2");
    assert!(close(cx, &m, 1));
    m.read_with(cx, |m, _| {
        let r = m.results();
        assert_eq!(shown(r), Some(0));
        assert_eq!(
            displayed(r, Some(1)),
            Some(0),
            "not even a pick or a failure"
        );
        assert_eq!(body_subject(r, Some(1)), Some(0));
        assert_eq!(run_elapsed(r), r[0].elapsed);
    });
    assert!(close(cx, &m, 0));
    m.read_with(cx, |m, _| {
        let r = m.results();
        assert_eq!((shown(r), displayed(r, Some(0))), (None, None));
        assert_eq!(body_subject(r, None), None);
        assert_eq!(
            result_body(r, None),
            dbento_app::result_body::ResultBody::Grid
        );
        assert_eq!(run_elapsed(r), None);
        assert_eq!(
            empty_text(r, None, false, Unloaded::No, None, 0, None).as_deref(),
            Some("Run a statement")
        );
    });
}

#[gpui_kit::test]
fn the_pane_drops_a_closed_tab_and_keeps_the_others_names(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT 1; SELECT 2; SELECT 3");
    o.idle(cx);
    let m = o.model(cx);
    assert!(close(cx, &m, 0));
    cx.run_until_parked();
    assert!(!present(cx, o.win, ("statement-result", 0usize)));
    assert!(present(cx, o.win, ("statement-result", 1usize)));
    assert!(present(cx, o.win, ("statement-result", 2usize)));
    assert_eq!(
        label_of(cx, o.win, "run-summary").as_deref(),
        Some("2 statements")
    );
    assert!(close(cx, &m, 1) && close(cx, &m, 2));
    cx.run_until_parked();
    assert!(!present(cx, o.win, "statement-list"));
    assert!(!present(cx, o.win, "run-summary"));
}

#[gpui_kit::test]
fn a_parked_read_in_a_transaction_stays_with_it_on_postgres(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _in = rt.enter();
    let (_db, _dir, spec) = rt.block_on(pg_spec(""));
    let m = cx.new(|_| TabModel::with_tuning(spec, RunnerTuning::default()));
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    run(
        cx,
        &m,
        "BEGIN; CREATE TABLE kept(x int); SELECT x FROM generate_series(1, 100000) x",
    );
    until(cx, &m, "the park", |m| m.parked_at_cap() == Some(2));
    assert_eq!(
        m.read_with(cx, |m, _| m.close_refusal(2)),
        Some("open transaction")
    );
    assert!(!close(cx, &m, 2));
    assert!(close(cx, &m, 1), "an ended one closes inside it");
    m.read_with(cx, |m, _| {
        assert_eq!(m.parked_at_cap(), Some(2), "the read stays parked");
        assert_eq!(m.txn().report().state, TxnState::Open);
        assert_eq!(m.cancels_fired(), 0);
        assert!(matches!(m.results()[2].count, CountState::Idle));
        assert_eq!(m.results()[2].writes, Some(Writes::No));
    });
    let done = m.update(cx, |m, cx| m.end_txn(true, cx)).unwrap();
    wait_real(cx, "the commit", |_| !done.is_empty());
    assert_eq!(done.try_recv().unwrap(), dbento_app::txn::TxnOutcome::Ended);
    run(cx, &m, "SELECT count(*) FROM kept");
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(
            matches!(m.results()[0].store.end(), Some(StatementEnd::Complete(_))),
            "the table was committed"
        );
    });
}

#[gpui_kit::test]
fn a_closed_parked_read_leaves_the_postgres_session_open(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _in = rt.enter();
    let (_db, _dir, spec) = rt.block_on(pg_spec(""));
    let m = cx.new(|_| TabModel::new(spec));
    let pid = |cx: &mut TestAppContext| {
        run(cx, &m, "SELECT pg_backend_pid()::text");
        ended(cx, &m);
        m.read_with(cx, |m, _| format!("{:?}", m.results()[0].store.cell(0, 0)))
    };
    let before = pid(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    run(cx, &m, "SELECT x FROM generate_series(1, 100000) x");
    until(cx, &m, "the park", |m| m.parked_at_cap().is_some());
    assert!(close(cx, &m, 0));
    ended(cx, &m);
    until(cx, &m, "its end", |m| m.results()[0].store.end().is_some());
    assert!(
        m.read_with(cx, |m, _| m.pane_closed()),
        "the cut is no failure"
    );
    assert_eq!(pid(cx), before, "the same session answers");
}

#[test]
fn a_released_store_counts_what_it_no_longer_keeps() {
    let (columns, rows) = batches("SELECT 1 UNION ALL SELECT 2");
    let ledger = dbento_app::results::ResultLedger::new();
    let mut s = dbento_app::results::ResultStore::with_ledger(Arc::clone(&columns), &ledger);
    rows.into_iter().for_each(|b| s.push(b));
    s.sort_local(0, true);
    s.release_rows();
    let (_, more) = batches("SELECT 3");
    more.into_iter().for_each(|b| s.push(b));
    s.finish(StatementEnd::Complete(Outcome::complete(3)));
    assert_eq!((s.rows(), s.received(), s.heap_bytes()), (0, 3, 0));
    assert_eq!((ledger.total(), s.local_sort()), (0, None));
    assert!(s.cell(0, 0).is_none() && s.columns().len() == 1);
}
