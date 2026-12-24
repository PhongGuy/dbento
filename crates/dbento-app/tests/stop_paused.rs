//! Cancel on a paused write in the tab: it ends with what the database did, and inside a block
//! it leaves the block's earlier work alone.
use crate::support::{self, Fx, fixture, init_tokio, spec, wait_real};
use dbento_app::runner::{StatementEnd, StopReason};
use dbento_app::tab_model::TabModel;
use dbento_app::txn::TxnOutcome;
use dbento_core::TxnState;
use gpui_kit::{AppContext as _, Entity, TestAppContext};

const T: &str = "CREATE TABLE t(x);";

/// A write of `rows` rows whose RETURNING pauses in the tab.
fn write(rows: i64) -> String {
    format!(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < {rows}) \
         INSERT INTO t SELECT x FROM r RETURNING x"
    )
}

/// A tab without a row cap whose run of `sql` has paused.
fn paused(cx: &mut TestAppContext, fx: &Fx, sql: String) -> Entity<TabModel> {
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(fx, "lite")));
    m.update(cx, |m, cx| {
        m.set_max_rows(None);
        m.run(sql, cx);
    });
    wait_real(cx, "the pause", |cx| {
        m.read_with(cx, |m, _| m.paused().is_some())
    });
    m
}

fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the run's end", |cx| {
        m.read_with(cx, |m, _| m.paused().is_none() && !m.running())
    });
}

/// Whether the last result reads as done, or as the user's stop.
fn shown_done(cx: &mut TestAppContext, m: &Entity<TabModel>) -> bool {
    m.read_with(cx, |m, _| {
        let end = m.results().last().unwrap().store.end();
        let done = matches!(end, Some(StatementEnd::Complete(_)));
        let stopped = matches!(
            end,
            Some(StatementEnd::Stopped {
                reason: StopReason::User,
                ..
            })
        );
        assert!(done || stopped, "{end:?}");
        done
    })
}

#[gpui_kit::test]
fn cancel_on_a_paused_write_fires_and_shows_what_was_saved(cx: &mut TestAppContext) {
    for rows in [5_000, 200_000] {
        let fx = fixture(T, "");
        let m = paused(cx, &fx, write(rows));
        m.update(cx, |m, _| m.cancel());
        m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
        ended(cx, &m);
        let saved = fx.count("SELECT count(*) FROM t");
        assert_eq!(shown_done(cx, &m), saved == rows, "saved {saved} of {rows}");
    }
}

#[gpui_kit::test]
fn cancel_on_a_paused_write_in_a_block_keeps_the_block(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(5_000));
    let m = paused(cx, &fx, sql);
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 0));
    ended(cx, &m);
    assert!(shown_done(cx, &m), "the write ran to its end");
    m.read_with(cx, |m, _| {
        assert_eq!(m.txn().report().state, TxnState::Open);
    });
    let done = m.update(cx, |m, cx| m.end_txn(true, cx)).unwrap();
    wait_real(cx, "the commit", |_| !done.is_empty());
    assert_eq!(done.try_recv().unwrap(), TxnOutcome::Ended);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 5_001);
}

#[gpui_kit::test]
fn a_second_cancel_on_a_paused_write_in_a_block_fires(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(200_000));
    let m = paused(cx, &fx, sql);
    m.update(cx, |m, _| {
        m.cancel();
        m.cancel();
    });
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
    ended(cx, &m);
    assert!(!shown_done(cx, &m), "the cancel cut it");
}

/// The runner reads no Stop while a Commit waits, so only the cancel can end the write.
#[gpui_kit::test]
fn cancel_while_a_commit_waits_on_a_paused_write_fires_and_fails_the_commit(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(200_000));
    let m = paused(cx, &fx, sql);
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).unwrap();
        m.cancel();
        done
    });
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
    wait_real(cx, "the commit's answer", |_| !done.is_empty());
    assert_eq!(
        done.try_recv().unwrap(),
        TxnOutcome::Failed(dbento_app::runner::NOT_COMMITTED.into())
    );
    ended(cx, &m);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[gpui_kit::test]
fn cancel_on_a_paused_read_still_fires_nothing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = paused(cx, &fx, support::MANY.into());
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 0));
    ended(cx, &m);
    assert!(!shown_done(cx, &m));
}
