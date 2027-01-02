//! Rows that outlive what they were read from take no save: a transaction that ended, a COMMIT
//! whose outcome is unknown, a connection whose settings changed. The edits stay, and a run brings
//! saving back.
use crate::support::{
    Fx, browsing, db, fixture, init_tokio, my_spec, pg_ready, pg_spec, ready, relayed_pg_spec,
    value_of, wait_idle, wait_prompt, wait_real, wait_real_or,
};
use dbento_app::browse::BrowseEvent;
use dbento_app::runner::{Event, RunnerSpec, RunnerTuning, SETTINGS_LOST, StatementEnd};
use dbento_app::tab_model::{
    CountState, ROWS_FROM_BLOCK, ROWS_FROM_OLD_SETTINGS, ROWS_SAVE_UNKNOWN, SaveState, TabModel,
};
use dbento_app::txn::{
    COMMIT_UNCONFIRMED, IDLE_ROLLED_BACK, ROWS_IN_OPEN_TXN, SAVE_IN_TXN, TXN_TICK, TxnOutcome,
    lost_text,
};
use dbento_core::{Browse, CellRef, RelationRef, TxnState, Workspace};
use dbento_testkit::{MyDb, PgDb};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

mod printed;
mod printed_my;
mod servers;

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
        m.read_with(cx, |m, _| {
            !m.running() && m.target_pending().is_none() && m.read_only().is_some()
        })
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
/// A tab on `spec` that runs what its browse asks for, with nothing loaded.
fn tab_on(cx: &mut TestAppContext, spec: RunnerSpec) -> Entity<TabModel> {
    tuned_tab(cx, spec, RunnerTuning::default())
}
fn tuned_tab(cx: &mut TestAppContext, spec: RunnerSpec, t: RunnerTuning) -> Entity<TabModel> {
    let m = cx.new(|_| TabModel::with_tuning(spec, t));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &BrowseEvent, cx| {
            if let BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m
}
/// A tab on `spec` with `rel` loaded and editable.
fn browse_on(cx: &mut TestAppContext, spec: RunnerSpec, rel: RelationRef) -> Entity<TabModel> {
    let m = tab_on(cx, spec);
    m.update(cx, |m, cx| m.load_target(rel, cx));
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    m
}
/// A tab that runs `set`, opens `rel` under it, runs `back` if any, and reconnects.
fn opened_under(
    cx: &mut TestAppContext,
    spec: RunnerSpec,
    rel: RelationRef,
    set: &str,
    back: Option<&str>,
) -> Entity<TabModel> {
    let m = tab_on(cx, spec);
    run(cx, &m, set);
    m.update(cx, |m, cx| m.load_target(rel, cx));
    wait_real(cx, "the table", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    if let Some(back) = back {
        run(cx, &m, back);
        run_table(cx, &m);
    }
    // A session that ran SET takes no edit while it lives, set back or not.
    assert!(!m.read_with(cx, |m, _| m.editable()), "{set}, {back:?}");
    let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
    reconnect(cx, &m, ws);
    // The first run only says that the settings are gone.
    run_table(cx, &m);
    m
}
/// Saves and commits if Save lets it, so that a count tells where the edit went.
fn try_save(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    if m.update(cx, |m, cx| m.save(cx)) {
        wait_prompt(cx, m);
        m.update(cx, |m, cx| m.commit(cx));
        wait_idle(cx, m);
    }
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
/// The same workspace with `lite` on `data/b.db`, which `setup` builds.
fn moved(fx: &Fx, setup: &str) -> Arc<Workspace> {
    rusqlite::Connection::open(fx.dir.path().join("data/b.db"))
        .unwrap()
        .execute_batch(setup)
        .unwrap();
    let toml = fx.dir.path().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    assert!(text.contains("data/app.db"), "{text}");
    std::fs::write(&toml, text.replace("data/app.db", "data/b.db")).unwrap();
    Arc::new(Workspace::open(fx.dir.path()).unwrap())
}
fn count_b(fx: &Fx, sql: &str) -> i64 {
    rusqlite::Connection::open(fx.dir.path().join("data/b.db"))
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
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

/// The same for rows loaded in that block: the run asked for since is not theirs.
#[gpui_kit::test]
fn a_late_commit_of_the_rows_block_leaves_the_next_run_saveable(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    run(cx, &m, "BEGIN");
    run_table(cx, &m);
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).expect("commits");
        m.run(sql, cx);
        done
    });
    wait_real(cx, "the run", |cx| {
        !done.is_empty() && m.read_with(cx, |m, _| !m.running() && m.editable())
    });
    stage(cx, &m);
    assert!(m.read_with(cx, |m, _| m.can_save()));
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

#[gpui_kit::test]
fn rows_of_other_settings_take_no_save(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    stage(cx, &m);
    let b = moved(&fx, T);
    reconnect(cx, &m, b);
    assert_eq!(said(cx, &m).as_deref(), Some(ROWS_FROM_OLD_SETTINGS));
    try_save(cx, &m);
    assert_eq!((fx.count(TYPED), count_b(&fx, TYPED)), (0, 0));
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "another file");
    saves_after_a_run(cx, &m);
    assert_eq!((fx.count(TYPED), count_b(&fx, TYPED)), (0, 1));
}

/// Nothing is said where Save had nothing to do: over other rows, or on a read-only connection.
#[gpui_kit::test]
fn a_reconnect_over_rows_that_take_no_edit_says_nothing(cx: &mut TestAppContext) {
    for read_only in [false, true] {
        let fx = fixture(T, "");
        let m = ready(cx, &fx, "t");
        if !read_only {
            run(cx, &m, "SELECT 1");
        }
        let mut b = moved(&fx, T);
        if read_only {
            let toml = fx.dir.path().join("dbento.toml");
            let text = std::fs::read_to_string(&toml).unwrap();
            let path = "path = \"data/b.db\"";
            assert!(text.contains(path), "{text}");
            let text = text.replace(path, &format!("{path}\nread_only = true"));
            std::fs::write(&toml, text).unwrap();
            b = Arc::new(Workspace::open(fx.dir.path()).unwrap());
        }
        reconnect(cx, &m, b);
        assert_eq!(said(cx, &m), None, "read-only: {read_only}");
    }
}

/// The rows of an ended block are the earlier settings' too, and those words weigh more.
#[gpui_kit::test]
fn a_reconnect_over_an_open_block_names_the_settings(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    swapped_in_block(cx, &m);
    stage(cx, &m);
    let b = moved(&fx, T);
    reconnect(cx, &m, b);
    let said = said(cx, &m).unwrap();
    assert!(said.contains(ROWS_FROM_OLD_SETTINGS), "{said}");
    assert!(!said.contains(ROWS_FROM_BLOCK), "advice once: {said}");
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "another file");
}

#[gpui_kit::test]
fn a_connection_gone_from_the_file_takes_no_save(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    stage(cx, &m);
    std::fs::write(fx.dir.path().join("dbento.toml"), "dbento = 1\n").unwrap();
    let ws = Arc::new(Workspace::open(fx.dir.path()).unwrap());
    drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "gone");
    // Back in the file, it is still not known to be what the rows came from.
    reconnect(cx, &m, Arc::clone(&fx.ws));
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "back again");
}

#[gpui_kit::test]
fn a_save_overtaken_by_a_reconnect_to_other_settings_writes_nothing(cx: &mut TestAppContext) {
    const BIG: &str = "CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT, note TEXT); \
        WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
        INSERT INTO big SELECT x, 'v', 'n' FROM r;";
    let fx = fixture(BIG, "");
    let tuning = RunnerTuning {
        idle_complete: Duration::from_secs(120),
        ..RunnerTuning::default()
    };
    let m = browsing(cx, &fx, "big", tuning, "");
    m.update(cx, |m, _| m.set_max_rows(Some(100_000)));
    wait_real(cx, "the parked stream", |cx| {
        m.read_with(cx, |m, _| m.editable() && m.paused().is_some())
    });
    stage(cx, &m);
    let b = moved(&fx, BIG);
    m.update(cx, |m, cx| {
        assert!(m.save(cx));
        assert_eq!(m.save_state(), SaveState::Stopping);
        drop(m.reconnect(b, cx));
    });
    wait_idle(cx, &m);
    wait_real(cx, "the new session", |cx| {
        m.read_with(cx, |m, _| m.read_only().is_some())
    });
    assert_eq!(said(cx, &m).as_deref(), Some(ROWS_FROM_OLD_SETTINGS));
    m.read_with(cx, |m, _| {
        assert!(m.apply_prompt().is_none(), "nothing was applied");
        assert_eq!(m.edits().len(), 1, "the edit stays");
    });
    let typed = "SELECT count(*) FROM big WHERE note <> 'n'";
    assert_eq!((fx.count(typed), count_b(&fx, typed)), (0, 0));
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

const PG_T: &str = "CREATE TABLE t(id int PRIMARY KEY, name text, note text); \
                    INSERT INTO t VALUES (1, 'first', 'n'), (2, 'second', 'n');";

fn pg_count(rt: &tokio::runtime::Handle, db: &PgDb, sql: &str) -> String {
    rt.block_on(db.scalar(sql)).expect("a count")
}

/// The connection is pointed at another database of the server, which has the same keys.
#[gpui_kit::test]
fn rows_of_another_postgres_database_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (a, dir, m) = pg_ready(cx, &rt, PG_T, "t");
    let b = rt.block_on(dbento_testkit::pg_db_at(&a.server_url()));
    rt.block_on(async { b.admin().await.batch_execute(PG_T).await.unwrap() });
    assert_ne!(a.database(), b.database());
    stage(cx, &m);
    let toml = format!("dbento = 1\n{}", b.connection_toml("pg", ""));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Arc::new(Workspace::open(dir.path()).unwrap());
    reconnect(cx, &m, ws);
    try_save(cx, &m);
    let counts = |rt| (pg_count(rt, &a, TYPED), pg_count(rt, &b, TYPED));
    assert_eq!(counts(&rt), ("0".to_owned(), "0".to_owned()));
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "another database");
    saves_after_a_run(cx, &m);
    assert_eq!(counts(&rt), ("0".to_owned(), "1".to_owned()));
}

/// The password is not sent to a new host, port or user by itself, so nothing connects here; Save
/// must refuse before that matters.
#[gpui_kit::test]
fn a_changed_host_port_or_user_takes_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, dir, spec) = rt.block_on(pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(PG_T).await.unwrap() });
    let first = db.connection_toml("pg", "");
    let host = (
        format!("host = \"{}\"", db.host()),
        "host = \"127.0.0.2\"".to_owned(),
    );
    let port = (format!("port = {}", db.port()), "port = 1".to_owned());
    let user = (
        format!("user = \"{}\"", db.user()),
        "user = \"someone\"".to_owned(),
    );
    for (what, (from, to)) in [("host", host), ("port", port), ("user", user)] {
        let m = browse_on(cx, spec.clone(), RelationRef::new("public", "t"));
        stage(cx, &m);
        assert!(first.contains(&from), "{first}");
        let toml = format!("dbento = 1\n{}", first.replace(&from, &to));
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Arc::new(Workspace::open(dir.path()).unwrap());
        drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
        refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, what);
        assert_eq!(pg_count(&rt, &db, TYPED), "0", "{what}");
    }
}

/// A key printed under one DateStyle names another row under the connection's own.
#[gpui_kit::test]
fn rows_read_under_a_changed_date_style_take_no_save_after_it_is_gone(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = "CREATE TABLE t(id date PRIMARY KEY, name text, note text); \
                 INSERT INTO t VALUES ('2024-01-02', 'first', 'n'), ('2024-02-01', 'second', 'n');";
    for disconnects in [false, true] {
        let what = format!("disconnects: {disconnects}");
        let (db, _dir, m) = pg_ready(cx, &rt, setup, "t");
        run(cx, &m, "SET DateStyle = 'SQL, DMY'");
        run_table(cx, &m);
        assert!(!m.read_with(cx, |m, _| m.editable()), "{what}: changed");
        let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
        if disconnects {
            drop(m.update(cx, |m, cx| m.disconnect(cx)));
        }
        reconnect(cx, &m, ws);
        assert_eq!(name(cx, &m, 0).as_deref(), Some("first"), "{what}");
        stage(cx, &m);
        try_save(cx, &m);
        let wrong = "SELECT count(*) FROM t WHERE name = 'second' AND note = 'typed'";
        assert_eq!(pg_count(&rt, &db, wrong), "0", "{what}: another row");
        refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, &what);
        // The first run only says that the settings are gone.
        run_table(cx, &m);
        refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, &what);
        saves_after_a_run(cx, &m);
        let right = "SELECT count(*) FROM t WHERE name = 'first' AND note = 'typed'";
        assert_eq!(pg_count(&rt, &db, right), "1", "{what}");
    }
}

/// The browse and the save name the schema, so neither a search path nor a temporary table of the
/// same name takes their place.
#[gpui_kit::test]
fn a_search_path_and_a_temp_table_never_stand_in_for_the_table(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = format!(
        "{PG_T} CREATE SCHEMA other; CREATE TABLE other.t AS SELECT id, 'other' AS name, note FROM t;"
    );
    for shadow in [
        "SET search_path = other, public",
        "CREATE TEMP TABLE t AS SELECT id, 'temp'::text AS name, note FROM public.t",
    ] {
        let (db, _dir, m) = pg_ready(cx, &rt, &setup, "t");
        run(cx, &m, shadow);
        run_table(cx, &m);
        assert_eq!(name(cx, &m, 0).as_deref(), Some("first"), "{shadow}");
        let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
        reconnect(cx, &m, ws);
        stage(cx, &m);
        try_save(cx, &m);
        assert_eq!(
            pg_count(&rt, &db, "SELECT count(*) FROM other.t WHERE note <> 'n'"),
            "0"
        );
        // A temporary table changes no setting, so that save went through, to the right table.
        let client = rt.block_on(db.admin());
        rt.block_on(client.batch_execute("UPDATE public.t SET note = 'n'"))
            .unwrap();
        // A refused first run leaves the rows as they are; the second one loads them.
        run_table(cx, &m);
        saves_after_a_run(cx, &m);
        let right = "SELECT count(*) FROM public.t WHERE name = 'first' AND note = 'typed'";
        assert_eq!(pg_count(&rt, &db, right), "1", "{shadow}");
    }
}

fn my_servers(rt: &tokio::runtime::Handle) -> [MyDb; 2] {
    rt.block_on(async {
        [
            dbento_testkit::mysql_db().await,
            dbento_testkit::mariadb_db().await,
        ]
    })
}
fn my_run(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str) {
    run(cx, m, sql);
    m.read_with(cx, |m, _| {
        for r in m.results() {
            let end = r.store.end();
            assert!(
                matches!(end, Some(StatementEnd::Complete(_))),
                "{sql}: {end:?}"
            );
        }
    });
}

/// USE moves the session, not the table: its edits name the database they were read from.
#[gpui_kit::test]
fn a_table_loaded_after_use_is_saved_in_its_own_database(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for db in my_servers(&rt) {
        let what = format!("{:?}", db.flavor());
        let (home, other) = (db.database().to_owned(), format!("{}_b", db.database()));
        let (_dir, spec) = my_spec(&db, "");
        let m = cx.new(|_| TabModel::new(spec.clone()));
        for at in [&home, &other] {
            my_run(
                cx,
                &m,
                &format!(
                    "CREATE DATABASE IF NOT EXISTS {at}; \
                 CREATE TABLE {at}.t(id int PRIMARY KEY, name varchar(99), note varchar(9)); \
                 INSERT INTO {at}.t VALUES (1, '{at}', 'n'), (2, 'second', 'n')"
                ),
            );
        }
        let typed = |at: &str| {
            let sql = format!("SELECT count(*) FROM {at}.t WHERE note <> 'n'");
            rt.block_on(db.scalar(&sql)).unwrap()
        };
        // With no USE at all, the configured database stays out of it.
        let m = browse_on(cx, spec.clone(), RelationRef::new(&other, "t"));
        stage(cx, &m);
        try_save(cx, &m);
        assert_eq!(
            (typed(&home), typed(&other)),
            ("0".into(), "1".into()),
            "{what}"
        );
        rt.block_on(db.scalar(&format!("UPDATE {other}.t SET note = 'n'")));
        let m = browse_on(cx, spec, RelationRef::new(&home, "t"));
        my_run(cx, &m, &format!("USE {other}"));
        m.update(cx, |m, cx| m.load_target(RelationRef::new(&other, "t"), cx));
        wait_real(cx, "the other table", |cx| {
            name(cx, &m, 0).as_deref() == Some(&other) && !m.read_with(cx, |m, _| m.running())
        });
        let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
        reconnect(cx, &m, ws);
        stage(cx, &m);
        try_save(cx, &m);
        assert_eq!(typed(&home), "0", "{what}: the configured database");
        run_table(cx, &m);
        saves_after_a_run(cx, &m);
        assert_eq!(
            (typed(&home), typed(&other)),
            ("0".into(), "1".into()),
            "{what}"
        );
        rt.block_on(db.scalar(&format!("DROP DATABASE {other}")));
    }
}

/// A TIMESTAMP key printed in one time zone names another row in the connection's own.
#[gpui_kit::test]
fn rows_read_in_a_changed_time_zone_take_no_save_after_it_is_gone(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for db in my_servers(&rt) {
        let what = format!("{:?}", db.flavor());
        let (_dir, spec) = my_spec(&db, "");
        let m = cx.new(|_| TabModel::new(spec.clone()));
        my_run(
            cx,
            &m,
            "SET time_zone = '+00:00'; \
             CREATE TABLE t(id timestamp NOT NULL DEFAULT '2024-01-01 00:00:00' PRIMARY KEY, \
                name varchar(9), note varchar(9)); \
             INSERT INTO t VALUES ('2024-01-01 10:00:00', 'first', 'n'), \
                ('2024-01-01 11:00:00', 'second', 'n')",
        );
        let m = browse_on(cx, spec, RelationRef::new(db.database(), "t"));
        // The test servers keep UTC, so this is one hour ahead of the connection's own zone.
        my_run(cx, &m, "SET time_zone = '+01:00'");
        run_table(cx, &m);
        assert!(!m.read_with(cx, |m, _| m.editable()), "{what}: changed");
        let ws = m.read_with(cx, |m, _| Arc::clone(&m.spec().workspace));
        reconnect(cx, &m, ws);
        stage(cx, &m);
        try_save(cx, &m);
        let count = |row: &str| {
            let sql = format!("SELECT count(*) FROM t WHERE name = '{row}' AND note = 'typed'");
            rt.block_on(db.scalar(&sql)).unwrap()
        };
        assert_eq!(count("second"), "0", "{what}: another row");
        refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, &what);
        run_table(cx, &m);
        saves_after_a_run(cx, &m);
        assert_eq!(
            (count("first"), count("second")),
            ("1".into(), "0".into()),
            "{what}"
        );
    }
}

/// A table opened under SET is described again once that session is gone, so its keys are not read
/// by settings its rows were not printed with.
#[gpui_kit::test]
fn a_table_opened_under_another_time_zone_saves_its_own_row_after_it_is_gone(
    cx: &mut TestAppContext,
) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let mut wrong = Vec::new();
    for db in my_servers(&rt) {
        let (_dir, spec) = my_spec(&db, "");
        let m = tab_on(cx, spec.clone());
        my_run(
            cx,
            &m,
            "SET time_zone = '+00:00'; \
             CREATE TABLE t(id timestamp NOT NULL DEFAULT '2024-01-01 00:00:00' PRIMARY KEY, \
                name varchar(9), note varchar(9)); \
             INSERT INTO t VALUES ('2024-01-01 10:00:00', 'first', 'n'), \
                ('2024-01-01 11:00:00', 'second', 'n')",
        );
        for back in [None, Some("SET time_zone = '+00:00'")] {
            let rel = RelationRef::new(db.database(), "t");
            let m = opened_under(cx, spec.clone(), rel, "SET time_zone = '-01:00'", back);
            saves_after_a_run(cx, &m);
            assert_eq!(said(cx, &m), None, "nothing to tell");
            let typed = "SELECT group_concat(name) FROM t WHERE note = 'typed'";
            let row = rt.block_on(db.scalar(typed)).unwrap();
            if row != "first" {
                wrong.push(format!("{:?}, back {back:?}: {row}", db.flavor()));
            }
            let other = tab_on(cx, spec.clone());
            my_run(cx, &other, "UPDATE t SET note = 'n' WHERE note = 'typed'");
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

const DATES: &str = "CREATE TABLE t(id date PRIMARY KEY, name text, note text); \
    INSERT INTO t VALUES ('2024-01-02', 'first', 'n'), ('2024-02-01', 'second', 'n');";

fn pg_typed(rt: &tokio::runtime::Handle, db: &PgDb) -> String {
    let typed = "SELECT coalesce(string_agg(name, ','), '') FROM t WHERE note = 'typed'";
    pg_count(rt, db, typed)
}

/// The same on Postgres, whose database prints dates in a style that DateStyle's order decides.
#[gpui_kit::test]
fn a_table_opened_under_another_date_style_saves_its_own_row_after_it_is_gone(
    cx: &mut TestAppContext,
) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(pg_spec(""));
    let client = rt.block_on(db.admin());
    let style = format!(
        "{DATES} ALTER DATABASE \"{}\" SET DateStyle = 'SQL, MDY';",
        db.database()
    );
    rt.block_on(client.batch_execute(&style)).unwrap();
    let mut wrong = Vec::new();
    for back in [None, Some("SET DateStyle = 'SQL, MDY'")] {
        let rel = RelationRef::new("public", "t");
        let m = opened_under(cx, spec.clone(), rel, "SET DateStyle = 'SQL, DMY'", back);
        saves_after_a_run(cx, &m);
        assert_eq!(said(cx, &m), None, "nothing to tell");
        let row = pg_typed(&rt, &db);
        if row != "first" {
            wrong.push(format!("back {back:?}: {row}"));
        }
        rt.block_on(client.batch_execute("UPDATE t SET note = 'n'"))
            .unwrap();
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// Postgres prints a timestamptz with its offset, so a time zone alone never moves a key.
#[gpui_kit::test]
fn a_timestamptz_key_names_its_row_in_any_time_zone(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(pg_spec(""));
    let setup = "CREATE TABLE t(id timestamptz PRIMARY KEY, name text, note text); \
        INSERT INTO t VALUES ('2024-01-01 10:00+00', 'first', 'n'), \
            ('2024-01-01 11:00+00', 'second', 'n');";
    rt.block_on(async { db.admin().await.batch_execute(setup).await.unwrap() });
    let rel = RelationRef::new("public", "t");
    let m = opened_under(cx, spec, rel, "SET TIME ZONE 'Asia/Tokyo'", None);
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// With nothing SET, the run after a reconnect is the table's own at once.
#[gpui_kit::test]
fn a_reconnect_with_the_same_settings_describes_nothing_again(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    reconnect(cx, &m, Arc::clone(&fx.ws));
    let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
    m.update(cx, |m, cx| {
        m.run(sql, cx);
        assert!(m.running() && m.target_pending().is_none(), "runs at once");
    });
    saves_after_a_run(cx, &m);
    assert_eq!(value_of(&fx, "t", "note", 1), "typed");
}

/// Describing the table again can be stopped, and can fail; either way the tab keeps its table and
/// the next run tries again.
#[gpui_kit::test]
fn a_describe_that_did_not_finish_is_tried_by_the_next_run(cx: &mut TestAppContext) {
    for stopped in [true, false] {
        let fx = fixture(T, "");
        let m = ready(cx, &fx, "t");
        // A stopped load with a filter waits with it for the next run, as any other does.
        let filter = Browse::new((!stopped).then(|| "id < 9".into()), None);
        m.update(cx, |m, cx| {
            m.load_target_browse(RelationRef::new("main", "t"), filter, cx)
        });
        wait_real(cx, "the filtered rows", |cx| {
            m.read_with(cx, |m, _| {
                m.editable()
                    && !m.running()
                    && m.target_pending().is_none()
                    && m.browse().unwrap().sql().contains("id < 9") != stopped
            })
        });
        let b = moved(&fx, if stopped { T } else { "CREATE TABLE other(id)" });
        reconnect(cx, &m, b);
        let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
        m.update(cx, |m, cx| {
            m.run(sql.clone(), cx);
            assert!(m.target_pending().is_some(), "describes first");
            if stopped {
                m.cancel();
                m.flush_browse(cx);
            }
        });
        wait_real(cx, "its end", |cx| {
            m.read_with(cx, |m, _| m.target_pending().is_none() && !m.running())
        });
        let says = said(cx, &m).unwrap_or_default();
        assert_eq!(says.starts_with("t did not open"), !stopped, "{says}");
        m.read_with(cx, |m, _| {
            assert_eq!(m.browse().map(|b| b.sql()), Some(sql.as_str()), "stays");
            assert!(!m.can_save());
        });
        if !stopped {
            rusqlite::Connection::open(fx.dir.path().join("data/b.db"))
                .unwrap()
                .execute_batch(T)
                .unwrap();
        }
        saves_after_a_run(cx, &m);
        assert_eq!((fx.count(TYPED), count_b(&fx, TYPED)), (0, 1));
    }
}

/// A save names the connection it was started on, whatever the file says by the time it lands.
#[gpui_kit::test]
fn a_save_warns_of_production_as_it_was_when_it_started(cx: &mut TestAppContext) {
    for (before, after) in [("color = \"red\"", ""), ("", "color = \"red\"")] {
        let fx = fixture(T, before);
        let other = fixture("", after);
        let m = ready(cx, &fx, "t");
        stage(cx, &m);
        let ws = Arc::clone(&other.ws);
        m.update(cx, |m, cx| {
            assert!(m.save(cx));
            drop(m.reconnect(ws, cx));
        });
        wait_prompt(cx, &m);
        let prompt = m.read_with(cx, |m, _| m.apply_prompt().cloned()).unwrap();
        let red = !before.is_empty();
        assert_eq!(prompt.production, red);
        assert_eq!(
            prompt.title.ends_with("on production 'lite'"),
            red,
            "{}",
            prompt.title
        );
        m.update(cx, |m, cx| m.rollback(cx));
        wait_idle(cx, &m);
    }
}

/// A tab on two of `rel`'s rows, read to their cap under `set`.
fn capped_under(
    cx: &mut TestAppContext,
    spec: RunnerSpec,
    rel: RelationRef,
    set: &str,
) -> Entity<TabModel> {
    let tuning = RunnerTuning {
        park_at_cap: Duration::from_millis(300),
        ..RunnerTuning::default()
    };
    let m = tuned_tab(cx, spec, tuning);
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(2));
        m.load_target(rel, cx);
    });
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    run(cx, &m, set);
    run_table(cx, &m);
    assert!(!m.read_with(cx, |m, _| m.editable()), "{set}: changed");
    m
}
/// Saves the first row's edit if the tab takes one.
fn try_edit(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    if m.update(cx, |m, cx| m.stage_cell(0, 2, "typed", cx)) {
        try_save(cx, m);
    }
}
/// Asks for more rows, which the lost session's settings refuse, and edits the ones shown.
fn refused_more(cx: &mut TestAppContext, m: &Entity<TabModel>, what: &str) {
    // The result parks at its cap first, and MySQL hears of its lost session only by asking.
    wait_real(cx, what, |cx| {
        let refused = said(cx, m).as_deref() == Some(SETTINGS_LOST);
        m.update(cx, |m, cx| {
            if !refused && !m.running() {
                m.continue_browse(cx);
            }
            refused && !m.running()
        })
    });
    assert_eq!(name(cx, m, 0).as_deref(), Some("first"), "{what}: stays");
    try_edit(cx, m);
}
fn end_sessions(rt: &tokio::runtime::Handle, db: &PgDb) {
    let end = "SELECT count(pg_terminate_backend(pid, 5000)) FROM pg_stat_activity \
               WHERE application_name = 'dbento' AND datname = current_database()";
    assert_ne!(pg_count(rt, db, end), "0", "a session to end");
}

const MANY_DATES: &str = "INSERT INTO t VALUES ('2024-03-20', 'third', 'n'), \
    ('2024-03-21', 'fourth', 'n');";

/// The server ends the changed session, and the next batch of rows is refused for it.
#[gpui_kit::test]
fn rows_of_a_date_style_lost_before_more_were_fetched_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(pg_spec(""));
    let setup = format!("{DATES} {MANY_DATES}");
    rt.block_on(async { db.admin().await.batch_execute(&setup).await.unwrap() });
    let rel = RelationRef::new("public", "t");
    let m = capped_under(cx, spec, rel, "SET DateStyle = 'SQL, DMY'");
    end_sessions(&rt, &db);
    refused_more(cx, &m, "postgres");
    assert_eq!(pg_typed(&rt, &db), "", "another row");
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "postgres");
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

#[gpui_kit::test]
fn rows_of_a_time_zone_lost_before_more_were_fetched_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    for db in my_servers(&rt) {
        let what = format!("{:?}", db.flavor());
        let (_dir, spec) = my_spec(&db, "");
        for sql in [
            "CREATE TABLE t(id timestamp NOT NULL DEFAULT '2024-01-01 00:00:00' PRIMARY KEY, \
                name varchar(9), note varchar(9))",
            "INSERT INTO t VALUES ('2024-01-01 10:00:00', 'first', 'n'), \
                ('2024-01-01 11:00:00', 'second', 'n'), ('2024-01-01 12:00:00', 'third', 'n'), \
                ('2024-01-01 13:00:00', 'fourth', 'n')",
        ] {
            rt.block_on(db.scalar(sql));
        }
        let rel = RelationRef::new(db.database(), "t");
        let m = capped_under(cx, spec, rel, "SET time_zone = '+01:00'");
        let ids = "SELECT group_concat(id) FROM information_schema.processlist \
                   WHERE db = database() AND id <> connection_id()";
        let ids = rt.block_on(db.scalar(ids)).expect("a session to end");
        for id in ids.split(',') {
            rt.block_on(db.scalar(&format!("KILL {id}")));
        }
        refused_more(cx, &m, &what);
        let typed = "SELECT coalesce(group_concat(name), '') FROM t WHERE note = 'typed'";
        let typed = || rt.block_on(db.scalar(typed)).unwrap();
        assert_eq!(typed(), "", "{what}: another row");
        refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, &what);
        saves_after_a_run(cx, &m);
        assert_eq!(typed(), "first", "{what}");
    }
}

/// Opening another table gets a new session without a word of the old one's settings; when that
/// table is not there, the rows shown stay, and they are the old session's.
#[gpui_kit::test]
fn rows_of_a_lost_session_take_no_save_when_another_table_does_not_open(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = pg_ready(cx, &rt, DATES, "t");
    run(cx, &m, "SET DateStyle = 'SQL, DMY'");
    run_table(cx, &m);
    end_sessions(&rt, &db);
    m.update(cx, |m, cx| {
        m.load_target(RelationRef::new("public", "gone"), cx);
        m.stay_if_unfound();
    });
    wait_real(cx, "the answer", |cx| {
        m.read_with(cx, |m, _| m.target_pending().is_none() && !m.running())
    });
    assert_eq!(
        m.read_with(cx, |m, _| m
            .browse()
            .unwrap()
            .target()
            .relation()
            .name()
            .to_owned()),
        "t"
    );
    try_edit(cx, &m);
    assert!(
        matches!(pg_typed(&rt, &db).as_str(), "" | "first"),
        "another row"
    );
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// The runner that held the changed session ended by itself.
#[gpui_kit::test]
fn rows_of_a_changed_session_whose_runner_stopped_take_no_save(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, m) = pg_ready(cx, &rt, DATES, "t");
    run(cx, &m, "SET DateStyle = 'SQL, DMY'");
    run_table(cx, &m);
    let ws = m.update(cx, |m, _| {
        let message = "gone".to_owned();
        m.apply(Event::Stopped { message });
        Arc::clone(&m.spec().workspace)
    });
    reconnect(cx, &m, ws);
    try_edit(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "", "another row");
    refuses(cx, &m, ROWS_FROM_OLD_SETTINGS, "stopped");
    run_table(cx, &m);
    saves_after_a_run(cx, &m);
    assert_eq!(pg_typed(&rt, &db), "first");
}

/// The run that describes a moved connection's table again has no changed columns to tell of, and
/// gives way to another table on its way.
#[gpui_kit::test]
fn a_moved_table_says_nothing_and_gives_way_to_another(cx: &mut TestAppContext) {
    let both = format!("{T} CREATE TABLE u(id INTEGER PRIMARY KEY, name TEXT, note TEXT);");
    for another in [false, true] {
        let fx = fixture(&both, "");
        let m = ready(cx, &fx, "t");
        let b = moved(&fx, &both);
        reconnect(cx, &m, b);
        let sql = m.read_with(cx, |m, _| m.browse().unwrap().sql().to_owned());
        m.update(cx, |m, cx| {
            if another {
                m.load_target(RelationRef::new("main", "u"), cx);
            }
            m.run(sql, cx);
            let loads = m.target_pending().map(|rel| rel.name().to_owned());
            assert_eq!(loads.as_deref(), Some(if another { "u" } else { "t" }));
        });
        wait_real(cx, "the table", |cx| {
            m.read_with(cx, |m, _| {
                m.target_pending().is_none() && !m.running() && m.editable()
            })
        });
        assert_eq!(said(cx, &m), None, "another: {another}");
        let shows = m.read_with(cx, |m, _| {
            m.browse().unwrap().target().relation().name().to_owned()
        });
        assert_eq!(shows, if another { "u" } else { "t" });
    }
}

/// A save begun before the connection moved commits where it began; its count and its rows say
/// nothing of the table the tab shows next, be that described at once or only by a later run.
#[gpui_kit::test]
fn a_commit_carries_nothing_over_to_a_moved_connection(cx: &mut TestAppContext) {
    const ROWS: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, note TEXT); \
        INSERT INTO t VALUES (7, 'seventh', 'n');";
    for found in [true, false] {
        let fx = fixture(&format!("{T} INSERT INTO t VALUES (3, 'third', 'n');"), "");
        let m = ready(cx, &fx, "t");
        m.update(cx, |m, _| m.set_max_rows(Some(2)));
        run_table(cx, &m);
        assert!(m.update(cx, |m, cx| m.start_count(0, cx)), "counts");
        wait_real(cx, "the count", |cx| {
            m.read_with(cx, |m, _| {
                matches!(m.results()[0].count, CountState::Done { .. }) && !m.running()
            })
        });
        stage(cx, &m);
        assert!(m.update(cx, |m, cx| m.save(cx)), "saves");
        wait_prompt(cx, &m);
        let b = moved(
            &fx,
            if found {
                ROWS
            } else {
                "CREATE TABLE other(id)"
            },
        );
        reconnect(cx, &m, b);
        m.update(cx, |m, cx| m.commit(cx));
        let settled = |cx: &mut TestAppContext| {
            wait_idle(cx, &m);
            wait_real(cx, "the table", |cx| {
                m.read_with(cx, |m, _| m.target_pending().is_none() && !m.running())
            });
        };
        settled(cx);
        assert_eq!(value_of(&fx, "t", "note", 1), "typed", "where it began");
        if !found {
            rusqlite::Connection::open(fx.dir.path().join("data/b.db"))
                .unwrap()
                .execute_batch(ROWS)
                .unwrap();
            m.update(cx, |m, cx| m.apply_filter("id > 0", cx));
            settled(cx);
        }
        assert_eq!(name(cx, &m, 0).as_deref(), Some("seventh"), "{found}");
        m.read_with(cx, |m, _| {
            let count = &m.results()[0].count;
            let kept: Vec<_> = m.kept_rows().iter().map(|k| &k.label).collect();
            assert!(
                matches!(count, CountState::Idle) && kept.is_empty(),
                "{found}: {count:?}, {kept:?}"
            );
        });
    }
}
