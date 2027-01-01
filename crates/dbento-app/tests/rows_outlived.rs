//! Rows that outlive what they were read from take no save: a transaction that ended, a COMMIT
//! whose outcome is unknown. The edits stay, and a run brings saving back.
use crate::support::{
    browsing, db, fixture, init_tokio, pg_ready, ready, relayed_pg_spec, value_of, wait_idle,
    wait_prompt, wait_real, wait_real_or,
};
use dbento_app::browse::BrowseEvent;
use dbento_app::runner::{Event, RunnerSpec, RunnerTuning};
use dbento_app::tab_model::{ROWS_FROM_BLOCK, ROWS_SAVE_UNKNOWN, SaveState, TabModel};
use dbento_app::txn::{
    COMMIT_UNCONFIRMED, IDLE_ROLLED_BACK, ROWS_IN_OPEN_TXN, SAVE_IN_TXN, TXN_TICK, TxnOutcome,
    lost_text,
};
use dbento_core::{CellRef, RelationRef, TxnState, Workspace};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, note TEXT); \
                 INSERT INTO t VALUES (1, 'first', 'n'), (2, 'second', 'n');";
const TYPED: &str = "SELECT count(*) FROM t WHERE note <> 'n'";

fn said(cx: &mut TestAppContext, m: &Entity<TabModel>) -> Option<String> {
    m.read_with(cx, |m, _| m.notice().map(str::to_owned))
}
fn name(cx: &mut TestAppContext, m: &Entity<TabModel>, row: u64) -> Option<String> {
    m.read_with(cx, |m, _| {
        match m.results().first()?.store.cell(row, 1)? {
            CellRef::Text(s) => Some(s.to_owned()),
            CellRef::Null | CellRef::Bytes(_) | _ => None,
        }
    })
}
/// Runs `sql` to its end.
fn run(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    m.update(cx, |m, cx| m.run(sql.to_owned(), cx));
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.read_only().is_some())
    });
}
/// Runs the browsed table's own SQL again.
fn run_table(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    run(cx, m, &sql);
    assert_eq!(m.read_with(cx, |m, _| m.results().len()), 1, "the table");
}
fn stage(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    let staged = m.update(cx, |m, cx| m.stage_cell(0, 2, "typed", cx));
    assert!(staged, "stages");
}
fn another_notice(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, _| {
        let (run_id, note) = (m.run_id(), "another notice".to_owned());
        m.apply(Event::Unasked { run_id, note });
    });
}
/// The one staged edit is refused with `why`, each time, and stays.
fn refuses(cx: &mut TestAppContext, m: &Entity<TabModel>, why: &str, what: &str) {
    for _ in 0..2 {
        another_notice(cx, m);
        assert!(!m.update(cx, |m, cx| m.save(cx)), "{what}: refused");
        assert_eq!(said(cx, m).as_deref(), Some(why), "{what}");
    }
    m.read_with(cx, |m, _| {
        assert!(!m.can_save(), "{what}: Save is off");
        assert_eq!(m.edits().len(), 1, "{what}: the edit stays");
        assert_eq!(m.save_state(), SaveState::Idle, "{what}");
    });
}
/// Runs the table again and saves an edit of its first row.
fn saves_after_a_run(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    run_table(cx, m);
    stage(cx, m);
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves after a run");
    wait_prompt(cx, m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, m);
    assert_eq!(
        m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned)),
        None,
        "the commit went through"
    );
}
/// A tab on `spec` with `rel` loaded and editable.
fn browse_on(cx: &mut TestAppContext, spec: RunnerSpec, rel: RelationRef) -> Entity<TabModel> {
    let m = cx.new(|_| TabModel::new(spec));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| m.load_target(rel, cx));
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    m
}
/// The table loaded inside a transaction that has swapped the two rows' keys.
fn swapped_in_block(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    run(cx, m, "BEGIN");
    run(
        cx,
        m,
        "UPDATE t SET id = -id WHERE id > 0; UPDATE t SET id = 3 + id WHERE id < 0",
    );
    run_table(cx, m);
    assert!(m.read_with(cx, |m, _| m.txn().open()), "the block is open");
    assert_eq!(name(cx, m, 0).as_deref(), Some("second"), "swapped");
}
/// Asks the runner to end the block and waits for its word.
fn end(cx: &mut TestAppContext, m: &Entity<TabModel>, commit: bool) {
    let done = m.update(cx, |m, cx| m.end_txn(commit, cx)).expect("ends");
    wait_real(cx, "the end", |_| !done.is_empty());
    assert_eq!(done.try_recv(), Ok(TxnOutcome::Ended), "ends");
}
fn reconnect(cx: &mut TestAppContext, m: &Entity<TabModel>, ws: Arc<Workspace>) {
    drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
    wait_real_or(
        cx,
        |cx| m.read_with(cx, |m, _| m.read_only().is_some()),
        |cx| m.read_with(cx, |m, _| format!("the new session: {:?}", m.error())),
    );
}

#[gpui_kit::test]
fn rows_of_a_block_the_user_ended_take_no_save(cx: &mut TestAppContext) {
    for commit in [false, true] {
        let what = format!("commit: {commit}");
        let fx = fixture(T, "");
        let m = ready(cx, &fx, "t");
        swapped_in_block(cx, &m);
        stage(cx, &m);
        end(cx, &m, commit);
        assert_eq!(said(cx, &m).as_deref(), Some(ROWS_FROM_BLOCK), "{what}");
        refuses(cx, &m, ROWS_FROM_BLOCK, &what);
        assert_eq!(fx.count(TYPED), 0, "{what}: nothing is written");
        let first = if commit { "second" } else { "first" };
        saves_after_a_run(cx, &m);
        assert_eq!(value_of(&fx, "t", "name", 1), first, "{what}");
        assert_eq!(value_of(&fx, "t", "note", 1), "typed", "{what}");
        assert_eq!(value_of(&fx, "t", "note", 2), "n", "{what}");
    }
}

#[gpui_kit::test]
fn rows_of_a_block_the_idle_clock_ended_take_no_save(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    let (base, offset) = (SystemTime::now(), Arc::new(AtomicU64::new(0)));
    let o = Arc::clone(&offset);
    m.update(cx, |m, _| {
        m.set_clock(Arc::new(move || {
            base + Duration::from_secs(o.load(Ordering::SeqCst))
        }))
    });
    swapped_in_block(cx, &m);
    stage(cx, &m);
    offset.store(16 * 60, Ordering::SeqCst);
    cx.executor().advance_clock(TXN_TICK);
    wait_real(cx, "the idle roll back", |cx| {
        m.read_with(cx, |m, _| !m.txn().open())
    });
    let both = format!("{IDLE_ROLLED_BACK} {ROWS_FROM_BLOCK}");
    assert_eq!(said(cx, &m), Some(both));
    refuses(cx, &m, ROWS_FROM_BLOCK, "idle");
    assert_eq!(fx.count(TYPED), 0);
    saves_after_a_run(cx, &m);
    assert_eq!(value_of(&fx, "t", "note", 1), "typed");
}

#[gpui_kit::test]
fn rows_of_a_lost_block_take_no_save(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    swapped_in_block(cx, &m);
    stage(cx, &m);
    let idle = || Event::Transaction {
        state: TxnState::Idle,
        statements: 0,
        since: None,
    };
    let lost = Event::TransactionLost {
        statements: 4,
        kept: None,
    };
    m.update(cx, |m, _| {
        m.apply(lost);
        m.apply(idle());
    });
    let both = format!("{} {ROWS_FROM_BLOCK}", lost_text(4, None));
    assert_eq!(said(cx, &m), Some(both.clone()));
    // A Commit that waited on the lost session is told after the loss.
    m.update(cx, |m, _| {
        m.apply(Event::TransactionFailed {
            message: lost_text(4, None),
            unknown: false,
        });
        m.apply(idle());
    });
    assert_eq!(said(cx, &m), Some(both));
    refuses(cx, &m, ROWS_FROM_BLOCK, "lost");
    // The session behind the reported loss is still there, so it goes now.
    reconnect(cx, &m, Arc::clone(&fx.ws));
    refuses(cx, &m, ROWS_FROM_BLOCK, "after a reconnect");
    assert_eq!(fx.count(TYPED), 0);
    saves_after_a_run(cx, &m);
    assert_eq!(value_of(&fx, "t", "note", 1), "typed");
}

/// The words on an unconfirmed COMMIT stay beside the ones about the rows.
#[gpui_kit::test]
fn an_unconfirmed_commit_of_the_rows_block_says_both(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    swapped_in_block(cx, &m);
    m.update(cx, |m, _| {
        m.apply(Event::TransactionFailed {
            message: COMMIT_UNCONFIRMED.into(),
            unknown: true,
        });
        m.apply(Event::Transaction {
            state: TxnState::Idle,
            statements: 0,
            since: None,
        });
    });
    let both = format!("{COMMIT_UNCONFIRMED} {ROWS_FROM_BLOCK}");
    assert_eq!(said(cx, &m), Some(both));
}

#[gpui_kit::test]
fn rows_of_a_block_whose_session_went_away_take_no_save(cx: &mut TestAppContext) {
    for stopped in [false, true] {
        let what = format!("stopped: {stopped}");
        let fx = fixture(T, "");
        let m = ready(cx, &fx, "t");
        swapped_in_block(cx, &m);
        stage(cx, &m);
        let closing = m.update(cx, |m, cx| {
            if stopped {
                let message = "gone".to_owned();
                m.apply(Event::Stopped { message });
                None
            } else {
                Some(m.disconnect(cx))
            }
        });
        drop(closing);
        refuses(cx, &m, ROWS_FROM_BLOCK, &what);
        reconnect(cx, &m, Arc::clone(&fx.ws));
        refuses(cx, &m, ROWS_FROM_BLOCK, &what);
        assert_eq!(fx.count(TYPED), 0, "{what}");
        saves_after_a_run(cx, &m);
        assert_eq!(value_of(&fx, "t", "note", 1), "typed", "{what}");
    }
}

/// Committing first does not help these rows, unlike the ones loaded before the block began.
#[gpui_kit::test]
fn save_over_an_open_block_tells_its_own_rows_apart(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    swapped_in_block(cx, &m);
    stage(cx, &m);
    let banner = |cx: &mut TestAppContext| {
        assert!(!m.update(cx, |m, cx| m.save(cx)), "refused");
        m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned))
    };
    assert_eq!(banner(cx).as_deref(), Some(ROWS_IN_OPEN_TXN));
    end(cx, &m, false);
    let left = m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned));
    assert_eq!(left, None, "no advice about a block that has ended");
    run_table(cx, &m);
    stage(cx, &m);
    m.update(cx, |m, _| {
        m.apply(Event::Transaction {
            state: TxnState::Open,
            statements: 1,
            since: Some(SystemTime::now()),
        })
    });
    assert_eq!(banner(cx).as_deref(), Some(SAVE_IN_TXN));
}

/// An earlier run's report that its block ended may be heard after the next run was asked for.
#[gpui_kit::test]
fn a_late_word_on_an_earlier_block_leaves_saving_on(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    m.update(cx, |m, cx| {
        m.apply(Event::Transaction {
            state: TxnState::Open,
            statements: 1,
            since: Some(SystemTime::now()),
        });
        m.run(sql, cx);
        m.apply(Event::Transaction {
            state: TxnState::Idle,
            statements: 0,
            since: None,
        });
    });
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    stage(cx, &m);
    assert!(m.read_with(cx, |m, _| m.can_save()));
    assert_eq!(said(cx, &m), None);
}

#[gpui_kit::test]
fn a_reconnect_with_the_same_settings_leaves_saving_on(cx: &mut TestAppContext) {
    for disconnects in [false, true] {
        let fx = fixture(T, "");
        let m = ready(cx, &fx, "t");
        stage(cx, &m);
        if disconnects {
            drop(m.update(cx, |m, cx| m.disconnect(cx)));
        }
        // A fresh read of the file, as the app has after an unrelated change to it.
        let same = Arc::new(Workspace::open(fx.dir.path()).unwrap());
        reconnect(cx, &m, same);
        assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
        wait_prompt(cx, &m);
        m.update(cx, |m, cx| m.commit(cx));
        wait_idle(cx, &m);
        assert_eq!(value_of(&fx, "t", "note", 1), "typed");
    }
}

/// A COMMIT that surely failed leaves the rows as they were.
#[gpui_kit::test]
fn a_commit_that_met_a_lock_can_be_tried_again(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    stage(cx, &m);
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    let reader = rusqlite::Connection::open(db(&fx)).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM t")
        .unwrap();
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    let banner = m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned));
    let banner = banner.expect("the commit failed");
    assert!(banner.contains("Nothing was committed"), "{banner}");
    reader.execute_batch("ROLLBACK").unwrap();
    assert!(m.update(cx, |m, cx| m.save(cx)), "saves again");
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    assert_eq!(value_of(&fx, "t", "note", 1), "typed");
}

/// The task that waits for the COMMIT ends without its answer, while a reader holds the COMMIT up.
#[gpui_kit::test]
fn a_commit_whose_task_died_takes_no_second_save(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    stage(cx, &m);
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    let reader = rusqlite::Connection::open(db(&fx)).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM t")
        .unwrap();
    m.update(cx, |m, cx| m.commit(cx));
    // Replacing the runtime ends every task on it.
    init_tokio(cx);
    wait_idle(cx, &m);
    let banner = m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned));
    assert!(banner.expect("a banner").contains("unknown"));
    refuses(cx, &m, ROWS_SAVE_UNKNOWN, "a dead task");
    let banner = m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned));
    assert!(banner.is_some(), "the banner stays");
}

/// The connection is cut while the server holds the COMMIT, which goes on to succeed there.
#[gpui_kit::test]
fn a_commit_cut_off_takes_no_second_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (server, _dir, spec, relay) = rt.block_on(relayed_pg_spec());
    let other = rt.block_on(server.admin());
    let does = |sql: &str| rt.block_on(other.batch_execute(sql)).unwrap();
    let count = |sql: &str| -> i64 { rt.block_on(other.query_one(sql, &[])).unwrap().get(0) };
    does(
        "CREATE TABLE t(id int PRIMARY KEY, name text, note text); \
         INSERT INTO t VALUES (1, 'first', 'n'), (2, 'second', 'n'); \
         CREATE FUNCTION held() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_advisory_xact_lock(7); RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER held AFTER UPDATE ON t DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION held();",
    );
    let m = browse_on(cx, spec, RelationRef::new("public", "t"));
    stage(cx, &m);
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_prompt(cx, &m);
    does("SELECT pg_advisory_lock(7)");
    m.update(cx, |m, cx| m.commit(cx));
    let waits = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
    wait_real(cx, "the COMMIT to wait", |_| count(waits) == 1);
    relay.cut();
    wait_idle(cx, &m);
    let banner = m.read_with(cx, |m, _| m.edit_banner().map(str::to_owned));
    assert!(banner.expect("a banner").contains("unknown"));
    refuses(cx, &m, ROWS_SAVE_UNKNOWN, "a cut commit");
    does("SELECT pg_advisory_unlock(7)");
    wait_real(cx, "the server to end the COMMIT", |_| count(waits) == 0);
}

/// More rows of a table whose loaded ones outlived their block would mix the two states.
#[gpui_kit::test]
fn rows_that_take_no_save_load_no_further(cx: &mut TestAppContext) {
    const MANY: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, note TEXT); \
        WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
        INSERT INTO t SELECT x, 'v', 'n' FROM r;";
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: Duration::from_millis(300),
        ..RunnerTuning::default()
    };
    let fx = fixture(MANY, "");
    let m = browsing(cx, &fx, "t", tuning, "");
    let ended = |cx: &mut TestAppContext| {
        wait_real(cx, "the result to end", |cx| {
            m.read_with(cx, |m, _| {
                !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
            })
        });
    };
    ended(cx);
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    m.update(cx, |m, cx| m.run("BEGIN".into(), cx));
    ended(cx);
    m.update(cx, |m, cx| m.run(sql, cx));
    ended(cx);
    assert!(m.read_with(cx, |m, _| m.txn().open()));
    assert!(m.read_with(cx, |m, _| m.continuation().is_some()), "more");
    end(cx, &m, false);
    let rows = m.read_with(cx, |m, _| m.results()[0].store.rows());
    assert_eq!(m.read_with(cx, |m, _| m.continuation()), None);
    assert_eq!(m.read_with(cx, |m, _| m.scroll_load(0)), None);
    assert!(!m.update(cx, |m, cx| m.continue_browse(cx)));
    assert_eq!(m.read_with(cx, |m, _| m.results()[0].store.rows()), rows);
}

/// Rows kept in place of another table say what they lack, whatever left them behind.
#[gpui_kit::test]
fn rows_kept_in_place_of_a_table_that_did_not_open_say_why(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    swapped_in_block(cx, &m);
    stage(cx, &m);
    end(cx, &m, false);
    let gone = RelationRef::new("main", "gone");
    m.update(cx, |m, cx| m.load_target(gone, cx));
    wait_real(cx, "the answer", |cx| {
        m.read_with(cx, |m, _| {
            m.notice().is_some_and(|n| n.starts_with("gone did not"))
        })
    });
    let says = said(cx, &m).unwrap();
    assert!(says.ends_with(ROWS_FROM_BLOCK), "{says}");
    refuses(cx, &m, ROWS_FROM_BLOCK, "kept");
}

/// Postgres has the same tab state over a block, whose rows the server swaps back.
#[gpui_kit::test]
fn a_rolled_back_swap_on_postgres_takes_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = "CREATE TABLE t(id int PRIMARY KEY, name text, note text); \
                 INSERT INTO t VALUES (1, 'first', 'n'), (2, 'second', 'n');";
    let (server, _dir, m) = pg_ready(cx, &rt, setup, "t");
    swapped_in_block(cx, &m);
    stage(cx, &m);
    end(cx, &m, false);
    refuses(cx, &m, ROWS_FROM_BLOCK, "postgres");
    let typed = rt.block_on(server.scalar("SELECT count(*) FROM t WHERE note <> 'n'"));
    assert_eq!(typed.as_deref(), Some("0"));
}
