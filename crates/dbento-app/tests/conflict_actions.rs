//! After a rejected save: drop the conflicting rows and save the rest, or reload them to see
//! what the database holds now.
use crate::support::{
    Fx, Opened, browsing, click_id, exec, fixture, has_tip, init_tokio, label_of, launched,
    pg_ready, present, ready, value_of, wait_idle, wait_prompt, wait_real, wait_unlocked,
};
use dbento_app::results_pane::ResultsPane;
use dbento_app::runner::{Event, RunnerTuning};
use dbento_app::staged::{Fresh, GridRow, fresh_text, was_fresh_text};
use dbento_app::tab_model::{
    COLUMNS_BLOCKED, ROWS_FROM_BLOCK, ROWS_FROM_OLD_SETTINGS, SaveState, TabModel,
};
use dbento_app::txn::{ROWS_IN_OPEN_TXN, SAVE_IN_TXN};
use dbento_core::{
    CellRef, Change, EditValue, RelationKind, RowKey, SortValue, TxnState, Workspace,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, ElementId, Entity, Focusable as _, InputEvent as _, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, TestAppContext,
};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a'), (3, 'c');";

fn was(s: &str) -> SortValue {
    SortValue::Text(s.into())
}

/// Rows 0 and 1 (ids 1, 2) staged, id 1 deleted elsewhere, and the save rejected.
fn rejected(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    let m = ready(cx, fx, "t");
    reject(cx, fx, &m);
    m
}
fn reject(cx: &mut TestAppContext, fx: &Fx, m: &Entity<TabModel>) {
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)),
        "row 0 stages"
    );
    assert!(
        m.update(cx, |m, cx| m.stage_cell(1, 1, "y", cx)),
        "row 1 stages"
    );
    exec(fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_idle(cx, m);
    assert!(
        m.read_with(cx, |m, _| m.edit_banner().is_some()),
        "the conflict shows a banner"
    );
}

#[test]
fn fresh_lines_read_as_the_spec_says() {
    assert_eq!(
        fresh_text(Fresh::Value(CellRef::Text("q"))),
        "now in database: q"
    );
    assert_eq!(fresh_text(Fresh::Gone), "now in database: row deleted");
    assert_eq!(
        was_fresh_text(CellRef::Text("b"), Some(Fresh::Value(CellRef::Null))),
        "Was: b \u{b7} now in database: NULL"
    );
    assert_eq!(was_fresh_text(CellRef::Text("b"), None), "Was: b");
}

#[gpui_kit::test]
fn the_conflicting_rows_are_listed(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    m.read_with(cx, |m, _| {
        assert_eq!(m.conflicts(), [GridRow::Loaded(0)]);
        assert!(m.can_reload_conflicts());
    });
}

#[gpui_kit::test]
fn dropping_the_conflicts_saves_the_rest_through_the_prompt(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    assert!(m.update(cx, |m, cx| m.drop_conflicts(cx)));
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits().len(), 1);
        assert_eq!(m.edits().cell(0, 1), None);
        assert_eq!(m.edits().cell(1, 1), Some(&EditValue::Text("y".into())));
        assert!(m.conflicts().is_empty());
    });
    wait_prompt(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.apply_prompt().unwrap().detail.clone()),
        "Affects 1 row. Locks are held until you choose."
    );
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, &m);
    assert_eq!(value_of(&fx, "t", "name", 2), "y");
}

#[gpui_kit::test]
fn dropping_is_one_undo_step(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    assert!(m.update(cx, |m, cx| m.drop_conflicts(cx)));
    wait_prompt(cx, &m);
    m.update(cx, |m, cx| m.rollback(cx));
    wait_idle(cx, &m);
    assert!(m.update(cx, |m, cx| m.undo(cx)));
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits().len(), 2);
        assert_eq!(m.edits().cell(0, 1), Some(&EditValue::Text("z".into())));
    });
}

#[gpui_kit::test]
fn reloading_shows_what_the_database_holds_now(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    for (row, v) in [(0, "z"), (1, "y"), (2, "x")] {
        assert!(m.update(cx, |m, cx| m.stage_cell(row, 1, v, cx)));
    }
    exec(&fx, "DELETE FROM t WHERE id IN (1, 2)");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0), GridRow::Loaded(1)]
    );
    wait_unlocked(cx, &fx);
    exec(&fx, "INSERT INTO t VALUES (1, 'q')");
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)));
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| {
            !m.reloading() && m.fresh_at(GridRow::Loaded(1), 1).is_some()
        })
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.fresh_at(GridRow::Loaded(0), 1),
            Some(Fresh::Value(CellRef::Text("q")))
        );
        assert_eq!(m.fresh_at(GridRow::Loaded(1), 1), Some(Fresh::Gone));
        assert_eq!(m.fresh_at(GridRow::Loaded(2), 1), None);
        assert_eq!(m.edits().len(), 3, "staged edits stay");
    });
}

#[gpui_kit::test]
fn reloading_on_postgres_shows_what_the_database_holds_now(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = "CREATE TABLE t(id int PRIMARY KEY, name text); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a'), (3, 'c');";
    let (db, _dir, m) = pg_ready(cx, &rt, setup, "t");
    let admin = |sql: &'static str| {
        rt.block_on(async { db.admin().await.batch_execute(sql).await.unwrap() });
    };
    for (row, v) in [(0, "z"), (1, "y"), (2, "x")] {
        assert!(m.update(cx, |m, cx| m.stage_cell(row, 1, v, cx)));
    }
    admin("DELETE FROM t WHERE id IN (1, 2)");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0), GridRow::Loaded(1)]
    );
    admin("INSERT INTO t VALUES (1, 'q')");
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)));
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| {
            !m.reloading() && m.fresh_at(GridRow::Loaded(1), 1).is_some()
        })
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.fresh_at(GridRow::Loaded(0), 1),
            Some(Fresh::Value(CellRef::Text("q")))
        );
        assert_eq!(m.fresh_at(GridRow::Loaded(1), 1), Some(Fresh::Gone));
        assert_eq!(m.fresh_at(GridRow::Loaded(2), 1), None);
        assert_eq!(m.edits().len(), 3, "staged edits stay");
    });
}

fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
fn select(cx: &mut TestAppContext, o: &Opened, row: usize, data: usize) {
    let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(row, data + 1, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    cx.run_until_parked();
}
fn click(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(o.win, |_, w, cx| w.click(id, cx)).unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_banner_offers_both_ways_forward(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "y", cx)));
    exec(&o.fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        label_of(cx, o.win, "edit-banner-drop").as_deref(),
        Some("Save the rest, drop conflicting rows")
    );
    assert_eq!(
        label_of(cx, o.win, "edit-banner-reload").as_deref(),
        Some("Reload these rows")
    );
    wait_unlocked(cx, &o.fx);
    exec(&o.fx, "INSERT INTO t VALUES (1, 'q')");
    click(cx, &o, "edit-banner-reload");
    select(cx, &o, 0, 1);
    wait_real(cx, "the fresh value", |cx| {
        label_of(cx, o.win, "status-was").as_deref() == Some("Was: b \u{b7} now in database: q")
    });
    click_id(cx, o.win, "inspector-toggle");
    assert_eq!(
        label_of(cx, o.win, ("inspector-fresh", 1usize)).as_deref(),
        Some("now in database: q")
    );
    click(cx, &o, "edit-banner-drop");
    wait_real(cx, "the prompt", |cx| present(cx, o.win, "apply-commit"));
}

#[gpui_kit::test]
fn reverting_every_conflict_leaves_nothing_to_reload(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    assert!(m.update(cx, |m, cx| m.revert_row(GridRow::Loaded(0), cx)));
    m.read_with(cx, |m, _| {
        assert!(m.conflicts().is_empty());
        assert!(!m.can_reload_conflicts());
        assert_eq!(m.edit_banner(), None, "no rejected row is left staged");
    });
    assert!(!m.update(cx, |m, cx| m.reload_conflicts(cx)));
    let m = rejected(cx, &fixture(T, ""));
    assert!(m.update(cx, |m, cx| m.revert_cell(GridRow::Loaded(0), 1, cx)));
    m.read_with(cx, |m, _| {
        assert!(m.conflicts().is_empty());
        assert!(!m.can_reload_conflicts());
    });
}

#[gpui_kit::test]
fn a_later_reload_clears_a_failed_reloads_notice(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    wait_unlocked(cx, &fx);
    exec(&fx, "ALTER TABLE t RENAME TO t2");
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)));
    wait_real(cx, "the failed reload", |cx| {
        m.read_with(cx, |m, _| !m.reloading())
    });
    assert!(m.read_with(cx, |m, _| {
        m.notice()
            .is_some_and(|n| n.starts_with("Could not reload"))
    }));
    exec(&fx, "ALTER TABLE t2 RENAME TO t");
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)));
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| !m.reloading())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.notice(), None);
        assert_eq!(m.fresh_at(GridRow::Loaded(0), 1), Some(Fresh::Gone));
    });
}

#[gpui_kit::test]
fn dropping_when_every_row_conflicts_says_nothing_is_left(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    exec(&fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert!(!m.update(cx, |m, cx| m.drop_conflicts(cx)));
    m.read_with(cx, |m, _| {
        assert_eq!(m.notice(), Some("Nothing left to save"));
        assert_eq!(m.edits().len(), 1, "the edit stays staged");
        assert!(m.edit_banner().is_some());
        assert_eq!(m.conflicts(), [GridRow::Loaded(0)]);
    });
}

#[gpui_kit::test]
fn a_conflicting_delete_says_its_row_is_gone(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.delete_row(0, cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(1, 1, "y", cx)));
    exec(&o.fx, "DELETE FROM t WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)]
    );
    wait_unlocked(cx, &o.fx);
    click(cx, &o, "edit-banner-reload");
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| {
            !m.reloading() && m.fresh_at(GridRow::Loaded(0), 0).is_some()
        })
    });
    select(cx, &o, 0, 1);
    assert_eq!(
        label_of(cx, o.win, "status-was").as_deref(),
        Some("now in database: row deleted")
    );
    click_id(cx, o.win, "inspector-toggle");
    assert_eq!(
        label_of(cx, o.win, "inspector-fresh-row").as_deref(),
        Some("now in database: row deleted")
    );
    click_id(cx, o.win, "inspector-toggle");
    click(cx, &o, "row-view-expand");
    assert_eq!(
        label_of(cx, o.win, "record-fresh-row").as_deref(),
        Some("now in database: row deleted")
    );
}

/// 'mine' staged on id 1, 'theirs' written elsewhere, and the save refused.
fn overwritten(cx: &mut TestAppContext, fx: &Fx) -> Entity<TabModel> {
    let m = ready(cx, fx, "t");
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "mine", cx)),
        "id 1 stages"
    );
    exec(fx, "UPDATE t SET name = 'theirs' WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)],
        "the overwritten row conflicts"
    );
    wait_unlocked(cx, fx);
    m
}
fn reload(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    assert!(
        m.update(cx, |m, cx| m.reload_conflicts(cx)),
        "the reload starts"
    );
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| !m.reloading())
    });
}
fn save_and_commit(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    assert!(m.update(cx, |m, cx| m.save(cx)), "the save starts");
    wait_prompt(cx, m);
    m.update(cx, |m, cx| m.commit(cx));
    wait_idle(cx, m);
}

#[gpui_kit::test]
fn reloading_a_conflict_rebaselines_it_so_the_next_save_applies(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = overwritten(cx, &fx);
    reload(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.fresh_at(GridRow::Loaded(0), 1),
            Some(Fresh::Value(CellRef::Text("theirs")))
        );
        let base = m.edits().baseline(0).expect("a baseline");
        assert!(base.contains(&("name".to_string(), was("theirs"))));
        assert_eq!(m.edits().cell(0, 1), Some(&EditValue::Text("mine".into())));
    });
    save_and_commit(cx, &m);
    assert_eq!(value_of(&fx, "t", "name", 1), "mine");
    assert!(m.read_with(cx, |m, _| m.edits().baseline(0).is_none()));
}

#[gpui_kit::test]
fn a_cell_reverted_and_staged_again_after_a_reload_keeps_the_reloaded_baseline(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, "");
    let m = overwritten(cx, &fx);
    reload(cx, &m);
    assert!(m.update(cx, |m, cx| m.revert_cell(GridRow::Loaded(0), 1, cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "mine2", cx)));
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().changes().0),
        vec![Change::Update {
            key: RowKey::typed(vec![("id".into(), SortValue::Number("1".into()))]),
            set: vec![("name".into(), EditValue::Text("mine2".into()))],
            expected: vec![("name".into(), was("theirs"))],
        }]
    );
    save_and_commit(cx, &m);
    assert_eq!(value_of(&fx, "t", "name", 1), "mine2");
}

#[gpui_kit::test]
fn a_reloaded_delete_conflict_deletes_on_the_next_save(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.delete_row(0, cx)));
    exec(&fx, "UPDATE t SET name = 'theirs' WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)]
    );
    wait_unlocked(cx, &fx);
    reload(cx, &m);
    save_and_commit(cx, &m);
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE id = 1"), 0);
}

#[gpui_kit::test]
fn reloading_a_postgres_conflict_rebaselines_it_so_the_next_save_applies(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let setup = "CREATE TABLE t(id int PRIMARY KEY, name text, at timestamptz, f float8, j json); \
                 INSERT INTO t VALUES \
                 (1, 'b', '2026-01-02 03:04:05+00', 0.1, '{\"a\": 1}'), \
                 (2, 'a', '2026-06-07 08:09:10.5+02', 1e-7, '[ 1,2 ]');";
    let (db, _dir, m) = pg_ready(cx, &rt, setup, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "mine", cx)));
    assert!(m.update(cx, |m, cx| m.delete_row(1, cx)));
    rt.block_on(async {
        db.admin()
            .await
            .batch_execute("UPDATE t SET name = 'theirs' WHERE id = 1")
            .await
            .unwrap()
    });
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)]
    );
    reload(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.fresh_at(GridRow::Loaded(0), 1),
            Some(Fresh::Value(CellRef::Text("theirs")))
        );
    });
    // Row 1 was never touched elsewhere, so its delete must not conflict on its typed values.
    save_and_commit(cx, &m);
    let (name, left): (String, i64) = rt.block_on(async {
        let c = db.admin().await;
        let name = c
            .query_one("SELECT name FROM t WHERE id = 1", &[])
            .await
            .unwrap()
            .get(0);
        let left = c
            .query_one("SELECT count(*) FROM t WHERE id = 2", &[])
            .await
            .unwrap()
            .get(0);
        (name, left)
    });
    assert_eq!((name.as_str(), left), ("mine", 0));
}

// `name` is untyped, so 5 stays a number; row 2 lets `wait_unlocked` write.
const LOOSE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name); \
                     INSERT INTO t VALUES (1, 5), (2, 'x');";

#[gpui_kit::test]
fn a_reloaded_untyped_number_saves_as_a_number_without_a_second_conflict(cx: &mut TestAppContext) {
    let fx = fixture(LOOSE, "");
    let m = ready(cx, &fx, "t");
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 1, "6", cx)));
    exec(&fx, "UPDATE t SET name = 7 WHERE id = 1");
    assert!(m.update(cx, |m, cx| m.save(cx)));
    wait_idle(cx, &m);
    assert_eq!(
        m.read_with(cx, |m, _| m.conflicts().to_vec()),
        [GridRow::Loaded(0)]
    );
    wait_unlocked(cx, &fx);
    reload(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.fresh_at(GridRow::Loaded(0), 1),
            Some(Fresh::Value(CellRef::Text("7")))
        );
    });
    save_and_commit(cx, &m);
    assert_eq!(
        value_of(&fx, "t", "typeof(name) || ':' || name", 1),
        "integer:6"
    );
}

/// Tells the tab that its session's transaction opened or ended.
fn transaction(cx: &mut TestAppContext, m: &Entity<TabModel>, state: TxnState) {
    m.update(cx, |m, cx| {
        let open = state == TxnState::Open;
        m.apply(Event::Transaction {
            state,
            statements: u64::from(open),
            since: open.then(SystemTime::now),
        });
        cx.notify();
    });
}
/// Reconnects to a copy of the table in another file, where id 1 is a row of its own.
pub(crate) fn reconnect_elsewhere(cx: &mut TestAppContext, fx: &Fx, m: &Entity<TabModel>) {
    let ws = elsewhere(fx);
    drop(m.update(cx, |m, cx| m.reconnect(ws, cx)));
    wait_real(cx, "the new session", |cx| {
        m.read_with(cx, |m, _| m.read_only().is_some())
    });
}
/// The workspace with its connection moved to that other file.
fn elsewhere(fx: &Fx) -> Arc<Workspace> {
    rusqlite::Connection::open(fx.dir.path().join("data/b.db"))
        .unwrap()
        .execute_batch(T)
        .unwrap();
    let toml = fx.dir.path().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    assert!(text.contains("data/app.db"), "{text}");
    std::fs::write(&toml, text.replace("data/app.db", "data/b.db")).unwrap();
    Arc::new(Workspace::open(fx.dir.path()).unwrap())
}
/// The rest cannot be saved because of `why`, so neither the edits nor the conflict go.
fn drops_nothing(cx: &mut TestAppContext, m: &Entity<TabModel>, why: &str) {
    let now = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, _| {
            let (edits, undo) = (m.edits().clone(), m.can_undo());
            (edits, undo, m.conflicts().to_vec(), m.save_state())
        })
    };
    let before = now(cx);
    assert_eq!((before.0.len(), before.2.len()), (2, 1), "{why}");
    assert_eq!(
        m.read_with(cx, |m, _| m.save_refusal()),
        Some(why),
        "the reason"
    );
    m.update(cx, |m, cx| m.drop_conflicts(cx));
    assert_eq!(now(cx), before, "{why}");
    assert!(!m.read_with(cx, |m, _| m.can_drop_conflicts()), "{why}");
}
fn reloads_nothing(cx: &mut TestAppContext, m: &Entity<TabModel>, why: &str) {
    assert!(!m.read_with(cx, |m, _| m.can_reload_conflicts()), "{why}");
    assert!(!m.update(cx, |m, cx| m.reload_conflicts(cx)), "{why}");
    assert!(!m.read_with(cx, |m, _| m.reloading()), "{why}");
}

#[gpui_kit::test]
fn changed_columns_drop_no_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    wait_unlocked(cx, &fx);
    exec(&fx, "ALTER TABLE t RENAME COLUMN name TO label");
    reload(cx, &m);
    drops_nothing(cx, &m, COLUMNS_BLOCKED);
}

#[gpui_kit::test]
fn an_open_transaction_drops_no_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    assert!(m.read_with(cx, |m, _| m.can_drop_conflicts()));
    transaction(cx, &m, TxnState::Open);
    drops_nothing(cx, &m, SAVE_IN_TXN);
    transaction(cx, &m, TxnState::Idle);
    assert!(m.update(cx, |m, cx| m.drop_conflicts(cx)), "once it ended");
}

#[gpui_kit::test]
fn rows_of_other_settings_drop_and_reload_no_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    reconnect_elsewhere(cx, &fx, &m);
    drops_nothing(cx, &m, ROWS_FROM_OLD_SETTINGS);
    reloads_nothing(cx, &m, ROWS_FROM_OLD_SETTINGS);
}

/// `rejected` over the first `rows` rows of a table that holds more, its stream closed.
fn rejected_page(cx: &mut TestAppContext, fx: &Fx, rows: u64) -> Entity<TabModel> {
    let tuning = RunnerTuning {
        park_at_cap: Duration::from_millis(300),
        ..RunnerTuning::default()
    };
    let m = browsing(cx, fx, "t", tuning, "");
    m.update(cx, |m, _| m.set_max_rows(Some(rows)));
    wait_real(cx, "the first page", |cx| {
        m.read_with(cx, |m, _| m.editable() && m.continuation().is_some())
    });
    reject(cx, fx, &m);
    m
}

/// A page read inside a transaction makes the whole result one of that transaction.
#[gpui_kit::test]
fn rows_of_a_block_drop_and_reload_no_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected_page(cx, &fx, 2);
    transaction(cx, &m, TxnState::Open);
    assert!(m.update(cx, |m, cx| m.continue_browse(cx)), "one page more");
    wait_real(cx, "the last page", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.results()[0].store.rows() == 3)
    });
    drops_nothing(cx, &m, ROWS_IN_OPEN_TXN);
    reloads_nothing(cx, &m, ROWS_IN_OPEN_TXN);
    transaction(cx, &m, TxnState::Idle);
    drops_nothing(cx, &m, ROWS_FROM_BLOCK);
    reloads_nothing(cx, &m, ROWS_FROM_BLOCK);
}

#[gpui_kit::test]
fn the_banner_says_why_the_rest_cannot_be_saved(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    let m = o.model(cx);
    reject(cx, &o.fx, &m);
    let tip = |cx: &mut TestAppContext| {
        has_tip(cx, &o, "edit-banner-drop")
            .then(|| label_of(cx, o.win, "tooltip-text"))
            .flatten()
    };
    assert_eq!(tip(cx), None, "nothing stands in the way");
    transaction(cx, &m, TxnState::Open);
    assert_eq!(tip(cx).as_deref(), Some(SAVE_IN_TXN));
    transaction(cx, &m, TxnState::Idle);
    reconnect_elsewhere(cx, &o.fx, &m);
    assert_eq!(tip(cx).as_deref(), Some(ROWS_FROM_OLD_SETTINGS));
    let now = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, _| {
            let (notice, banner) = (m.notice(), m.edit_banner());
            let said = (notice.map(str::to_owned), banner.map(str::to_owned));
            (said, m.edits().len(), m.conflicts().len())
        })
    };
    let before = now(cx);
    click(cx, &o, "edit-banner-drop");
    click(cx, &o, "edit-banner-reload");
    assert!(!m.read_with(cx, |m, _| m.reloading()));
    assert_eq!(now(cx), before, "both are off");
}

#[gpui_kit::test]
fn a_loading_page_drops_no_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected_page(cx, &fx, 2);
    m.update(cx, |m, cx| {
        assert!(m.continue_browse(cx), "one page more");
        assert!(!m.can_drop_conflicts(), "the page loads");
        assert!(!m.drop_conflicts(cx), "the page loads");
        assert_eq!((m.edits().len(), m.conflicts().len()), (2, 1));
    });
}

/// "Save the rest" first waits for a stream that still reads. What comes up by then refuses the
/// save, or calls it off, and the conflict is as it was.
#[gpui_kit::test]
fn a_rest_that_was_not_saved_keeps_the_conflict(cx: &mut TestAppContext) {
    const MANY: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
        WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
        INSERT INTO t SELECT x, 'v' FROM r;";
    for refused in [true, false] {
        let fx = fixture(MANY, "");
        let m = rejected_page(cx, &fx, 1_000);
        assert!(m.update(cx, |m, cx| m.continue_browse(cx)), "a page more");
        wait_real(cx, "the second park", |cx| {
            m.read_with(cx, |m, _| m.parked_at_cap().is_some())
        });
        let now = |m: &TabModel| {
            let banner = m.edit_banner().map(str::to_owned);
            (m.edits().clone(), m.conflicts().to_vec(), banner)
        };
        let before = m.read_with(cx, |m, _| now(m));
        assert_eq!((before.0.len(), before.1.len()), (2, 1), "{refused}");
        let ws = elsewhere(&fx);
        m.update(cx, |m, cx| {
            assert!(m.drop_conflicts(cx), "{refused}: the save starts");
            assert_eq!(m.save_state(), SaveState::Stopping, "{refused}");
            if refused {
                drop(m.reconnect(ws, cx));
            } else {
                drop(m.disconnect(cx));
            }
        });
        wait_idle(cx, &m);
        m.update(cx, |m, cx| {
            assert_eq!(now(m), before, "{refused}");
            assert!(m.undo(cx), "{refused}");
            assert_eq!(m.edits().len(), 1, "{refused}: undo takes the last edit");
        });
        assert_eq!(fx.count("SELECT count(*) FROM t WHERE name <> 'v'"), 0);
    }
}

/// A save of the rest that never reached the database leaves the conflict as it was, beside why.
#[gpui_kit::test]
fn a_rest_that_did_not_connect_keeps_the_conflict(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    let now = |m: &TabModel| (m.edits().clone(), m.conflicts().to_vec());
    let before = m.read_with(cx, |m, _| now(m));
    assert_eq!((before.0.len(), before.1.len()), (2, 1));
    let (file, away) = (
        fx.dir.path().join("data/app.db"),
        fx.dir.path().join("away.db"),
    );
    std::fs::rename(&file, &away).unwrap();
    assert!(m.update(cx, |m, cx| m.drop_conflicts(cx)), "starts");
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        let banner = m.edit_banner().expect("says why");
        assert!(banner.starts_with("Nothing was committed"), "{banner}");
        assert!(!banner.contains("onflict"), "{banner}");
        assert_eq!(now(m), before);
    });
    std::fs::rename(&away, &file).unwrap();
    // A rejection is a new answer: only what it names conflicts now.
    exec(&fx, "DELETE FROM t WHERE id = 2");
    assert!(m.update(cx, |m, cx| m.drop_conflicts(cx)), "starts again");
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits().len(), 1);
        assert_eq!(m.conflicts(), &[GridRow::Loaded(1)]);
    });
}

/// Edits the user discarded while that save was on its way stay discarded when it fails.
#[gpui_kit::test]
fn edits_discarded_during_a_failing_rest_stay_gone(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    let ws = elsewhere(&fx);
    std::fs::remove_file(fx.dir.path().join("data/app.db")).unwrap();
    // The next table waits on this lock, so the save fails while the discarding run still loads.
    let lock = rusqlite::Connection::open(fx.dir.path().join("data/b.db")).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    m.update(cx, |m, cx| {
        assert!(m.drop_conflicts(cx), "starts");
        assert_eq!(m.save_state(), SaveState::Applying);
        drop(m.reconnect(ws, cx));
        let sql = m.browse().unwrap().sql().to_owned();
        assert!(!m.request_run(sql, cx), "asks first");
        let id = m.discard_question().unwrap().id;
        assert!(m.answer_discard(id, true, cx).is_some(), "discards");
        assert_eq!(m.edits().len(), 0);
    });
    wait_idle(cx, &m);
    m.read_with(cx, |m, _| {
        assert!(m.target_pending().is_some(), "still loading");
        assert_eq!(m.edits().len(), 0, "stay gone");
    });
    lock.execute_batch("ROLLBACK").unwrap();
    wait_real(cx, "the table", |cx| {
        m.read_with(cx, |m, _| {
            m.target_pending().is_none() && !m.running() && m.editable()
        })
    });
    m.read_with(cx, |m, _| {
        assert_eq!((m.edits().len(), m.conflicts().len()), (0, 0));
        assert!(m.discard_question().is_none());
    });
}

#[gpui_kit::test]
fn a_reload_that_lands_on_outlived_rows_changes_nothing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = rejected(cx, &fx);
    wait_unlocked(cx, &fx);
    exec(&fx, "INSERT INTO t VALUES (1, 'other')");
    let before = m.read_with(cx, |m, _| m.edits().clone());
    assert!(m.update(cx, |m, cx| m.reload_conflicts(cx)), "reloads");
    reconnect_elsewhere(cx, &fx, &m);
    wait_real(cx, "the reload", |cx| {
        m.read_with(cx, |m, _| !m.reloading())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.edits(), &before, "the edit keeps its base");
        assert_eq!(m.fresh_at(GridRow::Loaded(0), 1), None);
        assert_eq!(m.notice(), Some(ROWS_FROM_OLD_SETTINGS));
    });
}

/// Presses the button as last drawn, with no frame between, so that only the button itself can
/// turn the click down.
fn press_as_drawn(
    cx: &mut TestAppContext,
    o: &Opened,
    id: &'static str,
    then: impl FnOnce(&mut gpui_kit::App),
) {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let position = w.find(id).bounds().center();
        let (button, modifiers) = (MouseButton::Left, Modifiers::default());
        let hover = MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        };
        w.dispatch_event(hover.to_platform_input(), cx);
        w.render_frame(cx);
        then(cx);
        let down = MouseDownEvent {
            button,
            position,
            modifiers,
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button,
            position,
            modifiers,
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_button_itself_is_off_while_the_rest_cannot_be_saved(cx: &mut TestAppContext) {
    for open in [true, false] {
        let o = launched(cx, T, "");
        o.open_relation(cx, "t", RelationKind::Table);
        o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
        let m = o.model(cx);
        reject(cx, &o.fx, &m);
        if open {
            transaction(cx, &m, TxnState::Open);
        }
        // The model would take the click by then; the view has not heard of it.
        press_as_drawn(cx, &o, "edit-banner-drop", |cx| {
            m.update(cx, |m, _| {
                m.apply(Event::Transaction {
                    state: TxnState::Idle,
                    statements: 0,
                    since: None,
                });
                assert!(m.can_drop_conflicts(), "open: {open}");
            })
        });
        let left = m.read_with(cx, |m, _| m.conflicts().len());
        assert_eq!(left, usize::from(open), "open: {open}");
    }
}
